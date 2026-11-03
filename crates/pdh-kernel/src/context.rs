use std::sync::Arc;

use pdh_log::{Event, EventDraft, ScopeId};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::bus::{Pattern, valid_topic};
use crate::kernel::Shared;
use crate::scope::{Scope, ScopeState};
use crate::service::Provided;
use crate::{KernelError, Manifest, PluginId, Service, ServiceName};

/// A plugin's handle to the kernel. Everything done through it is recorded in
/// the plugin's scope and undone when that scope is disposed.
#[derive(Clone)]
pub struct Context {
    shared: Arc<Shared>,
    scope: Arc<Scope>,
}

impl Context {
    pub(crate) fn new(shared: Arc<Shared>, scope: Arc<Scope>) -> Self {
        Self { shared, scope }
    }

    pub fn manifest(&self) -> &Manifest {
        &self.scope.manifest
    }

    pub fn plugin_id(&self) -> &PluginId {
        &self.scope.manifest.id
    }

    pub fn scope_id(&self) -> ScopeId {
        self.scope.id
    }

    pub fn scope_state(&self) -> ScopeState {
        self.scope.state()
    }

    /// Cancelled when this scope (or its parent) starts disposing.
    pub fn cancel_token(&self) -> CancellationToken {
        self.scope.cancel.clone()
    }

    /// Registers a service declared in the manifest's `provide`. Root
    /// context only; removed when the scope is disposed.
    pub fn provide(&self, name: ServiceName, service: Service) -> Result<(), KernelError> {
        let manifest = &self.scope.manifest;
        if !manifest.provide.contains(&name) {
            return Err(KernelError::Undeclared {
                plugin: manifest.id.clone(),
                service: name,
                section: "provide",
            });
        }
        if !self.scope.is_root() {
            return Err(KernelError::ChildProvide);
        }
        self.scope.ensure_active()?;
        let scope = self.scope.id;
        let provided = Provided {
            provider: manifest.provider_ref(),
            scope,
            service,
        };
        self.shared.lock().services.add(name.clone(), provided)?;
        let shared = Arc::clone(&self.shared);
        let removed = name.clone();
        let disposer = Box::new(move || shared.lock().services.remove(&removed, scope));
        if let Err(e) = self.scope.add_disposer(disposer) {
            self.shared.lock().services.remove(&name, scope);
            return Err(e);
        }
        Ok(())
    }

    /// The current provider of a service declared in `require` or
    /// `optional`. Optional users should inject at call time, not cache.
    pub fn inject(&self, name: &ServiceName) -> Result<Option<Service>, KernelError> {
        self.check_uses(name)?;
        Ok(self.shared.lock().services.get(name))
    }

    /// Every provider of a collection service, in registration order.
    pub fn inject_all(&self, name: &ServiceName) -> Result<Vec<Service>, KernelError> {
        self.check_uses(name)?;
        Ok(self.shared.lock().services.all(name))
    }

    fn check_uses(&self, name: &ServiceName) -> Result<(), KernelError> {
        let manifest = &self.scope.manifest;
        if manifest.require.contains(name) || manifest.optional.contains(name) {
            Ok(())
        } else {
            Err(KernelError::Undeclared {
                plugin: manifest.id.clone(),
                service: name.clone(),
                section: "require or optional",
            })
        }
    }

    /// Runs `handler` for each event matching `pattern`, one at a time, on a
    /// task owned by this scope. A slow handler drops events (`bus.lagged`)
    /// instead of blocking the bus.
    pub fn on<F, Fut>(&self, pattern: &str, handler: F) -> Result<(), KernelError>
    where
        F: Fn(Arc<Event>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let parsed = Pattern::parse(pattern)?;
        self.scope.ensure_active()?;
        let capacity = self.shared.config.subscriber_capacity;
        let owner = Some(self.plugin_id().clone());
        let (id, mut rx) = self
            .shared
            .lock()
            .bus
            .subscribe(parsed, pattern, capacity, owner);

        let shared = Arc::clone(&self.shared);
        if let Err(e) = self
            .scope
            .add_disposer(Box::new(move || shared.unsubscribe(id)))
        {
            self.shared.unsubscribe(id);
            return Err(e);
        }
        let cancel = self.cancel_token();
        // If spawning fails the scope is closing and the disposer above unsubscribes.
        self.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    event = rx.recv() => match event {
                        Some(event) => handler(event).await,
                        None => break,
                    },
                }
            }
        })
    }

    /// Logs then dispatches an event; returns its seq.
    pub fn emit(&self, topic: &str, payload: Value) -> Result<u64, KernelError> {
        self.emit_inner(topic, payload, None)
    }

    /// Like [`Context::emit`], recording the seq of the event that caused it.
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
        // Tasks may still emit during the grace period, not after.
        if self.scope.state() == ScopeState::Disposed {
            return Err(KernelError::ScopeClosed(self.scope.id));
        }
        let mut draft = EventDraft::new(
            topic,
            self.scope.manifest.plugin_ref(),
            self.scope.id,
            payload,
        );
        draft.cause = cause;
        self.shared.emit(draft)
    }

    /// Spawns a task owned by this scope: cancelled on dispose, aborted after
    /// the grace period.
    pub fn spawn<F>(&self, task: F) -> Result<(), KernelError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.scope.spawn(task, &self.shared.runtime)
    }

    /// Runs `f` when this scope is disposed (in reverse registration order).
    pub fn on_dispose(&self, f: impl FnOnce() + Send + 'static) -> Result<(), KernelError> {
        self.scope.add_disposer(Box::new(f))
    }

    /// A nested scope for a sub-feature; disposed before this one.
    pub fn child(&self, name: &str) -> Result<Context, KernelError> {
        let scope = self.scope.child(self.shared.next_scope_id(), name)?;
        Ok(Self::new(Arc::clone(&self.shared), scope))
    }

    /// Disposes a child context early. Root contexts are disposed by the kernel.
    pub async fn dispose(self) -> Result<(), KernelError> {
        let Some(parent) = self.scope.parent.clone() else {
            return Err(KernelError::RootDispose);
        };
        Arc::clone(&self.scope)
            .dispose(Arc::clone(&self.shared))
            .await;
        if let Some(parent) = parent.upgrade() {
            parent.remove_child(self.scope.id);
        }
        Ok(())
    }
}
