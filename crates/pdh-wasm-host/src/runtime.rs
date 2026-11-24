//! Pieces every world adapter shares: store setup, lazy instances,
//! cancellation and draining guest streams and futures.

use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};

use pdh_kernel::{BoxFuture, Context, ServiceError};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use wasmtime::component::{
    FutureConsumer, Lift, ResourceTable, Source, StreamConsumer, StreamResult,
};
use wasmtime::{Store, StoreContextMut, StoreLimitsBuilder};
use wasmtime_wasi_http::WasiHttpCtx;

use crate::LoadedPlugin;
use crate::state::{HostState, HttpGate};

/// A component instance with the world's typed bindings.
pub(crate) struct Instance<B> {
    pub(crate) store: Store<HostState>,
    pub(crate) bindings: B,
}

pub(crate) fn failed(context: &str) -> impl FnOnce(wasmtime::Error) -> ServiceError + '_ {
    move |e| ServiceError::Failed(format!("{context}: {e:#}"))
}

pub(crate) fn new_store(
    loaded: &LoadedPlugin,
    ctx: &Context,
) -> Result<Store<HostState>, ServiceError> {
    let wasi = loaded
        .grants
        .wasi_ctx()
        .map_err(|e| ServiceError::Failed(e.to_string()))?;
    let state = HostState {
        ctx: ctx.clone(),
        config: loaded.config.clone(),
        exec: loaded.grants.exec,
        cause: None,
        log: loaded
            .grants
            .log
            .then(|| loaded.options.log.clone())
            .flatten(),
        session: loaded.options.session.clone().unwrap_or_default(),
        workspace: Some(loaded.host.config.workspace.to_string_lossy().into_owned())
            .filter(|w| !w.is_empty()),
        wasi,
        http: WasiHttpCtx::new(),
        http_gate: HttpGate::new(
            loaded.grants.net.clone(),
            loaded.grants.net_public_only,
            loaded.options.resolver.clone(),
        ),
        table: ResourceTable::new(),
        limits: StoreLimitsBuilder::new()
            .memory_size(loaded.memory_bytes)
            .build(),
    };
    let mut store = Store::new(&loaded.host.engine, state);
    store.limiter(|s| &mut s.limits);
    store
        .set_fuel(loaded.fuel)
        .map_err(failed("setting fuel"))?;
    Ok(store)
}

/// The locked instance slot for one call. If the call does not reach
/// [`CallSlot::done`] (its future was dropped by a cancelled turn, or it
/// failed part-way), the instance is discarded: a store abandoned mid-call
/// cannot be re-entered safely, and plugin state lives in the log anyway.
/// The next call instantiates a fresh one.
pub(crate) struct CallSlot<'a, B> {
    guard: tokio::sync::MutexGuard<'a, Option<Instance<B>>>,
    done: bool,
}

impl<'a, B> CallSlot<'a, B> {
    pub(crate) fn new(guard: tokio::sync::MutexGuard<'a, Option<Instance<B>>>) -> Self {
        Self { guard, done: false }
    }

    /// The call completed; keep the instance for the next one.
    pub(crate) fn done(&mut self) {
        self.done = true;
    }
}

impl<B> std::ops::Deref for CallSlot<'_, B> {
    type Target = Option<Instance<B>>;
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<B> std::ops::DerefMut for CallSlot<'_, B> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl<B> Drop for CallSlot<'_, B> {
    fn drop(&mut self) {
        if !self.done {
            *self.guard = None;
        }
    }
}

/// Locks the service's instance slot, instantiating on first use, and
/// refills fuel for the call. Evaluates to a [`CallSlot`].
macro_rules! instance {
    ($service:expr, $pre:expr) => {{
        let mut slot = $service.instance.lock().await;
        if slot.is_none() {
            let mut store = $crate::runtime::new_store(&$service.loaded, &$service.ctx)?;
            let bindings = $pre
                .instantiate_async(&mut store)
                .await
                .map_err($crate::runtime::failed("instantiating"))?;
            *slot = Some($crate::runtime::Instance { store, bindings });
        }
        if let Some(instance) = slot.as_mut() {
            instance
                .store
                .set_fuel($service.loaded.fuel)
                .map_err($crate::runtime::failed("setting fuel"))?;
        }
        $crate::runtime::CallSlot::new(slot)
    }};
}
pub(crate) use instance;

/// Runs a service call unless the plugin's scope is disposed first, in which
/// case the call ends with `aborted_by_reload`.
pub(crate) fn guarded<'a>(
    ctx: &Context,
    call: impl Future<Output = Result<Value, ServiceError>> + Send + 'a,
) -> BoxFuture<'a, Result<Value, ServiceError>> {
    let cancel = ctx.cancel_token();
    Box::pin(async move {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(ServiceError::Failed("aborted_by_reload".into())),
            result = call => result,
        }
    })
}

/// Forwards every item a guest writes to a stream; dropped (closing the
/// channel) when the guest closes its end.
pub(crate) struct ChannelSink<T>(pub(crate) mpsc::UnboundedSender<T>);

impl<T, D> StreamConsumer<D> for ChannelSink<T>
where
    T: Lift + Send + Sync + 'static,
    D: 'static,
{
    type Item = T;

    fn poll_consume(
        self: Pin<&mut Self>,
        _cx: &mut TaskContext<'_>,
        mut store: StoreContextMut<D>,
        mut source: Source<'_, T>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let available = source.remaining(&mut store);
        if available == 0 {
            return Poll::Ready(Ok(if finish {
                StreamResult::Cancelled
            } else {
                StreamResult::Completed
            }));
        }
        let mut items = Vec::with_capacity(available);
        source.read(&mut store, &mut items)?;
        for item in items {
            if self.0.send(item).is_err() {
                return Poll::Ready(Ok(StreamResult::Dropped));
            }
        }
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

/// Receives the single value a guest writes to a future.
pub(crate) struct OnceSink<T>(pub(crate) Option<oneshot::Sender<T>>);

impl<T, D> FutureConsumer<D> for OnceSink<T>
where
    T: Lift + Send + Sync + 'static,
    D: 'static,
{
    type Item = T;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        _cx: &mut TaskContext<'_>,
        mut store: StoreContextMut<D>,
        mut source: Source<'_, T>,
        _finish: bool,
    ) -> Poll<wasmtime::Result<()>> {
        let mut value = None;
        source.read(&mut store, &mut value)?;
        if let (Some(value), Some(tx)) = (value, self.0.take()) {
            let _ = tx.send(value);
        }
        Poll::Ready(Ok(()))
    }
}

/// Text that should be JSON: parsed if it is, kept as a string if not.
pub(crate) fn parse_or_string(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
}

pub(crate) fn bad_args(message: impl Into<String>) -> ServiceError {
    ServiceError::Failed(message.into())
}
