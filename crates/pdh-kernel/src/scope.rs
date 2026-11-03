use std::any::Any;
use std::mem;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use pdh_log::ScopeId;
use serde_json::json;
use tokio::runtime::Handle;
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::kernel::Shared;
use crate::{BoxFuture, KernelError, Manifest};

pub(crate) type Disposer = Box<dyn FnOnce() + Send + 'static>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeState {
    Active,
    Disposing,
    Disposed,
}

/// Owns everything a plugin (or a sub-feature of one) did through its
/// context: disposers, tasks and child scopes.
pub(crate) struct Scope {
    pub(crate) id: ScopeId,
    pub(crate) name: String,
    pub(crate) manifest: Arc<Manifest>,
    pub(crate) parent: Option<Weak<Scope>>,
    pub(crate) cancel: CancellationToken,
    tasks: TaskTracker,
    data: Mutex<ScopeData>,
}

struct ScopeData {
    state: ScopeState,
    disposers: Vec<Disposer>,
    children: Vec<Arc<Scope>>,
    aborts: Vec<AbortHandle>,
}

impl Scope {
    pub(crate) fn root(id: ScopeId, manifest: Arc<Manifest>) -> Arc<Self> {
        Arc::new(Self::new(
            id,
            String::new(),
            manifest,
            None,
            CancellationToken::new(),
        ))
    }

    fn new(
        id: ScopeId,
        name: String,
        manifest: Arc<Manifest>,
        parent: Option<Weak<Scope>>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            id,
            name,
            manifest,
            parent,
            cancel,
            tasks: TaskTracker::new(),
            data: Mutex::new(ScopeData {
                state: ScopeState::Active,
                disposers: Vec::new(),
                children: Vec::new(),
                aborts: Vec::new(),
            }),
        }
    }

    pub(crate) fn child(
        self: &Arc<Self>,
        id: ScopeId,
        name: &str,
    ) -> Result<Arc<Self>, KernelError> {
        let mut data = self.active_data()?;
        let child = Arc::new(Self::new(
            id,
            name.to_owned(),
            Arc::clone(&self.manifest),
            Some(Arc::downgrade(self)),
            self.cancel.child_token(),
        ));
        data.children.push(Arc::clone(&child));
        Ok(child)
    }

    fn data(&self) -> MutexGuard<'_, ScopeData> {
        self.data.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn active_data(&self) -> Result<MutexGuard<'_, ScopeData>, KernelError> {
        let data = self.data();
        if data.state == ScopeState::Active {
            Ok(data)
        } else {
            Err(KernelError::ScopeClosed(self.id))
        }
    }

    pub(crate) fn is_root(&self) -> bool {
        self.parent.is_none()
    }

    pub(crate) fn state(&self) -> ScopeState {
        self.data().state
    }

    pub(crate) fn ensure_active(&self) -> Result<(), KernelError> {
        self.active_data().map(drop)
    }

    pub(crate) fn add_disposer(&self, disposer: Disposer) -> Result<(), KernelError> {
        self.active_data()?.disposers.push(disposer);
        Ok(())
    }

    pub(crate) fn spawn<F>(&self, task: F, runtime: &Handle) -> Result<(), KernelError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut data = self.active_data()?;
        let handle = self.tasks.spawn_on(task, runtime);
        data.aborts.retain(|a| !a.is_finished());
        data.aborts.push(handle.abort_handle());
        Ok(())
    }

    pub(crate) fn remove_child(&self, id: ScopeId) {
        self.data().children.retain(|c| c.id != id);
    }

    /// Children (newest first), then cancel and wait up to the grace period,
    /// abort stragglers, run disposers in reverse. A second call is a no-op.
    pub(crate) fn dispose(self: Arc<Self>, shared: Arc<Shared>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let children = {
                let mut data = self.data();
                if data.state != ScopeState::Active {
                    return;
                }
                data.state = ScopeState::Disposing;
                mem::take(&mut data.children)
            };
            for child in children.into_iter().rev() {
                child.dispose(Arc::clone(&shared)).await;
            }

            self.cancel.cancel();
            self.tasks.close();
            let grace = shared.config.grace;
            if tokio::time::timeout(grace, self.tasks.wait())
                .await
                .is_err()
            {
                let aborts = mem::take(&mut self.data().aborts);
                let aborted = aborts.iter().filter(|a| !a.is_finished()).count();
                aborts.iter().for_each(AbortHandle::abort);
                // Aborts land at the task's next await; don't hang on one that never yields.
                let _ = tokio::time::timeout(grace, self.tasks.wait()).await;
                shared.kernel_emit(
                    "scope.dispose.timeout",
                    self.id,
                    json!({ "plugin": self.manifest.id, "scope": self.id, "name": self.name, "aborted": aborted }),
                );
            }

            let disposers = mem::take(&mut self.data().disposers);
            for disposer in disposers.into_iter().rev() {
                if let Err(panic) = catch_unwind(AssertUnwindSafe(disposer)) {
                    let message = panic_message(&*panic);
                    tracing::error!(plugin = %self.manifest.id, scope = self.id.0, %message, "disposer panicked");
                    shared.kernel_emit(
                        "disposer.panicked",
                        self.id,
                        json!({ "plugin": self.manifest.id, "scope": self.id, "message": message }),
                    );
                }
            }
            self.data().state = ScopeState::Disposed;
        })
    }
}

pub(crate) fn panic_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".to_owned())
}
