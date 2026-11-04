//! Out-of-process plugins: a child process speaking JSON-RPC 2.0, one
//! message per line, on stdin/stdout, adapted to the kernel's `Plugin`.
//!
//! Host → plugin:
//! - `initialize {config}` once, before anything else.
//! - `service.call {service, method, args}` → result JSON.
//!
//! Plugin → host:
//! - `host.emit {topic, payload}` and `host.log {level, msg}` (notifications).
//! - `host.call_service {service, method, args}` → result JSON; only
//!   services the manifest requires or lists as optional are reachable.
//!
//! Process plugins are trusted and unsandboxed until Phase 6, which adds
//! supervision, restarts and the sandbox. See docs/adr/0003-minimal-agent.md.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

pub const MANIFEST_FILE: &str = "pdh-plugin.toml";

#[derive(Debug, thiserror::Error)]
pub enum ProcError {
    #[error("reading {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid manifest {path}: {message}")]
    Manifest { path: PathBuf, message: String },
    #[error("config does not match its schema: {}", .0.join("; "))]
    Config(Vec<String>),
}

/// `pdh-plugin.toml` for a process plugin.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcManifest {
    pub plugin: PluginSection,
    #[serde(default)]
    pub services: Services,
    #[serde(default)]
    pub config: ConfigSection,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginSection {
    pub id: String,
    pub version: String,
    /// Must be `"process"`.
    pub kind: String,
    /// Program and arguments. A relative program path resolves against the
    /// manifest's directory if it exists there, else against `PATH`.
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Services {
    #[serde(default)]
    pub provide: Vec<ServiceName>,
    #[serde(default)]
    pub require: Vec<ServiceName>,
    #[serde(default)]
    pub optional: Vec<ServiceName>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigSection {
    pub schema: Option<String>,
}

/// Reads and validates a process plugin directory.
pub fn load(dir: &Path, config: Value) -> Result<ProcPlugin, ProcError> {
    let path = dir.join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&path).map_err(|source| ProcError::Io {
        path: path.clone(),
        source,
    })?;
    let bad = |message: String| ProcError::Manifest {
        path: path.clone(),
        message,
    };
    let file: ProcManifest = toml::from_str(&text).map_err(|e| bad(e.to_string()))?;
    if file.plugin.kind != "process" {
        return Err(bad(format!(
            "kind is {:?}, expected \"process\"",
            file.plugin.kind
        )));
    }
    let Some((program, args)) = file.plugin.command.split_first() else {
        return Err(bad("command is empty".into()));
    };
    if let Some(schema) = &file.config.schema {
        validate(&dir.join(schema), &config)?;
    }
    let local = dir.join(program);
    let program = if local.is_file() {
        local
    } else {
        PathBuf::from(program)
    };
    let mut manifest = Manifest::new(file.plugin.id.as_str(), file.plugin.version.as_str());
    manifest.provide = file.services.provide.clone();
    manifest.require = file.services.require.clone();
    manifest.optional = file.services.optional.clone();
    Ok(ProcPlugin {
        manifest,
        program,
        args: args.to_vec(),
        dir: dir.to_owned(),
        config,
    })
}

fn validate(schema_path: &Path, config: &Value) -> Result<(), ProcError> {
    let text = std::fs::read_to_string(schema_path).map_err(|source| ProcError::Io {
        path: schema_path.to_owned(),
        source,
    })?;
    let bad = |message: String| ProcError::Manifest {
        path: schema_path.to_owned(),
        message,
    };
    let schema: Value = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    let validator = jsonschema::validator_for(&schema).map_err(|e| bad(e.to_string()))?;
    let errors: Vec<String> = validator
        .iter_errors(config)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(ProcError::Config(errors))
    }
}

/// A process plugin ready to mount. Each mount spawns a fresh process; the
/// process is killed when the plugin's scope is disposed.
pub struct ProcPlugin {
    manifest: Manifest,
    program: PathBuf,
    args: Vec<String>,
    dir: PathBuf,
    config: Value,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

impl Plugin for ProcPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let mut child = Command::new(&self.program)
            .args(&self.args)
            .current_dir(&self.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("spawning {}: {e}", self.program.display()))?;
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err("child has no stdio".into());
        };

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
        let pending: Pending = Arc::default();
        let conn = Arc::new(Conn {
            out: out_tx.clone(),
            pending: Arc::clone(&pending),
            next_id: AtomicU64::new(1),
        });

        ctx.spawn(async move {
            while let Some(message) = out_rx.recv().await {
                let line = format!("{message}\n");
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        })?;
        let reader_ctx = ctx.clone();
        let plugin_id = self.manifest.id.clone();
        ctx.spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    tracing::warn!(plugin = %plugin_id, %line, "non-JSON line from process plugin");
                    continue;
                };
                handle_incoming(&reader_ctx, &out_tx, &pending, message);
            }
            // The process is gone: fail everything still waiting.
            let waiting: Vec<_> = pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .drain()
                .collect();
            for (_, tx) in waiting {
                let _ = tx.send(Err("process plugin exited".into()));
            }
        })?;
        let child = Arc::new(Mutex::new(Some(child)));
        ctx.on_dispose(move || {
            // kill_on_drop sends SIGKILL.
            child.lock().unwrap_or_else(PoisonError::into_inner).take();
        })?;

        // Ordered before any service call on the same pipe.
        let init = conn.request("initialize", json!({ "config": self.config }));
        drop(init);

        for name in &self.manifest.provide {
            let service = Arc::new(ProcService {
                conn: Arc::clone(&conn),
                ctx: ctx.clone(),
                service: name.clone(),
            });
            ctx.provide(name.clone(), service)?;
        }
        Ok(())
    }
}

struct Conn {
    out: mpsc::UnboundedSender<Value>,
    pending: Pending,
    next_id: AtomicU64,
}

impl Conn {
    /// Sends a request now; the returned receiver yields its response.
    fn request(&self, method: &str, params: Value) -> oneshot::Receiver<Result<Value, String>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, tx);
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if self.out.send(message).is_err()
            && let Some(tx) = self
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id)
        {
            let _ = tx.send(Err("process plugin is not running".into()));
        }
        rx
    }
}

fn handle_incoming(
    ctx: &Context,
    out: &mpsc::UnboundedSender<Value>,
    pending: &Pending,
    message: Value,
) {
    let id = message.get("id").cloned();
    match message["method"].as_str() {
        // A response to one of our requests.
        None => {
            let Some(id) = id.and_then(|id| id.as_u64()) else {
                return;
            };
            let tx = pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            if let Some(tx) = tx {
                let result = match message.get("error") {
                    Some(error) => Err(error["message"].as_str().unwrap_or("error").to_owned()),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = tx.send(result);
            }
        }
        Some("host.emit") => {
            let p = &message["params"];
            let topic = p["topic"].as_str().unwrap_or_default();
            let payload = p.get("payload").cloned().unwrap_or(Value::Null);
            let result = match p["cause"].as_u64() {
                Some(cause) => ctx.emit_caused(topic, payload, cause),
                None => ctx.emit(topic, payload),
            };
            if let Err(error) = result {
                tracing::warn!(plugin = %ctx.plugin_id(), %error, "process plugin emit rejected");
            }
        }
        Some("host.log") => {
            let p = &message["params"];
            let msg = p["msg"].as_str().unwrap_or_default();
            tracing::info!(plugin = %ctx.plugin_id(), level = p["level"].as_str().unwrap_or("info"), "{msg}");
            let _ = ctx.emit("plugin.log", p.clone());
        }
        Some("host.call_service") => {
            let caller = ctx.clone();
            let out = out.clone();
            let p = message["params"].clone();
            let task = async move {
                let result = call_service(&caller, &p).await;
                let reply = match result {
                    Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }),
                    Err(error) => {
                        json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": error } })
                    }
                };
                let _ = out.send(reply);
            };
            if let Err(error) = ctx.spawn(task) {
                tracing::warn!(%error, "could not run host.call_service");
            }
        }
        Some(other) => {
            if id.is_some() {
                let reply = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("unknown method {other}") } });
                let _ = out.send(reply);
            }
        }
    }
}

async fn call_service(ctx: &Context, p: &Value) -> Result<Value, String> {
    let name =
        ServiceName::new(p["service"].as_str().unwrap_or_default()).map_err(|e| e.to_string())?;
    let target = ctx
        .inject(&name)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no provider for {name}"))?;
    let method = p["method"].as_str().unwrap_or_default();
    let args = p.get("args").cloned().unwrap_or(Value::Null);
    target.call(method, args).await.map_err(|e| e.to_string())
}

struct ProcService {
    conn: Arc<Conn>,
    ctx: Context,
    service: ServiceName,
}

impl ServiceObj for ProcService {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        let rx = self.conn.request(
            "service.call",
            json!({ "service": self.service, "method": method, "args": args }),
        );
        let cancel = self.ctx.cancel_token();
        Box::pin(async move {
            tokio::select! {
                () = cancel.cancelled() => Err(ServiceError::Failed("aborted_by_reload".into())),
                reply = rx => match reply {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(message)) => Err(ServiceError::Failed(message)),
                    Err(_) => Err(ServiceError::Failed("process plugin exited".into())),
                },
            }
        })
    }
}
