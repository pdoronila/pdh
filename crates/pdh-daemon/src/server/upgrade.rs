//! Self-upgrade (Phase 10, ADR 0013): hand the daemon over to a new binary
//! without losing a session.
//!
//! Old daemon ([`Sessions::upgrade`]):
//! 1. check the binary: a passing eval gate for exactly its hash, and the
//!    same protocol version (`<binary> version --json`);
//! 2. quiesce: refuse new turns, wait until every session is idle with no
//!    pending approval;
//! 3. log `daemon.handoff.started` in every live session, close them
//!    (flushing their logs);
//! 4. spawn `<binary> daemon --takeover`, give it the sessions and their
//!    client env over stdin (secrets never touch disk), wait for `ready`;
//! 5. on success, stop (clients reconnect to the successor); on any failure
//!    kill the child, resume the sessions here, log `daemon.upgrade.failed`
//!    and keep serving.
//!
//! New daemon ([`Daemon::take_over`]): binds `daemon.sock.next`, resumes
//! every session (logging `daemon.handoff.finished`), renames the socket over
//! `daemon.sock` (atomic: new connections never miss), writes `daemon.json`
//! and prints `ready <pid>`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use pdh_protocol as proto;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

use super::{Daemon, Sessions, runtime_info_path, write_private};
use crate::DaemonError;

/// How long a successor has to resume everything and say `ready`.
const READY_TIMEOUT: Duration = Duration::from_secs(120);

fn err(msg: impl Into<String>) -> DaemonError {
    DaemonError::Process(msg.into())
}

/// The daemon-wide upgrade state.
pub struct UpgradeCtl {
    upgrading: AtomicBool,
    stop: OnceLock<CancellationToken>,
    started: String,
    upgraded_from: Mutex<Option<Value>>,
    /// How long to wait for running turns before giving up.
    pub idle_timeout: Mutex<Duration>,
}

impl Default for UpgradeCtl {
    fn default() -> Self {
        Self {
            upgrading: AtomicBool::new(false),
            stop: OnceLock::new(),
            started: chrono::Utc::now().to_rfc3339(),
            upgraded_from: Mutex::new(None),
            idle_timeout: Mutex::new(Duration::from_secs(600)),
        }
    }
}

impl UpgradeCtl {
    pub(super) fn set_stop(&self, stop: CancellationToken) {
        let _ = self.stop.set(stop);
    }
}

/// What a successor is told on stdin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Handoff {
    pub sessions: Vec<HandoffSession>,
    /// `{pid, version, binary_hash}` of the daemon handing over.
    pub from: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffSession {
    pub id: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// `<socket>.next`: where a successor listens until it takes over.
pub fn next_socket(socket: &Path) -> PathBuf {
    let mut name = socket.file_name().unwrap_or_default().to_os_string();
    name.push(".next");
    socket.with_file_name(name)
}

/// Checks that `gate` passed for exactly `binary`; returns its hash.
pub fn verify_gate(binary: &Path, gate: &Value) -> Result<String, DaemonError> {
    let hash = crate::eval::file_hash(binary)
        .ok_or_else(|| err(format!("cannot read {}", binary.display())))?;
    if gate["passed"].as_bool() != Some(true) {
        return Err(err("the eval gate did not pass for this build"));
    }
    if gate["binary_hash"].as_str() != Some(hash.as_str()) {
        return Err(err(format!(
            "the eval gate was for another build (gate {}, binary {hash})",
            gate["binary_hash"].as_str().unwrap_or("none")
        )));
    }
    Ok(hash)
}

/// How long `<binary> version` may take. A freshly copied binary's first
/// exec waits for macOS to assess its signature, which under load can take
/// well over the second or so it normally does.
const VERSION_TIMEOUT: Duration = Duration::from_secs(60);

/// `<binary> version --json` → `{version, protocol}`.
pub async fn binary_version(binary: &Path) -> Result<Value, DaemonError> {
    let out = tokio::time::timeout(
        VERSION_TIMEOUT,
        tokio::process::Command::new(binary)
            .args(["version", "--json"])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| err(format!("{} version timed out", binary.display())))?
    .map_err(|e| err(format!("running {}: {e}", binary.display())))?;
    if !out.status.success() {
        return Err(err(format!(
            "{} version failed: {}",
            binary.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|e| err(format!("{} version: {e}", binary.display())))
}

impl Sessions {
    pub fn upgrading(&self) -> bool {
        self.upgrade.upgrading.load(Ordering::SeqCst)
    }

    pub async fn info(&self) -> proto::DaemonStatus {
        let exe = std::env::current_exe().ok();
        let sessions = self.running.lock().await.len();
        proto::DaemonStatus {
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").into(),
            protocol: proto::PROTOCOL_VERSION,
            binary_hash: crate::eval::current_binary_hash(),
            binary: exe,
            started: self.upgrade.started.clone(),
            upgraded_from: self
                .upgrade
                .upgraded_from
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            upgrading: self.upgrading(),
            sessions,
        }
    }

    /// Emits `topic` into every live session's log.
    pub(super) async fn broadcast(&self, topic: &str, payload: Value) {
        let all: Vec<_> = self.running.lock().await.values().cloned().collect();
        for r in all {
            let _ = r.session.kernel().emit(topic, payload.clone());
        }
    }

    /// Runs an upgrade in the background (from a tool inside a turn, which
    /// must end before the daemon can go idle). The outcome is logged.
    pub fn schedule_upgrade(self: &Arc<Self>, req: proto::DaemonUpgrade) {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(error) = me.upgrade(req).await {
                tracing::warn!(%error, "scheduled upgrade failed");
            }
        });
    }

    /// The whole handoff (see the module docs). On success this daemon is
    /// stopping when it returns.
    pub async fn upgrade(
        self: &Arc<Self>,
        req: proto::DaemonUpgrade,
    ) -> Result<proto::Upgraded, DaemonError> {
        self.guarded(
            "daemon.upgrade.failed",
            json!({ "binary": req.binary, "commit": req.commit }),
            self.upgrade_inner(&req),
        )
        .await
    }

    /// Runs `work` as the one upgrade in progress: refuses a second, stops
    /// this daemon once `work` handed over, and on a failure logs
    /// `failed_event` (`failed_payload` plus the `reason`) everywhere. The
    /// update path passes `daemon.update.failed`, an upgrade passes
    /// `daemon.upgrade.failed`.
    pub(super) async fn guarded<F>(
        self: &Arc<Self>,
        failed_event: &str,
        failed_payload: Value,
        work: F,
    ) -> Result<proto::Upgraded, DaemonError>
    where
        F: std::future::Future<Output = Result<proto::Upgraded, DaemonError>>,
    {
        if self
            .upgrade
            .upgrading
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(err("an upgrade is already in progress"));
        }
        let outcome = work.await;
        match &outcome {
            Ok(done) => {
                tracing::info!(pid = done.pid, "handed over; stopping");
                // Let the reply go out, then stop.
                if let Some(stop) = self.upgrade.stop.get().cloned() {
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        stop.cancel();
                    });
                }
            }
            Err(error) => {
                let mut payload = failed_payload;
                if let Some(map) = payload.as_object_mut() {
                    map.insert("reason".into(), json!(error.to_string()));
                }
                self.broadcast(failed_event, payload).await;
                self.upgrade.upgrading.store(false, Ordering::SeqCst);
            }
        }
        outcome
    }

    async fn upgrade_inner(
        self: &Arc<Self>,
        req: &proto::DaemonUpgrade,
    ) -> Result<proto::Upgraded, DaemonError> {
        let binary = std::path::absolute(&req.binary).map_err(|e| err(e.to_string()))?;
        let hash = verify_gate(&binary, &req.gate)?;
        let version = binary_version(&binary).await?;
        if version["protocol"].as_u64() != Some(u64::from(proto::PROTOCOL_VERSION)) {
            return Err(err(format!(
                "the new build speaks protocol {} but clients speak {}; restart clients with it instead",
                version["protocol"],
                proto::PROTOCOL_VERSION
            )));
        }
        self.wait_idle().await?;
        self.hand_over(&binary, &hash, &version, req.commit.clone(), None)
            .await
    }

    /// Closes every live session and hands them to `<binary> daemon
    /// --takeover`. On a failure, `before_resume` runs, then the sessions
    /// resume here.
    pub(super) async fn hand_over(
        self: &Arc<Self>,
        binary: &Path,
        hash: &str,
        version: &Value,
        commit: Option<String>,
        before_resume: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<proto::Upgraded, DaemonError> {
        let from = json!({
            "pid": std::process::id(),
            "version": env!("CARGO_PKG_VERSION"),
            "binary_hash": crate::eval::current_binary_hash(),
        });
        self.broadcast(
            "daemon.handoff.started",
            json!({ "to": { "binary": binary, "binary_hash": hash, "version": version["version"], "commit": commit }, "from": from }),
        )
        .await;
        // Close every live session cleanly; remember how to resume it.
        let all: Vec<_> = self.running.lock().await.drain().collect();
        let mut handoff = Handoff {
            sessions: Vec::new(),
            from,
        };
        for (id, r) in all {
            handoff.sessions.push(HandoffSession {
                id: id.clone(),
                env: r.session.client_env(),
            });
            if let Err(error) = r.close().await {
                tracing::warn!(%id, %error, "closing a session for the handoff");
            }
        }

        match self.spawn_successor(binary, &handoff).await {
            Ok(pid) => Ok(proto::Upgraded {
                pid,
                sessions: handoff.sessions.iter().map(|s| s.id.clone()).collect(),
            }),
            Err(error) => {
                // Roll back: the sessions come back here.
                if let Some(undo) = before_resume {
                    undo();
                }
                let _ = std::fs::remove_file(next_socket(&pdh_protocol::runtime::socket_path(
                    &self.config.home,
                )));
                for s in &handoff.sessions {
                    if let Err(e) = self.resume(&s.id, s.env.clone()).await {
                        tracing::warn!(id = %s.id, error = %e, "resuming after a failed upgrade");
                    }
                }
                Err(error)
            }
        }
    }

    /// Waits until no turn is running and no approval is pending.
    pub(super) async fn wait_idle(&self) -> Result<(), DaemonError> {
        let timeout = *self
            .upgrade
            .idle_timeout
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let busy: Vec<String> = self
                .running
                .lock()
                .await
                .values()
                .filter(|r| r.state() != proto::SessionState::Idle)
                .map(|r| r.id.clone())
                .collect();
            if busy.is_empty() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(err(format!(
                    "sessions still busy after {}s: {}",
                    timeout.as_secs(),
                    busy.join(", ")
                )));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Starts `<binary> daemon --takeover`; returns its pid once it is ready.
    async fn spawn_successor(&self, binary: &Path, handoff: &Handoff) -> Result<u32, DaemonError> {
        let home = &self.config.home;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(home.join("daemon.log"))
            .map_err(|e| err(format!("daemon.log: {e}")))?;
        let mut cmd = tokio::process::Command::new(binary);
        cmd.args(["daemon", "--takeover"])
            .env("PDH_HOME", home)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(log)
            .process_group(0);
        if self.config.safe {
            cmd.env("PDH_SAFE", "1");
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| err(format!("starting {}: {e}", binary.display())))?;
        let payload = serde_json::to_vec(handoff).map_err(|e| err(e.to_string()))?;
        let mut stdin = child.stdin.take().ok_or_else(|| err("no stdin"))?;
        if let Err(e) = stdin.write_all(&payload).await {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                // The child is already gone (e.g. it is a build that exits on
                // start); reading its output below will say why.
                tracing::debug!("handing over failed with broken pipe: {e}");
            } else {
                let _ = child.kill().await;
                return Err(err(format!("handing over: {e}")));
            }
        }
        drop(stdin);
        let stdout = child.stdout.take().ok_or_else(|| err("no stdout"))?;
        let mut lines = BufReader::new(stdout).lines();
        let ready = tokio::time::timeout(READY_TIMEOUT, async {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(pid) = line.strip_prefix("ready ") {
                    return pid.trim().parse::<u32>().map_err(|e| err(e.to_string()));
                }
                if let Some(reason) = line.strip_prefix("failed: ") {
                    return Err(err(format!("the new daemon failed: {reason}")));
                }
            }
            // Its stdout closed: the child is gone (or went away). Include
            // its exit status when we can read it; the phrase matters.
            let status = match child.try_wait() {
                Ok(Some(status)) => format!(" ({status})"),
                _ => String::new(),
            };
            Err(err(format!(
                "the new daemon exited before it was ready{status}"
            )))
        })
        .await;
        match ready {
            Ok(Ok(pid)) => {
                // Keep its stdout drained; it is detached from here on.
                tokio::spawn(async move {
                    while let Ok(Some(_)) = lines.next_line().await {}
                    let _ = child.wait().await;
                });
                Ok(pid)
            }
            Ok(Err(e)) => {
                let _ = child.kill().await;
                Err(e)
            }
            Err(_) => {
                let _ = child.kill().await;
                Err(err(format!(
                    "the new daemon was not ready within {}s",
                    READY_TIMEOUT.as_secs()
                )))
            }
        }
    }
}

impl Daemon {
    /// The successor's half: resume every session, take over the socket,
    /// write `daemon.json`. The daemon must have been served on
    /// [`next_socket`] with `write_runtime_info: false`.
    pub async fn take_over(&mut self, handoff: Handoff) -> Result<Vec<String>, DaemonError> {
        let home = self.sessions.config.home.clone();
        let target = pdh_protocol::runtime::socket_path(&home);
        let mut resumed = Vec::new();
        for s in &handoff.sessions {
            let (running, _) = self
                .sessions
                .resume(&s.id, s.env.clone())
                .await
                .map_err(|e| err(format!("resuming {}: {e}", s.id)))?;
            running.session.kernel().emit(
                "daemon.handoff.finished",
                json!({ "from": handoff.from, "to": { "pid": std::process::id(), "version": env!("CARGO_PKG_VERSION"), "binary_hash": crate::eval::current_binary_hash() } }),
            )?;
            running.session.kernel().flush_log()?;
            resumed.push(s.id.clone());
        }
        *self
            .sessions
            .upgrade
            .upgraded_from
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(handoff.from.clone());
        // Atomic: from here new connections reach this daemon.
        std::fs::rename(&self.socket, &target)
            .map_err(|e| err(format!("taking over {}: {e}", target.display())))?;
        self.socket = target.clone();
        let info = super::RuntimeInfo {
            pid: std::process::id(),
            socket: target,
            ws_url: self.ws_addr.map(|a| format!("ws://{a}")),
            token: self.sessions.config.token.clone(),
            protocol: proto::PROTOCOL_VERSION,
        };
        let path = runtime_info_path(&home);
        write_private(
            &path,
            &serde_json::to_string_pretty(&info).unwrap_or_default(),
        )?;
        self.info_path = Some(path);
        Ok(resumed)
    }
}
