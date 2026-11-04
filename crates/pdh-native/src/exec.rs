use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use pdh_kernel::{BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceObj};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::svc;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);
const TAIL_BYTES: usize = 8 * 1024;

/// `exec@1`: runs `sh -c <cmd>` in the workspace. **No sandbox** (Phase 6
/// replaces this with `sandbox@1`); only plugins with the `exec` capability
/// can reach it, and the profile's policy should ask before shell tools run.
pub struct HostExec {
    manifest: Manifest,
    workspace: PathBuf,
}

impl HostExec {
    pub fn new(workspace: PathBuf) -> Self {
        Self {
            manifest: Manifest::new("pdh.host-exec", env!("CARGO_PKG_VERSION"))
                .provides(svc("exec@1")),
            workspace,
        }
    }
}

impl Plugin for HostExec {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let service = Arc::new(Exec {
            ctx: ctx.clone(),
            workspace: self.workspace.clone(),
        });
        ctx.provide(svc("exec@1"), service)?;
        Ok(())
    }
}

struct Exec {
    ctx: Context,
    workspace: PathBuf,
}

impl ServiceObj for Exec {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "run" => self.run(args).await,
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

impl Exec {
    /// `{cmd, call_id?, cause?, timeout_s?, quiet?, max_bytes?}` →
    /// `{exit_code, timed_out, output, stdout, stderr, truncated}`.
    ///
    /// Each output line is emitted as `tool.call.output` as it arrives,
    /// unless `quiet` (tools that parse machine output, like `rg --json`).
    /// `output` is the last 8 KB of both streams; with `max_bytes` (≤ 4 MB),
    /// `stdout`/`stderr` keep their *first* `max_bytes` each instead.
    async fn run(&self, args: Value) -> Result<Value, ServiceError> {
        let cmd = args["cmd"]
            .as_str()
            .ok_or_else(|| ServiceError::Failed("run needs a string `cmd`".into()))?;
        let call_id = args["call_id"].as_str().unwrap_or_default().to_owned();
        let cause = args["cause"].as_u64();
        let timeout = args["timeout_s"]
            .as_u64()
            .map_or(DEFAULT_TIMEOUT, Duration::from_secs);
        let quiet = args["quiet"].as_bool().unwrap_or(false);
        let max_bytes = args["max_bytes"]
            .as_u64()
            .map_or(TAIL_BYTES, |n| (n as usize).min(4 << 20));

        let mut child = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(&self.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| ServiceError::Failed(format!("spawning sh: {e}")))?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        if let Some(out) = child.stdout.take() {
            tokio::spawn(forward_lines(out, "stdout", tx.clone()));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(forward_lines(err, "stderr", tx.clone()));
        }
        drop(tx);

        let cancel = self.ctx.cancel_token();
        let mut tail = String::new();
        let (mut stdout, mut stderr, mut truncated) = (String::new(), String::new(), false);
        let mut seq = 0u64;
        let collect = async {
            while let Some((stream, line)) = rx.recv().await {
                if !quiet {
                    let payload =
                        json!({ "call_id": call_id, "seq": seq, "stream": stream, "text": line });
                    seq += 1;
                    let emitted = match cause {
                        Some(cause) => self.ctx.emit_caused("tool.call.output", payload, cause),
                        None => self.ctx.emit("tool.call.output", payload),
                    };
                    if let Err(error) = emitted {
                        tracing::warn!(%error, "dropping exec output");
                    }
                }
                let head = if stream == "stdout" {
                    &mut stdout
                } else {
                    &mut stderr
                };
                if head.len() + line.len() <= max_bytes {
                    head.push_str(&line);
                } else {
                    truncated = true;
                }
                tail.push_str(&line);
                if tail.len() > TAIL_BYTES {
                    let cut = tail.len() - TAIL_BYTES;
                    let cut = (cut..tail.len())
                        .find(|&i| tail.is_char_boundary(i))
                        .unwrap_or(cut);
                    tail.drain(..cut);
                }
            }
            child.wait().await
        };
        let outcome = tokio::select! {
            () = cancel.cancelled() => return Err(ServiceError::Failed("aborted_by_reload".into())),
            outcome = tokio::time::timeout(timeout, collect) => outcome,
        };
        let (exit_code, timed_out) = match outcome {
            Ok(Ok(status)) => (status.code().unwrap_or(-1), false),
            Ok(Err(e)) => return Err(ServiceError::Failed(format!("waiting for sh: {e}"))),
            Err(_) => (-1, true),
        };
        Ok(json!({
            "exit_code": exit_code,
            "timed_out": timed_out,
            "output": tail,
            "stdout": stdout,
            "stderr": stderr,
            "truncated": truncated,
        }))
    }
}

async fn forward_lines(
    reader: impl AsyncRead + Unpin,
    stream: &'static str,
    tx: mpsc::UnboundedSender<(&'static str, String)>,
) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if tx.send((stream, format!("{line}\n"))).is_err() {
            break;
        }
    }
}
