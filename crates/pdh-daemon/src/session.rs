use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use pdh_kernel::{
    BoxError, Context, Kernel, KernelBuilder, Manifest, Plugin, PluginId, PluginState, Redactor,
    ServiceName,
};
use pdh_native::{NativeHost, Natives};
use pdh_wasm_host::{HostConfig, LoadOptions, WasmHost};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::profile::{Entry, Profile, Source};
use crate::{DaemonError, printer};

const DEBOUNCE: Duration = Duration::from_millis(250);

/// How tool approvals are answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approvals {
    /// Ask on stderr, read y/N from stdin.
    Stdin,
    /// Answer every request the same way (tests, `--yes`).
    Always(bool),
    /// Leave requests pending until a protocol client answers them with
    /// [`Session::respond`] (the daemon).
    External,
}

pub struct SessionOptions {
    pub profile: PathBuf,
    pub workspace: PathBuf,
    /// The session's log file (created, or continued if `resume`).
    pub log_path: PathBuf,
    pub resume: bool,
    pub approvals: Approvals,
    /// Where to render the live transcript, if anywhere.
    pub transcript: Option<Box<dyn Write + Send>>,
    /// Key for redaction markers; `None` reads (or creates)
    /// `$PDH_HOME/redaction.key`.
    pub redaction_key: Option<[u8; 32]>,
    /// Replay mode: the tool-registry answers from these instead of running
    /// tools.
    pub replay: Option<Vec<pdh_native::RecordedCall>>,
    /// The session id written into every event; a new one if `None`.
    pub session_id: Option<pdh_log::SessionId>,
    /// Values for env names the profile grants, overriding the process
    /// environment (the daemon passes the creating client's values).
    pub env: BTreeMap<String, String>,
    /// Profile layers (`[{source, hash}]`) recorded in `session.started`.
    pub layers: Option<Value>,
}

/// How a session relates to others: the parent that started it (a
/// subagent's `{session, call_id}`, recorded in `session.started`) and where
/// its own subagents run.
#[derive(Default)]
pub struct Links {
    pub parent: Option<Value>,
    pub children: Option<Arc<dyn crate::subagent::Children>>,
    /// The daemon, for `self.upgrade` (none in-process).
    pub upgrader: Option<Arc<dyn crate::selfhost::Upgrader>>,
    /// The daemon, for the main session's `sessions.*` (none in-process).
    pub orchestrator: Option<Arc<dyn crate::orchestrator::Orchestrator>>,
    /// The daemon's Settings, for the global host's sections.
    pub settings: Option<Arc<dyn crate::settings_views::sections::SettingsHost>>,
    /// The keychain: granted env names not set by the client are looked up
    /// here before the process env. `None` (tests, `Session::start`) skips it.
    pub credentials: Option<pdh_credentials::Credentials>,
}

/// A running agent session: a kernel with the profile's plugins mounted, a
/// driver plugin that calls the loop, and a watcher on the profile file.
pub struct Session {
    inner: Arc<Inner>,
    printer: Mutex<Option<(oneshot::Sender<()>, JoinHandle<()>)>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    pending: Pending,
    _watcher: RecommendedWatcher,
}

pub(crate) struct Inner {
    kernel: Kernel,
    host: WasmHost,
    /// What native plugins get from this session, and the factories that
    /// build them (crate::natives).
    native: NativeHost,
    natives: Natives,
    profile_path: PathBuf,
    log_path: PathBuf,
    /// Slot → (entry it was mounted from, plugin id).
    slots: AsyncMutex<BTreeMap<String, (Entry, PluginId)>>,
    driver: Arc<Mutex<Option<Context>>>,
    redactor: Arc<Redactor>,
    env: BTreeMap<String, String>,
    /// Artifact hash (hex) of each loaded plugin, by plugin id.
    hashes: Mutex<BTreeMap<String, String>>,
    /// The session's sandboxes, if the profile has a sandbox slot.
    sandboxes: Option<Arc<pdh_sandbox::Sandboxes>>,
    /// Whether sandboxed process plugins that ask for network get it.
    plugin_network: bool,
    /// This session's id (also the kernel's).
    session_id: String,
    /// A handle to itself, for plugins that need the session (Creator).
    me: Arc<std::sync::OnceLock<std::sync::Weak<Inner>>>,
    /// The log as WASM plugins read it (`read-log`), made on first use.
    log_tail: std::sync::OnceLock<Arc<crate::log_tail::LogTail>>,
    credentials: Option<pdh_credentials::Credentials>,
}

fn hex_encode(bytes: [u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Built-in patterns, the profile's extra ones, keyed by the install key.
fn redactor(profile: &Profile, key: Option<[u8; 32]>) -> Result<Redactor, DaemonError> {
    let key = match key {
        Some(key) => key,
        None => {
            let path = crate::pdh_home().join("redaction.key");
            pdh_log::load_or_create_key(&path).map_err(|e| {
                DaemonError::Profile(format!("redaction key {}: {e}", path.display()))
            })?
        }
    };
    let mut redactor = Redactor::new(key);
    for p in &profile.redaction.patterns {
        redactor = redactor
            .with_pattern(&p.kind, &p.regex, p.group)
            .map_err(|e| DaemonError::Profile(format!("redaction pattern {}: {e}", p.kind)))?;
    }
    Ok(redactor)
}

/// The profile's sandbox slot, if any (the first native slot
/// [`pdh_sandbox::for_slot`] knows as a backend), as this session's
/// [`pdh_sandbox::Sandboxes`], and whether sandboxed process plugins may
/// have network.
///
/// Containers are labelled with the owning home only when the session is
/// logged under one (`<home>/sessions/<id>/session.jsonl`), so the
/// leftover sweep of that home finds the log; eval, replay and test
/// sessions logged elsewhere get no owner and are never swept.
fn sandboxes(
    profile: &Profile,
    session: &str,
    workspace: &Path,
    log_path: &Path,
    kernel: &Kernel,
) -> (Option<Arc<pdh_sandbox::Sandboxes>>, bool) {
    let owner = crate::server::leftovers::owner_tag(log_path, session);
    let events = kernel.clone();
    let events: pdh_sandbox::EventSink = Arc::new(move |topic, payload| {
        if let Err(error) = events.emit(topic, payload) {
            tracing::warn!(%error, "could not record a sandbox event");
        }
    });
    profile
        .plugins
        .iter()
        .find_map(|e| {
            pdh_sandbox::for_slot(
                e.native.as_deref()?,
                &e.config,
                session,
                workspace,
                Arc::clone(&events),
                owner.clone(),
            )
        })
        .map_or((None, false), |(s, net)| (Some(Arc::new(s)), net))
}

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

/// How many of a profile's plugins [`Session::start_with`] loads at once.
const LOAD_AT_ONCE: usize = 8;

impl Session {
    pub async fn start(options: SessionOptions) -> Result<Self, DaemonError> {
        Self::start_with(options, Links::default()).await
    }

    /// [`Session::start`] with links to a parent session and children.
    pub async fn start_with(options: SessionOptions, links: Links) -> Result<Self, DaemonError> {
        crate::init_tls();
        let profile = Profile::read(&options.profile)?;
        let redactor = Arc::new(redactor(&profile, options.redaction_key)?);
        let session_key = options
            .session_id
            .map(|s| s.0.to_string())
            .unwrap_or_else(|| pdh_log::SessionId::new().0.to_string());
        let mut builder = KernelBuilder::new(&options.log_path)
            .resume(options.resume)
            .redactor(Arc::clone(&redactor));
        match options.session_id {
            Some(id) => builder = builder.session(id),
            None => {
                if let Ok(uuid) = session_key.parse() {
                    builder = builder.session(pdh_log::SessionId(uuid));
                }
            }
        }
        for collection in pdh_native::collections() {
            builder = builder.collection(collection);
        }
        let clock = std::time::Instant::now();
        let kernel = builder.start()?;
        tracing::debug!(
            ms = clock.elapsed().as_millis() as u64,
            resume = options.resume,
            "session: log opened"
        );
        let (sandboxes, plugin_network) = sandboxes(
            &profile,
            &session_key,
            &options.workspace,
            &options.log_path,
            &kernel,
        );

        let printer = match options.transcript {
            Some(out) => {
                let events = kernel.subscribe("*", 1 << 16)?;
                let (stop_tx, stop_rx) = oneshot::channel();
                Some((stop_tx, tokio::spawn(printer::print(events, out, stop_rx))))
            }
            None => None,
        };
        let pending: Pending = Arc::default();
        let tracker = tokio::spawn(track_approvals(kernel.clone(), Arc::clone(&pending))?);
        let mut tasks = vec![tracker];
        if options.approvals != Approvals::External {
            tasks.push(tokio::spawn(answer_approvals(
                kernel.clone(),
                options.approvals,
            )?));
        }

        let mut host_config = HostConfig::new(&options.workspace);
        // Compiled plugins persist across daemon restarts (the engine is
        // process-wide, so the first session's home wins).
        host_config.cache_dir = Some(crate::pdh_home().join("cache/wasmtime"));
        // Measurement knob (see examples/log_overhead.rs); 0 disables batching.
        if let Some(ms) = std::env::var("PDH_CHUNK_BATCH_MS")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            host_config.chunk_batch = std::time::Duration::from_millis(ms);
        }
        let host = WasmHost::new(host_config)?;
        let me: Arc<std::sync::OnceLock<std::sync::Weak<Inner>>> = Arc::default();
        let mut native = NativeHost::new(
            kernel.clone(),
            options.log_path.clone(),
            options.workspace.clone(),
            session_key.clone(),
            crate::pdh_home(),
        )
        .with(Arc::new(crate::natives::SessionParts {
            profile_path: options.profile.clone(),
            env: options.env.clone(),
            approvals: options.approvals,
            children: links.children,
            upgrader: links.upgrader,
            orchestrator: links.orchestrator,
            settings: links.settings,
            credentials: links.credentials.clone(),
            redactor: Arc::clone(&redactor),
            session: Arc::clone(&me),
        }));
        if let Some(recorded) = options.replay {
            native = native.with(Arc::new(pdh_native::Replay(recorded)));
        }
        if let Some(sandboxes) = &sandboxes {
            native = native.with(Arc::clone(sandboxes));
        }
        let inner = Arc::new(Inner {
            kernel: kernel.clone(),
            host,
            native,
            natives: crate::natives::natives(),
            profile_path: options.profile.clone(),
            log_path: options.log_path.clone(),
            slots: AsyncMutex::new(BTreeMap::new()),
            driver: Arc::default(),
            redactor,
            env: options.env,
            hashes: Mutex::default(),
            sandboxes,
            plugin_network,
            session_id: session_key.clone(),
            me,
            log_tail: std::sync::OnceLock::new(),
            credentials: links.credentials,
        });
        let _ = inner.me.set(Arc::downgrade(&inner));

        let mut started = Vec::new();
        {
            let mut slots = inner.slots.lock().await;
            // Loading (compiling, instantiating, starting processes) runs up
            // to 8 at a time; `buffered` hands them back in profile order, so
            // mounts, `started` and the first error stay in that order.
            use futures_util::StreamExt;
            let clock = std::time::Instant::now();
            // Owned entries and inner: futures borrowing them aren't Send
            // for every lifetime (the daemon spawns this).
            let mut loads = futures_util::stream::iter(profile.plugins.clone())
                .map(|entry| {
                    let inner = Arc::clone(&inner);
                    async move {
                        let clock = std::time::Instant::now();
                        let plugin = inner.load(&entry).await;
                        tracing::debug!(slot = %entry.slot, ms = clock.elapsed().as_millis() as u64, "session: plugin loaded");
                        plugin
                    }
                })
                .buffered(LOAD_AT_ONCE);
            for entry in &profile.plugins {
                let Some(plugin) = loads.next().await else {
                    break;
                };
                let plugin = plugin?;
                let clock = std::time::Instant::now();
                let manifest = plugin.manifest().clone();
                started.push(json!({
                    "slot": entry.slot,
                    "source": entry.source(inner.base())?.describe(),
                    "config": entry.config,
                    "env": entry.env,
                    "plugin": manifest.id,
                    "version": manifest.version,
                    "artifact_hash": manifest.artifact_hash.map(hex_encode),
                }));
                kernel.mount(plugin).await?;
                tracing::debug!(slot = %entry.slot, ms = clock.elapsed().as_millis() as u64, "session: plugin mounted");
                slots.insert(entry.slot.clone(), (entry.clone(), manifest.id));
            }
            tracing::debug!(
                plugins = profile.plugins.len(),
                ms = clock.elapsed().as_millis() as u64,
                "session: plugins loaded and mounted"
            );
        }
        kernel.emit(
            "session.started",
            json!({
                "profile": options.profile,
                "workspace": options.workspace,
                "resumed": options.resume,
                "slots": started,
                "layers": options.layers,
                "parent": links.parent,
                "agent": crate::agent::active(&profile),
            }),
        )?;
        kernel.mount(driver(Arc::clone(&inner.driver))).await?;
        let clock = std::time::Instant::now();
        kernel.settle().await?;
        tracing::debug!(ms = clock.elapsed().as_millis() as u64, "session: settled");
        let clock = std::time::Instant::now();
        inner.ensure_ready().await?;
        tracing::debug!(ms = clock.elapsed().as_millis() as u64, "session: ready");

        let (watcher, changes) = watch(&options.profile)?;
        let reloads = tokio::spawn(reload_on_change(Arc::clone(&inner), changes));
        tasks.push(reloads);
        Ok(Self {
            inner,
            printer: Mutex::new(printer),
            tasks: Mutex::new(tasks),
            pending,
            _watcher: watcher,
        })
    }

    pub fn kernel(&self) -> &Kernel {
        &self.inner.kernel
    }

    pub fn log_path(&self) -> &Path {
        &self.inner.log_path
    }

    /// Runs one turn of the agent loop with `text` as the user's input.
    pub async fn run_turn(&self, text: &str) -> Result<Value, DaemonError> {
        let result = self.run_turn_input(json!({ "text": text })).await?;
        if result["status"] == "incomplete" {
            return Err(DaemonError::Incomplete(
                result["message"]
                    .as_str()
                    .unwrap_or("turn stopped without a final answer")
                    .to_owned(),
            ));
        }
        Ok(result)
    }

    /// Runs one turn with structured input: `{text, images?}` where each
    /// image is `{media_type, data}` (base64).
    pub async fn run_turn_input(&self, input: Value) -> Result<Value, DaemonError> {
        self.inner.kernel.settle().await?;
        self.inner.ensure_ready().await?;
        let ctx = self
            .inner
            .driver
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or(DaemonError::NotReady("driver not mounted".into()))?;
        let agent = ctx
            .inject(&svc("agent-loop@1"))?
            .ok_or(DaemonError::NotReady("no agent-loop@1 provider".into()))?;
        Ok(agent
            .call("run_turn", json!({ "session_id": "main", "input": input }))
            .await?)
    }

    /// Runs a UI plugin's command (a button in its view).
    pub async fn ui_command(
        &self,
        plugin: &str,
        command: &str,
        args: Value,
    ) -> Result<Value, DaemonError> {
        let ctx = self
            .inner
            .driver
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or(DaemonError::NotReady("driver not mounted".into()))?;
        for ui in ctx.inject_all(&svc("ui@1"))? {
            let out = ui
                .call(
                    "command",
                    json!({ "plugin": plugin, "name": command, "args": args }),
                )
                .await?;
            if !out.is_null() {
                return Ok(out["result"].clone());
            }
        }
        Err(DaemonError::NotReady(format!("no UI plugin {plugin}")))
    }

    fn driver(&self) -> Result<pdh_kernel::Context, DaemonError> {
        self.inner
            .driver
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or(DaemonError::NotReady("driver not mounted".into()))
    }

    /// Sets a UI plugin view's client state; the plugin re-renders.
    pub async fn ui_state(
        &self,
        plugin: &str,
        view: &str,
        state: Value,
    ) -> Result<Value, DaemonError> {
        for ui in self.driver()?.inject_all(&svc("ui@1"))? {
            let out = ui
                .call(
                    "state",
                    json!({ "plugin": plugin, "view": view, "state": state }),
                )
                .await?;
            if !out.is_null() {
                return Ok(Value::Bool(true));
            }
        }
        Err(DaemonError::NotReady(format!("no UI plugin {plugin}")))
    }

    /// `ui.resync` (ADR 0042): the plugin sends its view whole again.
    pub async fn ui_resync(&self, plugin: &str, view: &str) -> Result<Value, DaemonError> {
        for ui in self.driver()?.inject_all(&svc("ui@1"))? {
            // Native views (always whole) answer an unknown method: skip.
            if let Ok(out) = ui
                .call("resync", json!({ "plugin": plugin, "view": view }))
                .await
                && !out.is_null()
            {
                return Ok(Value::Bool(true));
            }
        }
        Err(DaemonError::NotReady(format!("no UI plugin {plugin}")))
    }

    /// Every composer command the session's `command@1` plugins offer
    /// (docs/adr/0014), each tagged with its plugin.
    pub async fn commands(&self) -> Result<Vec<Value>, DaemonError> {
        let mut out = Vec::new();
        for provider in self.driver()?.inject_all(&svc("command@1"))? {
            match provider.call("available", json!({})).await {
                Ok(Value::Array(list)) => out.extend(list),
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "command@1 available"),
            }
        }
        Ok(out)
    }

    /// Runs `/name args` (or an alias) in the plugin that offers it, with
    /// `context` from the client plus the session's workspace.
    pub async fn run_command(
        &self,
        name: &str,
        args: &str,
        mut context: Value,
    ) -> Result<Value, DaemonError> {
        let name = name.trim_start_matches('/');
        let commands = self.commands().await?;
        let offered = commands.iter().find(|c| {
            c["name"] == name
                || c["aliases"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|x| x == name))
        });
        let Some(command) = offered else {
            return Err(DaemonError::NotReady(format!("no command /{name}")));
        };
        let plugin = command["plugin"].clone();
        let canonical = command["name"].as_str().unwrap_or(name).to_owned();
        if let Some(ctx) = context.as_object_mut() {
            ctx.insert(
                "workspace".into(),
                json!(self.workspace().map(|w| w.display().to_string())),
            );
        }
        for provider in self.driver()?.inject_all(&svc("command@1"))? {
            let out = provider
                .call(
                    "run",
                    json!({ "plugin": plugin, "name": canonical, "args": args, "context": context }),
                )
                .await?;
            if !out.is_null() {
                return Ok(out["result"].clone());
            }
        }
        Err(DaemonError::NotReady(format!("no command /{name}")))
    }

    /// Completions for a composer trigger (`@` and a query) from every
    /// `command@1` plugin.
    pub async fn complete(&self, prefix: &str, query: &str) -> Result<Vec<Value>, DaemonError> {
        let mut out = Vec::new();
        for provider in self.driver()?.inject_all(&svc("command@1"))? {
            match provider
                .call("complete", json!({ "prefix": prefix, "query": query }))
                .await
            {
                Ok(Value::Array(list)) => out.extend(list),
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "command@1 complete"),
            }
        }
        Ok(out)
    }

    /// Approval requests no one has answered yet, oldest first.
    pub fn pending_approvals(&self) -> Vec<pdh_kernel::Event> {
        let mut pending: Vec<_> = self
            .pending
            .map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        pending.sort_by_key(|e| e.seq);
        pending
    }

    /// Answers a pending approval (recorded as `tool.call.approval.resolved`,
    /// caused by the request). A request a client already saw may not be
    /// recorded yet (another subscriber records it): this waits up to
    /// [`APPROVAL_CATCH_UP`] for it, then fails if `call_id` is not waiting.
    pub async fn respond(&self, call_id: &str, approved: bool) -> Result<u64, DaemonError> {
        let answer = json!({ "call_id": call_id, "approved": approved });
        self.resolve_waiting(call_id, answer).await
    }

    /// Denies a pending approval and stops: `{approved: false, stop: true}`.
    /// A call made by a `code.run` script ends the script (ADR 0030); any
    /// other call is denied as by [`Session::respond`].
    pub async fn respond_and_stop(&self, call_id: &str) -> Result<u64, DaemonError> {
        let answer = json!({ "call_id": call_id, "approved": false, "stop": true });
        self.resolve_waiting(call_id, answer).await
    }

    /// Refuses a pending approval nobody needs any more (a paused turn's
    /// "Continue?" once a new turn starts): `{approved: false, superseded}`.
    pub fn dismiss(&self, call_id: &str, reason: &str) -> Result<u64, DaemonError> {
        let answer =
            json!({ "call_id": call_id, "approved": false, "reason": reason, "superseded": true });
        self.resolve(call_id, answer)
    }

    /// Puts a logged request back among the pending ones (a resumed
    /// session's open question: the bus never saw it in this process).
    pub fn restore_pending(&self, request: pdh_kernel::Event) {
        if let Some(call_id) = request.payload["call_id"].as_str().map(str::to_owned) {
            self.pending.insert(call_id, request);
        }
    }

    fn resolve(&self, call_id: &str, answer: Value) -> Result<u64, DaemonError> {
        let request = self
            .pending
            .take(call_id)
            .ok_or_else(|| DaemonError::NotReady(format!("no approval pending for {call_id}")))?;
        self.emit_resolved(answer, &request)
    }

    async fn resolve_waiting(&self, call_id: &str, answer: Value) -> Result<u64, DaemonError> {
        let request = self
            .pending
            .take_waiting(call_id, APPROVAL_CATCH_UP)
            .await
            .ok_or_else(|| DaemonError::NotReady(format!("no approval pending for {call_id}")))?;
        self.emit_resolved(answer, &request)
    }

    fn emit_resolved(
        &self,
        answer: Value,
        request: &pdh_kernel::Event,
    ) -> Result<u64, DaemonError> {
        Ok(self
            .inner
            .kernel
            .emit_caused("tool.call.approval.resolved", answer, request.seq)?)
    }

    /// Artifact hash (hex) of each plugin loaded from an artifact, by id.
    pub fn artifact_hashes(&self) -> BTreeMap<String, String> {
        self.inner
            .hashes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The profile file this session runs from (and watches).
    pub fn workspace(&self) -> Option<&Path> {
        Some(self.inner.native.workspace.as_path())
    }

    pub fn profile_path(&self) -> &Path {
        &self.inner.profile_path
    }

    /// The env the client gave this session (kept only in memory; handed to
    /// a successor daemon over a pipe on upgrade).
    pub fn client_env(&self) -> BTreeMap<String, String> {
        self.inner.env.clone()
    }

    /// Each slot's profile entry and the id of the plugin filling it.
    pub async fn slots(&self) -> Vec<(Entry, PluginId)> {
        self.inner.slots.lock().await.values().cloned().collect()
    }

    /// Puts `entry` in its slot: writes it to the profile file, then mounts
    /// it, replacing whatever filled the slot (even an identical entry, which
    /// reloads the plugin from its source). Returns the new plugin's id.
    pub async fn set_slot(&self, entry: Entry) -> Result<PluginId, DaemonError> {
        self.inner.set_slot(entry).await
    }

    /// Removes a slot from the profile file and unmounts its plugin.
    pub async fn remove_slot(&self, slot: &str) -> Result<(), DaemonError> {
        self.inner.remove_slot(slot).await
    }

    /// Switches to `agent` between turns: the agent layer is applied to the
    /// session's base profile (`profile.base.toml` next to the effective
    /// one, saved on the first switch), the effective profile rewritten and
    /// changed slots reloaded. Logs `agent.switched {from, to}`.
    pub async fn switch_agent(&self, agent: &crate::agent::Agent) -> Result<Value, DaemonError> {
        let path = self.inner.profile_path.clone();
        let base = path.with_file_name("profile.base.toml");
        if !base.exists() {
            std::fs::copy(&path, &base)
                .map_err(|e| DaemonError::Profile(format!("saving the base profile: {e}")))?;
        }
        let from = crate::agent::active(&Profile::read(&path)?);
        let mut profile = Profile::read(&base)?;
        // The user's Settings budgets win per field over the agent's.
        let budgets = if crate::profile::safe_mode() {
            serde_json::json!({})
        } else {
            crate::user_settings::UserSettings::load_or_default(&self.inner.native.home)
                .map(|s| s.budgets())
                .unwrap_or_else(|| serde_json::json!({}))
        };
        crate::agent::apply_with_settings(&mut profile, agent, &budgets)?;
        let text = toml::to_string(&profile).map_err(|e| DaemonError::Profile(e.to_string()))?;
        std::fs::write(&path, text)
            .map_err(|e| DaemonError::Profile(format!("writing {}: {e}", path.display())))?;
        self.reload_profile().await?;
        let payload = json!({ "from": from, "to": agent.name, "models": agent.models });
        self.inner.kernel.emit("agent.switched", payload.clone())?;
        Ok(payload)
    }

    /// Puts `provider/model` first for the rest of the session (`/model`);
    /// the router reads it from the `model.selected` event.
    pub fn select_model(&self, provider: &str, model: Option<&str>) -> Result<u64, DaemonError> {
        Ok(self.inner.kernel.emit(
            "model.selected",
            json!({ "provider": provider, "model": model }),
        )?)
    }

    /// Starts this session on the model `parent_log`'s session picked
    /// (`/model`, the picker), if it picked one: a child inherits it.
    pub fn inherit_model(&self, parent_log: &std::path::Path) -> Result<(), DaemonError> {
        if let Some((provider, model)) = selected_model(parent_log) {
            self.select_model(&provider, model.as_deref())?;
        }
        Ok(())
    }

    /// Drops a model picked with [`Self::select_model`]: the router goes
    /// back to the profile's (or the mode's) models.
    pub fn clear_model(&self) -> Result<u64, DaemonError> {
        Ok(self.inner.kernel.emit(
            "model.selected",
            json!({ "provider": null, "model": null, "cleared": true }),
        )?)
    }

    /// Calls a service the session provides (the catalog, the router).
    pub async fn call_service(
        &self,
        service: &str,
        method: &str,
        args: Value,
    ) -> Result<Value, DaemonError> {
        let ctx = self
            .inner
            .driver
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or(DaemonError::NotReady("driver not mounted".into()))?;
        let target = ctx
            .inject(&svc(service))?
            .ok_or_else(|| DaemonError::NotReady(format!("no {service} provider")))?;
        Ok(target.call(method, args).await?)
    }

    /// Re-reads the profile and swaps changed slots in place. Also runs
    /// automatically when the profile file changes.
    pub async fn reload_profile(&self) -> Result<(), DaemonError> {
        self.inner.reload_profile().await
    }

    /// Disposes every plugin, flushes the log and finishes the transcript.
    pub async fn shutdown(self) -> Result<(), DaemonError> {
        self.close().await
    }

    /// [`Session::shutdown`] through a shared reference (the daemon holds
    /// sessions in `Arc`s). Calls after the first do nothing harmful.
    pub async fn close(&self) -> Result<(), DaemonError> {
        for task in self
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
        {
            task.abort();
        }
        if let Some(sandboxes) = &self.inner.sandboxes {
            sandboxes.destroy_all().await;
        }
        let result = self.inner.kernel.shutdown().await;
        let printer = self
            .printer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((stop, task)) = printer {
            let _ = stop.send(());
            let _ = task.await;
        }
        Ok(result?)
    }
}

impl Inner {
    /// The session's events so far, flushed and hydrated (UI plugins replay
    /// them when they mount).
    fn history(&self) -> pdh_wasm_host::History {
        let kernel = self.kernel.clone();
        let log = self.log_path.clone();
        pdh_wasm_host::History(Arc::new(move |keep| {
            let _ = kernel.flush_log();
            crate::server::sessions::scan_events(&log, 0, keep)
                .map(|scan| pdh_wasm_host::HistoryRead {
                    events: scan.events,
                    last: scan.last,
                })
                .unwrap_or_default()
        }))
    }

    /// The log for plugins with the `log` capability.
    fn session_log(&self) -> Option<pdh_wasm_host::SessionLog> {
        if let Some(tail) = self.log_tail.get() {
            return Some(pdh_wasm_host::SessionLog(tail.clone()));
        }
        match crate::log_tail::LogTail::new(self.kernel.clone(), self.log_path.clone()) {
            Ok(tail) => {
                let tail = self.log_tail.get_or_init(|| Arc::new(tail));
                Some(pdh_wasm_host::SessionLog(tail.clone()))
            }
            Err(error) => {
                tracing::warn!(%error, "no session log for plugins");
                None
            }
        }
    }

    /// The slot's `data` folder, or `$PDH_HOME/data/<plugin id>` when the
    /// plugin's manifest allows `data:rw`.
    fn data_dir(
        &self,
        entry: &Entry,
        manifest: Option<&pdh_wasm_host::PluginManifest>,
    ) -> Option<PathBuf> {
        if entry.data.is_some() {
            return entry.data.clone();
        }
        let file = manifest?;
        file.capabilities
            .fs
            .iter()
            .any(|f| f == "data:rw")
            .then(|| crate::pdh_home().join("data").join(&file.plugin.id))
    }

    /// A granted env name's value: the client's env, then the keychain,
    /// then this process's env.
    fn env_value(&self, name: &str) -> Option<String> {
        self.env
            .get(name)
            .cloned()
            .or_else(|| {
                let c = self.credentials.as_ref()?;
                match c.get(name) {
                    Ok(v) => v,
                    Err(error) => {
                        tracing::warn!(%name, %error, "keychain lookup failed");
                        None
                    }
                }
            })
            .or_else(|| std::env::var(name).ok())
    }

    /// Values for an entry's granted names (WASM plugins read these).
    fn granted(&self, names: &[String]) -> BTreeMap<String, String> {
        names
            .iter()
            .filter_map(|n| self.env_value(n).map(|v| (n.clone(), v)))
            .collect()
    }

    fn base(&self) -> &Path {
        self.profile_path.parent().unwrap_or(Path::new("."))
    }

    async fn load(&self, entry: &Entry) -> Result<Arc<dyn Plugin>, DaemonError> {
        let plugin = self.load_source(entry).await?;
        let manifest = plugin.manifest();
        if let Some(hash) = manifest.artifact_hash {
            self.hashes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(manifest.id.as_str().to_owned(), hex_encode(hash));
        }
        Ok(plugin)
    }

    async fn load_source(&self, entry: &Entry) -> Result<Arc<dyn Plugin>, DaemonError> {
        // Granted secrets are redacted from the log wherever they show up.
        for name in &entry.env {
            if let Some(value) = self.env_value(name) {
                self.redactor.add_known(value);
            }
        }
        match entry.source(self.base())? {
            Source::Wasm(dir) => {
                let host = self.host.clone();
                let manifest = pdh_wasm_host::PluginManifest::read(&dir).ok();
                // The skills plugin also reads the Agent Skills standard
                // folders (crate::skills), told where each mount lives.
                let (config, dirs) = if manifest
                    .as_ref()
                    .is_some_and(|m| m.plugin.id == "pdh.skills")
                {
                    let home = std::env::var_os("HOME").map(PathBuf::from);
                    let dirs = crate::skills::dirs(
                        &entry.dirs,
                        &entry.config,
                        home.as_deref(),
                        &self.native.workspace,
                    );
                    // The slot's `allow` (Settings → Skills puts it there
                    // when the daemon composes the profile, ADR 0035).
                    let config = crate::skills::config_with(
                        &entry.config,
                        &dirs,
                        &[],
                        home.as_deref(),
                        Some(&self.native.workspace),
                    );
                    (config, dirs)
                } else {
                    (entry.config.clone(), entry.dirs.clone())
                };
                let data = self.data_dir(entry, manifest.as_ref());
                // The plan plugin opens its files in the person's editor, so
                // it needs to know where its folder is on the host.
                let config = match (&manifest, &data) {
                    (Some(m), Some(d)) if m.plugin.id == "pdh.plan" => {
                        let mut c = if config.is_object() {
                            config
                        } else {
                            json!({})
                        };
                        c["data_path"] = json!(d.display().to_string());
                        c
                    }
                    _ => config,
                };
                let options = LoadOptions {
                    config,
                    env: entry.env.clone(),
                    env_values: self.granted(&entry.env),
                    provide_as: entry
                        .provide_as
                        .as_deref()
                        .map(pdh_kernel::ServiceName::new)
                        .transpose()
                        .map_err(|e| {
                            DaemonError::Profile(format!("slot {}: as: {e}", entry.slot))
                        })?,
                    label: entry.provide_as.as_ref().map(|_| entry.slot.clone()),
                    history: Some(self.history()),
                    dirs,
                    data,
                    private_net: entry.private_net,
                    resolver: None,
                    // Only plugins that may read it get one: the tail is
                    // drained by reads.
                    log: manifest
                        .as_ref()
                        .filter(|m| m.capabilities.log)
                        .and_then(|_| self.session_log()),
                    session: Some(self.session_id.clone()),
                };
                let loaded = tokio::task::spawn_blocking(move || host.load(&dir, options))
                    .await
                    .map_err(|e| DaemonError::Profile(format!("load task failed: {e}")))??;
                Ok(loaded.into_plugin())
            }
            Source::Native(name) => self
                .natives
                .build(&self.native, &name, &entry.config)
                .ok_or_else(|| {
                    DaemonError::Profile(format!(
                        "unknown native plugin {name:?} (known: {})",
                        self.natives.names().join(", ")
                    ))
                })?
                .map_err(|e| DaemonError::Profile(format!("native plugin {name:?}: {e}"))),
            Source::Process(dir) => {
                let granted = self.granted(&entry.env);
                crate::process::load(
                    &dir,
                    entry,
                    &self.native,
                    self.sandboxes.as_ref(),
                    self.plugin_network,
                    granted,
                )
                .await
            }
        }
    }

    /// Fails with a readable list of what is still waiting, if the driver
    /// (and so the loop and everything it needs) is not mounted.
    async fn ensure_ready(&self) -> Result<(), DaemonError> {
        let snapshot = self.kernel.snapshot().await?;
        if snapshot.state("pdh.driver") == Some(PluginState::Active) {
            return Ok(());
        }
        let waiting: Vec<String> = snapshot
            .plugins
            .iter()
            .filter(|p| p.state != PluginState::Active)
            .map(|p| {
                let missing: Vec<&str> = p
                    .require
                    .iter()
                    .filter(|s| !snapshot.providers.contains_key(*s))
                    .map(ServiceName::as_str)
                    .collect();
                format!("{} ({:?}; missing {})", p.id, p.state, missing.join(", "))
            })
            .collect();
        Err(DaemonError::NotReady(waiting.join("; ")))
    }

    async fn set_slot(&self, entry: Entry) -> Result<PluginId, DaemonError> {
        let mut profile = Profile::read(&self.profile_path)?;
        match profile.plugins.iter_mut().find(|e| e.slot == entry.slot) {
            Some(existing) => *existing = entry.clone(),
            None => profile.plugins.push(entry.clone()),
        }
        self.write_profile(&profile)?;
        self.put(&entry).await
    }

    async fn remove_slot(&self, slot: &str) -> Result<(), DaemonError> {
        let mut profile = Profile::read(&self.profile_path)?;
        let before = profile.plugins.len();
        profile.plugins.retain(|e| e.slot != slot);
        if profile.plugins.len() == before {
            return Err(DaemonError::Profile(format!("no slot {slot:?}")));
        }
        self.write_profile(&profile)?;
        let removed = self.slots.lock().await.remove(slot);
        if let Some((_, id)) = removed {
            self.kernel.unmount(&id).await?;
            self.kernel
                .emit("plugin.slot.removed", json!({ "slot": slot, "plugin": id }))?;
        }
        Ok(())
    }

    fn write_profile(&self, profile: &Profile) -> Result<(), DaemonError> {
        let text = toml::to_string(profile).map_err(|e| DaemonError::Profile(e.to_string()))?;
        std::fs::write(&self.profile_path, text).map_err(|e| {
            DaemonError::Profile(format!("writing {}: {e}", self.profile_path.display()))
        })
    }

    /// Mounts `entry` into its slot, replacing the current plugin if any.
    async fn put(&self, entry: &Entry) -> Result<PluginId, DaemonError> {
        let mut slots = self.slots.lock().await;
        let plugin = self.load(entry).await?;
        let new_id = plugin.manifest().id.clone();
        match slots.get(&entry.slot) {
            Some((_, old_id)) => {
                let old_id = old_id.clone();
                let state = self.kernel.replace(&old_id, plugin).await?;
                self.kernel.emit(
                    "plugin.reloaded",
                    json!({ "slot": entry.slot, "previous": old_id, "plugin": new_id, "state": state }),
                )?;
            }
            None => {
                self.kernel.mount(plugin).await?;
            }
        }
        slots.insert(entry.slot.clone(), (entry.clone(), new_id.clone()));
        Ok(new_id)
    }

    async fn reload_profile(&self) -> Result<(), DaemonError> {
        let profile = Profile::read(&self.profile_path)?;
        let mut slots = self.slots.lock().await;
        for entry in &profile.plugins {
            match slots.get(&entry.slot) {
                Some((current, _)) if current == entry => {}
                Some((_, old_id)) => {
                    let old_id = old_id.clone();
                    let plugin = self.load(entry).await?;
                    let new_id = plugin.manifest().id.clone();
                    let state = self.kernel.replace(&old_id, plugin).await?;
                    self.kernel.emit(
                        "plugin.reloaded",
                        json!({ "slot": entry.slot, "previous": old_id, "plugin": new_id, "state": state }),
                    )?;
                    slots.insert(entry.slot.clone(), (entry.clone(), new_id));
                }
                None => {
                    let plugin = self.load(entry).await?;
                    let id = plugin.manifest().id.clone();
                    self.kernel.mount(plugin).await?;
                    slots.insert(entry.slot.clone(), (entry.clone(), id));
                }
            }
        }
        let removed: Vec<String> = slots
            .keys()
            .filter(|s| profile.entry(s).is_none())
            .cloned()
            .collect();
        for slot in removed {
            if let Some((_, id)) = slots.remove(&slot) {
                self.kernel.unmount(&id).await?;
            }
        }
        Ok(())
    }
}

/// The session's own plugin: needs `agent-loop@1` and hands its context to
/// [`Session::run_turn`]. Remounted (with a fresh context) whenever the loop
/// or anything below it is swapped.
fn driver(slot: Arc<Mutex<Option<Context>>>) -> Arc<dyn Plugin> {
    struct Driver(Manifest, Arc<Mutex<Option<Context>>>);
    impl Plugin for Driver {
        fn manifest(&self) -> &Manifest {
            &self.0
        }
        fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
            *self.1.lock().unwrap_or_else(PoisonError::into_inner) = Some(ctx.clone());
            Ok(())
        }
    }
    let manifest = Manifest::new("pdh.driver", env!("CARGO_PKG_VERSION"))
        .requires(svc("agent-loop@1"))
        .optionally(svc("ui@1"))
        .optionally(svc("command@1"))
        .optionally(svc("model-catalog@1"))
        .optionally(svc("model@1"))
        // The daemon answers `terminal.*` over the protocol by calling the
        // session's `terminal@1` through this context, so the driver has to
        // name it. Optional, not required: a session whose profile has no
        // `terminal` slot must still mount its driver, and then answer "no
        // terminal@1 provider" rather than refusing to start.
        .optionally(svc("terminal@1"));
    Arc::new(Driver(manifest, slot))
}

/// How long an answer waits for its request to be recorded: the tracker
/// and a client's connection subscribe to the bus separately, so a quick
/// client can answer before the tracker has taken the request in.
const APPROVAL_CATCH_UP: std::time::Duration = std::time::Duration::from_secs(2);

/// Approval requests waiting for an answer, by call id.
#[derive(Default)]
struct PendingApprovals {
    map: Mutex<BTreeMap<String, pdh_kernel::Event>>,
    /// Woken each time a request is recorded.
    added: tokio::sync::Notify,
}

type Pending = Arc<PendingApprovals>;

impl PendingApprovals {
    fn insert(&self, call_id: String, request: pdh_kernel::Event) {
        self.map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(call_id, request);
        self.added.notify_waiters();
    }

    fn take(&self, call_id: &str) -> Option<pdh_kernel::Event> {
        self.map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(call_id)
    }

    /// Takes `call_id`'s request, waiting up to `wait` for it to be
    /// recorded.
    async fn take_waiting(
        &self,
        call_id: &str,
        wait: std::time::Duration,
    ) -> Option<pdh_kernel::Event> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            // Registered before looking, so an insert in between still wakes us.
            let added = self.added.notified();
            tokio::pin!(added);
            added.as_mut().enable();
            if let Some(request) = self.take(call_id) {
                return Some(request);
            }
            if tokio::time::timeout_at(deadline, added).await.is_err() {
                return self.take(call_id);
            }
        }
    }
}

/// Keeps [`Pending`] in step with the bus: a request is added, and removed
/// when it is resolved or its call finishes another way (cancelled, reload).
fn track_approvals(
    kernel: Kernel,
    pending: Pending,
) -> Result<impl Future<Output = ()> + Send + 'static, DaemonError> {
    let mut events = kernel.subscribe("tool.call.*", 1 << 12)?;
    Ok(async move {
        while let Some(event) = events.recv().await {
            let Some(call_id) = event.payload["call_id"].as_str().map(str::to_owned) else {
                continue;
            };
            match event.topic.as_str() {
                "tool.call.approval.requested" => {
                    pending.insert(call_id, (*event).clone());
                }
                "tool.call.approval.resolved" | "tool.call.finished" => {
                    pending.take(&call_id);
                }
                _ => {}
            }
        }
    })
}

fn answer_approvals(
    kernel: Kernel,
    mode: Approvals,
) -> Result<impl Future<Output = ()> + Send + 'static, DaemonError> {
    let mut requests = kernel.subscribe("tool.call.approval.requested", 64)?;
    Ok(async move {
        let mut stdin = BufReader::new(tokio::io::stdin()).lines();
        while let Some(request) = requests.recv().await {
            let p = &request.payload;
            // Guarded requests (promotes, rollbacks) need a human: automatic
            // approval refuses them, and says so in the log.
            if p["guarded"] == true && matches!(mode, Approvals::Always(_)) {
                let payload = json!({
                    "call_id": p["call_id"],
                    "approved": false,
                    "reason": "guarded: needs a human's approval; automatic approval refuses it",
                });
                if let Err(error) =
                    kernel.emit_caused("tool.call.approval.resolved", payload, request.seq)
                {
                    tracing::error!(%error, "could not record approval");
                }
                continue;
            }
            let approved = match mode {
                Approvals::Always(answer) => answer,
                Approvals::External => continue,
                Approvals::Stdin => {
                    use std::io::IsTerminal as _;
                    if p["name"] == "loop.continue" && !std::io::stdin().is_terminal() {
                        false
                    } else {
                        if p["name"] == "loop.continue"
                            && let Some(reason) = p["reason"].as_str()
                        {
                            eprint!("{reason} [y/N] ");
                        } else {
                            eprint!(
                                "approve {} {}? [y/N] ",
                                p["name"].as_str().unwrap_or("?"),
                                p["input"]
                            );
                        }
                        let _ = std::io::stderr().flush();
                        matches!(stdin.next_line().await, Ok(Some(line)) if line.trim().eq_ignore_ascii_case("y"))
                    }
                }
            };
            let payload = json!({ "call_id": p["call_id"], "approved": approved });
            if let Err(error) =
                kernel.emit_caused("tool.call.approval.resolved", payload, request.seq)
            {
                tracing::error!(%error, "could not record approval");
            }
        }
    })
}

/// Watches the profile's directory (editors replace files) for changes to it.
fn watch(profile: &Path) -> Result<(RecommendedWatcher, mpsc::UnboundedReceiver<()>), DaemonError> {
    let (tx, rx) = mpsc::unbounded_channel();
    let name = profile.file_name().map(ToOwned::to_owned);
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if let Ok(event) = event
            && !event.kind.is_access()
            && event.paths.iter().any(|p| p.file_name() == name.as_deref())
        {
            let _ = tx.send(());
        }
    })?;
    let dir = profile
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    watcher.watch(dir, RecursiveMode::NonRecursive)?;
    Ok((watcher, rx))
}

async fn reload_on_change(inner: Arc<Inner>, mut changes: mpsc::UnboundedReceiver<()>) {
    while changes.recv().await.is_some() {
        while let Ok(Some(())) = tokio::time::timeout(DEBOUNCE, changes.recv()).await {}
        inner
            .kernel
            .emit("profile.changed", json!({ "path": inner.profile_path }))
            .ok();
        if let Err(error) = inner.reload_profile().await {
            tracing::warn!(%error, "profile reload failed");
            inner
                .kernel
                .emit(
                    "profile.reload.failed",
                    json!({ "error": error.to_string() }),
                )
                .ok();
        }
    }
}

/// `pdh.creator`'s view of this session.
pub(crate) struct CreatorBridge {
    pub(crate) inner: std::sync::Weak<Inner>,
    pub(crate) home: PathBuf,
    /// The trusted eval suite promotes are gated on (Phase 10).
    pub(crate) evals: Option<PathBuf>,
    pub(crate) evals_required: bool,
    /// The plugins the suite runs with; default: the session's own
    /// (the directory its `loop` plugin lives in).
    pub(crate) evals_dist: Option<PathBuf>,
}

impl CreatorBridge {
    fn inner(&self) -> Result<Arc<Inner>, String> {
        self.inner
            .upgrade()
            .ok_or_else(|| "the session has closed".to_owned())
    }
}

impl pdh_creator::CreatorHost for CreatorBridge {
    fn session_id(&self) -> String {
        self.inner()
            .map(|i| i.session_id.clone())
            .unwrap_or_default()
    }

    fn home(&self) -> PathBuf {
        self.home.clone()
    }

    fn workspace(&self) -> PathBuf {
        self.inner()
            .map(|i| i.native.workspace.clone())
            .unwrap_or_default()
    }

    fn log_path(&self) -> PathBuf {
        self.inner().map(|i| i.log_path.clone()).unwrap_or_default()
    }

    fn flush_log(&self) {
        if let Ok(i) = self.inner() {
            let _ = i.kernel.flush_log();
        }
    }

    fn inspect(&self) -> pdh_kernel::BoxFuture<'_, Result<Value, String>> {
        Box::pin(async move {
            let inner = self.inner()?;
            let snapshot = inner.kernel.snapshot().await.map_err(|e| e.to_string())?;
            let slots = inner.slots.lock().await.clone();
            let plugins: Vec<Value> = snapshot
                .plugins
                .iter()
                .map(|p| {
                    let slot = slots
                        .iter()
                        .find(|(_, (_, id))| id == &p.id)
                        .map(|(s, _)| s.clone());
                    let provides: Vec<&str> = snapshot
                        .providers
                        .iter()
                        .filter(|(_, ids)| ids.contains(&p.id))
                        .map(|(s, _)| s.as_str())
                        .collect();
                    json!({
                        "id": p.id.as_str(),
                        "version": p.version,
                        "state": format!("{:?}", p.state).to_lowercase(),
                        "slot": slot,
                        "provides": provides,
                        "requires": p.require.iter().map(ServiceName::as_str).collect::<Vec<_>>(),
                    })
                })
                .collect();
            let slot_entries: BTreeMap<String, Value> = slots
                .iter()
                .map(|(s, (e, _))| (s.clone(), serde_json::to_value(e).unwrap_or(Value::Null)))
                .collect();
            Ok(json!({ "plugins": plugins, "slots": slot_entries }))
        })
    }

    fn slot(&self, slot: &str) -> pdh_kernel::BoxFuture<'_, Option<Value>> {
        let slot = slot.to_owned();
        Box::pin(async move {
            let inner = self.inner().ok()?;
            let slots = inner.slots.lock().await;
            slots
                .get(&slot)
                .and_then(|(e, _)| serde_json::to_value(e).ok())
        })
    }

    fn put_slot(&self, entry: Value) -> pdh_kernel::BoxFuture<'_, Result<String, String>> {
        Box::pin(async move {
            let inner = self.inner()?;
            let entry: Entry =
                serde_json::from_value(entry).map_err(|e| format!("bad entry: {e}"))?;
            let id = inner.set_slot(entry).await.map_err(|e| e.to_string())?;
            inner.kernel.settle().await.map_err(|e| e.to_string())?;
            Ok(id.as_str().to_owned())
        })
    }

    fn remove_slot(&self, slot: &str) -> pdh_kernel::BoxFuture<'_, Result<(), String>> {
        let slot = slot.to_owned();
        Box::pin(async move {
            let inner = self.inner()?;
            inner.remove_slot(&slot).await.map_err(|e| e.to_string())
        })
    }

    fn profile_toml(&self) -> Result<String, String> {
        let inner = self.inner()?;
        std::fs::read_to_string(&inner.profile_path).map_err(|e| e.to_string())
    }

    fn eval_gate(&self, entry: Value) -> pdh_kernel::BoxFuture<'_, Result<Option<Value>, String>> {
        Box::pin(async move {
            let Some(evals) = self.evals.clone() else {
                return if self.evals_required {
                    Err("evals_required is set but no eval suite is configured (creator slot `evals`)".into())
                } else {
                    Ok(None)
                };
            };
            let inner = self.inner()?;
            let dist = match &self.evals_dist {
                Some(d) => Some(d.clone()),
                None => Profile::read(&inner.profile_path)
                    .ok()
                    .and_then(|p| p.entry("loop").and_then(|e| e.wasm.clone()))
                    .and_then(|w| w.parent().map(Path::to_owned)),
            };
            let work = self
                .home
                .join("evals/work")
                .join(pdh_log::SessionId::new().to_string());
            std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
            let patch = work.with_extension("candidate.toml");
            let mut slot = entry.clone();
            if let Some(obj) = slot.as_object_mut() {
                obj.retain(|_, v| !v.is_null());
            }
            let text = toml::to_string(&json!({ "plugin": [slot] })).map_err(|e| e.to_string())?;
            std::fs::write(&patch, text).map_err(|e| e.to_string())?;
            let outcome =
                crate::eval::gate_candidate(&evals, vec![patch.clone()], dist, &work, "creator")
                    .await;
            let _ = std::fs::remove_file(&patch);
            let (_, gate) = outcome.map_err(|e| e.to_string())?;
            let mut v = serde_json::to_value(&gate).map_err(|e| e.to_string())?;
            v["summary"] = json!(gate.summary());
            Ok(Some(v))
        })
    }

    fn capture(&self, request: Value) -> pdh_kernel::BoxFuture<'_, Result<Value, String>> {
        Box::pin(crate::capture::hub().capture(request, crate::capture::TIMEOUT))
    }
}

/// The model a session's log says it picked (`model.selected`), unless
/// that was cleared since: `(provider, model)`. The codemax guard's
/// handbacks and their clears (`by: "codemax"`) are not the user's pick
/// and are skipped.
pub fn selected_model(log: &std::path::Path) -> Option<(String, Option<String>)> {
    let events = crate::server::sessions::read_events(log, 0).ok()?;
    let last = events
        .iter()
        .rev()
        .find(|e| e.topic == "model.selected" && e.payload["by"] != "codemax")?;
    let provider = last.payload["provider"].as_str()?.to_owned();
    Some((provider, last.payload["model"].as_str().map(str::to_owned)))
}

#[cfg(test)]
mod selected_model_tests {
    #![allow(clippy::unwrap_used)]

    use serde_json::{Value, json};

    fn log_of(events: &[Value]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let kernel = pdh_kernel::KernelBuilder::new(&path).start().unwrap();
        for payload in events {
            kernel.emit("model.selected", payload.clone()).unwrap();
        }
        kernel.flush_log().unwrap();
        (dir, path)
    }

    #[tokio::test]
    async fn selected_model_skips_an_active_codemax_handback() {
        let (_dir, log) =
            log_of(&[json!({ "provider": "anthropic", "model": "opus", "by": "codemax" })]);
        assert_eq!(super::selected_model(&log), None);
    }

    #[tokio::test]
    async fn selected_model_keeps_the_users_pick_after_a_cleared_handback() {
        let (_dir, log) = log_of(&[
            json!({ "provider": "bedrock", "model": "sonnet" }),
            json!({ "provider": "anthropic", "model": "opus", "by": "codemax" }),
            json!({ "provider": null, "model": null, "cleared": true, "by": "codemax" }),
        ]);
        assert_eq!(
            super::selected_model(&log),
            Some(("bedrock".to_owned(), Some("sonnet".to_owned())))
        );
    }

    #[tokio::test]
    async fn selected_model_returns_a_plain_pick() {
        let (_dir, log) = log_of(&[json!({ "provider": "anthropic", "model": "haiku" })]);
        assert_eq!(
            super::selected_model(&log),
            Some(("anthropic".to_owned(), Some("haiku".to_owned())))
        );
    }
}

#[cfg(test)]
mod approval_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// A client sees an approval request on its own subscription and can
    /// answer before the tracker has recorded it: the answer waits for it.
    /// (A current-thread runtime: the tracker runs only when the test awaits.)
    #[tokio::test]
    async fn an_answer_waits_for_its_request_to_be_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let kernel = pdh_kernel::KernelBuilder::new(dir.path().join("session.jsonl"))
            .start()
            .unwrap();
        let pending: Pending = Arc::default();
        let tracker = tokio::spawn(track_approvals(kernel.clone(), Arc::clone(&pending)).unwrap());
        let seq = kernel
            .emit("tool.call.approval.requested", json!({ "call_id": "c1" }))
            .unwrap();
        // The tracker hasn't run yet: looking straight away misses it.
        assert!(pending.take("c1").is_none());
        let request = pending
            .take_waiting("c1", std::time::Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(request.seq, seq);
        // An id nobody asked for is given up on after the wait.
        let started = std::time::Instant::now();
        let wait = std::time::Duration::from_millis(50);
        assert!(pending.take_waiting("nope", wait).await.is_none());
        assert!(started.elapsed() >= wait);
        tracker.abort();
    }
}
