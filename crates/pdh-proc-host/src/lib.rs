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
//! Each mount is supervised: when the process exits, its in-flight calls fail
//! (`process plugin crashed …`), `plugin.process.exited` is logged, and the
//! process is restarted with backoff (`plugin.process.restarted`) behind the
//! same services, so dependents are not remounted. Too many restarts in a
//! window ends in `plugin.failed`. A [`Launcher`] lets the daemon run the
//! process inside a sandbox. See docs/adr/0006-sandbox.md.

use std::collections::{HashMap, VecDeque};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch};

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
    #[serde(default)]
    pub sandbox: SandboxSpec,
}

/// Where a process plugin may run (`[sandbox]` in its manifest).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxSpec {
    #[serde(default)]
    pub mode: SandboxMode,
    /// Container image for sandboxed runs.
    pub image: Option<String>,
    /// Needs network access inside the sandbox.
    #[serde(default)]
    pub network: bool,
    pub memory_mb: Option<u64>,
    pub cpus: Option<u32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    /// Refuse to run without a sandbox.
    Required,
    /// Sandbox when a provider is available, else run on the host.
    #[default]
    Preferred,
    /// Always on the host (it needs host binaries or the user's login).
    Host,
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
        command: file.plugin.command.clone(),
        args: args.to_vec(),
        dir: dir.to_owned(),
        config,
        sandbox: file.sandbox.clone(),
        launcher: None,
        restart: RestartPolicy::default(),
        workspace: None,
        env: Default::default(),
        label: None,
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

/// Builds the command that starts a plugin process. The default runs the
/// manifest's command on the host; the daemon substitutes one that runs it
/// inside the session's sandbox.
pub type Launcher = Arc<dyn Fn(&LaunchSpec) -> Command + Send + Sync>;

/// What a [`Launcher`] needs to know.
#[derive(Debug, Clone)]
pub struct LaunchSpec {
    /// The manifest's command, unresolved (program relative to the plugin
    /// directory or on `PATH`).
    pub command: Vec<String>,
    /// The resolved host program and its arguments.
    pub program: PathBuf,
    pub args: Vec<String>,
    /// The plugin directory.
    pub dir: PathBuf,
    /// Env values granted to the plugin (the profile entry's `env`).
    pub env: std::collections::BTreeMap<String, String>,
}

/// When to give up restarting.
#[derive(Debug, Clone, Copy)]
pub struct RestartPolicy {
    /// More than this many restarts within `window` means the plugin failed.
    pub max_restarts: usize,
    pub window: Duration,
    pub min_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: 5,
            window: Duration::from_secs(60),
            min_backoff: Duration::from_millis(200),
            max_backoff: Duration::from_secs(5),
        }
    }
}

/// A process plugin ready to mount. Each mount supervises one process at a
/// time; it is killed when the plugin's scope is disposed.
pub struct ProcPlugin {
    manifest: Manifest,
    program: PathBuf,
    command: Vec<String>,
    args: Vec<String>,
    dir: PathBuf,
    config: Value,
    sandbox: SandboxSpec,
    launcher: Option<Launcher>,
    restart: RestartPolicy,
    workspace: Option<PathBuf>,
    env: std::collections::BTreeMap<String, String>,
    label: Option<String>,
}

impl ProcPlugin {
    /// The workspace path as the process sees it, sent in `initialize`.
    /// Env values to set in the plugin's process (granted by the profile).
    pub fn with_env(mut self, env: std::collections::BTreeMap<String, String>) -> Self {
        self.env = env;
        self
    }

    /// Provide `name` instead of the manifest's services (a model plugin as
    /// one `model-provider@1` of several), labelled with the profile slot
    /// (sent in `initialize` as `label`).
    pub fn with_provide_as(mut self, name: ServiceName, label: &str) -> Self {
        self.manifest.provide = vec![name];
        self.manifest.id =
            pdh_kernel::PluginId::new(format!("{}/{label}", self.manifest.id.as_str()));
        self.label = Some(label.to_owned());
        self
    }

    pub fn with_workspace(mut self, path: impl Into<PathBuf>) -> Self {
        self.workspace = Some(path.into());
        self
    }

    pub fn sandbox(&self) -> &SandboxSpec {
        &self.sandbox
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Runs the process through `launcher` (e.g. inside a sandbox).
    pub fn with_launcher(mut self, launcher: Launcher) -> Self {
        self.launcher = Some(launcher);
        self
    }

    pub fn with_restart_policy(mut self, policy: RestartPolicy) -> Self {
        self.restart = policy;
        self
    }

    /// A command factory for this plugin's process (used for every restart).
    fn command_factory(&self) -> Arc<dyn Fn() -> Command + Send + Sync> {
        let launcher = self.launcher.clone();
        let spec = LaunchSpec {
            command: self.command.clone(),
            program: self.program.clone(),
            args: self.args.clone(),
            dir: self.dir.clone(),
            env: self.env.clone(),
        };
        Arc::new(move || match &launcher {
            Some(launch) => launch(&spec),
            None => {
                let mut c = Command::new(&spec.program);
                c.args(&spec.args).current_dir(&spec.dir).envs(&spec.env);
                c
            }
        })
    }
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// The current process, as services see it.
#[derive(Clone)]
enum Link {
    Up(Arc<Conn>),
    Restarting,
    Failed(String),
}

impl Plugin for ProcPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        // The first spawn happens here so a plugin that cannot start at all
        // fails its mount, as before.
        let init =
            json!({ "config": self.config, "workspace": self.workspace, "label": self.label });
        let factory = self.command_factory();
        let first = start(ctx, factory(), &init, &self.manifest.id)?;
        let (link_tx, link_rx) = watch::channel(Link::Up(Arc::clone(&first.conn)));
        let supervisor = Supervisor {
            ctx: ctx.clone(),
            plugin: ProcPluginHandle {
                command: Arc::clone(&factory),
                init: init.clone(),
                id: self.manifest.id.clone(),
            },
            policy: self.restart,
            link: link_tx,
        };
        ctx.spawn(supervisor.run(first))?;

        for name in &self.manifest.provide {
            let service = Arc::new(ProcService {
                link: link_rx.clone(),
                ctx: ctx.clone(),
                service: name.clone(),
            });
            ctx.provide(name.clone(), service)?;
        }
        Ok(())
    }
}

/// What the supervisor needs to start the process again.
struct ProcPluginHandle {
    command: Arc<dyn Fn() -> Command + Send + Sync>,
    /// `initialize` params.
    init: Value,
    id: pdh_kernel::PluginId,
}

/// One running process and its I/O tasks.
struct Running {
    conn: Arc<Conn>,
    child: Child,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// Spawns the process, wires its stdio and sends `initialize` (ordered
/// before any service call on the same pipe).
fn start(
    ctx: &Context,
    mut command: Command,
    init: &Value,
    plugin_id: &pdh_kernel::PluginId,
) -> Result<Running, BoxError> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("spawning {}: {e}", plugin_id))?;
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
    let writer = tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            let line = format!("{message}\n");
            if stdin.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let reader_ctx = ctx.clone();
    let id = plugin_id.clone();
    let reader = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                tracing::warn!(plugin = %id, %line, "non-JSON line from process plugin");
                continue;
            };
            handle_incoming(&reader_ctx, &out_tx, &pending, message);
        }
    });
    drop(conn.request("initialize", init.clone()));
    Ok(Running {
        conn,
        child,
        tasks: vec![writer, reader],
    })
}

struct Supervisor {
    ctx: Context,
    plugin: ProcPluginHandle,
    policy: RestartPolicy,
    link: watch::Sender<Link>,
}

impl Supervisor {
    async fn run(self, first: Running) {
        let cancel = self.ctx.cancel_token();
        let mut running = first;
        let mut restarts: VecDeque<Instant> = VecDeque::new();
        let mut backoff = self.policy.min_backoff;
        let mut attempt = 0u64;
        loop {
            let started = Instant::now();
            let status = tokio::select! {
                () = cancel.cancelled() => {
                    let _ = running.child.kill().await;
                    for t in &running.tasks { t.abort(); }
                    return;
                }
                status = running.child.wait() => status,
            };
            let _ = self.link.send(Link::Restarting);
            for t in &running.tasks {
                t.abort();
            }
            let (code, signal) = match &status {
                Ok(s) => (s.code(), s.signal()),
                Err(_) => (None, None),
            };
            let reason = match (code, signal) {
                (Some(c), _) => format!("exit {c}"),
                (None, Some(sig)) => format!("signal {sig}"),
                _ => "unknown exit".to_owned(),
            };
            let waiting: Vec<_> = running
                .conn
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .drain()
                .collect();
            let in_flight = waiting.len();
            for (_, tx) in waiting {
                let _ = tx.send(Err(format!("process plugin crashed ({reason})")));
            }
            let _ = self.ctx.emit(
                "plugin.process.exited",
                json!({ "plugin": self.plugin.id, "code": code, "signal": signal, "in_flight": in_flight }),
            );

            // A process that ran a good while resets the backoff.
            if started.elapsed() > Duration::from_secs(30) {
                backoff = self.policy.min_backoff;
            }
            let now = Instant::now();
            restarts.push_back(now);
            while restarts
                .front()
                .is_some_and(|t| now.duration_since(*t) > self.policy.window)
            {
                restarts.pop_front();
            }
            if restarts.len() > self.policy.max_restarts {
                let error = format!(
                    "exited {} times within {:?}; giving up ({reason})",
                    restarts.len(),
                    self.policy.window
                );
                let _ = self.link.send(Link::Failed(error.clone()));
                let _ = self.ctx.emit(
                    "plugin.failed",
                    json!({ "plugin": self.plugin.id, "error": error }),
                );
                return;
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(self.policy.max_backoff);
            attempt += 1;
            match start(
                &self.ctx,
                (self.plugin.command)(),
                &self.plugin.init,
                &self.plugin.id,
            ) {
                Ok(next) => {
                    let _ = self.ctx.emit(
                        "plugin.process.restarted",
                        json!({ "plugin": self.plugin.id, "attempt": attempt }),
                    );
                    let _ = self.link.send(Link::Up(Arc::clone(&next.conn)));
                    running = next;
                }
                Err(error) => {
                    let error = error.to_string();
                    let _ = self.link.send(Link::Failed(error.clone()));
                    let _ = self.ctx.emit(
                        "plugin.failed",
                        json!({ "plugin": self.plugin.id, "error": error }),
                    );
                    return;
                }
            }
        }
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
    link: watch::Receiver<Link>,
    ctx: Context,
    service: ServiceName,
}

/// How long a call waits for a restarting process before failing.
const RESTART_WAIT: Duration = Duration::from_secs(10);

impl ServiceObj for ProcService {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        let cancel = self.ctx.cancel_token();
        let mut link = self.link.clone();
        let params = json!({ "service": self.service, "method": method, "args": args });
        Box::pin(async move {
            let conn = tokio::time::timeout(RESTART_WAIT, async {
                loop {
                    let current = link.borrow_and_update().clone();
                    match current {
                        Link::Up(conn) => return Ok(conn),
                        Link::Failed(error) => {
                            return Err(format!("process plugin failed: {error}"));
                        }
                        Link::Restarting => {
                            if link.changed().await.is_err() {
                                return Err("process plugin stopped".to_owned());
                            }
                        }
                    }
                }
            })
            .await
            .map_err(|_| ServiceError::Failed("process plugin is restarting".into()))?
            .map_err(ServiceError::Failed)?;
            let rx = conn.request("service.call", params);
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
