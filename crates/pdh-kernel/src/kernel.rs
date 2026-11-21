use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use pdh_log::{
    BlobStore, DEFAULT_BLOB_THRESHOLD, EventDraft, JsonlSink, PluginRef, Redactor, ScopeId,
    SessionId, SinkStats,
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::bus::{Bus, Pattern, Subscription, valid_topic};
use crate::scope::{Scope, panic_message};
use crate::service::ServiceRegistry;
use crate::{Context, KernelError, Manifest, Plugin, PluginId, ServiceName, graph};

pub(crate) struct Config {
    pub(crate) grace: Duration,
    pub(crate) debounce: Duration,
    pub(crate) subscriber_capacity: usize,
}

pub(crate) struct State {
    pub(crate) services: ServiceRegistry,
    pub(crate) bus: Bus,
}

/// State shared by the actor and every [`Context`]. One lock covers the
/// service registry and the bus; it is never held across an await, a
/// disposer or a handler.
pub(crate) struct Shared {
    state: Mutex<State>,
    pub(crate) runtime: Handle,
    pub(crate) config: Config,
    next_scope: AtomicU64,
    kernel_ref: PluginRef,
}

impl Shared {
    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn next_scope_id(&self) -> ScopeId {
        ScopeId(self.next_scope.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) fn emit(&self, draft: EventDraft) -> Result<u64, KernelError> {
        self.lock().bus.emit(draft)
    }

    /// Emits a kernel event. Failures (log I/O) are reported via tracing:
    /// kernel bookkeeping must carry on regardless.
    pub(crate) fn kernel_emit(&self, topic: &str, scope: ScopeId, payload: Value) {
        let draft = EventDraft::new(topic, self.kernel_ref.clone(), scope, payload);
        if let Err(error) = self.emit(draft) {
            tracing::error!(%error, topic, "failed to log kernel event");
        }
    }

    pub(crate) fn unsubscribe(&self, id: u64) {
        if let Err(error) = self.lock().bus.unsubscribe(id) {
            tracing::error!(%error, "failed to log bus.lagged on unsubscribe");
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginState {
    /// Registered, waiting for its `require`d services.
    Pending,
    Active,
    Disposing,
    /// Unmounted on request; stays visible until mounted again.
    Disposed,
    /// `apply` returned an error or panicked. Not retried automatically.
    Failed,
}

#[derive(Debug, Clone)]
pub struct PluginInfo {
    pub id: PluginId,
    pub version: String,
    pub state: PluginState,
    pub require: Vec<ServiceName>,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub plugins: Vec<PluginInfo>,
    pub providers: BTreeMap<ServiceName, Vec<PluginId>>,
}

impl Snapshot {
    pub fn state(&self, id: &str) -> Option<PluginState> {
        self.plugins
            .iter()
            .find(|p| p.id.as_str() == id)
            .map(|p| p.state)
    }
}

pub struct KernelBuilder {
    log_path: PathBuf,
    session: SessionId,
    collections: Vec<ServiceName>,
    grace: Duration,
    debounce: Duration,
    subscriber_capacity: usize,
    resume: bool,
    redactor: Option<Arc<Redactor>>,
    blob_threshold: Option<usize>,
}

impl KernelBuilder {
    /// A kernel logging to a new file at `log_path`.
    pub fn new(log_path: impl Into<PathBuf>) -> Self {
        Self {
            log_path: log_path.into(),
            session: SessionId::new(),
            collections: Vec::new(),
            grace: Duration::from_secs(2),
            debounce: Duration::from_millis(100),
            subscriber_capacity: 256,
            resume: false,
            redactor: None,
            blob_threshold: Some(DEFAULT_BLOB_THRESHOLD),
        }
    }

    /// Redacts every event before it is written or dispatched.
    pub fn redactor(mut self, redactor: Arc<Redactor>) -> Self {
        self.redactor = Some(redactor);
        self
    }

    /// Payloads above this many bytes have their largest parts moved to the
    /// session's blob store (`None` disables it). Default 8 KB.
    pub fn blob_threshold(mut self, threshold: Option<usize>) -> Self {
        self.blob_threshold = threshold;
        self
    }

    /// Continue an existing session log instead of creating a new one. The
    /// file is verified first; its session id wins over [`Self::session`].
    pub fn resume(mut self, resume: bool) -> Self {
        self.resume = resume;
        self
    }

    pub fn session(mut self, session: SessionId) -> Self {
        self.session = session;
        self
    }

    /// Declares a multi-provider service (e.g. `tool@1`).
    pub fn collection(mut self, name: ServiceName) -> Self {
        self.collections.push(name);
        self
    }

    pub fn grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    pub fn debounce(mut self, debounce: Duration) -> Self {
        self.debounce = debounce;
        self
    }

    /// Channel capacity for plugin event handlers.
    pub fn subscriber_capacity(mut self, capacity: usize) -> Self {
        self.subscriber_capacity = capacity;
        self
    }

    /// Creates the log and spawns the kernel task on the current runtime.
    pub fn start(self) -> Result<Kernel, KernelError> {
        let runtime = Handle::try_current().map_err(|_| KernelError::NoRuntime)?;
        let sink = if self.resume {
            JsonlSink::open(&self.log_path)?
        } else {
            JsonlSink::create(&self.log_path, self.session)?
        };
        let sink = match self.blob_threshold {
            Some(threshold) => sink.with_blobs(BlobStore::for_log(&self.log_path), threshold),
            None => sink,
        };
        let sink = match self.redactor {
            Some(redactor) => sink.with_redactor(redactor),
            None => sink,
        };
        let kernel_ref = PluginRef::new("pdh.kernel", env!("CARGO_PKG_VERSION"));
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                services: ServiceRegistry::new(self.collections),
                bus: Bus::new(sink, kernel_ref.clone()),
            }),
            runtime: runtime.clone(),
            config: Config {
                grace: self.grace,
                debounce: self.debounce,
                subscriber_capacity: self.subscriber_capacity,
            },
            next_scope: AtomicU64::new(1),
            kernel_ref,
        });
        let (tx, rx) = mpsc::unbounded_channel();
        let actor = Actor {
            shared: Arc::clone(&shared),
            rx,
            plugins: BTreeMap::new(),
            deadline: None,
        };
        runtime.spawn(actor.run());
        Ok(Kernel { tx, shared })
    }
}

type Reply<T> = oneshot::Sender<T>;

enum Command {
    Mount(Arc<dyn Plugin>, Reply<Result<PluginState, KernelError>>),
    Unmount(PluginId, Reply<Result<(), KernelError>>),
    Replace(
        PluginId,
        Arc<dyn Plugin>,
        Reply<Result<PluginState, KernelError>>,
    ),
    Settle(Reply<()>),
    Snapshot(Reply<Snapshot>),
    Shutdown(Reply<()>),
}

/// Handle to a running kernel. Cheap to clone; the kernel shuts down when
/// the last handle is dropped or [`Kernel::shutdown`] is called.
#[derive(Clone)]
pub struct Kernel {
    tx: mpsc::UnboundedSender<Command>,
    shared: Arc<Shared>,
}

impl Kernel {
    async fn request<T>(
        &self,
        command: impl FnOnce(Reply<T>) -> Command,
    ) -> Result<T, KernelError> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(command(tx))
            .map_err(|_| KernelError::Shutdown)?;
        rx.await.map_err(|_| KernelError::Shutdown)
    }

    /// Registers a plugin. It mounts now if its requires are met, otherwise
    /// it waits as [`PluginState::Pending`].
    pub async fn mount(&self, plugin: Arc<dyn Plugin>) -> Result<PluginState, KernelError> {
        self.request(|r| Command::Mount(plugin, r)).await?
    }

    /// Disposes a plugin; its dependents are disposed first and requeued.
    pub async fn unmount(&self, id: &PluginId) -> Result<(), KernelError> {
        self.request(|r| Command::Unmount(id.clone(), r)).await?
    }

    /// Unmounts `old` and mounts `plugin` in one step, so dependents see a
    /// single provider change and remount once.
    pub async fn replace(
        &self,
        old: &PluginId,
        plugin: Arc<dyn Plugin>,
    ) -> Result<PluginState, KernelError> {
        self.request(|r| Command::Replace(old.clone(), plugin, r))
            .await?
    }

    /// Mounts every ready Pending plugin now instead of after the debounce.
    pub async fn settle(&self) -> Result<(), KernelError> {
        self.request(Command::Settle).await
    }

    pub async fn snapshot(&self) -> Result<Snapshot, KernelError> {
        self.request(Command::Snapshot).await
    }

    /// Disposes every plugin in reverse dependency order and flushes the log.
    pub async fn shutdown(&self) -> Result<(), KernelError> {
        self.request(Command::Shutdown).await
    }

    /// Observes events from outside any plugin (daemon, tests).
    pub fn subscribe(&self, pattern: &str, capacity: usize) -> Result<Subscription, KernelError> {
        let parsed = Pattern::parse(pattern)?;
        let (_, rx) = self
            .shared
            .lock()
            .bus
            .subscribe(parsed, pattern, capacity, None);
        Ok(Subscription { rx })
    }

    /// Emits an event with the kernel as its source (used by hosts and UIs).
    pub fn emit(&self, topic: &str, payload: Value) -> Result<u64, KernelError> {
        self.emit_inner(topic, payload, None)
    }

    /// Like [`Kernel::emit`], recording the seq of the event that caused it.
    pub fn emit_caused(&self, topic: &str, payload: Value, cause: u64) -> Result<u64, KernelError> {
        self.emit_inner(topic, payload, Some(cause))
    }

    fn emit_inner(
        &self,
        topic: &str,
        payload: Value,
        cause: Option<u64>,
    ) -> Result<u64, KernelError> {
        if !valid_topic(topic) {
            return Err(KernelError::InvalidTopic(topic.to_owned()));
        }
        let mut draft = EventDraft::new(topic, self.shared.kernel_ref.clone(), ScopeId(0), payload);
        draft.cause = cause;
        self.shared.emit(draft)
    }

    /// Log overhead counters (events, bytes, blob bytes, append time).
    pub fn log_stats(&self) -> SinkStats {
        self.shared.lock().bus.stats()
    }

    /// The seq of the last event written to the log (`None` if the log is empty).
    /// Read under the kernel lock, so it is consistent with emits: every event
    /// emitted after this call has a greater seq.
    pub fn head_seq(&self) -> Option<u64> {
        self.shared.lock().bus.head_seq()
    }

    /// Flushes and fsyncs the log.
    pub fn flush_log(&self) -> Result<(), KernelError> {
        self.shared.lock().bus.flush()
    }
}

struct Record {
    plugin: Arc<dyn Plugin>,
    manifest: Arc<Manifest>,
    state: PluginState,
    scope: Option<Arc<Scope>>,
}

impl Record {
    fn is_live(&self) -> bool {
        matches!(
            self.state,
            PluginState::Pending | PluginState::Active | PluginState::Disposing
        )
    }
}

#[derive(Clone, Copy)]
enum Reason {
    Unmount,
    Dependency,
    Replace,
    Shutdown,
}

impl Reason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unmount => "unmount",
            Self::Dependency => "dependency",
            Self::Replace => "replace",
            Self::Shutdown => "shutdown",
        }
    }
}

enum Next {
    Command(Option<Command>),
    Wave,
}

/// Owns the plugin registry and runs one command at a time.
struct Actor {
    shared: Arc<Shared>,
    rx: mpsc::UnboundedReceiver<Command>,
    plugins: BTreeMap<PluginId, Record>,
    /// When the debounced remount wave runs.
    deadline: Option<Instant>,
}

impl Actor {
    async fn run(mut self) {
        loop {
            let next = match self.deadline {
                Some(at) => tokio::select! {
                    cmd = self.rx.recv() => Next::Command(cmd),
                    () = tokio::time::sleep_until(at) => Next::Wave,
                },
                None => Next::Command(self.rx.recv().await),
            };
            let command = match next {
                Next::Wave => {
                    self.deadline = None;
                    self.wave().await;
                    continue;
                }
                Next::Command(Some(command)) => command,
                Next::Command(None) => {
                    self.shutdown().await;
                    return;
                }
            };
            match command {
                Command::Mount(plugin, reply) => {
                    let result = self.mount(plugin).await;
                    self.schedule_wave();
                    let _ = reply.send(result);
                }
                Command::Unmount(id, reply) => {
                    let result = self.unmount(&id).await;
                    self.schedule_wave();
                    let _ = reply.send(result);
                }
                Command::Replace(old, plugin, reply) => {
                    let result = self.replace(&old, plugin).await;
                    self.schedule_wave();
                    let _ = reply.send(result);
                }
                Command::Settle(reply) => {
                    self.deadline = None;
                    self.wave().await;
                    let _ = reply.send(());
                }
                Command::Snapshot(reply) => {
                    let _ = reply.send(self.snapshot());
                }
                Command::Shutdown(reply) => {
                    self.shutdown().await;
                    let _ = reply.send(());
                    return;
                }
            }
        }
    }

    async fn mount(&mut self, plugin: Arc<dyn Plugin>) -> Result<PluginState, KernelError> {
        let manifest = Arc::new(plugin.manifest().clone());
        let id = manifest.id.clone();
        if self.plugins.get(&id).is_some_and(Record::is_live) {
            return Err(KernelError::DuplicatePlugin(id));
        }
        self.check_admissible(&manifest, None)?;
        self.insert_pending(plugin, Arc::clone(&manifest));
        if self.ready(&manifest) {
            self.activate(&id).await;
        }
        self.flush_changes();
        Ok(self.state_of(&id))
    }

    async fn unmount(&mut self, id: &PluginId) -> Result<(), KernelError> {
        match self.plugins.get(id).map(|r| r.state) {
            Some(PluginState::Active) => {
                for dependent in self.dependents(id) {
                    self.dispose(&dependent, Reason::Dependency, PluginState::Pending, true)
                        .await;
                }
                self.dispose(id, Reason::Unmount, PluginState::Disposed, true)
                    .await;
                Ok(())
            }
            Some(PluginState::Pending | PluginState::Failed) => {
                self.set_state(id, PluginState::Disposed);
                Ok(())
            }
            _ => Err(KernelError::UnknownPlugin(id.clone())),
        }
    }

    async fn replace(
        &mut self,
        old: &PluginId,
        plugin: Arc<dyn Plugin>,
    ) -> Result<PluginState, KernelError> {
        let manifest = Arc::new(plugin.manifest().clone());
        let new_id = manifest.id.clone();
        let old_state = match self.plugins.get(old).map(|r| r.state) {
            Some(s @ (PluginState::Pending | PluginState::Active | PluginState::Failed)) => s,
            _ => return Err(KernelError::UnknownPlugin(old.clone())),
        };
        if new_id != *old && self.plugins.get(&new_id).is_some_and(Record::is_live) {
            return Err(KernelError::DuplicatePlugin(new_id));
        }
        self.check_admissible(&manifest, Some(old))?;
        if old_state == PluginState::Active {
            for dependent in self.dependents(old) {
                self.dispose(&dependent, Reason::Dependency, PluginState::Pending, true)
                    .await;
            }
            // No flush: the new provider's mount reports old -> new as one change.
            self.dispose(old, Reason::Replace, PluginState::Disposed, false)
                .await;
        } else {
            self.set_state(old, PluginState::Disposed);
        }
        self.insert_pending(plugin, Arc::clone(&manifest));
        if self.ready(&manifest) {
            self.activate(&new_id).await;
        }
        self.flush_changes();
        Ok(self.state_of(&new_id))
    }

    /// Mounts ready Pending plugins in dependency order until none are left.
    async fn wave(&mut self) {
        while let Some(id) = self.topo_order().into_iter().find(|id| {
            self.plugins
                .get(id)
                .is_some_and(|r| r.state == PluginState::Pending && self.ready(&r.manifest))
        }) {
            self.activate(&id).await;
        }
        self.flush_changes();
    }

    async fn shutdown(&mut self) {
        self.deadline = None;
        let mut order = self.topo_order();
        order.reverse();
        for id in order {
            match self.plugins.get(&id).map(|r| r.state) {
                Some(PluginState::Active) => {
                    self.dispose(&id, Reason::Shutdown, PluginState::Disposed, true)
                        .await;
                }
                Some(PluginState::Pending) => self.set_state(&id, PluginState::Disposed),
                _ => {}
            }
        }
        // Closing releases the log's writer lock even while `Kernel`
        // handles live on, so the session can be resumed (here or by the
        // next daemon).
        if let Err(error) = self.shared.lock().bus.close() {
            tracing::error!(%error, "failed to close the log on shutdown");
        }
    }

    /// Rejects a duplicate single-service provider or a require cycle among
    /// live plugins. `replacing` is left out of both checks.
    fn check_admissible(
        &self,
        manifest: &Manifest,
        replacing: Option<&PluginId>,
    ) -> Result<(), KernelError> {
        let mut live: Vec<&Manifest> = self
            .plugins
            .values()
            .filter(|r| {
                r.is_live() && Some(&r.manifest.id) != replacing && r.manifest.id != manifest.id
            })
            .map(|r| &*r.manifest)
            .collect();
        {
            let state = self.shared.lock();
            for service in &manifest.provide {
                if state.services.is_collection(service) {
                    continue;
                }
                if let Some(other) = live.iter().find(|m| m.provide.contains(service)) {
                    return Err(KernelError::ServiceConflict {
                        service: service.clone(),
                        existing: other.id.clone(),
                    });
                }
            }
        }
        live.push(manifest);
        match graph::find_cycle(&live) {
            Some(path) => Err(KernelError::Cycle { path }),
            None => Ok(()),
        }
    }

    fn insert_pending(&mut self, plugin: Arc<dyn Plugin>, manifest: Arc<Manifest>) {
        let record = Record {
            plugin,
            manifest: Arc::clone(&manifest),
            state: PluginState::Pending,
            scope: None,
        };
        self.plugins.insert(manifest.id.clone(), record);
    }

    fn ready(&self, manifest: &Manifest) -> bool {
        let state = self.shared.lock();
        manifest
            .require
            .iter()
            .all(|s| state.services.has_provider(s))
    }

    /// Creates a scope and runs `apply`. On error or panic the scope is
    /// disposed (undoing partial work) and the plugin is marked Failed.
    async fn activate(&mut self, id: &PluginId) {
        let Some(record) = self.plugins.get(id) else {
            return;
        };
        let plugin = Arc::clone(&record.plugin);
        let manifest = Arc::clone(&record.manifest);
        let scope = Scope::root(self.shared.next_scope_id(), Arc::clone(&manifest));
        let ctx = Context::new(Arc::clone(&self.shared), Arc::clone(&scope));
        let outcome = match catch_unwind(AssertUnwindSafe(|| plugin.apply(&ctx))) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(panic) => Err(format!("apply panicked: {}", panic_message(&*panic))),
        };
        drop(ctx);
        match outcome {
            Ok(()) => {
                self.set_scope(id, PluginState::Active, Some(Arc::clone(&scope)));
                self.flush_changes();
                self.shared.kernel_emit(
                    "plugin.mounted",
                    scope.id,
                    json!({
                        "plugin": manifest.id,
                        "version": manifest.version,
                        "artifact_hash": manifest.artifact_hash.map(hex::encode),
                        "scope": scope.id,
                    }),
                );
            }
            Err(error) => {
                Arc::clone(&scope).dispose(Arc::clone(&self.shared)).await;
                self.shared.lock().services.discard_scope(scope.id);
                self.set_scope(id, PluginState::Failed, None);
                self.flush_changes();
                tracing::warn!(plugin = %manifest.id, %error, "plugin failed to mount");
                self.shared.kernel_emit(
                    "plugin.failed",
                    scope.id,
                    json!({ "plugin": manifest.id, "version": manifest.version, "error": error }),
                );
            }
        }
    }

    async fn dispose(&mut self, id: &PluginId, reason: Reason, then: PluginState, flush: bool) {
        let Some(record) = self.plugins.get_mut(id) else {
            return;
        };
        let scope = record.scope.take();
        let manifest = Arc::clone(&record.manifest);
        record.state = PluginState::Disposing;
        if let Some(scope) = &scope {
            Arc::clone(scope).dispose(Arc::clone(&self.shared)).await;
        }
        self.set_state(id, then);
        self.shared.kernel_emit(
            "plugin.unmounted",
            scope.as_ref().map_or(ScopeId(0), |s| s.id),
            json!({ "plugin": manifest.id, "version": manifest.version, "reason": reason.as_str() }),
        );
        if flush {
            self.flush_changes();
        }
    }

    /// Active plugins left without a provider for some `require` once
    /// `removing` is gone, transitively; dependents first.
    fn dependents(&self, removing: &PluginId) -> Vec<PluginId> {
        let mut gone = BTreeSet::from([removing.clone()]);
        {
            let state = self.shared.lock();
            while let Some(next) = self.plugins.values().find(|r| {
                r.state == PluginState::Active
                    && !gone.contains(&r.manifest.id)
                    && r.manifest.require.iter().any(|s| {
                        state
                            .services
                            .provider_ids(s)
                            .iter()
                            .all(|p| gone.contains(p))
                    })
            }) {
                gone.insert(next.manifest.id.clone());
            }
        }
        gone.remove(removing);
        let mut order = self.topo_order();
        order.reverse();
        order.retain(|id| gone.contains(id));
        order
    }

    fn topo_order(&self) -> Vec<PluginId> {
        let live: Vec<&Manifest> = self
            .plugins
            .values()
            .filter(|r| r.is_live())
            .map(|r| &*r.manifest)
            .collect();
        graph::topo_order(&live)
    }

    fn flush_changes(&self) {
        let changes = self.shared.lock().services.take_changes();
        for change in changes {
            self.shared.kernel_emit(
                "service.provider.changed",
                ScopeId(0),
                json!({ "service": change.service, "old": change.old, "new": change.new }),
            );
        }
    }

    /// Restarts the debounce timer if anything is waiting to mount.
    fn schedule_wave(&mut self) {
        let waiting = self
            .plugins
            .values()
            .any(|r| r.state == PluginState::Pending && self.ready(&r.manifest));
        if waiting {
            self.deadline = Some(Instant::now() + self.shared.config.debounce);
        }
    }

    fn state_of(&self, id: &PluginId) -> PluginState {
        self.plugins
            .get(id)
            .map_or(PluginState::Disposed, |r| r.state)
    }

    fn set_state(&mut self, id: &PluginId, state: PluginState) {
        if let Some(record) = self.plugins.get_mut(id) {
            record.state = state;
        }
    }

    fn set_scope(&mut self, id: &PluginId, state: PluginState, scope: Option<Arc<Scope>>) {
        if let Some(record) = self.plugins.get_mut(id) {
            record.state = state;
            record.scope = scope;
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            plugins: self
                .plugins
                .values()
                .map(|r| PluginInfo {
                    id: r.manifest.id.clone(),
                    version: r.manifest.version.clone(),
                    state: r.state,
                    require: r.manifest.require.clone(),
                })
                .collect(),
            providers: self.shared.lock().services.snapshot(),
        }
    }
}
