//! The kernel-facing plugins: `sandbox@1` over a session's [`Sandboxes`],
//! and `exec@1` (for `tool-shell`) on top of `sandbox@1`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{Mount, Sandboxes, WORKSPACE};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

fn failed(e: impl std::fmt::Display) -> ServiceError {
    ServiceError::Failed(e.to_string())
}

/// `sandbox@1`. Methods (see docs/adr/0006-sandbox.md):
/// - `default {}` → `{sandbox_id}`: the session's tool container.
/// - `create {image?, mounts?, network?}` → `{sandbox_id}`.
/// - `exec {sandbox_id, argv, cwd?, env?, call_id?, cause?, timeout_s?}` →
///   `{exit_code, timed_out, output}`; lines stream as `tool.call.output`.
/// - `copy_in {sandbox_id, host_path, guest_dir}`,
///   `copy_out {sandbox_id, guest_path, host_dir}`, `destroy {sandbox_id}`.
///
/// Network is off unless asked for *and* `policy@1` allows the synthetic
/// call `sandbox.network`.
pub struct SandboxPlugin {
    manifest: Manifest,
    sandboxes: Arc<Sandboxes>,
    /// Whether the tool container asks for network.
    network: bool,
}

impl SandboxPlugin {
    pub fn new(sandboxes: Arc<Sandboxes>, network: bool) -> Self {
        Self {
            manifest: Manifest::new(
                format!("pdh.sandbox.{}", sandboxes.backend().name()),
                env!("CARGO_PKG_VERSION"),
            )
            .provides(svc("sandbox@1"))
            .optionally(svc("policy@1")),
            sandboxes,
            network,
        }
    }
}

impl Plugin for SandboxPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let service = Arc::new(Service {
            ctx: ctx.clone(),
            sandboxes: Arc::clone(&self.sandboxes),
            network: self.network,
        });
        ctx.provide(svc("sandbox@1"), service)?;
        Ok(())
    }
}

struct Service {
    ctx: Context,
    sandboxes: Arc<Sandboxes>,
    network: bool,
}

impl ServiceObj for Service {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "default" => {
                    let id = self.container(None, &[], self.network, "tools").await?;
                    Ok(json!({ "sandbox_id": id }))
                }
                "create" => {
                    let mounts: Vec<Mount> =
                        serde_json::from_value(args["mounts"].clone()).unwrap_or_default();
                    let wants = args["network"].as_bool().unwrap_or(false);
                    let id = self
                        .container(args["image"].as_str(), &mounts, wants, "create")
                        .await?;
                    Ok(json!({ "sandbox_id": id }))
                }
                "exec" => self.exec(args).await,
                "copy_in" => {
                    let id = self.resolve(&args).await?;
                    let host = PathBuf::from(args["host_path"].as_str().unwrap_or_default());
                    let guest = args["guest_dir"].as_str().unwrap_or(WORKSPACE);
                    self.sandboxes
                        .copy_in(&id, &host, guest)
                        .await
                        .map_err(failed)?;
                    Ok(json!({}))
                }
                "copy_out" => {
                    let id = self.resolve(&args).await?;
                    let guest = args["guest_path"].as_str().unwrap_or_default();
                    let host = PathBuf::from(args["host_dir"].as_str().unwrap_or_default());
                    self.sandboxes
                        .copy_out(&id, guest, &host)
                        .await
                        .map_err(failed)?;
                    Ok(json!({}))
                }
                "destroy" => {
                    let id = self.resolve(&args).await?;
                    self.sandboxes.destroy(&id).await.map_err(failed)?;
                    Ok(json!({}))
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

impl Service {
    /// `sandbox_id`, where `"default"` (or none) is the tool container.
    async fn resolve(&self, args: &Value) -> Result<String, ServiceError> {
        match args["sandbox_id"].as_str() {
            Some(id) if id != "default" => Ok(id.to_owned()),
            _ => self.container(None, &[], self.network, "tools").await,
        }
    }

    async fn container(
        &self,
        image: Option<&str>,
        mounts: &[Mount],
        wants_network: bool,
        reason: &str,
    ) -> Result<String, ServiceError> {
        let network = wants_network && self.network_granted(image, reason).await;
        let (id, _) = self
            .sandboxes
            .ensure(image, mounts, network)
            .await
            .map_err(failed)?;
        Ok(id)
    }

    async fn network_granted(&self, image: Option<&str>, reason: &str) -> bool {
        let Ok(Some(policy)) = self.ctx.inject(&svc("policy@1")) else {
            return false;
        };
        let call = json!({
            "call_id": format!("sandbox-network-{reason}"),
            "name": "sandbox.network",
            "input": { "image": image, "reason": reason },
        });
        let granted = policy
            .call("decide", json!({ "call": call }))
            .await
            .is_ok_and(|v| v["decision"] == "allow");
        let _ = self.ctx.emit(
            "sandbox.network",
            json!({ "granted": granted, "image": image, "reason": reason }),
        );
        granted
    }

    async fn exec(&self, args: Value) -> Result<Value, ServiceError> {
        let id = self.resolve(&args).await?;
        let argv: Vec<String> = match (&args["argv"], args["cmd"].as_str()) {
            (Value::Array(a), _) => a
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
            (_, Some(cmd)) => vec!["sh".into(), "-c".into(), cmd.into()],
            _ => return Err(ServiceError::Failed("exec needs `argv` or `cmd`".into())),
        };
        let cwd = args["cwd"].as_str().unwrap_or(WORKSPACE).to_owned();
        let env: BTreeMap<String, String> =
            serde_json::from_value(args["env"].clone()).unwrap_or_default();
        let timeout = args["timeout_s"]
            .as_u64()
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_TIMEOUT);
        let call_id = args["call_id"].as_str().unwrap_or_default().to_owned();
        let cause = args["cause"].as_u64();
        let quiet = args["quiet"].as_bool().unwrap_or(false);
        let max_bytes = args["max_bytes"]
            .as_u64()
            .map_or(16 * 1024, |n| (n as usize).min(4 << 20));
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let ctx = self.ctx.clone();
        let streamer = tokio::spawn(async move {
            let mut seq = 0u64;
            while let Some(text) = rx.recv().await {
                let payload = json!({ "call_id": call_id, "seq": seq, "text": text });
                let _ = match cause {
                    Some(cause) => ctx.emit_caused("tool.call.output", payload, cause),
                    None => ctx.emit("tool.call.output", payload),
                };
                seq += 1;
            }
        });
        let result = self
            .sandboxes
            .exec_capped(
                &id,
                &argv,
                &cwd,
                &env,
                timeout,
                (!quiet).then_some(tx),
                max_bytes,
            )
            .await
            .map_err(failed)?;
        let _ = streamer.await;
        Ok(serde_json::to_value(result).unwrap_or(Value::Null))
    }
}

/// `exec@1` for `tool-shell`, run in the session's tool container through
/// `sandbox@1` (the drop-in replacement for `host-exec`).
pub struct SandboxExec {
    manifest: Manifest,
}

impl SandboxExec {
    pub fn new() -> Self {
        Self {
            manifest: Manifest::new("pdh.sandbox-exec", env!("CARGO_PKG_VERSION"))
                .provides(svc("exec@1"))
                .requires(svc("sandbox@1")),
        }
    }
}

impl Default for SandboxExec {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for SandboxExec {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        ctx.provide(svc("exec@1"), Arc::new(Exec { ctx: ctx.clone() }))?;
        Ok(())
    }
}

struct Exec {
    ctx: Context,
}

impl ServiceObj for Exec {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            if method != "run" {
                return Err(ServiceError::UnknownMethod(method.to_owned()));
            }
            let sandbox = self
                .ctx
                .inject(&svc("sandbox@1"))
                .map_err(failed)?
                .ok_or_else(|| ServiceError::Failed("no sandbox@1 provider".into()))?;
            let cmd = args["cmd"]
                .as_str()
                .ok_or_else(|| ServiceError::Failed("run needs a string `cmd`".into()))?;
            sandbox
                .call(
                    "exec",
                    json!({
                        "sandbox_id": "default",
                        "cmd": cmd,
                        "cwd": WORKSPACE,
                        "call_id": args["call_id"],
                        "cause": args["cause"],
                        "timeout_s": args["timeout_s"],
                        "quiet": args["quiet"],
                        "max_bytes": args["max_bytes"],
                    }),
                )
                .await
        })
    }
}
