//! The daemon's sessions: create, resume, fork, list, search; turns and
//! plugin management for each running one.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::FutureExt;
use pdh_kernel::Event;
use pdh_log::{BlobStore, EventDraft, JsonlSink, SessionId};
use pdh_protocol as proto;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

use super::later;
use crate::profile::{Entry, Profile};
use crate::{Approvals, DaemonError, Session, SessionOptions};

/// Daemon-wide settings.
#[derive(Clone)]
pub struct DaemonConfig {
    /// `$PDH_HOME`: sessions live in `<home>/sessions/<id>/`.
    pub home: PathBuf,
    /// Every connection must present this in `initialize`.
    pub token: String,
    /// Key for redaction markers; `None` uses `$PDH_HOME/redaction.key`.
    pub redaction_key: Option<[u8; 32]>,
    /// Every session built-in plugins only (`pdh --safe daemon`).
    pub safe: bool,
    /// Where granted secrets are looked up after the client's env (the
    /// keychain); `None` skips it.
    pub credentials: Option<pdh_credentials::Credentials>,
}

/// A session loaded in the daemon.
pub struct Running {
    pub id: String,
    pub dir: PathBuf,
    pub session: Session,
    turn: Mutex<Option<JoinHandle<()>>>,
    turns: AtomicU64,
    /// Messages waiting for the next turn (ADR 0021).
    queue: Mutex<super::queue::Queue>,
    /// Steers sent during the running turn.
    steers: Mutex<Vec<super::queue::Steer>>,
    /// A mode set for every session while this one was mid-turn: applied
    /// when the turn ends (with `$PDH_HOME`).
    pending_mode: Mutex<Option<(String, PathBuf)>>,
    /// Settings → Codemax changed while this codemax session was mid-turn:
    /// its profile is rebuilt when the turn ends (with `$PDH_HOME`).
    pending_refresh: Mutex<Option<PathBuf>>,
}

impl Running {
    pub fn log(&self) -> PathBuf {
        self.dir.join("session.jsonl")
    }

    pub fn turn_running(&self) -> bool {
        self.turn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|t| !t.is_finished())
    }

    pub fn state(&self) -> proto::SessionState {
        if !self.turn_running() {
            proto::SessionState::Idle
        } else if self.session.pending_approvals().is_empty() {
            proto::SessionState::Running
        } else {
            proto::SessionState::Waiting
        }
    }

    pub fn pending(&self) -> Vec<proto::PendingApproval> {
        self.session
            .pending_approvals()
            .into_iter()
            .map(|e| proto::PendingApproval {
                call_id: e.payload["call_id"].as_str().unwrap_or_default().to_owned(),
                name: e.payload["name"].as_str().unwrap_or_default().to_owned(),
                input: e.payload["input"].clone(),
                seq: e.seq,
                reason: e.payload["reason"].as_str().map(str::to_owned),
                guarded: e.payload["guarded"] == true,
            })
            .collect()
    }

    /// Starts a turn in the background; progress is on the bus. While a
    /// turn runs, `when` decides: steer into it, queue for the next, or
    /// (absent) answer BUSY.
    pub fn submit(
        self: &Arc<Self>,
        text: String,
        images: Vec<proto::Image>,
        when: Option<proto::When>,
    ) -> Result<proto::Submitted, proto::RpcError> {
        for image in &images {
            if image.data.len() > MAX_IMAGE_BASE64 {
                return Err(proto::RpcError::new(
                    proto::code::INVALID_PARAMS,
                    "image larger than 5 MB",
                ));
            }
        }
        let mut slot = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.as_ref().is_some_and(|t| !t.is_finished()) {
            let turn = self.turns.load(Ordering::SeqCst);
            let emit_failed = |e: pdh_kernel::KernelError| {
                proto::RpcError::new(proto::code::INTERNAL, e.to_string())
            };
            return match when {
                None => Err(proto::RpcError::new(
                    proto::code::BUSY,
                    "a turn is already running in this session",
                )),
                Some(proto::When::Steer) => {
                    let mut payload = json!({ "turn": turn, "text": text });
                    if !images.is_empty() {
                        payload["images"] = serde_json::to_value(&images).unwrap_or_default();
                    }
                    // Logged and recorded under the turn lock, so the turn's
                    // end (which takes it too) either sees this steer or has
                    // already let go of the slot.
                    let seq = self
                        .session
                        .kernel()
                        .emit("session.steer", payload)
                        .map_err(emit_failed)?;
                    self.steers
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(super::queue::Steer { seq, text, images });
                    Ok(proto::Submitted {
                        turn,
                        queued: None,
                        steered: true,
                    })
                }
                Some(proto::When::Queue) => {
                    let item = self
                        .queue
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(text, images);
                    self.session
                        .kernel()
                        .emit("session.queued", super::queue::queued_payload(&item))
                        .map_err(emit_failed)?;
                    Ok(proto::Submitted {
                        turn,
                        queued: Some(item.id),
                        steered: false,
                    })
                }
            };
        }
        let input = super::queue::turn_input(&text, &images, &[]);
        Ok(proto::Submitted {
            turn: self.start(&mut slot, input),
            queued: None,
            steered: false,
        })
    }

    /// Starts a turn in `slot` (held by the caller).
    fn start(self: &Arc<Self>, slot: &mut Option<JoinHandle<()>>, input: Value) -> u64 {
        // A new turn answers an open "Continue?" (the person moved on).
        for e in self.session.pending_approvals() {
            if let Some(id) = e.payload["call_id"]
                .as_str()
                .filter(|id| later::is_later(id))
                && let Err(error) = self.session.dismiss(id, "a new turn started")
            {
                tracing::warn!(%error, "dismissing a paused turn's offer");
            }
        }
        let turn = self.turns.fetch_add(1, Ordering::SeqCst) + 1;
        self.steers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        // Dispatch is synchronous: once the turn is over, its paused end
        // (if it paused) is already in here, or, if this filled up, in the
        // log (`paused_end`).
        let ends = self
            .session
            .kernel()
            .subscribe("session.turn.incomplete", TURN_ENDS)
            .ok();
        let running = Arc::clone(self);
        *slot = Some(tokio::spawn(async move {
            // A panic anywhere in the turn still ends it with
            // `session.turn.failed`, so clients don't wait forever.
            let result = match turn_result(running.session.run_turn_input(input)).await {
                Ok(result) => Some(result),
                Err(error) => {
                    let _ = running.session.kernel().emit(
                        "session.turn.failed",
                        json!({ "turn": turn, "error": error }),
                    );
                    None
                }
            };
            let paused = ends
                .map(|mut ends| std::iter::from_fn(|| ends.try_recv()).collect())
                .and_then(|ends| paused_end(ends, running.session.kernel(), &running.log()))
                .filter(|_| result.is_some());
            running.after_turn(result, paused);
        }));
        turn
    }

    /// The end of a turn: steers it never read run next (so a correction is
    /// never lost), else the next queued message. After a failed turn
    /// nothing starts on its own. (A cancelled turn never gets here.) A
    /// turn that `paused` (its continue ask timed out) with nothing to run
    /// next leaves a "Continue?" question open (`later`).
    fn after_turn(self: &Arc<Self>, result: Option<Value>, paused: Option<Arc<Event>>) {
        let mut slot = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        let steers =
            std::mem::take(&mut *self.steers.lock().unwrap_or_else(PoisonError::into_inner));
        let next = result.and_then(|result| {
            let unread = super::queue::unread(steers, &result);
            if !unread.is_empty() {
                return Some(super::queue::steers_input(&unread));
            }
            let item = self
                .queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .items
                .pop_front()?;
            let _ = self.session.kernel().emit(
                "session.unqueued",
                json!({ "id": item.id, "reason": "sent" }),
            );
            Some(super::queue::turn_input(&item.text, &item.images, &[]))
        });
        match next {
            Some(input) => {
                self.start(&mut slot, input);
            }
            // Let go of this (finishing) task, so a submit from now on
            // starts a turn instead of steering into this one.
            None => {
                // Logged before the slot frees, so a wait that sees the
                // session idle sees the question too.
                if let Some(e) = paused
                    && let Err(error) = self.session.kernel().emit_caused(
                        "tool.call.approval.requested",
                        later::offer(e.seq, &e.payload),
                        e.seq,
                    )
                {
                    tracing::warn!(%error, "offering to continue a paused turn");
                }
                *slot = None;
                let pending = self
                    .pending_mode
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                let refresh = self
                    .pending_refresh
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                if pending.is_some() || refresh.is_some() {
                    let me = Arc::clone(self);
                    tokio::spawn(async move {
                        if let Some((mode, home)) = pending {
                            me.set_mode(&home, &mode).await;
                        }
                        if let Some(home) = refresh {
                            me.refresh_codemax(&home).await;
                        }
                    });
                }
            }
        }
    }

    /// Switches to `mode` (ask or auto) now, or when the running turn ends.
    /// A session in plan mode keeps it: plans are per session.
    pub async fn set_mode(self: &Arc<Self>, home: &Path, mode: &str) {
        let current = crate::settings::Settings::load(&self.dir).map(|s| s.mode);
        if current.as_deref() == Some("plan") || current.as_deref() == Some(mode) {
            return;
        }
        if self.turn_running() {
            *self
                .pending_mode
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some((mode.to_owned(), home.to_owned()));
            return;
        }
        let change = crate::settings::Change {
            mode: Some(mode.to_owned()),
            ..Default::default()
        };
        if let Err(error) = self.configure(home, change).await {
            tracing::warn!(%error, session = self.id, "setting the mode for every session");
        }
    }

    /// Rebuilds a codemax session's profile after Settings → Codemax
    /// changed: now, or when the running turn ends. Other sessions are left
    /// alone.
    pub async fn refresh_codemax(self: &Arc<Self>, home: &Path) {
        if !crate::settings::Settings::load(&self.dir).is_some_and(|s| s.codemax) {
            return;
        }
        if self.turn_running() {
            *self
                .pending_refresh
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(home.to_owned());
            return;
        }
        let change = crate::settings::Change::default();
        if let Err(error) = self.configure(home, change).await {
            tracing::warn!(%error, session = self.id, "applying codemax settings");
        }
    }

    /// Takes a queued message off the queue; with `send`, it goes to the
    /// agent now (into the running turn, or as a new turn). Logs
    /// `session.unqueued {id, reason: removed | steered | sent}`.
    pub fn unqueue(self: &Arc<Self>, id: &str, send: bool) -> Result<bool, proto::RpcError> {
        let Some(item) = self
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(id)
        else {
            return Ok(false);
        };
        // Logged first, so a client drops the queued message before the
        // turn it becomes shows up.
        let reason = match (send, self.turn_running()) {
            (false, _) => "removed",
            (true, true) => "steered",
            (true, false) => "sent",
        };
        self.session
            .kernel()
            .emit("session.unqueued", json!({ "id": id, "reason": reason }))
            .map_err(|e| proto::RpcError::new(proto::code::INTERNAL, e.to_string()))?;
        if send {
            self.submit(item.text, item.images, Some(proto::When::Steer))?;
        }
        Ok(true)
    }

    /// The messages waiting for the next turn.
    pub fn queued(&self) -> Vec<super::queue::Queued> {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .items
            .iter()
            .cloned()
            .collect()
    }

    /// Aborts the running turn. Everything it was doing is dropped: open tool
    /// calls are closed as `cancelled`, plugin instances mid-call are
    /// discarded, and `session.turn.cancelled` tells the session store to
    /// answer unanswered tool calls.
    pub async fn cancel(&self) -> Result<bool, DaemonError> {
        let task = self
            .turn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(task) = task.filter(|t| !t.is_finished()) else {
            return Ok(false);
        };
        task.abort();
        let _ = task.await;
        self.session.kernel().emit(
            "session.turn.cancelled",
            json!({ "turn": self.turns.load(Ordering::SeqCst) }),
        )?;
        Ok(true)
    }

    /// Switches the agent between turns (a settings change).
    pub async fn switch_agent(&self, home: &Path, name: &str) -> Result<Value, DaemonError> {
        let from =
            crate::agent::active(&crate::profile::Profile::read(self.session.profile_path())?);
        let (to, models) = if name == "default" {
            ("default".to_owned(), Vec::new())
        } else {
            let path = crate::agent::locate(name, home, self.session.workspace())?;
            let agent = crate::agent::load(&path)?;
            (agent.name, agent.models)
        };
        self.configure(
            home,
            crate::settings::Change {
                agent: Some(name.to_owned()),
                ..Default::default()
            },
        )
        .await?;
        let payload = json!({ "from": from, "to": to, "models": models });
        self.session
            .kernel()
            .emit("agent.switched", payload.clone())?;
        Ok(payload)
    }

    /// Changes the session's settings between turns (mode, patches, agent),
    /// or with an empty change re-reads the source profile and patches.
    /// The profile is rebuilt and only changed slots reload. Logs
    /// `session.settings.changed`.
    pub async fn configure(
        &self,
        home: &Path,
        change: crate::settings::Change,
    ) -> Result<crate::settings::Settings, DaemonError> {
        if self.turn_running() {
            return Err(DaemonError::Busy(
                "a turn is running; change settings between turns".into(),
            ));
        }
        let mut settings = crate::settings::Settings::load_or_legacy(&self.dir)?;
        let before = (settings.mode.clone(), settings.codemax);
        settings.apply(change, home)?;
        let built =
            crate::settings::recompose(&settings, &self.dir, home, self.session.workspace())?;
        settings.save(&self.dir)?;
        // Codemax (ADR 0025): a new mode routes to its model, so a model
        // picked by hand lasts until the mode changes.
        if settings.codemax && (before.0 != settings.mode || !before.1) {
            self.session.clear_model()?;
        }
        self.session.reload_profile().await?;
        let mut payload = settings.json();
        payload["models"] = built
            .effective
            .entry("model")
            .map(|e| e.config["models"].clone())
            .unwrap_or(Value::Null);
        self.session
            .kernel()
            .emit("session.settings.changed", payload)?;
        Ok(settings)
    }

    pub async fn close(&self) -> Result<(), DaemonError> {
        if let Some(task) = self
            .turn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
        self.session.close().await
    }

    pub async fn plugins(&self) -> Result<Vec<proto::PluginInfo>, DaemonError> {
        let snapshot = self.session.kernel().snapshot().await?;
        let slots = self.session.slots().await;
        let hashes = self.session.artifact_hashes();
        let mut out = Vec::new();
        for p in &snapshot.plugins {
            let slot = slots.iter().find(|(_, id)| id == &p.id);
            let provides: Vec<String> = snapshot
                .providers
                .iter()
                .filter(|(_, ids)| ids.contains(&p.id))
                .map(|(s, _)| s.as_str().to_owned())
                .collect();
            out.push(proto::PluginInfo {
                slot: slot.map(|(e, _)| e.slot.clone()),
                plugin: p.id.as_str().to_owned(),
                version: p.version.clone(),
                state: format!("{:?}", p.state).to_lowercase(),
                source: slot.and_then(|(e, _)| source_of(e)),
                config: slot.map(|(e, _)| e.config.clone()).unwrap_or(Value::Null),
                artifact_hash: hashes.get(p.id.as_str()).cloned(),
                provides,
                requires: p.require.iter().map(|s| s.as_str().to_owned()).collect(),
            });
        }
        Ok(out)
    }

    pub async fn load_plugin(&self, req: proto::PluginLoad) -> Result<proto::Loaded, DaemonError> {
        let current = self
            .session
            .slots()
            .await
            .into_iter()
            .find(|(e, _)| e.slot == req.slot)
            .map(|(e, _)| e);
        let mut entry = match (&req.source, current) {
            (Some(_), current) => Entry {
                slot: req.slot.clone(),
                wasm: None,
                process: None,
                native: None,
                config: current
                    .as_ref()
                    .map(|c| c.config.clone())
                    .unwrap_or_else(|| json!({})),
                provide_as: current.as_ref().and_then(|c| c.provide_as.clone()),
                dirs: current.as_ref().map(|c| c.dirs.clone()).unwrap_or_default(),
                data: current.as_ref().and_then(|c| c.data.clone()),
                env: current.map(|c| c.env).unwrap_or_default(),
                // A new source is a different plugin: it does not inherit the
                // old one's grant to reach private addresses.
                private_net: false,
            },
            (None, Some(current)) => current,
            (None, None) => {
                return Err(DaemonError::Profile(format!(
                    "no slot {:?}; give a source to add one",
                    req.slot
                )));
            }
        };
        match req.source {
            Some(proto::PluginSource::Wasm(dir)) => entry.wasm = Some(dir),
            Some(proto::PluginSource::Process(dir)) => entry.process = Some(dir),
            Some(proto::PluginSource::Native(name)) => entry.native = Some(name),
            None => {}
        }
        if let Some(config) = req.config {
            entry.config = config;
        }
        if let Some(env) = req.env {
            entry.env = env;
        }
        self.put(entry).await
    }

    pub async fn set_config(
        &self,
        slot: &str,
        config: Value,
    ) -> Result<proto::Loaded, DaemonError> {
        let mut entry = self
            .session
            .slots()
            .await
            .into_iter()
            .find(|(e, _)| e.slot == slot)
            .map(|(e, _)| e)
            .ok_or_else(|| DaemonError::Profile(format!("no slot {slot:?}")))?;
        entry.config = config;
        self.put(entry).await
    }

    async fn put(&self, entry: Entry) -> Result<proto::Loaded, DaemonError> {
        let id = self.session.set_slot(entry).await?;
        self.session.kernel().settle().await?;
        let state = self
            .session
            .kernel()
            .snapshot()
            .await?
            .state(id.as_str())
            .map(|s| format!("{s:?}").to_lowercase())
            .unwrap_or_else(|| "unknown".into());
        Ok(proto::Loaded {
            plugin: id.as_str().to_owned(),
            state,
        })
    }
}

/// 5 MB of image, base64-encoded.
const MAX_IMAGE_BASE64: usize = 5 * 1024 * 1024 * 4 / 3 + 4;

fn source_of(entry: &Entry) -> Option<proto::PluginSource> {
    match (&entry.wasm, &entry.process, &entry.native) {
        (Some(d), _, _) => Some(proto::PluginSource::Wasm(d.clone())),
        (_, Some(d), _) => Some(proto::PluginSource::Process(d.clone())),
        (_, _, Some(n)) => Some(proto::PluginSource::Native(n.clone())),
        _ => None,
    }
}

/// `self.upgrade` → the daemon's handoff, once the requesting turn ends.
struct DaemonUpgrader(std::sync::Weak<Sessions>);

impl crate::selfhost::Upgrader for DaemonUpgrader {
    fn schedule(&self, req: proto::DaemonUpgrade) -> Result<(), String> {
        let sessions = self
            .0
            .upgrade()
            .ok_or_else(|| "the daemon is shutting down".to_owned())?;
        if sessions.upgrading() {
            return Err("an upgrade is already in progress".into());
        }
        sessions.schedule_upgrade(req);
        Ok(())
    }
}

/// The main session's way into the daemon (ADR 0023), and `sessions@1`'s
/// (ADR 0026).
struct DaemonOrchestrator {
    sessions: std::sync::Weak<Sessions>,
    /// Sessions started with `notify: false`: their first turn's end, for
    /// `wait` (listened for before the task went in, so a fast answer is
    /// never missed).
    first: Mutex<HashMap<String, tokio::sync::watch::Receiver<Option<Value>>>>,
}

impl DaemonOrchestrator {
    fn new(sessions: std::sync::Weak<Sessions>) -> Self {
        Self {
            sessions,
            first: Mutex::new(HashMap::new()),
        }
    }

    fn sessions(&self) -> Result<Arc<Sessions>, String> {
        self.sessions
            .upgrade()
            .ok_or_else(|| "the daemon is shutting down".to_owned())
    }
}

impl DaemonOrchestrator {
    /// Waits until session `id` has started turn `n` and no turn is running,
    /// then answers that turn's end from its log: `{status, text, error?}`.
    /// Checked often, not only on events: a turn's tail (after its last
    /// event) still counts as running.
    async fn wait_for_turn(
        &self,
        id: &str,
        n: u64,
        timeout: std::time::Duration,
    ) -> Result<Value, String> {
        let s = self.sessions()?;
        uuid_of(id).map_err(|e| e.message)?;
        let running = s.running(id).await.map_err(|e| e.message)?;
        let mut events = running
            .session
            .kernel()
            .subscribe("session.*", 1 << 10)
            .map_err(|e| e.to_string())?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if running.turns.load(Ordering::SeqCst) >= n && !running.turn_running() {
                let end = logged_turn_end(running.session.kernel(), &running.log())?;
                // Yes to a paused turn: its continuation is the turn now.
                if end["status"] != "continuing" {
                    return Ok(end);
                }
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(json!({ "status": "timeout" }));
            }
            // An event, or a look again soon.
            let _ = tokio::time::timeout(
                left.min(std::time::Duration::from_millis(250)),
                events.recv(),
            )
            .await;
        }
    }

    /// Waits past pause `pause` of session `id` (a `paused` answer's
    /// `pause`): while its "Continue?" is open, and through the
    /// continuation turn a yes starts. Answers that turn's end, or
    /// `incomplete` after a no. No events are missed across a restart: the
    /// state is read from the log.
    async fn wait_through_pause(
        &self,
        id: &str,
        pause: u64,
        timeout: std::time::Duration,
    ) -> Result<Value, String> {
        let s = self.sessions()?;
        uuid_of(id).map_err(|e| e.message)?;
        // Loaded (after a restart), so its question can be answered.
        let (running, _) = s
            .resume(id, Default::default())
            .await
            .map_err(|e| e.to_string())?;
        let kernel = running.session.kernel();
        let mut events = kernel
            .subscribe("session.*", 1 << 10)
            .map_err(|e| e.to_string())?;
        let mut answers = kernel
            .subscribe("tool.call.approval.*", 64)
            .map_err(|e| e.to_string())?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if !running.turn_running() {
                let end = logged_turn_end(kernel, &running.log())?;
                let waiting = match end["status"].as_str() {
                    Some("continuing") => true,
                    Some("paused") => end["pause"].as_u64() == Some(pause),
                    _ => false,
                };
                if !waiting {
                    return Ok(end);
                }
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(json!({ "status": "timeout" }));
            }
            // An event, or a look again in a while.
            let nap = left.min(std::time::Duration::from_secs(5));
            tokio::select! {
                Some(_) = events.recv() => {}
                Some(_) = answers.recv() => {}
                () = tokio::time::sleep(nap) => {}
            }
        }
    }
}

/// The topics [`logged_turn_end`] reads.
fn turn_topics(e: &Event) -> bool {
    matches!(e.topic.as_str(), "session.user" | "session.assistant")
        || e.topic.starts_with("session.turn.")
        || later::wants(&e.topic, &e.payload)
}

/// The log's last turn's pause, if it ended paused.
fn pause_in(events: &[Event]) -> Option<later::Pause> {
    later::last_pause(events.iter().map(|e| (e.seq, e.topic.as_str(), &e.payload)))
}

/// The `session.turn.incomplete` events a turn's end keeps (the bus drops
/// what comes past a full subscription, without a word to it).
const TURN_ENDS: usize = 16;

/// A turn's paused end, if it paused: the last of `ends` (what its
/// `session.turn.incomplete` subscription heard), or, when that filled up
/// and may have dropped the last ones, the log's (`log`, of `kernel`).
fn paused_end(
    ends: Vec<Arc<Event>>,
    kernel: &pdh_kernel::Kernel,
    log: &Path,
) -> Option<Arc<Event>> {
    if ends.len() < TURN_ENDS {
        return ends
            .into_iter()
            .last()
            .filter(|e| e.payload["paused"] == true);
    }
    if let Err(error) = kernel.flush_log() {
        tracing::warn!(%error, "reading a turn's end from the log");
    }
    let scan = scan_events(log, 0, |e| later::wants(&e.topic, &e.payload))
        .inspect_err(|error| tracing::warn!(%error, "reading a turn's end from the log"))
        .ok()?;
    let pause =
        pause_in(&scan.events).filter(|p| p.answer == later::Answer::Open && p.offer.is_none())?;
    scan.events
        .into_iter()
        .find(|e| e.seq == pause.seq)
        .map(Arc::new)
}

/// A paused turn's open "Continue?" request in a log, and its step count.
fn open_offer(log: &Path) -> Option<(Event, u64)> {
    let scan = scan_events(log, 0, |e| later::wants(&e.topic, &e.payload)).ok()?;
    open_offer_in(&scan.events)
}

/// [`open_offer`] in events [`later::wants`] kept.
fn open_offer_in(events: &[Event]) -> Option<(Event, u64)> {
    let pause = pause_in(events).filter(|p| p.answer == later::Answer::Open)?;
    let seq = pause.offer?;
    let more = pause.more();
    let request = events.iter().find(|e| e.seq == seq)?.clone();
    Some((request, more))
}

/// After a restart: a yes to a paused turn's "Continue?" logged just
/// before the daemon stopped, whose continuation never started (no turn
/// since), ends the paused turn incomplete (`not_continued`), so the log
/// stops reading `continuing` and waits on it return. Not submitted again:
/// nothing starts on its own after a restart (as with queued messages).
/// True if it did. (A resume uses [`close_unstarted_yes_in`] on the scan
/// it shares with the queue and [`open_offer_in`].)
#[cfg(test)]
fn close_unstarted_yes(kernel: &pdh_kernel::Kernel, log: &Path) -> bool {
    if let Err(error) = kernel.flush_log() {
        tracing::warn!(%error, "reading a paused turn's answer from the log");
    }
    let Ok(scan) = scan_events(log, 0, |e| later::wants(&e.topic, &e.payload)) else {
        return false;
    };
    close_unstarted_yes_in(kernel, &scan.events)
}

/// [`close_unstarted_yes`] in events [`later::wants`] kept (read after a
/// flush of the kernel's log).
fn close_unstarted_yes_in(kernel: &pdh_kernel::Kernel, events: &[Event]) -> bool {
    let Some(pause) = pause_in(events).filter(|p| p.answer == later::Answer::Approved) else {
        return false;
    };
    let id = later::call_id(pause.seq);
    let Some(yes) = events
        .iter()
        .find(|e| e.topic == "tool.call.approval.resolved" && e.payload["call_id"] == id.as_str())
    else {
        return false;
    };
    not_continued(
        kernel,
        yes.seq,
        "the daemon restarted before it started; send the session a message to carry on",
    );
    true
}

/// Hears the answers to a session's "Continue?" questions (`offers`: call
/// id → steps it offers): a yes continues the session with a new turn, as
/// `sessions@1.send` would; a no leaves the turn incomplete. A yes whose
/// continuation cannot start leaves it incomplete too (`not_continued`),
/// so waits on it end.
async fn continue_when_approved(
    me: std::sync::Weak<Running>,
    mut events: pdh_kernel::Subscription,
    mut offers: HashMap<String, u64>,
) {
    while let Some(e) = events.recv().await {
        let Some(id) = e.payload["call_id"]
            .as_str()
            .filter(|id| later::is_later(id))
        else {
            continue;
        };
        match e.topic.as_str() {
            "tool.call.approval.requested" => {
                let more = e.payload["input"]["additional_steps"].as_u64().unwrap_or(0);
                offers.insert(id.to_owned(), more);
            }
            "tool.call.approval.resolved" => {
                let Some(more) = offers.remove(id) else {
                    continue;
                };
                if e.payload["approved"] != true {
                    continue;
                }
                let Some(running) = me.upgrade() else {
                    return;
                };
                if let Err(error) = running.submit(
                    later::continuation(more),
                    Vec::new(),
                    Some(proto::When::Queue),
                ) {
                    tracing::warn!(error = %error.message, "continuing a paused turn");
                    not_continued(running.session.kernel(), e.seq, &error.message);
                }
            }
            _ => {}
        }
    }
}

/// `sessions/<id>/auto_merge` (ADR 0041): an automation's session; its text
/// is the automation id.
pub(crate) const AUTO_MERGE_FILE: &str = "auto_merge";
/// The tools an automation's grant answers.
pub(crate) const AUTO_MERGE_TOOLS: [&str; 2] = ["self.merge", "task.merge"];

/// Whether the grant answers this approval request (merges only, not from a
/// code.run script).
pub(crate) fn auto_merge_approves(request: &Value) -> bool {
    request["name"]
        .as_str()
        .is_some_and(|n| AUTO_MERGE_TOOLS.contains(&n))
        && request.get("parent").is_none_or(Value::is_null)
        && request["external"] != true
}

/// Whether an automation session answers this approval itself: a merge
/// outside a script, while Settings' `automation_auto_merge` is on (read now).
pub(crate) fn auto_merge_grants(request: &Value, home: &Path) -> bool {
    auto_merge_approves(request)
        && crate::user_settings::UserSettings::load_or_default(home)
            .unwrap_or_default()
            .automation_auto_merge
}

/// Approves an automation session's own merges (ADR 0041) while Settings'
/// `automation_auto_merge` is on, read at each approval; otherwise they are
/// left for a human. Every grant is logged first as `automation.auto_approved`.
fn watch_auto_merge(r: &Arc<Running>, home: PathBuf) {
    let Ok(text) = std::fs::read_to_string(r.dir.join(AUTO_MERGE_FILE)) else {
        return;
    };
    let automation = text.trim().to_owned();
    let mut events = match r
        .session
        .kernel()
        .subscribe("tool.call.approval.requested", 64)
    {
        Ok(events) => events,
        Err(error) => {
            tracing::warn!(%error, "watching for automation merges");
            return;
        }
    };
    let me = Arc::downgrade(r);
    tokio::spawn(async move {
        while let Some(e) = events.recv().await {
            if !auto_merge_grants(&e.payload, &home) {
                continue;
            }
            let Some(running) = me.upgrade() else {
                return;
            };
            let Some(call_id) = e.payload["call_id"].as_str() else {
                continue;
            };
            let name = e.payload["name"].clone();
            if let Err(error) = running.session.kernel().emit_caused(
                "automation.auto_approved",
                json!({ "call_id": call_id, "name": name, "automation": automation }),
                e.seq,
            ) {
                tracing::warn!(%error, "logging an automation's merge approval");
                continue;
            }
            // The pending approval is recorded by another subscriber: it may
            // not be there yet.
            let mut tries = 0;
            while let Err(error) = running.session.respond(call_id, true) {
                tries += 1;
                if tries > 20 {
                    tracing::warn!(%error, call_id, "approving an automation's merge");
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    });
}

/// Records that the continuation a yes (the `tool.call.approval.resolved`
/// at `cause`) asked for could not start: the paused turn ends incomplete
/// with why, so the log no longer reads `continuing`.
fn not_continued(kernel: &pdh_kernel::Kernel, cause: u64, error: &str) {
    if let Err(error) = kernel.emit_caused(
        "session.turn.incomplete",
        later::not_continued(error),
        cause,
    ) {
        tracing::warn!(%error, "recording a continuation that did not start");
    }
}

fn logged_turn_end(kernel: &pdh_kernel::Kernel, path: &Path) -> Result<Value, String> {
    // A turn can be idle while its terminal event is still in the log buffer.
    kernel.flush_log().map_err(|e| e.to_string())?;
    let log = scan_events(path, 0, turn_topics)
        .map_err(|e| e.to_string())?
        .events;
    // No logged turn reads as finished, as before; a logged turn with no
    // terminal event even after the flush did not end cleanly.
    let Some(last) = last_turns(&log, 1).pop() else {
        return Ok(json!({ "status": "finished", "text": "" }));
    };
    // Paused, its question open: `paused`; answered yes, the continuation
    // is about to start (`continuing`, for the waits here); no: incomplete.
    if let Some(pause) = pause_in(&log) {
        let text = last["answered"].as_str().unwrap_or_default();
        match pause.answer {
            later::Answer::Open => return Ok(pause.status(text)),
            later::Answer::Approved => {
                return Ok(json!({ "status": "continuing", "pause": pause.seq }));
            }
            later::Answer::Refused => {}
        }
    }
    let status = terminal_status(last["ended"].as_str().unwrap_or_default(), &last);
    let mut out = json!({ "status": status,
                          "text": last["answered"].as_str().unwrap_or_default() });
    if let Some(e) = last.get("error").or_else(|| last.get("message")) {
        out["error"] = e.clone();
    }
    Ok(out)
}

fn terminal_status(ended: &str, payload: &Value) -> &'static str {
    match ended {
        "incomplete" => "incomplete",
        "finished" if payload.get("error").is_none() => "finished",
        _ => "failed",
    }
}

/// The end of the next turn in `events`: `{status, text, error?}`.
async fn turn_end(events: &mut pdh_kernel::Subscription) -> Value {
    let mut text = String::new();
    while let Some(e) = events.recv().await {
        match e.topic.as_str() {
            "session.assistant" => {
                if let Some(t) = e.payload["text"].as_str().filter(|t| !t.is_empty()) {
                    text = t.to_owned();
                }
            }
            "session.turn.finished"
            | "session.turn.failed"
            | "session.turn.cancelled"
            | "session.turn.incomplete" => {
                // Its question goes up as the turn lets go (`after_turn`).
                if e.payload["paused"] == true {
                    let pause = later::Pause {
                        seq: e.seq,
                        payload: e.payload.clone(),
                        offer: None,
                        answer: later::Answer::Open,
                    };
                    return pause.status(&text);
                }
                let status =
                    terminal_status(e.topic.trim_start_matches("session.turn."), &e.payload);
                let mut out = json!({ "status": status, "text": text });
                if let Some(err) = e.payload.get("error").or_else(|| e.payload.get("message")) {
                    out["error"] = err.clone();
                }
                return out;
            }
            _ => {}
        }
    }
    json!({ "status": "failed", "text": text, "error": "the session closed" })
}

impl crate::orchestrator::Orchestrator for DaemonOrchestrator {
    fn list(&self) -> pdh_kernel::BoxFuture<'_, Vec<proto::SessionInfo>> {
        Box::pin(async move {
            match self.sessions() {
                Ok(s) => s.list().await,
                Err(_) => Vec::new(),
            }
        })
    }

    fn workspaces(&self) -> pdh_kernel::BoxFuture<'_, Vec<proto::WorkspaceInfo>> {
        Box::pin(async move {
            match self.sessions() {
                Ok(s) => s.workspaces().await.unwrap_or_else(|error| {
                    tracing::warn!(%error, "workspaces");
                    Vec::new()
                }),
                Err(_) => Vec::new(),
            }
        })
    }

    fn start(
        &self,
        from: &str,
        spec: crate::orchestrator::Start,
    ) -> pdh_kernel::BoxFuture<'_, Result<String, String>> {
        let from = from.to_owned();
        Box::pin(async move {
            let s = self.sessions()?;
            let home = &s.config.home;
            let name = spec.profile.clone().unwrap_or_else(|| "coding".into());
            let profile = crate::profile::locate(&name, home)
                .or_else(|e| {
                    crate::profile::list(home, Some(&spec.workspace))
                        .into_iter()
                        .find(|p| p.name == name)
                        .map(|p| p.path)
                        .ok_or(e)
                })
                .map_err(|e| e.to_string())?;
            let dirs = crate::settings::patch_dirs(home, Some(&profile));
            let patches = spec
                .patches
                .iter()
                .map(|p| crate::settings::find_patch(p, &dirs))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            let parent = spec
                .child
                .then(|| json!({ "session": from, "via": "sessions@1" }));
            // A child (a pipeline stage, a review) runs on the model its
            // parent picked, unless its agent names models of its own.
            let agent_models = spec.agent.as_deref().is_some_and(|a| {
                crate::agent::locate(a, home, Some(&spec.workspace))
                    .and_then(|p| crate::agent::load(&p))
                    .is_ok_and(|a| !a.models.is_empty())
            });
            let inherit = spec.child && spec.profile.is_none() && !agent_models;
            let created = s
                .create_child(
                    proto::SessionCreate {
                        profile,
                        workspace: spec.workspace.clone(),
                        env: Default::default(),
                        title: spec.title.clone(),
                        patches,
                        safe: false,
                        agent: spec.agent.clone(),
                        codemax: spec.codemax,
                        code_mode: spec.code_mode,
                    },
                    parent,
                    // Started in the background with nobody to answer its
                    // asks: its loop's continue ask times out (and pauses).
                    !spec.notify && spec.child,
                )
                .await
                .map_err(|e| e.to_string())?;
            let id = created.session_id;
            // A top-level session's folder joins the workspaces (ADR 0039).
            if !spec.child {
                s.register_workspace(&spec.workspace).await;
            }
            // A session the global host started (a todo's Start) is yours.
            if !s.is_global(&from) {
                let _ = std::fs::write(s.sessions_dir().join(&id).join("delegated_by"), &from);
            }
            let running = s.running(&id).await.map_err(|e| e.message)?;
            if let Some(automation) = &spec.auto_merge {
                let _ =
                    std::fs::write(s.sessions_dir().join(&id).join(AUTO_MERGE_FILE), automation);
                watch_auto_merge(&running, home.clone());
            }
            if inherit {
                running
                    .session
                    .inherit_model(&s.sessions_dir().join(&from).join("session.jsonl"))
                    .map_err(|e| e.to_string())?;
            }
            // Started idle (no task): no turn to watch or submit.
            let idle = spec.task.trim().is_empty();
            if spec.notify && !idle {
                s.watch(&running, &from);
            } else if !idle {
                let mut events = running
                    .session
                    .kernel()
                    .subscribe("session.*", 1 << 10)
                    .map_err(|e| e.to_string())?;
                let (tx, rx) = tokio::sync::watch::channel(None);
                self.first
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(id.clone(), rx);
                tokio::spawn(async move {
                    let end = turn_end(&mut events).await;
                    let _ = tx.send(Some(end));
                });
            }
            // The mode first; only once it holds does the task go in.
            if let Some(mode) = spec.mode.clone() {
                running
                    .configure(
                        home,
                        crate::settings::Change {
                            mode: Some(mode),
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(|e| e.to_string())?;
            }
            if idle {
                return Ok(id);
            }
            running
                .submit(spec.task, Vec::new(), None)
                .map_err(|e| e.message)?;
            Ok(id)
        })
    }

    fn send(
        &self,
        from: &str,
        id: &str,
        text: String,
        steer: bool,
        notify: bool,
    ) -> pdh_kernel::BoxFuture<'_, Result<(String, u64), String>> {
        let (from, id) = (from.to_owned(), id.to_owned());
        Box::pin(async move {
            let s = self.sessions()?;
            uuid_of(&id).map_err(|e| e.message)?;
            let (running, _) = s
                .resume(&id, Default::default())
                .await
                .map_err(|e| e.to_string())?;
            if notify {
                s.watch(&running, &from);
            }
            let when = if steer {
                proto::When::Steer
            } else {
                proto::When::Queue
            };
            let out = running
                .submit(text, Vec::new(), Some(when))
                .map_err(|e| e.message)?;
            // A queued message runs as the turn after the running one.
            Ok(if out.steered {
                ("steered".to_owned(), out.turn)
            } else if out.queued.is_some() {
                ("queued".to_owned(), out.turn + 1)
            } else {
                ("started".to_owned(), out.turn)
            })
        })
    }

    fn command(
        &self,
        id: &str,
        plugin: &str,
        command: &str,
        args: Value,
    ) -> pdh_kernel::BoxFuture<'_, Result<Value, String>> {
        let (id, plugin, command) = (id.to_owned(), plugin.to_owned(), command.to_owned());
        Box::pin(async move {
            let s = self.sessions()?;
            uuid_of(&id).map_err(|e| e.message)?;
            let (running, _) = s
                .resume(&id, Default::default())
                .await
                .map_err(|e| e.to_string())?;
            running
                .session
                .ui_command(&plugin, &command, args)
                .await
                .map_err(|e| e.to_string())
        })
    }

    /// Only an unused session goes: never the global host, none with a turn
    /// in its log or one running, none with sessions under it (`delete`
    /// would take them too) and none whose log has a `pipeline.` event (a
    /// run's host), so a plugin can't delete real work.
    ///
    /// The checks read the disk, not under a lock; a turn running is looked
    /// at again right before deleting. What remains: a turn or a child
    /// session started in the moment between that last look and the delete
    /// goes with the session.
    fn delete(&self, id: &str) -> pdh_kernel::BoxFuture<'_, Result<(), String>> {
        let id = id.to_owned();
        Box::pin(async move {
            let s = self.sessions()?;
            uuid_of(&id).map_err(|e| e.message)?;
            s.refuse_global(&id, "deleted").map_err(|e| e.message)?;
            let used = self.read(&id, 1)?.as_array().is_some_and(|t| !t.is_empty());
            let busy = s.get(&id).await.is_some_and(|r| r.turn_running());
            if used || busy {
                return Err(format!("session {id} has turns: not deleted"));
            }
            if !s.descendants(&id).is_empty() {
                return Err(format!("session {id} has sessions under it: not deleted"));
            }
            let events = read_events(&s.sessions_dir().join(&id).join("session.jsonl"), 0)
                .map_err(|e| e.to_string())?;
            if events.iter().any(|e| e.topic.starts_with("pipeline.")) {
                return Err(format!("session {id} has run a pipeline: not deleted"));
            }
            if s.get(&id).await.is_some_and(|r| r.turn_running()) {
                return Err(format!("session {id} has turns: not deleted"));
            }
            s.delete(&id).await.map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    fn read(&self, id: &str, turns: usize) -> Result<Value, String> {
        let s = self.sessions()?;
        uuid_of(id).map_err(|e| e.message)?;
        let events = read_events(&s.sessions_dir().join(id).join("session.jsonl"), 0)
            .map_err(|e| e.to_string())?;
        Ok(json!(last_turns(&events, turns)))
    }

    fn wait(
        &self,
        id: &str,
        timeout: std::time::Duration,
        turn: Option<u64>,
    ) -> pdh_kernel::BoxFuture<'_, Result<Value, String>> {
        let id = id.to_owned();
        Box::pin(async move {
            if let Some(n) = turn {
                return self.wait_for_turn(&id, n, timeout).await;
            }
            let first = self
                .first
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&id)
                .cloned();
            if let Some(mut rx) = first {
                let ended = tokio::time::timeout(timeout, rx.wait_for(Option::is_some)).await;
                return Ok(match ended {
                    Ok(Ok(v)) => {
                        let v = v.clone().unwrap_or(Value::Null);
                        self.first
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&id);
                        v
                    }
                    Ok(Err(_)) => json!({ "status": "failed", "error": "the session closed" }),
                    Err(_) => json!({ "status": "timeout" }),
                });
            }
            // Any other session: its turn in progress, if one is.
            let s = self.sessions()?;
            uuid_of(&id).map_err(|e| e.message)?;
            let running = match s.running(&id).await {
                Ok(running) => running,
                // Stopped (a restart) with a paused turn's question open:
                // loaded again, so the question can be answered.
                Err(e) => {
                    let log = s.sessions_dir().join(&id).join("session.jsonl");
                    if open_offer(&log).is_none() {
                        return Err(e.message);
                    }
                    s.resume(&id, Default::default())
                        .await
                        .map_err(|e| e.to_string())?
                        .0
                }
            };
            let mut events = running
                .session
                .kernel()
                .subscribe("session.*", 1 << 10)
                .map_err(|e| e.to_string())?;
            if !running.turn_running() {
                // Callers may follow an idle result with `read` to pick up
                // the last turn (`logged_turn_end` flushes the log). A
                // paused last turn says so while its question is open.
                let end = logged_turn_end(running.session.kernel(), &running.log())?;
                return match end["status"].as_str() {
                    Some("paused") => Ok(end),
                    Some("continuing") => {
                        let pause = end["pause"].as_u64().unwrap_or_default();
                        self.wait_through_pause(&id, pause, timeout).await
                    }
                    _ => Ok(json!({ "status": "idle" })),
                };
            }
            Ok(tokio::time::timeout(timeout, turn_end(&mut events))
                .await
                .unwrap_or_else(|_| json!({ "status": "timeout" })))
        })
    }

    fn wait_past(
        &self,
        id: &str,
        timeout: std::time::Duration,
        pause: u64,
    ) -> pdh_kernel::BoxFuture<'_, Result<Value, String>> {
        let id = id.to_owned();
        Box::pin(async move { self.wait_through_pause(&id, pause, timeout).await })
    }
}

/// `[{asked, answered, ended}]` for the last `n` turns of a log: the user's
/// message and the model's last answer in each.
fn last_turns(events: &[Event], n: usize) -> Vec<Value> {
    let mut turns: Vec<Value> = Vec::new();
    for e in events {
        match e.topic.as_str() {
            "session.user" => turns.push(json!({ "asked": e.payload["text"], "answered": null })),
            "session.assistant" => {
                if let Some(t) = turns.last_mut()
                    && e.payload["text"].as_str().is_some_and(|x| !x.is_empty())
                {
                    t["answered"] = e.payload["text"].clone();
                }
            }
            "session.turn.finished"
            | "session.turn.failed"
            | "session.turn.cancelled"
            | "session.turn.incomplete" => {
                if let Some(t) = turns.last_mut() {
                    t["ended"] = json!(e.topic.trim_start_matches("session.turn."));
                    for key in ["error", "message"] {
                        if let Some(value) = e.payload.get(key) {
                            t[key] = value.clone();
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let skip = turns.len().saturating_sub(n);
    turns.into_iter().skip(skip).collect()
}

/// All sessions the daemon has loaded.
pub struct Sessions {
    pub config: DaemonConfig,
    pub(super) running: AsyncMutex<HashMap<String, Arc<Running>>>,
    /// One guard per session id being started, so two starts (or resumes)
    /// of the same id never both open its log. Held across the start
    /// instead of `running`, which every RPC needs.
    starting: AsyncMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    /// Self-upgrade state (ADR 0013).
    pub upgrade: super::upgrade::UpgradeCtl,
    /// A handle to itself: sessions start their subagents here.
    me: std::sync::Weak<Sessions>,
    /// Sessions the main session handed work to, watched for the end of
    /// their turns (ADR 0023).
    watched: Mutex<std::collections::HashSet<String>>,
    /// Reactions in a row per main session since the user last wrote.
    reactions: Mutex<HashMap<String, u32>>,
    /// Spend per day across every session's log (ADR 0034).
    spend: Arc<Mutex<crate::spend::SpendIndex>>,
}

/// After this many reactions in a row without a message from the user, the
/// main session gets a note instead of a new turn (a loop guard).
const MAX_REACTIONS: u32 = 20;

/// Serializes finding, creating and replacing the main session.
pub(super) static MAIN_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

impl Sessions {
    pub fn shared(config: DaemonConfig) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            config,
            running: AsyncMutex::new(HashMap::new()),
            starting: AsyncMutex::new(HashMap::new()),
            upgrade: Default::default(),
            me: me.clone(),
            watched: Mutex::new(Default::default()),
            reactions: Mutex::new(HashMap::new()),
            spend: Default::default(),
        })
    }

    /// `spend.summary` (ADR 0034): reads what the logs gained, off the
    /// runtime, and sums today, days, weeks and months in local time.
    pub async fn spend_summary(&self) -> Result<proto::SpendSummary, DaemonError> {
        let index = Arc::clone(&self.spend);
        let home = self.config.home.clone();
        tokio::task::spawn_blocking(move || {
            let mut index = index.lock().unwrap_or_else(PoisonError::into_inner);
            index.refresh(&home);
            crate::spend::summary(&index.days(), chrono::Local::now().date_naive())
        })
        .await
        .map_err(|e| DaemonError::Profile(format!("spend summary: {e}")))
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.config.home.join("sessions")
    }

    pub(super) fn dir(&self, id: &str) -> Result<PathBuf, proto::RpcError> {
        uuid_of(id)?;
        Ok(self.sessions_dir().join(id))
    }

    /// Every loaded session.
    pub async fn loaded(&self) -> Vec<Arc<Running>> {
        self.running.lock().await.values().cloned().collect()
    }

    pub async fn get(&self, id: &str) -> Option<Arc<Running>> {
        self.running.lock().await.get(id).cloned()
    }

    /// The running session, or an error saying it is not loaded.
    pub async fn running(&self, id: &str) -> Result<Arc<Running>, proto::RpcError> {
        self.get(id).await.ok_or_else(|| {
            proto::RpcError::new(
                proto::code::NO_SUCH_SESSION,
                format!("session {id} is not running; attach to resume it"),
            )
        })
    }

    /// The main session's id (ADR 0023), created on first use: workspace
    /// `$PDH_HOME/main`, profile `profile` or the one named `main`, and a
    /// `role` file saying `main`.
    pub async fn main(&self, profile: Option<PathBuf>) -> Result<proto::MainSession, DaemonError> {
        let _once = MAIN_LOCK.lock().await;
        if let Some(id) = self.find_main() {
            return Ok(proto::MainSession {
                session_id: id,
                created: false,
            });
        }
        Ok(proto::MainSession {
            session_id: self.create_main(profile).await?,
            created: true,
        })
    }

    /// The profile named `main`.
    pub(super) fn main_profile(&self) -> Result<PathBuf, DaemonError> {
        let home = &self.config.home;
        crate::profile::locate("main", home).or_else(|e| {
            crate::profile::list(home, None)
                .into_iter()
                .find(|p| p.name == "main")
                .map(|p| p.path)
                .ok_or(e)
        })
    }

    /// Creates a main session (the caller holds [`MAIN_LOCK`]): workspace
    /// `$PDH_HOME/main`, title "Main", role `main`, codemax off (the plan
    /// copies and model swaps fill its context; the header chip turns it
    /// back on). Returns its id.
    pub(super) async fn create_main(
        &self,
        profile: Option<PathBuf>,
    ) -> Result<String, DaemonError> {
        let home = &self.config.home;
        let profile = match profile {
            Some(p) => p,
            None => self.main_profile()?,
        };
        let workspace = home.join("main");
        std::fs::create_dir_all(&workspace)
            .map_err(|e| DaemonError::Profile(format!("{}: {e}", workspace.display())))?;
        let created = self
            .create(proto::SessionCreate {
                profile,
                workspace,
                env: Default::default(),
                title: Some("Main".into()),
                patches: Vec::new(),
                safe: false,
                agent: None,
                // Settings' default is the user's, for their own sessions;
                // the main session starts with codemax off (ADR 0023:
                // keeping it small) — the header chip still turns it on.
                codemax: Some(false),
                code_mode: None,
            })
            .await?;
        std::fs::write(
            self.sessions_dir().join(&created.session_id).join("role"),
            "main\n",
        )
        .map_err(|e| DaemonError::Profile(e.to_string()))?;
        Ok(created.session_id)
    }

    /// Watches a session the main session `main` handed work to: each turn
    /// it ends comes back to `main` as a queued turn (ADR 0023).
    fn watch(&self, child: &Arc<Running>, main: &str) {
        if !self
            .watched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(child.id.clone())
        {
            return;
        }
        let Ok(mut events) = child.session.kernel().subscribe("session.*", 1 << 10) else {
            return;
        };
        let (me, child_id, main) = (self.me.clone(), child.id.clone(), main.to_owned());
        let title = std::fs::read_to_string(self.sessions_dir().join(&child_id).join("title"))
            .ok()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| {
                child_id
                    .chars()
                    .rev()
                    .take(8)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect()
            });
        tokio::spawn(async move {
            let (mut answer, mut turn) = (String::new(), 0u64);
            while let Some(e) = events.recv().await {
                match e.topic.as_str() {
                    "session.user" => {
                        turn += 1;
                        answer.clear();
                    }
                    "session.assistant" => {
                        if let Some(t) = e.payload["text"].as_str().filter(|t| !t.is_empty()) {
                            answer = t.to_owned();
                        }
                    }
                    "session.turn.finished" | "session.turn.failed" | "session.turn.incomplete" => {
                        let status = terminal_status(
                            e.topic.trim_start_matches("session.turn."),
                            &e.payload,
                        );
                        let body: String = if status != "finished" {
                            format!(
                                "{status}: {}",
                                e.payload["error"]
                                    .as_str()
                                    .or_else(|| e.payload["message"].as_str())
                                    .unwrap_or("no final answer")
                            )
                        } else {
                            answer.chars().take(1500).collect()
                        };
                        let msg = format!(
                            "↩ [Session \"{title}\" ({child_id}) {status} turn {turn}]\n{body}"
                        );
                        let Some(s) = me.upgrade() else { break };
                        s.react(&main, msg).await;
                    }
                    _ => {}
                }
            }
            if let Some(s) = me.upgrade() {
                s.watched
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&child_id);
            }
        });
    }

    /// A delegated session's result for the main session: a queued turn, or
    /// past [`MAX_REACTIONS`] in a row, a note that waits for the user.
    async fn react(&self, main: &str, msg: String) {
        // The current main session: after `session.main.new` results from
        // the old one's delegations go to its successor.
        let current = self.find_main();
        let main = current.as_deref().unwrap_or(main);
        let n = {
            let mut r = self
                .reactions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let n = r.entry(main.to_owned()).or_insert(0);
            *n += 1;
            *n
        };
        let Ok((running, _)) = self.resume(main, Default::default()).await else {
            return;
        };
        if n > MAX_REACTIONS {
            let _ = running.session.kernel().emit(
                "session.note",
                json!({ "source": "orchestrator",
                        "text": format!("{msg}\n\n(Not acted on: {MAX_REACTIONS} results in a row came back without a message from you.)") }),
            );
            return;
        }
        if let Err(error) = running.submit(msg, Vec::new(), Some(proto::When::Queue)) {
            tracing::warn!(main, error = %error.message, "orchestrator: could not hand back a result");
        }
    }

    /// The user wrote to `id`: its reactions count starts over.
    pub fn user_wrote(&self, id: &str) {
        self.reactions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
    }

    /// The session whose `role` file says `main` (the oldest, if several).
    pub(super) fn find_main(&self) -> Option<String> {
        let mut found: Vec<(std::time::SystemTime, String)> =
            std::fs::read_dir(self.sessions_dir())
                .ok()?
                .flatten()
                .filter(|e| read_note(&e.path(), "role").as_deref() == Some("main"))
                .filter_map(|e| {
                    let made = e.metadata().and_then(|m| m.created()).ok()?;
                    Some((made, e.file_name().to_string_lossy().into_owned()))
                })
                .collect();
        found.sort();
        found.into_iter().next().map(|(_, id)| id)
    }

    /// Provider patches (`providers/<name>.toml`) for the providers of
    /// `ids` the profile has no slot for, skipping ones without a saved key.
    fn provider_patches(
        &self,
        profile: &crate::profile::Profile,
        ids: &[String],
        source: &Path,
        user: &crate::user_settings::UserSettings,
    ) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(d) = source.parent() {
            dirs.push(d.join("providers"));
        }
        dirs.push(PathBuf::from("profiles/providers"));
        let mut out: Vec<PathBuf> = Vec::new();
        for id in ids {
            let Some((slot, _)) = id.split_once('/') else {
                continue;
            };
            if profile.entry(slot).is_some() {
                continue;
            }
            let has = |env: &str| self.key(env).is_some();
            let file = match slot {
                "openrouter" if has("OPENROUTER_API_KEY") => "openrouter",
                "commandcode" if has("COMMAND_CODE_API_KEY") => "commandcode",
                "bedrock" if has("AWS_ACCESS_KEY_ID") || user.aws.profile.is_some() => "bedrock",
                "anthropic" if has("ANTHROPIC_API_KEY") => "anthropic",
                "anthropic" if has("CLAUDE_CODE_OAUTH_TOKEN") => "anthropic-oauth",
                "claude-plan" | "ollama" | "lmstudio" => slot,
                _ => {
                    tracing::warn!(model = %id, "no saved key for this model's provider");
                    continue;
                }
            };
            let found = crate::settings::find_patch(file, &dirs);
            match found {
                Ok(p) if !out.contains(&p) => out.push(p),
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "a provider patch is missing"),
            }
        }
        out
    }

    pub async fn create(&self, req: proto::SessionCreate) -> Result<proto::Created, DaemonError> {
        self.create_child(req, None, false).await
    }

    /// The remembered workspaces (ADR 0039) with their session counts;
    /// seeded from the sessions when the file does not exist yet.
    pub async fn workspaces(&self) -> Result<Vec<proto::WorkspaceInfo>, DaemonError> {
        let sessions = self.list().await;
        let home = self.config.home.clone();
        // File I/O under a lock: off the async threads.
        tokio::task::spawn_blocking(move || {
            let list = crate::workspaces::edit(&home, &sessions, |l| Ok(l.clone()))?;
            Ok(crate::workspaces::info(&list, &sessions))
        })
        .await
        .map_err(|e| DaemonError::Profile(format!("workspaces: {e}")))?
    }

    /// Changes the workspace list; what `change` returns, as clients see it.
    pub async fn edit_workspaces(
        &self,
        change: impl FnOnce(
            &mut Vec<crate::workspaces::Workspace>,
        ) -> Result<crate::workspaces::Workspace, DaemonError>,
    ) -> Result<proto::WorkspaceInfo, DaemonError> {
        let sessions = self.list().await;
        let w = crate::workspaces::edit(&self.config.home, &sessions, change)?;
        crate::workspaces::info(std::slice::from_ref(&w), &sessions)
            .pop()
            .ok_or_else(|| DaemonError::Profile("workspaces.json: no entry".into()))
    }

    /// Takes `path` off the workspace list (its sessions stay).
    pub async fn remove_workspace(&self, path: &Path) -> Result<bool, DaemonError> {
        let sessions = self.list().await;
        crate::workspaces::edit(&self.config.home, &sessions, |l| {
            Ok(crate::workspaces::remove(l, path))
        })
    }

    /// Adds a new top-level session's folder to the list (auto-register,
    /// ADR 0039). Never fails the session: a problem is only logged.
    pub async fn register_workspace(&self, path: &Path) {
        // A relative folder is taken from the daemon's directory (the
        // request carries no cwd; `pdh run` sends an absolute path).
        let path = match std::path::absolute(path) {
            Ok(p) => proto::clean_path(&p),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "workspace not remembered: no absolute path");
                return;
            }
        };
        let sessions = self.list().await;
        let home = self.config.home.clone();
        let done = tokio::task::spawn_blocking(move || {
            crate::workspaces::edit(&home, &sessions, |l| {
                let changed = crate::workspaces::ensure(l, &path);
                if !changed {
                    tracing::debug!(path = %path.display(), "workspace not added (listed already, or not a folder)");
                }
                Ok(changed)
            })
        })
        .await;
        match done {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::warn!(%error, "could not remember the workspace"),
            Err(error) => tracing::warn!(%error, "could not remember the workspace"),
        }
    }

    /// [`Self::create`], as `parent`'s child (`{session, ...}`) when given.
    /// An `unattended` session (a background child nobody watches) gets a
    /// loop continue timeout (`Settings::unattended`).
    pub async fn create_child(
        &self,
        mut req: proto::SessionCreate,
        parent: Option<Value>,
        unattended: bool,
    ) -> Result<proto::Created, DaemonError> {
        // Absolute and lexically clean, so the session's folder and its
        // workspace entry agree (a relative folder is the daemon's).
        req.workspace = proto::clean_path(
            &std::path::absolute(&req.workspace)
                .map_err(|e| DaemonError::Profile(format!("{}: {e}", req.workspace.display())))?,
        );
        let id = SessionId::new();
        let dir = self.sessions_dir().join(id.0.to_string());
        std::fs::create_dir_all(&dir)
            .map_err(|e| DaemonError::Profile(format!("{}: {e}", dir.display())))?;
        let safe = req.safe || self.config.safe;
        let user = if safe {
            crate::user_settings::UserSettings::default()
        } else {
            crate::user_settings::UserSettings::load_or_default(&self.config.home)
                .unwrap_or_default()
        };
        let codemax = req.codemax.unwrap_or(user.codemax.on_by_default);
        // Code mode (ADR 0030) mounts a patch, so `--safe` leaves it off.
        let code_mode = !safe && req.code_mode.unwrap_or(user.code_mode);
        // Patches switched on in Settings (ADR 0024) join every new session.
        let mut patches = req.patches.clone();
        if !safe {
            let dirs = crate::settings::patch_dirs(&self.config.home, Some(&req.profile));
            for name in user.patches.clone() {
                match crate::settings::find_patch(&name, &dirs) {
                    Ok(p) if !patches.contains(&p) => patches.push(p),
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(%error, "a default patch from Settings is missing")
                    }
                }
            }
        }
        let mut settings = crate::settings::Settings {
            source: Some(
                std::path::absolute(&req.profile)
                    .map_err(|e| DaemonError::Profile(e.to_string()))?,
            ),
            patches,
            agent: req.agent.clone(),
            // Codemax starts in plan mode (unless Settings turned plan_first
            // off); otherwise the mode set for every session (the header's
            // ask / auto), else ask.
            mode: if codemax && (safe || user.codemax.plan_first()) {
                "plan".to_owned()
            } else {
                user.default_mode
                    .clone()
                    .unwrap_or_else(|| "ask".to_owned())
            },
            safe,
            codemax,
            code_mode,
            unattended,
            child: None,
        };
        let mut built =
            crate::settings::compose(&settings, &dir, &self.config.home, Some(&req.workspace))?;
        // Models ticked in Settings (and codemax's) whose provider the
        // profile lacks bring its provider patch, when its key is saved.
        if !safe {
            let mut wanted = user.models.clone();
            if codemax {
                wanted.push(user.codemax.plan_model());
                wanted.push(user.codemax.implement_model());
                wanted.push(user.codemax.review_model());
            }
            let added = self.provider_patches(&built.effective, &wanted, &req.profile, &user);
            if !added.is_empty() {
                settings.patches.extend(added);
                built = crate::settings::compose(
                    &settings,
                    &dir,
                    &self.config.home,
                    Some(&req.workspace),
                )?;
            }
        }
        // A profile may start its sessions in another mode.
        if let Some(mode) = built
            .default_mode
            .clone()
            .filter(|m| m != "ask" && !codemax)
        {
            settings.mode = mode;
            built =
                crate::settings::compose(&settings, &dir, &self.config.home, Some(&req.workspace))?;
        }
        crate::settings::write(&dir, &settings, &built)?;
        settings.save(&dir)?;
        if let Some(title) = &req.title {
            let _ = std::fs::write(dir.join("title"), title);
        }
        let layers = Some(serde_json::to_value(&built.layers).unwrap_or(Value::Null));
        let running = self
            .start_linked(id, &dir, &req.workspace, false, req.env, layers, parent)
            .await?;
        running
            .session
            .kernel()
            .emit("session.settings.changed", settings.json())?;
        Ok(proto::Created {
            session_id: running.id.clone(),
            log: running.log(),
        })
    }

    /// Loads a stopped session from its log, or returns the running one.
    /// The bool says whether it was resumed by this call.
    pub async fn resume(
        &self,
        id: &str,
        env: BTreeMap<String, String>,
    ) -> Result<(Arc<Running>, bool), DaemonError> {
        if let Some(running) = self.get(id).await {
            return Ok((running, false));
        }
        let dir = self.dir(id).map_err(|e| DaemonError::Profile(e.message))?;
        if super::archive::is_archived(&dir) {
            return Err(DaemonError::Archived(id.to_owned()));
        }
        let log = dir.join("session.jsonl");
        let meta =
            read_meta(&log).ok_or_else(|| DaemonError::Profile(format!("no session {id}")))?;
        if !dir.join("profile.toml").is_file() {
            let profile = meta.profile.clone().ok_or_else(|| {
                DaemonError::Profile(format!("session {id} has no profile to resume with"))
            })?;
            let profile = Profile::read(&profile)?.absolute(&absolute_parent(&profile));
            write_profile(&dir, &profile)?;
        }
        let workspace = meta
            .workspace
            .clone()
            .ok_or_else(|| DaemonError::Profile(format!("session {id} has no workspace")))?;
        let home = &self.config.home;
        // The main session lives for months: it resumes on the current main
        // profile and plugins, not the one composed when it was made.
        let main = read_note(&dir, "role").as_deref() == Some("main");
        // What was stored, put back if the rebuilt profile doesn't start.
        let stored = StoredProfile::read(&dir);
        if main {
            match recompose(&dir, home, &workspace) {
                Ok(true) => {
                    let started = self
                        .start(meta.session, &dir, &workspace, true, env.clone(), None)
                        .await;
                    match started {
                        Ok(running) => return Ok((running, true)),
                        Err(error) => {
                            tracing::warn!(%error, session = id, "main session: the recomposed profile did not start; trying the stored one");
                            stored.restore(&dir)?;
                        }
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, session = id, "main session: recomposing its profile");
                    stored.restore(&dir)?;
                }
            }
            return self
                .start(meta.session, &dir, &workspace, true, env, None)
                .await
                .map(|running| (running, true));
        }
        let started = self
            .start(meta.session, &dir, &workspace, true, env.clone(), None)
            .await;
        match started {
            Ok(running) => Ok((running, true)),
            // A plugin grant or path the stored profile still names may be
            // gone from the plugins it now loads: rebuild it from the
            // session's settings once.
            Err(error) if is_plugin_load(&error) => {
                match recompose(&dir, home, &workspace) {
                    Ok(true) => {}
                    Ok(false) => return Err(error),
                    Err(again) => {
                        tracing::warn!(%error, %again, session = id, "resume: recomposing failed");
                        stored.restore(&dir)?;
                        return Err(error);
                    }
                }
                tracing::warn!(
                    %error,
                    session = id,
                    "resume: the stored profile did not load; recomposed it from its settings"
                );
                match self
                    .start(meta.session, &dir, &workspace, true, env, None)
                    .await
                {
                    Ok(running) => Ok((running, true)),
                    Err(again) => {
                        tracing::warn!(%again, session = id, "resume: the recomposed profile did not load either");
                        stored.restore(&dir)?;
                        Err(error)
                    }
                }
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn start(
        &self,
        id: SessionId,
        dir: &Path,
        workspace: &Path,
        resume: bool,
        env: BTreeMap<String, String>,
        layers: Option<Value>,
    ) -> Result<Arc<Running>, DaemonError> {
        self.start_linked(id, dir, workspace, resume, env, layers, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_linked(
        &self,
        id: SessionId,
        dir: &Path,
        workspace: &Path,
        resume: bool,
        env: BTreeMap<String, String>,
        layers: Option<Value>,
        parent: Option<Value>,
    ) -> Result<Arc<Running>, DaemonError> {
        let key = id.0.to_string();
        let guard = Arc::clone(
            self.starting
                .lock()
                .await
                .entry(key.clone())
                .or_insert_with(Arc::default),
        );
        let started = {
            let _starting = guard.lock().await;
            self.start_unguarded(id, key.clone(), dir, workspace, resume, env, layers, parent)
                .await
        };
        // The last one out removes the guard (the map holds one reference
        // and this call another).
        let mut starting = self.starting.lock().await;
        if starting
            .get(&key)
            .is_some_and(|g| Arc::ptr_eq(g, &guard) && Arc::strong_count(g) == 2)
        {
            starting.remove(&key);
        }
        started
    }

    /// [`Self::start_linked`] once the id's start guard is held: the map of
    /// running sessions is only locked briefly, not while plugins mount.
    #[allow(clippy::too_many_arguments)]
    async fn start_unguarded(
        &self,
        id: SessionId,
        key: String,
        dir: &Path,
        workspace: &Path,
        resume: bool,
        env: BTreeMap<String, String>,
        layers: Option<Value>,
        parent: Option<Value>,
    ) -> Result<Arc<Running>, DaemonError> {
        if let Some(existing) = self.get(&key).await {
            return Ok(existing);
        }
        let log = dir.join("session.jsonl");
        let clock = std::time::Instant::now();
        let turns = if resume { count_turns(&log) } else { 0 };
        tracing::debug!(
            ms = clock.elapsed().as_millis() as u64,
            "resume: turns counted"
        );
        let clock = std::time::Instant::now();
        let children: Arc<dyn crate::subagent::Children> =
            Arc::new(DaemonChildren(self.me.clone()));
        let session = Session::start_with(
            SessionOptions {
                profile: dir.join("profile.toml"),
                workspace: workspace.to_owned(),
                log_path: log,
                resume,
                approvals: Approvals::External,
                transcript: None,
                redaction_key: self.config.redaction_key,
                replay: None,
                session_id: Some(id),
                env,
                layers,
            },
            crate::session::Links {
                parent,
                children: Some(children),
                upgrader: Some(Arc::new(DaemonUpgrader(self.me.clone()))),
                orchestrator: Some(Arc::new(DaemonOrchestrator::new(self.me.clone()))),
                credentials: self.config.credentials.clone(),
            },
        )
        .await?;
        tracing::debug!(
            ms = clock.elapsed().as_millis() as u64,
            "resume: session started"
        );
        let clock = std::time::Instant::now();
        // One pass over the log for what a resume picks up again: the
        // queue, and a paused turn's "Continue?" (open, or answered yes
        // just before the restart). Flushed first so the scan sees all.
        let (queued, paused): (Vec<Event>, Vec<Event>) = if resume {
            if let Err(error) = session.kernel().flush_log() {
                tracing::warn!(%error, "resume: flushing the log");
            }
            scan_events(&dir.join("session.jsonl"), 0, |e| {
                super::queue::Queue::wants(&e.topic) || later::wants(&e.topic, &e.payload)
            })
            .map(|scan| {
                scan.events
                    .into_iter()
                    .partition(|e| super::queue::Queue::wants(&e.topic))
            })
            .inspect_err(|error| tracing::warn!(%error, "resume: reading the log"))
            .unwrap_or_default()
        } else {
            Default::default()
        };
        // Messages queued before a restart wait again (nothing starts on
        // its own: the client shows them with Send and ✕).
        let queue =
            super::queue::Queue::restore(queued.iter().map(|e| (e.topic.as_str(), &e.payload)));
        tracing::debug!(
            ms = clock.elapsed().as_millis() as u64,
            "resume: queue restored"
        );
        let r = Arc::new(Running {
            id: key.clone(),
            dir: dir.to_owned(),
            session,
            turn: Mutex::new(None),
            turns: AtomicU64::new(turns),
            queue: Mutex::new(queue),
            steers: Mutex::new(Vec::new()),
            pending_mode: Mutex::new(None),
            pending_refresh: Mutex::new(None),
        });
        // A paused turn's "Continue?" still open from before the restart
        // can be answered again.
        let mut offers = HashMap::new();
        // (restore_pending logs nothing, so the same scan serves both.)
        if resume && let Some((request, more)) = open_offer_in(&paused) {
            if let Some(id) = request.payload["call_id"].as_str() {
                offers.insert(id.to_owned(), more);
            }
            r.session.restore_pending(request);
        }
        if resume {
            close_unstarted_yes_in(r.session.kernel(), &paused);
        }
        match r
            .session
            .kernel()
            .subscribe("tool.call.approval.*", 1 << 10)
        {
            Ok(events) => {
                tokio::spawn(continue_when_approved(Arc::downgrade(&r), events, offers));
            }
            Err(error) => tracing::warn!(%error, "watching for continue answers"),
        }
        if resume {
            watch_auto_merge(&r, self.config.home.clone());
        }
        self.running.lock().await.insert(key, Arc::clone(&r));
        Ok(r)
    }

    /// Sets a session's title (`sessions/<id>/title`, which [`Self::list`]
    /// reads); an empty title removes it. False if there is no such session.
    pub fn rename(&self, id: &str, title: &str) -> Result<bool, DaemonError> {
        // An id is one path segment: never let it walk out of the sessions dir.
        if id.is_empty() || id.contains(['/', '\\']) || id.starts_with('.') {
            return Ok(false);
        }
        let dir = self.sessions_dir().join(id);
        if !dir.join("session.jsonl").is_file() {
            return Ok(false);
        }
        let path = dir.join("title");
        let title = title.trim();
        let written = if title.is_empty() {
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        } else {
            std::fs::write(&path, title)
        };
        written.map_err(|e| DaemonError::Profile(format!("{}: {e}", path.display())))?;
        Ok(true)
    }

    pub async fn close(&self, id: &str) -> Result<bool, DaemonError> {
        let removed = self.running.lock().await.remove(id);
        match removed {
            Some(r) => {
                r.close().await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Stops a session if it runs and removes `sessions/<id>/` from disk,
    /// together with its subagent sessions (and theirs). False if there is
    /// no such session; an error if `id` is not a session id.
    pub async fn delete(&self, id: &str) -> Result<bool, DaemonError> {
        let dir = self.dir(id).map_err(|e| DaemonError::Profile(e.message))?;
        if !dir.join("session.jsonl").is_file() {
            return Ok(false);
        }
        let mut doomed = vec![id.to_owned()];
        doomed.extend(self.descendants(id));
        for victim in &doomed {
            self.close(victim).await?;
            let dir = self
                .dir(victim)
                .map_err(|e| DaemonError::Profile(e.message))?;
            match std::fs::remove_dir_all(&dir) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(DaemonError::Profile(format!("{}: {e}", dir.display())));
                }
                _ => {}
            }
        }
        tracing::info!(%id, removed = doomed.len(), "deleted session");
        Ok(true)
    }

    /// Ids of the subagent sessions under `id`, at any depth.
    pub(super) fn descendants(&self, id: &str) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.sessions_dir()) else {
            return Vec::new();
        };
        let parents: Vec<(String, String)> = entries
            .flatten()
            .filter_map(|entry| {
                let child = entry.file_name().to_string_lossy().into_owned();
                uuid_of(&child).ok()?;
                let parent = read_meta(&entry.path().join("session.jsonl"))?.parent?;
                Some((child, parent))
            })
            .collect();
        let mut out: Vec<String> = Vec::new();
        let mut queue = vec![id.to_owned()];
        while let Some(next) = queue.pop() {
            for (child, parent) in &parents {
                if *parent == next && child != id && !out.contains(child) {
                    out.push(child.clone());
                    queue.push(child.clone());
                }
            }
        }
        out
    }

    /// Flushes every running session's log to disk.
    pub async fn flush_all(&self) {
        let running: Vec<_> = self.running.lock().await.values().cloned().collect();
        for r in running {
            if let Err(error) = r.session.kernel().flush_log() {
                tracing::warn!(id = %r.id, %error, "flushing a session log");
            }
        }
    }

    pub async fn close_all(&self) {
        let all: Vec<_> = self.running.lock().await.drain().collect();
        for (id, r) in all {
            if let Err(error) = r.close().await {
                tracing::warn!(%id, %error, "closing session");
            }
        }
    }

    /// Every session not archived, most recently active first. Archived
    /// ones (ADR 0036) are not read at all: their logs are most of a home.
    pub async fn list(&self) -> Vec<proto::SessionInfo> {
        self.flush_all().await;
        let running = self.running.lock().await.clone();
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(self.sessions_dir()) else {
            return out;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            // The global host (ADR 0038) is the daemon's, not a session of yours.
            if super::archive::is_archived(&dir) || super::global::is_global_dir(&dir) {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            let Some(mut info) = self.info_of(&dir, &id) else {
                continue;
            };
            if let Some(r) = running.get(&id) {
                info.state = r.state();
            }
            out.push(info);
        }
        out.sort_by(|a, b| b.updated.cmp(&a.updated));
        // Off the async workers: a few small files, after each list.
        let _ = tokio::task::spawn_blocking(save_metas).await;
        out
    }

    /// When someone last did something in session `id` (its last message
    /// or turn end), else its last event.
    pub(super) fn last_active(&self, id: &str) -> Option<String> {
        let meta = read_meta(&self.dir(id).ok()?.join("session.jsonl"))?;
        meta.active.or(meta.updated)
    }

    /// A session folder's [`proto::SessionInfo`] from its log (state
    /// `Stopped`: the caller knows what runs).
    pub(super) fn info_of(&self, dir: &Path, id: &str) -> Option<proto::SessionInfo> {
        let meta = read_meta(&dir.join("session.jsonl"))?;
        let title = std::fs::read_to_string(dir.join("title"))
            .ok()
            .or(meta.title);
        Some(proto::SessionInfo {
            session_id: id.to_owned(),
            title,
            profile: meta.profile,
            workspace: meta.workspace,
            state: proto::SessionState::Stopped,
            head: meta.head,
            updated: meta.updated,
            turns: meta.turns,
            forked_from: meta.forked_from,
            parent: meta.parent,
            doing: meta.doing.now,
            ended: meta.doing.ended,
            outcome: meta.doing.outcome,
            role: read_note(dir, "role"),
            delegated_by: read_note(dir, "delegated_by"),
        })
    }

    /// Full-text search over every session's index, best matches first.
    pub fn search(&self, query: &str, limit: usize) -> Vec<proto::SearchHit> {
        self.search_where(query, limit, |_| true)
    }

    /// [`Self::search`] over the sessions `ids` names.
    pub(super) fn search_in(
        &self,
        ids: &[String],
        query: &str,
        limit: usize,
    ) -> Vec<proto::SearchHit> {
        self.search_where(query, limit, |id| ids.iter().any(|i| i == id))
    }

    fn search_where(
        &self,
        query: &str,
        limit: usize,
        wanted: impl Fn(&str) -> bool,
    ) -> Vec<proto::SearchHit> {
        let mut hits = Vec::new();
        let Ok(entries) = std::fs::read_dir(self.sessions_dir()) else {
            return hits;
        };
        for entry in entries.flatten() {
            let log = entry.path().join("session.jsonl");
            if !log.is_file() || super::global::is_global_dir(&entry.path()) {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if !wanted(&id) {
                continue;
            }
            let index = match pdh_index::Index::open(&log) {
                Ok(index) => index,
                Err(error) => {
                    tracing::warn!(%id, %error, "indexing for search");
                    continue;
                }
            };
            match index.search_ranked(query, limit) {
                Ok(rows) => {
                    for (row, rank) in rows {
                        let snippet = index
                            .event(row.seq)
                            .ok()
                            .flatten()
                            .map(|e| snippet(&e.payload, query))
                            .unwrap_or_default();
                        hits.push(proto::SearchHit {
                            session_id: id.clone(),
                            seq: row.seq,
                            topic: row.topic,
                            ts: row.ts,
                            snippet,
                            rank,
                        });
                    }
                }
                Err(error) => tracing::debug!(%id, %error, "search"),
            }
        }
        // FTS5 rank: lower is better.
        hits.sort_by(|a, b| a.rank.total_cmp(&b.rank));
        hits.truncate(limit);
        hits
    }

    /// A new session holding turns `1..=turn` of `id`, ready to continue.
    pub async fn fork(&self, req: proto::SessionFork) -> Result<proto::Created, DaemonError> {
        let src_dir = self
            .dir(&req.session_id)
            .map_err(|e| DaemonError::Profile(e.message))?;
        let src_log = src_dir.join("session.jsonl");
        if let Some(running) = self.get(&req.session_id).await {
            running.session.kernel().flush_log()?;
        }
        let meta = read_meta(&src_log)
            .ok_or_else(|| DaemonError::Profile(format!("no session {}", req.session_id)))?;
        let events = read_events(&src_log, 0)?;
        let cut = events
            .iter()
            .filter(|e| e.topic == "session.user")
            .nth(req.turn as usize)
            .map(|e| e.seq)
            .unwrap_or(u64::MAX);

        let id = SessionId::new();
        let dir = self.sessions_dir().join(id.0.to_string());
        std::fs::create_dir_all(&dir)
            .map_err(|e| DaemonError::Profile(format!("{}: {e}", dir.display())))?;
        let profile_src = src_dir.join("profile.toml");
        let profile = if profile_src.is_file() {
            Profile::read(&profile_src)?
        } else {
            let path = meta
                .profile
                .clone()
                .ok_or_else(|| DaemonError::Profile("source session has no profile".into()))?;
            Profile::read(&path)?.absolute(&absolute_parent(&path))
        };
        write_profile(&dir, &profile)?;

        let log = dir.join("session.jsonl");
        let mut sink = JsonlSink::create(&log, id)
            .map_err(|e| DaemonError::Profile(e.to_string()))?
            .with_blobs(BlobStore::for_log(&log), pdh_log::DEFAULT_BLOB_THRESHOLD);
        let mut copied = 0u64;
        let mut seqs: HashMap<u64, u64> = HashMap::new();
        let header = EventDraft::new(
            "session.forked",
            pdh_log::PluginRef::new("pdh.daemon", env!("CARGO_PKG_VERSION")),
            pdh_log::ScopeId(0),
            json!({ "of": req.session_id, "turn": req.turn, "at_seq": cut }),
        );
        sink.append(header)
            .map_err(|e| DaemonError::Profile(e.to_string()))?;
        for e in events.iter().filter(|e| e.seq < cut && forkable(&e.topic)) {
            let mut draft = EventDraft::new(
                e.topic.clone(),
                e.source.clone(),
                e.scope,
                e.payload.clone(),
            );
            draft.ts = e.ts;
            draft.cause = e.cause.and_then(|c| seqs.get(&c).copied());
            let written = sink
                .append(draft)
                .map_err(|e| DaemonError::Profile(e.to_string()))?;
            seqs.insert(e.seq, written.seq);
            copied += 1;
        }
        sink.flush()
            .map_err(|e| DaemonError::Profile(e.to_string()))?;
        drop(sink);
        tracing::info!(from = %req.session_id, turn = req.turn, copied, "forked session");

        let workspace = meta
            .workspace
            .ok_or_else(|| DaemonError::Profile("source session has no workspace".into()))?;
        let running = self
            .start(id, &dir, &workspace, true, req.env, None)
            .await?;
        Ok(proto::Created {
            session_id: running.id.clone(),
            log,
        })
    }
}

/// What a fork carries over: the conversation and its lifecycle, not the
/// plugin mounts of the original process.
fn forkable(topic: &str) -> bool {
    let conversation = topic.starts_with("session.")
        || topic.starts_with("tool.call.")
        || topic.starts_with("model.")
        || topic.starts_with("context.");
    conversation
        && !matches!(
            topic,
            "session.started" | "session.replay" | "session.forked"
        )
}

pub(super) fn uuid_of(id: &str) -> Result<uuid::Uuid, proto::RpcError> {
    uuid::Uuid::parse_str(id).map_err(|_| {
        proto::RpcError::new(
            proto::code::NO_SUCH_SESSION,
            format!("{id:?} is not a session id"),
        )
    })
}

fn absolute_parent(path: &Path) -> PathBuf {
    std::path::absolute(path)
        .unwrap_or_else(|_| path.to_owned())
        .parent()
        .map(Path::to_owned)
        .unwrap_or_default()
}

fn write_profile(dir: &Path, profile: &Profile) -> Result<(), DaemonError> {
    let text = toml::to_string(profile).map_err(|e| DaemonError::Profile(e.to_string()))?;
    std::fs::write(dir.join("profile.toml"), text)
        .map_err(|e| DaemonError::Profile(format!("writing profile: {e}")))
}

/// Facts about a session read from its log without loading it.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Meta {
    session: SessionId,
    profile: Option<PathBuf>,
    workspace: Option<PathBuf>,
    title: Option<String>,
    head: Option<u64>,
    updated: Option<String>,
    turns: u64,
    forked_from: Option<String>,
    parent: Option<String>,
    /// When someone last did something in it (ADR 0036): the last message
    /// or turn end. Resuming (a restart, an upgrade) does not count.
    active: Option<String>,
    /// What it is doing now (ADR 0023), see [`Doing::fold`].
    doing: Doing,
}

/// What a session is doing, folded from its log: the model's turn, the
/// tool it runs, an approval it waits for, subagents it waits on.
#[derive(Clone, Default, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Doing {
    pub now: Option<String>,
    /// When and how the last turn ended.
    pub ended: Option<String>,
    pub outcome: Option<String>,
    /// Subagents started and not finished yet.
    subagents: u32,
    /// Tools running, by call id (an external agent's calls nest inside).
    tools: Vec<(String, String)>,
}

impl Doing {
    pub fn fold(&mut self, topic: &str, payload: &Value, ts: &str) {
        let name = |p: &Value| p["name"].as_str().unwrap_or("a tool").to_owned();
        let id = |p: &Value| p["call_id"].as_str().unwrap_or_default().to_owned();
        match topic {
            "session.user" => {
                self.tools.clear();
                self.subagents = 0;
                self.now = Some("thinking".into());
            }
            "model.request" => {
                if self.tools.is_empty() && self.subagents == 0 {
                    self.now = Some("thinking".into());
                }
            }
            "tool.call.started" => {
                self.tools.push((id(payload), name(payload)));
                self.now = Some(self.tool_line());
            }
            "tool.call.approval.requested" => {
                self.now = Some(format!("waiting for you: {}", name(payload)));
            }
            "tool.call.finished" => {
                let call = id(payload);
                self.tools.retain(|(c, _)| *c != call);
                self.now = Some(if self.tools.is_empty() {
                    "thinking".into()
                } else {
                    self.tool_line()
                });
            }
            "subagent.started" | "subagent.finished" => {
                self.subagents = if topic == "subagent.started" {
                    self.subagents + 1
                } else {
                    self.subagents.saturating_sub(1)
                };
                if !self.tools.is_empty() {
                    self.now = Some(self.tool_line());
                }
            }
            "session.turn.finished"
            | "session.turn.failed"
            | "session.turn.cancelled"
            | "session.turn.incomplete" => {
                self.now = None;
                self.tools.clear();
                self.subagents = 0;
                self.ended = Some(ts.to_owned());
                let failed = topic == "session.turn.failed" || payload.get("error").is_some();
                self.outcome = Some(
                    match topic {
                        "session.turn.incomplete" => "incomplete",
                        "session.turn.cancelled" => "cancelled",
                        _ if failed => "failed",
                        _ => "finished",
                    }
                    .into(),
                );
            }
            _ => {}
        }
    }

    /// The innermost running tool, with how many subagents run under it.
    fn tool_line(&self) -> String {
        let (_, tool) = self.tools.last().cloned().unwrap_or_default();
        // An external agent's own calls are `<agent>:<tool>`.
        let tool = match tool.split_once(':') {
            Some((agent, inner)) => format!("{}: {inner}", agent.replace('_', " ")),
            None => tool,
        };
        if self.subagents > 0 {
            format!("{tool} ({} subagent(s))", self.subagents)
        } else {
            tool
        }
    }
}

/// What each log said so far, and how many bytes of it that covers.
/// `session.list` runs every 1.5 s per client; reading every log whole each
/// time meant parsing tens of MB of JSON per poll.
/// A daemon start seeds it from each session's `meta.json` ([`SavedMeta`]),
/// so the first list after a restart reads only what was appended since.
static METAS: Mutex<Option<HashMap<PathBuf, MetaSoFar>>> = Mutex::new(None);

/// Bytes of a log read so far, its [`Meta`] up to there, and how far
/// `meta.json` has got.
#[derive(Clone, Default)]
struct MetaSoFar {
    read: u64,
    meta: Option<Meta>,
    /// The `read` that `meta.json` holds.
    saved: u64,
    /// When `meta.json` was last written by this process.
    saved_at: Option<std::time::Instant>,
}

/// `meta.json` is rewritten at most this often per session while its log
/// grows; [`save_metas`] (after every list) writes what is left.
const META_SAVE_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// What `sessions/<id>/meta.json` holds: a log's [`Meta`] after its first
/// `read` bytes. A file of another `version` is ignored (read in full and
/// rewritten), so bump it when [`Meta`] or [`Doing`] change meaning.
#[derive(serde::Serialize, serde::Deserialize)]
struct SavedMeta {
    version: u32,
    read: u64,
    meta: Meta,
}

const META_VERSION: u32 = 1;

/// The log's [`Meta`], reading only what was appended since the last call
/// (or since `meta.json` was saved). A log that got shorter (replaced,
/// rewritten) is read again from the start.
fn read_meta(log: &Path) -> Option<Meta> {
    let len = std::fs::metadata(log).ok()?.len();
    let cached = METAS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .get(log)
        .cloned()
        .filter(|c| c.read <= len);
    let fresh = cached.is_none();
    let mut so_far = match cached {
        Some(c) => c,
        None => load_meta(log, len).unwrap_or_default(),
    };
    if so_far.read == len && !fresh {
        return so_far.meta;
    }
    if so_far.read != len {
        let (read, meta) = read_meta_from(log, so_far.read, so_far.meta.take())?;
        so_far.read = read;
        so_far.meta = meta;
    }
    let due = so_far.saved != so_far.read
        && so_far
            .saved_at
            .is_none_or(|at| at.elapsed() >= META_SAVE_EVERY);
    if due {
        so_far.saved_at = Some(std::time::Instant::now());
        if save_meta(log, &so_far) {
            so_far.saved = so_far.read;
        }
    }
    let meta = so_far.meta.clone();
    METAS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .insert(log.to_owned(), so_far);
    meta
}

/// Where a session log's [`SavedMeta`] lives: `meta.json` beside it. Only
/// for session folders' `session.jsonl`.
fn meta_path(log: &Path) -> Option<PathBuf> {
    (log.file_name()? == "session.jsonl").then(|| log.with_file_name("meta.json"))
}

/// The saved [`Meta`] of a log `len` bytes long, if `meta.json` is there,
/// parses, has this [`META_VERSION`], covers no more than the log and ends
/// on a line end of a log of the same session. Anything else: `None`, and the
/// log is read in full.
fn load_meta(log: &Path, len: u64) -> Option<MetaSoFar> {
    use std::io::{Read, Seek, SeekFrom};
    let text = std::fs::read(meta_path(log)?).ok()?;
    let saved: SavedMeta = serde_json::from_slice(&text).ok()?;
    if saved.version != META_VERSION || saved.read == 0 || saved.read > len {
        return None;
    }
    // The same log it was saved for: its first event is of the same session
    // and the saved offset ends a line.
    let mut file = std::fs::File::open(log).ok()?;
    let mut first = String::new();
    BufReader::new(&mut file).read_line(&mut first).ok()?;
    let event: Event = serde_json::from_str(first.trim_end()).ok()?;
    if event.session != saved.meta.session {
        return None;
    }
    file.seek(SeekFrom::Start(saved.read - 1)).ok()?;
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).ok()?;
    if byte[0] != b'\n' {
        return None;
    }
    Some(MetaSoFar {
        read: saved.read,
        meta: Some(saved.meta),
        saved: saved.read,
        saved_at: None,
    })
}

/// Writes `meta.json` for `log` (a temporary file renamed over it, so a
/// reader never sees half of one); `false` when it could not.
fn save_meta(log: &Path, so_far: &MetaSoFar) -> bool {
    static TMP: AtomicU64 = AtomicU64::new(0);
    let (Some(path), Some(meta)) = (meta_path(log), so_far.meta.clone()) else {
        return false;
    };
    let saved = SavedMeta {
        version: META_VERSION,
        read: so_far.read,
        meta,
    };
    let Ok(text) = serde_json::to_vec(&saved) else {
        return false;
    };
    let tmp = path.with_file_name(format!(
        "meta.json.{}.{}.tmp",
        std::process::id(),
        TMP.fetch_add(1, Ordering::Relaxed)
    ));
    let result = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(error) = result {
        let _ = std::fs::remove_file(&tmp);
        tracing::debug!(path = %path.display(), %error, "meta.json not saved");
        return false;
    }
    true
}

/// Writes every `meta.json` that is behind what [`read_meta`] read (the
/// writes [`META_SAVE_EVERY`] held back).
fn save_metas() {
    let behind: Vec<(PathBuf, MetaSoFar)> = METAS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .iter()
        .filter(|(_, c)| c.saved != c.read && c.meta.is_some())
        .map(|(p, c)| (p.clone(), c.clone()))
        .collect();
    for (log, so_far) in behind {
        if !save_meta(&log, &so_far) {
            continue;
        }
        let mut metas = METAS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(c) = metas.get_or_insert_with(HashMap::new).get_mut(&log) {
            c.saved = c.saved.max(so_far.read).min(c.read);
            c.saved_at = Some(std::time::Instant::now());
        }
    }
}

/// Folds the complete lines of `log` after byte `offset` into `meta`;
/// returns the byte offset after the last complete line read.
fn read_meta_from(log: &Path, offset: u64, mut meta: Option<Meta>) -> Option<(u64, Option<Meta>)> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::File::open(log).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut reader = BufReader::new(file);
    let mut read = offset;
    let mut line = String::new();
    loop {
        line.clear();
        let Ok(n) = reader.read_line(&mut line) else {
            break;
        };
        // The end, or a partial last line (being written): stop before it.
        if n == 0 || !line.ends_with('\n') {
            break;
        }
        // A damaged line: stop there, and read it again next time.
        let Ok(event) = serde_json::from_str::<Event>(line.trim_end()) else {
            break;
        };
        read += n as u64;
        let m = meta.get_or_insert(Meta {
            session: event.session,
            profile: None,
            workspace: None,
            title: None,
            head: None,
            updated: None,
            turns: 0,
            forked_from: None,
            parent: None,
            active: None,
            doing: Doing::default(),
        });
        m.doing
            .fold(&event.topic, &event.payload, &event.ts.to_rfc3339());
        match event.topic.as_str() {
            "session.started" => {
                if m.profile.is_none() {
                    m.profile = event.payload["profile"].as_str().map(PathBuf::from);
                }
                if m.workspace.is_none() {
                    m.workspace = event.payload["workspace"].as_str().map(PathBuf::from);
                }
                if m.parent.is_none() {
                    m.parent = event.payload["parent"]["session"]
                        .as_str()
                        .map(str::to_owned);
                }
            }
            "session.forked" => {
                m.forked_from = event.payload["of"].as_str().map(str::to_owned);
            }
            "session.user" => {
                m.turns += 1;
                if m.title.is_none() {
                    m.title = event.payload["text"].as_str().map(|t| {
                        t.lines()
                            .next()
                            .unwrap_or_default()
                            .chars()
                            .take(80)
                            .collect()
                    });
                }
            }
            _ => {}
        }
        if event.topic == "session.user" || event.topic.starts_with("session.turn.") {
            m.active = Some(event.ts.to_rfc3339());
        }
        m.head = Some(event.seq);
        m.updated = Some(event.ts.to_rfc3339());
    }
    Some((read, meta))
}

/// Rebuilds a stopped session's `profile.toml` from its `settings.json`
/// (source profile, patches, agent, mode), as a settings change does for a
/// running one. `false` when it has no settings with a source to build from.
fn recompose(dir: &Path, home: &Path, workspace: &Path) -> Result<bool, DaemonError> {
    let Some(settings) = crate::settings::Settings::load(dir).filter(|s| s.source.is_some()) else {
        return Ok(false);
    };
    crate::settings::recompose(&settings, dir, home, Some(workspace))?;
    Ok(true)
}

/// Whether a session failed to start because a plugin the stored profile
/// names did not load the way it says, which a rebuilt profile can fix: a
/// capability or config its manifest no longer grants or accepts, a plugin
/// that moved (its files are gone) or whose manifest changed. Not a plugin
/// that fails to compile or to satisfy its world: rebuilding wouldn't help.
fn is_plugin_load(error: &DaemonError) -> bool {
    use pdh_wasm_host::LoadError as L;
    matches!(
        error,
        DaemonError::Load(
            L::Capability(_) | L::Io { .. } | L::Manifest { .. } | L::Config(_) | L::Schema { .. }
        )
    )
}

/// A session's stored `profile.toml` and `profile.base.toml`, kept before a
/// rebuild so a rebuilt profile that doesn't start can be put back.
struct StoredProfile {
    profile: Option<Vec<u8>>,
    base: Option<Vec<u8>>,
}

impl StoredProfile {
    const PROFILE: &str = "profile.toml";
    const BASE: &str = "profile.base.toml";

    fn read(dir: &Path) -> Self {
        Self {
            profile: std::fs::read(dir.join(Self::PROFILE)).ok(),
            base: std::fs::read(dir.join(Self::BASE)).ok(),
        }
    }

    /// Writes back what was stored (and removes a file that wasn't there).
    fn restore(&self, dir: &Path) -> Result<(), DaemonError> {
        for (name, text) in [(Self::PROFILE, &self.profile), (Self::BASE, &self.base)] {
            let path = dir.join(name);
            let done = match text {
                Some(text) => std::fs::write(&path, text),
                None => match std::fs::remove_file(&path) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    other => other,
                },
            };
            done.map_err(|e| DaemonError::Profile(format!("restoring {name}: {e}")))?;
        }
        Ok(())
    }
}

/// A one-line file in a session's folder (`role`, `delegated_by`).
pub(super) fn read_note(dir: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(name))
        .ok()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
}

fn count_turns(log: &Path) -> u64 {
    read_meta(log).map(|m| m.turns).unwrap_or(0)
}

/// Events from `from_seq` on, hydrated, stopping at a partial last line.
pub fn read_events(log: &Path, from_seq: u64) -> Result<Vec<Event>, DaemonError> {
    Ok(scan_events(log, from_seq, |_| true)?.events)
}

/// What [`scan_events`] kept, and the seq of the last event it read (kept
/// or not).
#[derive(Debug, Default)]
pub struct Scan {
    pub events: Vec<Event>,
    pub last: Option<u64>,
}

/// Events from `from_seq` on that `keep` accepts, stopping at a partial
/// last line. Only kept events are hydrated (ADR 0036): blobs are most of a
/// long session (UI view trees, model requests), and reading them all was
/// most of the time a resume took.
pub fn scan_events(
    log: &Path,
    from_seq: u64,
    keep: impl FnMut(&Event) -> bool,
) -> Result<Scan, DaemonError> {
    scan(log, from_seq, keep, true)
}

/// Events from `from_seq` on as stored: blob references left in place.
pub fn read_raw_events(log: &Path, from_seq: u64) -> Result<Vec<Event>, DaemonError> {
    Ok(scan(log, from_seq, |_| true, false)?.events)
}

fn scan(
    log: &Path,
    from_seq: u64,
    mut keep: impl FnMut(&Event) -> bool,
    hydrate: bool,
) -> Result<Scan, DaemonError> {
    let file = std::fs::File::open(log)
        .map_err(|e| DaemonError::Profile(format!("{}: {e}", log.display())))?;
    let blobs = BlobStore::for_log(log);
    let mut reader = BufReader::new(file);
    let mut out = Scan::default();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| DaemonError::Profile(e.to_string()))?;
        if n == 0 || !line.ends_with('\n') {
            break;
        }
        let mut event: Event = serde_json::from_str(line.trim_end())
            .map_err(|e| DaemonError::Profile(format!("{}: {e}", log.display())))?;
        if event.seq < from_seq {
            continue;
        }
        out.last = Some(event.seq);
        if !keep(&event) {
            continue;
        }
        if hydrate && let Err(error) = pdh_log::hydrate(&mut event.payload, &blobs) {
            tracing::warn!(seq = event.seq, %error, "blob missing");
        }
        out.events.push(event);
    }
    Ok(out)
}

/// A short excerpt of the payload's text around the first query term.
fn snippet(payload: &Value, query: &str) -> String {
    let mut text = String::new();
    collect_text(payload, &mut text);
    let lower = text.to_lowercase();
    let term = query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .find(|t| !t.is_empty() && !matches!(*t, "AND" | "OR" | "NOT" | "NEAR"))
        .unwrap_or("")
        .to_lowercase();
    let at = if term.is_empty() {
        0
    } else {
        lower.find(&term).unwrap_or(0)
    };
    let start = text
        .char_indices()
        .map(|(i, _)| i)
        .filter(|&i| i <= at)
        .rev()
        .nth(40)
        .unwrap_or(0);
    let excerpt: String = text[start..].chars().take(120).collect();
    excerpt.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn collect_text(value: &Value, out: &mut String) {
    match value {
        Value::String(s) => {
            out.push_str(s);
            out.push(' ');
        }
        Value::Array(items) => items.iter().for_each(|v| collect_text(v, out)),
        Value::Object(map) => map.values().for_each(|v| collect_text(v, out)),
        _ => {}
    }
}

/// Subagents of daemon sessions are daemon sessions too: clients list them
/// (nested under their parent), attach to them and answer their approvals.
struct DaemonChildren(std::sync::Weak<Sessions>);

impl crate::subagent::Children for DaemonChildren {
    fn start(
        &self,
        spec: crate::subagent::ChildSpec,
    ) -> pdh_kernel::BoxFuture<'_, Result<crate::subagent::Child, DaemonError>> {
        Box::pin(async move {
            let sessions = self
                .0
                .upgrade()
                .ok_or_else(|| DaemonError::NotReady("the daemon is shutting down".into()))?;
            let id = SessionId::new();
            let dir = sessions.sessions_dir().join(id.0.to_string());
            std::fs::create_dir_all(&dir)
                .map_err(|e| DaemonError::Profile(format!("{}: {e}", dir.display())))?;
            crate::subagent::write_child(&dir, &sessions.config.home, &spec)?;
            let running = sessions
                .start_linked(
                    id,
                    &dir,
                    &spec.workspace,
                    false,
                    spec.env,
                    None,
                    Some(spec.parent),
                )
                .await?;
            Ok(crate::subagent::Child {
                id: running.id.clone(),
                log: running.log(),
                session: crate::subagent::ChildRef::Daemon(running),
            })
        })
    }

    fn finish(&self, child: crate::subagent::Child) -> pdh_kernel::BoxFuture<'_, ()> {
        Box::pin(async move {
            // Children stay listed (stopped) with their logs; only the
            // running instance goes.
            if let Some(sessions) = self.0.upgrade()
                && let Err(error) = sessions.close(&child.id).await
            {
                tracing::warn!(child = %child.id, %error, "closing a child session");
            }
        })
    }
}

/// Runs a turn; its error, or the message of a panic inside it.
async fn turn_result<T, E: std::fmt::Display>(
    turn: impl Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match AssertUnwindSafe(turn).catch_unwind().await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error.to_string()),
        Err(panic) => {
            let msg = panic_message(panic.as_ref());
            tracing::error!(%msg, "turn panicked");
            Err(format!("internal error (panic): {msg}"))
        }
    }
}

/// The text of a panic payload (`&str` or `String`), if it has one.
fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_owned())
        .trim()
        .to_owned()
}

#[cfg(test)]
mod auto_merge_tests {
    #![allow(clippy::unwrap_used)]
    use serde_json::json;

    #[test]
    fn auto_merge_approves_only_merges_outside_scripts() {
        use super::auto_merge_approves as ok;
        assert!(ok(&json!({ "name": "self.merge" })));
        assert!(ok(&json!({ "name": "task.merge", "parent": null })));
        for name in [
            "self.upgrade",
            "plugin_promote",
            "git.push",
            "loop.continue",
        ] {
            assert!(!ok(&json!({ "name": name })), "{name}");
        }
        assert!(!ok(&json!({ "name": "self.merge", "parent": "c1" })));
        assert!(!ok(&json!({ "name": "self.merge", "external": true })));
    }

    #[test]
    fn auto_merge_grants_only_while_the_setting_is_on() {
        use super::auto_merge_grants as grants;
        let home = tempfile::tempdir().unwrap();
        let merge = json!({ "name": "self.merge", "call_id": "c" });
        assert!(!grants(&merge, home.path()), "no settings.toml: off");
        std::fs::write(
            home.path().join("settings.toml"),
            "automation_auto_merge = true\n",
        )
        .unwrap();
        assert!(grants(&merge, home.path()));
        assert!(!grants(&json!({ "name": "self.upgrade" }), home.path()));
        std::fs::write(home.path().join("settings.toml"), "").unwrap();
        assert!(
            !grants(&merge, home.path()),
            "switched off: read at each approval"
        );
    }
}

#[cfg(test)]
mod panic_tests {
    #[tokio::test]
    async fn a_panicking_turn_reports_an_error() {
        let ok = super::turn_result(async { Ok::<_, String>(()) }).await;
        assert_eq!(ok, Ok(()));
        let err = super::turn_result(async { Err::<(), _>("boom".to_owned()) }).await;
        assert_eq!(err.err().as_deref(), Some("boom"));
        let panicked = super::turn_result(async {
            if true {
                panic!("no crypto provider");
            }
            Ok::<(), String>(())
        })
        .await;
        assert_eq!(
            panicked.err().as_deref(),
            Some("internal error (panic): no crypto provider")
        );
    }
}

#[cfg(test)]
mod meta_tests {
    #![allow(clippy::unwrap_used)]
    use std::io::Write;

    use serde_json::json;

    #[tokio::test]
    async fn logged_turn_end_reads_the_buffered_retry_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let kernel = pdh_kernel::KernelBuilder::new(&path).start().unwrap();
        // No logged turn yet: finished, as before the step-limit change.
        assert_eq!(
            super::logged_turn_end(&kernel, &path).unwrap(),
            json!({ "status": "finished", "text": "" })
        );

        kernel
            .emit("session.user", json!({ "text": "start" }))
            .unwrap();
        kernel
            .emit(
                "session.turn.incomplete",
                json!({ "message": "step limit" }),
            )
            .unwrap();
        assert_eq!(
            super::logged_turn_end(&kernel, &path).unwrap(),
            json!({ "status": "incomplete", "text": "", "error": "step limit" })
        );

        kernel
            .emit("session.user", json!({ "text": "retry" }))
            .unwrap();
        kernel
            .emit("session.assistant", json!({ "text": "fixed" }))
            .unwrap();
        // The user's message is readable, but the terminal event isn't yet.
        kernel.flush_log().unwrap();
        kernel.emit("session.turn.finished", json!({})).unwrap();
        let events = super::read_events(&path, 0).unwrap();
        assert!(super::last_turns(&events, 1)[0].get("ended").is_none());
        assert_eq!(
            super::logged_turn_end(&kernel, &path).unwrap(),
            json!({ "status": "finished", "text": "fixed" })
        );
        kernel.shutdown().await.unwrap();
    }

    /// A paused turn reads `paused` while its offer is open; a yes reads
    /// `continuing` until the continuation's own end; a no, `incomplete`.
    #[tokio::test]
    async fn logged_turn_end_says_paused_until_the_offer_is_answered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let paused = json!({ "steps": 1, "additional_steps": 1, "paused": true,
                             "message": "Paused after 1 steps: waiting for you to continue" });
        // A turn that paused, and its offer: (seq of the pause, call id).
        let pause = |kernel: &pdh_kernel::Kernel, path: &std::path::Path| {
            kernel
                .emit("session.user", json!({ "text": "go" }))
                .unwrap();
            kernel
                .emit("session.assistant", json!({ "text": "half way" }))
                .unwrap();
            let seq = kernel
                .emit("session.turn.incomplete", paused.clone())
                .unwrap();
            // Paused even before the offer is logged.
            assert_eq!(
                super::logged_turn_end(kernel, path).unwrap()["status"],
                "paused"
            );
            let offer = super::later::offer(seq, &paused);
            let call_id = offer["call_id"].as_str().unwrap().to_owned();
            kernel.emit("tool.call.approval.requested", offer).unwrap();
            (seq, call_id)
        };
        let kernel = pdh_kernel::KernelBuilder::new(&path).start().unwrap();
        let end = || super::logged_turn_end(&kernel, &path).unwrap();
        let (seq, call_id) = pause(&kernel, &path);
        let open = end();
        assert_eq!(
            (
                open["status"].as_str(),
                open["pause"].as_u64(),
                open["text"].as_str()
            ),
            (Some("paused"), Some(seq), Some("half way"))
        );
        assert!(
            open["reason"]
                .as_str()
                .unwrap()
                .starts_with("Paused at 1 steps")
        );
        kernel.flush_log().unwrap();
        let (request, more) = super::open_offer(&path).unwrap();
        assert_eq!(
            (request.payload["call_id"].as_str(), more),
            (Some(call_id.as_str()), 1)
        );

        // A no: incomplete, and nothing left to answer.
        let no = dir.path().join("no.jsonl");
        let k2 = pdh_kernel::KernelBuilder::new(&no).start().unwrap();
        let (_, refused) = pause(&k2, &no);
        k2.emit(
            "tool.call.approval.resolved",
            json!({ "call_id": refused, "approved": false }),
        )
        .unwrap();
        assert_eq!(
            super::logged_turn_end(&k2, &no).unwrap()["status"],
            "incomplete"
        );
        assert!(super::open_offer(&no).is_none());
        k2.shutdown().await.unwrap();

        // A yes: continuing, then the continuation's end.
        kernel
            .emit(
                "tool.call.approval.resolved",
                json!({ "call_id": call_id, "approved": true }),
            )
            .unwrap();
        assert_eq!(end(), json!({ "status": "continuing", "pause": seq }));
        assert!(super::open_offer(&path).is_none());
        kernel
            .emit(
                "session.user",
                json!({ "text": super::later::continuation(1) }),
            )
            .unwrap();
        kernel
            .emit("session.assistant", json!({ "text": "all done" }))
            .unwrap();
        kernel.emit("session.turn.finished", json!({})).unwrap();
        assert_eq!(end(), json!({ "status": "finished", "text": "all done" }));
        kernel.shutdown().await.unwrap();
    }

    /// A yes whose continuation cannot start ends the paused turn
    /// incomplete, so waits on it (which read `continuing`) end.
    #[tokio::test]
    async fn a_continuation_that_cannot_start_ends_the_paused_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let kernel = pdh_kernel::KernelBuilder::new(&path).start().unwrap();
        let paused = json!({ "steps": 1, "additional_steps": 1, "paused": true });
        kernel
            .emit("session.user", json!({ "text": "go" }))
            .unwrap();
        kernel
            .emit("session.assistant", json!({ "text": "half way" }))
            .unwrap();
        let seq = kernel
            .emit("session.turn.incomplete", paused.clone())
            .unwrap();
        let offer = super::later::offer(seq, &paused);
        let call_id = offer["call_id"].clone();
        kernel.emit("tool.call.approval.requested", offer).unwrap();
        let yes = kernel
            .emit(
                "tool.call.approval.resolved",
                json!({ "call_id": call_id, "approved": true }),
            )
            .unwrap();
        let end = || super::logged_turn_end(&kernel, &path).unwrap();
        assert_eq!(end()["status"], "continuing");
        super::not_continued(&kernel, yes, "the session is shutting down");
        assert_eq!(
            end(),
            json!({ "status": "incomplete", "text": "half way",
                    "error": "Could not continue the paused turn: the session is shutting down" })
        );
        assert!(super::open_offer(&path).is_none());
        kernel.shutdown().await.unwrap();
    }

    /// A yes logged just before a restart, its continuation never started:
    /// on resume the paused turn ends incomplete (waits on it return); a
    /// yes whose continuation started is left alone.
    #[tokio::test]
    async fn a_yes_before_a_restart_with_no_continuation_ends_the_paused_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let kernel = pdh_kernel::KernelBuilder::new(&path).start().unwrap();
        let paused = json!({ "steps": 1, "additional_steps": 1, "paused": true });
        let pause_and_yes = |kernel: &pdh_kernel::Kernel| {
            kernel
                .emit("session.user", json!({ "text": "go" }))
                .unwrap();
            kernel
                .emit("session.assistant", json!({ "text": "half way" }))
                .unwrap();
            let seq = kernel
                .emit("session.turn.incomplete", paused.clone())
                .unwrap();
            let offer = super::later::offer(seq, &paused);
            let call_id = offer["call_id"].clone();
            kernel.emit("tool.call.approval.requested", offer).unwrap();
            kernel
                .emit(
                    "tool.call.approval.resolved",
                    json!({ "call_id": call_id, "approved": true }),
                )
                .unwrap();
        };
        let end = || super::logged_turn_end(&kernel, &path).unwrap();
        // Nothing paused: nothing to do.
        assert!(!super::close_unstarted_yes(&kernel, &path));
        pause_and_yes(&kernel);
        assert_eq!(end()["status"], "continuing");
        assert!(super::close_unstarted_yes(&kernel, &path));
        let ended = end();
        assert_eq!(ended["status"], "incomplete", "{ended}");
        assert!(
            ended["error"]
                .as_str()
                .unwrap()
                .contains("the daemon restarted before it started"),
            "{ended}"
        );
        // Once only.
        assert!(!super::close_unstarted_yes(&kernel, &path));
        // A continuation that started (its turn under way) is left alone.
        pause_and_yes(&kernel);
        kernel
            .emit(
                "session.user",
                json!({ "text": super::later::continuation(1) }),
            )
            .unwrap();
        assert!(!super::close_unstarted_yes(&kernel, &path));
        kernel.shutdown().await.unwrap();
    }

    /// A turn's paused end comes from its subscription, or from the log
    /// when the subscription filled up (the bus drops what is past it).
    #[tokio::test]
    async fn a_paused_end_past_a_full_subscription_is_read_from_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let kernel = pdh_kernel::KernelBuilder::new(&path).start().unwrap();
        kernel
            .emit("session.user", json!({ "text": "go" }))
            .unwrap();
        for n in 0..super::TURN_ENDS {
            kernel
                .emit("session.turn.incomplete", json!({ "n": n }))
                .unwrap();
        }
        let pause = kernel
            .emit(
                "session.turn.incomplete",
                json!({ "steps": 3, "paused": true }),
            )
            .unwrap();
        kernel.flush_log().unwrap();
        let all: Vec<std::sync::Arc<pdh_log::Event>> = super::read_events(&path, 0)
            .unwrap()
            .into_iter()
            .filter(|e| e.topic == "session.turn.incomplete")
            .map(std::sync::Arc::new)
            .collect();
        // What a full subscription kept: the first TURN_ENDS, not the pause.
        let heard = all[..super::TURN_ENDS].to_vec();
        let found = super::paused_end(heard, &kernel, &path).unwrap();
        assert_eq!(
            (found.seq, found.payload["steps"].as_u64()),
            (pause, Some(3))
        );
        // Heard in full: the last one, paused or not.
        let last = all[all.len() - 2..].to_vec();
        assert_eq!(super::paused_end(last, &kernel, &path).unwrap().seq, pause);
        let not_paused = all[..2].to_vec();
        assert!(super::paused_end(not_paused, &kernel, &path).is_none());
        kernel.shutdown().await.unwrap();
    }

    #[test]
    fn doing_follows_the_model_tools_approvals_subagents_and_the_end() {
        let mut d = super::Doing::default();
        let mut step = |topic: &str, p: serde_json::Value| {
            d.fold(topic, &p, "2026-11-22T10:00:00Z");
            d.now.clone()
        };
        assert_eq!(step("session.user", json!({})).as_deref(), Some("thinking"));
        assert_eq!(
            step(
                "tool.call.approval.requested",
                json!({ "call_id": "c1", "name": "shell.exec" })
            )
            .as_deref(),
            Some("waiting for you: shell.exec")
        );
        assert_eq!(
            step(
                "tool.call.started",
                json!({ "call_id": "c1", "name": "shell.exec" })
            )
            .as_deref(),
            Some("shell.exec")
        );
        assert_eq!(
            step("tool.call.finished", json!({ "call_id": "c1" })).as_deref(),
            Some("thinking")
        );
        // An external agent: its own calls nest inside the `.task` call.
        step(
            "tool.call.started",
            json!({ "call_id": "c2", "name": "claude_code.task" }),
        );
        assert_eq!(
            step(
                "tool.call.started",
                json!({ "call_id": "c2/x", "name": "claude_code:Edit", "external": "claude_code" })
            )
            .as_deref(),
            Some("claude code: Edit")
        );
        assert_eq!(
            step("tool.call.finished", json!({ "call_id": "c2/x" })).as_deref(),
            Some("claude_code.task")
        );
        step("tool.call.finished", json!({ "call_id": "c2" }));
        // Subagents under agent.run.
        step(
            "tool.call.started",
            json!({ "call_id": "c3", "name": "agent.run" }),
        );
        step("subagent.started", json!({}));
        assert_eq!(
            step("subagent.started", json!({})).as_deref(),
            Some("agent.run (2 subagent(s))")
        );
        assert_eq!(
            step("model.request", json!({})).as_deref(),
            Some("agent.run (2 subagent(s))"),
            "a child's request is not ours"
        );
        step("subagent.finished", json!({}));
        step("tool.call.finished", json!({ "call_id": "c3" }));
        assert_eq!(step("session.turn.finished", json!({})), None);
        assert_eq!(d.outcome.as_deref(), Some("finished"));
        assert_eq!(d.ended.as_deref(), Some("2026-11-22T10:00:00Z"));
        d.fold("session.turn.failed", &json!({ "error": "x" }), "t");
        assert_eq!(d.outcome.as_deref(), Some("failed"));
    }

    use super::{read_meta, read_meta_from};

    fn summary(m: &super::Meta) -> (u64, Option<u64>, Option<String>, Option<String>) {
        (m.turns, m.head, m.title.clone(), m.updated.clone())
    }

    #[test]
    fn a_resume_is_not_activity() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/sessions/phase3-mock/session.jsonl");
        let text = std::fs::read_to_string(&fixture).unwrap();
        let mut events: Vec<pdh_kernel::Event> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let (_, before) = read_meta_from(&fixture, 0, None).unwrap();
        let before = before.unwrap();
        let active = before.active.clone().expect("a message or turn end");
        // A resume a week later: the last event moves, the activity not.
        let mut resumed = events.last().unwrap().clone();
        resumed.seq += 1;
        resumed.ts += chrono::Duration::days(7);
        resumed.topic = "session.started".into();
        events.push(resumed);
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("session.jsonl");
        let lines: Vec<String> = events
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect();
        std::fs::write(&log, format!("{}\n", lines.join("\n"))).unwrap();
        let after = read_meta(&log).unwrap();
        assert_eq!(after.active.as_deref(), Some(active.as_str()));
        assert_ne!(after.updated, before.updated);
    }

    #[test]
    fn appended_lines_are_read_incrementally_and_match_a_full_read() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/sessions/phase3-mock/session.jsonl");
        let text = std::fs::read_to_string(&fixture).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("session.jsonl");
        let half = lines.len() / 2;
        std::fs::write(&log, format!("{}\n", lines[..half].join("\n"))).unwrap();
        let first = read_meta(&log).unwrap();
        assert_eq!(first.head, Some(half as u64 - 1));
        // The rest arrives, the last line still being written.
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        write!(
            f,
            "{}\n{}",
            lines[half..lines.len() - 1].join("\n"),
            &lines[lines.len() - 1][..10]
        )
        .unwrap();
        let partial = read_meta(&log).unwrap();
        assert_eq!(
            partial.head,
            Some(lines.len() as u64 - 2),
            "a partial line waits"
        );
        writeln!(f, "{}", &lines[lines.len() - 1][10..]).unwrap();
        let whole = read_meta(&log).unwrap();
        let (_, full) = read_meta_from(&fixture, 0, None).unwrap();
        assert_eq!(summary(&whole), summary(&full.unwrap()));
        // Replaced by a shorter log: read again from the start.
        std::fs::write(&log, format!("{}\n", lines[..2].join("\n"))).unwrap();
        assert_eq!(read_meta(&log).unwrap().head, Some(1));
    }

    fn fixture_lines() -> Vec<String> {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/sessions/phase3-mock/session.jsonl");
        std::fs::read_to_string(fixture)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// A new daemon: nothing cached in memory for `log`.
    fn forget(log: &std::path::Path) {
        super::METAS
            .lock()
            .unwrap()
            .get_or_insert_with(Default::default)
            .remove(log);
    }

    fn full(log: &std::path::Path) -> super::Meta {
        read_meta_from(log, 0, None).unwrap().1.unwrap()
    }

    fn saved_read(log: &std::path::Path) -> u64 {
        let text = std::fs::read(log.with_file_name("meta.json")).unwrap();
        serde_json::from_slice::<serde_json::Value>(&text).unwrap()["read"]
            .as_u64()
            .unwrap()
    }

    #[test]
    fn meta_json_seeds_a_new_daemon_and_matches_a_full_read() {
        let lines = fixture_lines();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("session.jsonl");
        let half = lines.len() / 2;
        std::fs::write(&log, format!("{}\n", lines[..half].join("\n"))).unwrap();
        let first = read_meta(&log).unwrap();
        let len = std::fs::metadata(&log).unwrap().len();
        assert_eq!(saved_read(&log), len, "the first read saves meta.json");
        assert_eq!(first, full(&log));

        // A new daemon, and the log grew meanwhile.
        forget(&log);
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        writeln!(f, "{}", lines[half..].join("\n")).unwrap();
        let seeded = read_meta(&log).unwrap();
        assert_eq!(seeded, full(&log));
        assert_eq!(seeded.head, Some(lines.len() as u64 - 1));

        // It really came from meta.json: a title only the file has shows.
        forget(&log);
        let text = std::fs::read(log.with_file_name("meta.json")).unwrap();
        let mut saved: serde_json::Value = serde_json::from_slice(&text).unwrap();
        saved["meta"]["title"] = "from meta.json".into();
        std::fs::write(log.with_file_name("meta.json"), saved.to_string()).unwrap();
        assert_eq!(
            read_meta(&log).unwrap().title.as_deref(),
            Some("from meta.json")
        );
    }

    #[test]
    fn meta_json_is_saved_after_a_list_when_held_back() {
        let lines = fixture_lines();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("session.jsonl");
        std::fs::write(&log, format!("{}\n", lines[..2].join("\n"))).unwrap();
        read_meta(&log).unwrap();
        // Within META_SAVE_EVERY of the first save: held back.
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        writeln!(f, "{}", lines[2..].join("\n")).unwrap();
        read_meta(&log).unwrap();
        let len = std::fs::metadata(&log).unwrap().len();
        assert!(saved_read(&log) < len);
        super::save_metas();
        assert_eq!(saved_read(&log), len);
    }

    #[test]
    fn meta_json_past_the_end_of_a_truncated_log_means_a_full_read() {
        let lines = fixture_lines();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("session.jsonl");
        std::fs::write(&log, format!("{}\n", lines.join("\n"))).unwrap();
        read_meta(&log).unwrap();
        forget(&log);
        std::fs::write(&log, format!("{}\n", lines[..3].join("\n"))).unwrap();
        let meta = read_meta(&log).unwrap();
        assert_eq!(meta, full(&log));
        assert_eq!(meta.head, Some(2));
        assert_eq!(saved_read(&log), std::fs::metadata(&log).unwrap().len());
    }

    #[test]
    fn corrupt_or_old_meta_json_means_a_full_read_and_a_rewrite() {
        let lines = fixture_lines();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("session.jsonl");
        std::fs::write(&log, format!("{}\n", lines.join("\n"))).unwrap();
        let len = std::fs::metadata(&log).unwrap().len();
        let meta_json = log.with_file_name("meta.json");
        for bad in [
            "{not json".to_owned(),
            json!({ "version": 0, "read": len, "meta": serde_json::to_value(full(&log)).unwrap() })
                .to_string(),
            // Ends mid-line.
            json!({ "version": super::META_VERSION, "read": len - 3, "meta": serde_json::to_value(full(&log)).unwrap() })
                .to_string(),
        ] {
            forget(&log);
            std::fs::write(&meta_json, &bad).unwrap();
            assert_eq!(read_meta(&log).unwrap(), full(&log), "{bad}");
            assert_eq!(saved_read(&log), len, "rewritten after {bad}");
        }
    }
}

#[cfg(test)]
mod resume_tests {
    #![allow(clippy::unwrap_used)]
    use std::path::Path;
    use std::sync::Arc;

    use super::{DaemonConfig, Sessions};
    use crate::DaemonError;
    use pdh_protocol as proto;

    /// A profile of native plugins only (no built guest plugins needed).
    const SOURCE: &str = "[[plugin]]\nslot = \"loop\"\nnative = \"global-host\"\n";

    fn sessions(home: &Path) -> Arc<Sessions> {
        Sessions::shared(DaemonConfig {
            home: home.to_owned(),
            token: "t".into(),
            redaction_key: Some([9; 32]),
            safe: false,
            credentials: None,
        })
    }

    fn source(home: &Path) -> std::path::PathBuf {
        let path = home.join("source.toml");
        std::fs::write(&path, SOURCE).unwrap();
        path
    }

    /// What an old session's stored profile still names: a plugin (and its
    /// env grant) the plugins it loads now don't have.
    fn make_stale(dir: &Path, home: &Path) {
        let path = dir.join("profile.toml");
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(&format!(
            "\n[[plugin]]\nslot = \"web-fetch\"\nwasm = {:?}\nenv = [\"JINA_API_KEY\"]\n",
            home.join("gone/web-fetch").display().to_string()
        ));
        std::fs::write(&path, text).unwrap();
    }

    async fn plain(s: &Arc<Sessions>, home: &Path) -> String {
        let workspace = home.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        s.create(proto::SessionCreate {
            profile: source(home),
            workspace,
            env: Default::default(),
            title: None,
            patches: Vec::new(),
            safe: false,
            agent: None,
            codemax: None,
            code_mode: None,
        })
        .await
        .unwrap()
        .session_id
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_main_session_with_a_stale_plugin_grant_resumes_on_its_current_profile() {
        let home = tempfile::tempdir().unwrap();
        let s = sessions(home.path());
        let id = s.main(Some(source(home.path()))).await.unwrap().session_id;
        s.close(&id).await.unwrap();
        let dir = s.sessions_dir().join(&id);
        make_stale(&dir, home.path());

        let (running, resumed) = s.resume(&id, Default::default()).await.unwrap();
        assert!(resumed);
        let profile = std::fs::read_to_string(dir.join("profile.toml")).unwrap();
        assert!(!profile.contains("web-fetch"), "recomposed: {profile}");
        s.close(&running.id).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_whose_stored_profile_fails_to_load_is_recomposed_once() {
        let home = tempfile::tempdir().unwrap();
        let s = sessions(home.path());
        let id = plain(&s, home.path()).await;
        s.close(&id).await.unwrap();
        let dir = s.sessions_dir().join(&id);
        make_stale(&dir, home.path());

        let (running, resumed) = s.resume(&id, Default::default()).await.unwrap();
        assert!(resumed);
        let profile = std::fs::read_to_string(dir.join("profile.toml")).unwrap();
        assert!(!profile.contains("web-fetch"), "recomposed: {profile}");
        s.close(&running.id).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn without_settings_to_rebuild_from_the_load_error_is_returned() {
        let home = tempfile::tempdir().unwrap();
        let s = sessions(home.path());
        let id = plain(&s, home.path()).await;
        s.close(&id).await.unwrap();
        let dir = s.sessions_dir().join(&id);
        make_stale(&dir, home.path());
        std::fs::remove_file(dir.join(crate::settings::FILE)).unwrap();

        let stored = std::fs::read(dir.join("profile.toml")).unwrap();

        let error = s.resume(&id, Default::default()).await.err().unwrap();
        assert!(matches!(error, DaemonError::Load(_)), "{error}");
        assert!(s.get(&id).await.is_none());
        assert_eq!(std::fs::read(dir.join("profile.toml")).unwrap(), stored);
    }

    /// The source the session was made from now names the stale plugin too,
    /// so the rebuilt profile fails like the stored one.
    fn make_source_stale(home: &Path) {
        let path = home.join("source.toml");
        std::fs::write(
            &path,
            format!(
                "{SOURCE}\n[[plugin]]\nslot = \"web-fetch\"\nwasm = {:?}\nenv = [\"JINA_API_KEY\"]\n",
                home.join("gone/web-fetch").display().to_string()
            ),
        )
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rebuilt_profile_that_fails_too_leaves_the_stored_one() {
        let home = tempfile::tempdir().unwrap();
        let s = sessions(home.path());
        let id = plain(&s, home.path()).await;
        s.close(&id).await.unwrap();
        let dir = s.sessions_dir().join(&id);
        make_stale(&dir, home.path());
        make_source_stale(home.path());
        let stored = std::fs::read(dir.join("profile.toml")).unwrap();
        let base = std::fs::read(dir.join("profile.base.toml")).ok();

        let error = s.resume(&id, Default::default()).await.err().unwrap();
        assert!(matches!(error, DaemonError::Load(_)), "{error}");
        assert!(s.get(&id).await.is_none());
        assert_eq!(std::fs::read(dir.join("profile.toml")).unwrap(), stored);
        assert_eq!(std::fs::read(dir.join("profile.base.toml")).ok(), base);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_main_session_whose_rebuilt_profile_fails_starts_on_the_stored_one() {
        let home = tempfile::tempdir().unwrap();
        let s = sessions(home.path());
        let id = s.main(Some(source(home.path()))).await.unwrap().session_id;
        s.close(&id).await.unwrap();
        let dir = s.sessions_dir().join(&id);
        make_source_stale(home.path());
        let stored = std::fs::read(dir.join("profile.toml")).unwrap();

        let (running, resumed) = s.resume(&id, Default::default()).await.unwrap();
        assert!(resumed);
        assert_eq!(std::fs::read(dir.join("profile.toml")).unwrap(), stored);
        s.close(&running.id).await.unwrap();
    }
}

#[cfg(test)]
mod delete_tests;
