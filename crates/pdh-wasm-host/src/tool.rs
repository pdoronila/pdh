use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

use pdh_kernel::{BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceObj};
use pdh_wit::tool::ToolPlugin;
use pdh_wit::types::{ToolCall, ToolResult, ToolSpec};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};
use wasmtime::component::{FutureConsumer, ResourceTable, Source, StreamConsumer, StreamResult};
use wasmtime::{Store, StoreContextMut, StoreLimitsBuilder};

use crate::LoadedPlugin;
use crate::state::HostState;

/// A `tool-plugin` component as a kernel plugin. Each mount gets a fresh
/// instance, provided as every service in the manifest's `provide`.
pub(crate) struct WasmToolPlugin {
    loaded: Arc<LoadedPlugin>,
}

impl WasmToolPlugin {
    pub(crate) fn new(loaded: LoadedPlugin) -> Self {
        Self {
            loaded: Arc::new(loaded),
        }
    }
}

impl Plugin for WasmToolPlugin {
    fn manifest(&self) -> &Manifest {
        &self.loaded.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let grants = &self.loaded.grants;
        ctx.emit(
            "plugin.capabilities",
            json!({
                "workspace": grants.workspace.as_ref().map(|(_, perms)| format!("{perms:?}")),
                "net": grants.net.len(),
                "exec": grants.exec,
            }),
        )?;
        let service = Arc::new(ToolService {
            loaded: Arc::clone(&self.loaded),
            ctx: ctx.clone(),
            instance: Mutex::new(None),
        });
        for name in &self.loaded.manifest.provide {
            ctx.provide(name.clone(), Arc::clone(&service) as Arc<dyn ServiceObj>)?;
        }
        Ok(())
    }
}

struct Instance {
    store: Store<HostState>,
    bindings: ToolPlugin,
}

/// `specs` and `invoke` over the component. Calls are serialized per
/// instance; the instance is created on first use, inside the caller's task.
struct ToolService {
    loaded: Arc<LoadedPlugin>,
    ctx: Context,
    instance: Mutex<Option<Instance>>,
}

impl ServiceObj for ToolService {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            let cancel = self.ctx.cancel_token();
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(ServiceError::Failed("aborted_by_reload".into())),
                result = self.dispatch(method, args) => result,
            }
        })
    }
}

fn failed(context: &str) -> impl FnOnce(wasmtime::Error) -> ServiceError + '_ {
    move |e| ServiceError::Failed(format!("{context}: {e:#}"))
}

impl ToolService {
    async fn dispatch(&self, method: &str, args: Value) -> Result<Value, ServiceError> {
        let mut slot = self.instance.lock().await;
        if slot.is_none() {
            *slot = Some(self.instantiate().await?);
        }
        let Some(Instance { store, bindings }) = slot.as_mut() else {
            return Err(ServiceError::Failed("instance unavailable".into()));
        };
        store
            .set_fuel(self.loaded.fuel)
            .map_err(failed("setting fuel"))?;
        let tool = bindings.pdh_core_tool();
        match method {
            "specs" => {
                let specs = tool
                    .call_specs(&mut *store)
                    .await
                    .map_err(failed("specs"))?;
                Ok(Value::Array(specs.iter().map(spec_json).collect()))
            }
            "invoke" => {
                let call = tool_call(&args)?;
                let call_id = call.call_id.clone();
                let ctx = self.ctx.clone();
                store
                    .run_concurrent(async |accessor| {
                        let (stream, future) = tool
                            .call_invoke(accessor, call)
                            .await
                            .map_err(failed("invoke"))?;
                        let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel();
                        let (result_tx, result_rx) = oneshot::channel();
                        accessor
                            .with(|mut access| {
                                stream.pipe(&mut access, ChunkSink(chunk_tx))?;
                                future.pipe(&mut access, ResultSink(Some(result_tx)))
                            })
                            .map_err(failed("reading invoke output"))?;
                        let mut chunks = Vec::new();
                        while let Some(text) = chunk_rx.recv().await {
                            let payload =
                                json!({ "call_id": call_id, "seq": chunks.len(), "text": text });
                            ctx.emit("tool.output.chunk", payload)
                                .map_err(|e| ServiceError::Failed(e.to_string()))?;
                            chunks.push(text);
                        }
                        let result = result_rx.await.unwrap_or_else(|_| {
                            ToolResult::Error("tool dropped its result".into())
                        });
                        Ok(json!({ "result": result_json(result), "chunks": chunks }))
                    })
                    .await
                    .map_err(failed("invoke"))?
            }
            other => Err(ServiceError::UnknownMethod(other.to_owned())),
        }
    }

    async fn instantiate(&self) -> Result<Instance, ServiceError> {
        let loaded = &self.loaded;
        let wasi = loaded
            .grants
            .wasi_ctx()
            .map_err(|e| ServiceError::Failed(e.to_string()))?;
        let state = HostState {
            ctx: self.ctx.clone(),
            config: loaded.config.clone(),
            wasi,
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
        let bindings = loaded
            .pre
            .instantiate_async(&mut store)
            .await
            .map_err(failed("instantiating"))?;
        Ok(Instance { store, bindings })
    }
}

fn tool_call(args: &Value) -> Result<ToolCall, ServiceError> {
    let field = |name: &str| {
        args[name]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| ServiceError::Failed(format!("invoke needs a string `{name}`")))
    };
    Ok(ToolCall {
        call_id: field("call_id")?,
        name: field("name")?,
        input: args
            .get("input")
            .cloned()
            .unwrap_or(Value::Null)
            .to_string(),
    })
}

fn spec_json(spec: &ToolSpec) -> Value {
    json!({
        "name": spec.name,
        "description": spec.description,
        "input_schema": parse_or_string(&spec.input_schema),
    })
}

fn result_json(result: ToolResult) -> Value {
    match result {
        ToolResult::Ok(output) => json!({ "status": "ok", "output": parse_or_string(&output) }),
        ToolResult::Error(message) => json!({ "status": "error", "message": message }),
        ToolResult::Denied(message) => json!({ "status": "denied", "message": message }),
    }
}

fn parse_or_string(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
}

/// Forwards every chunk the guest writes; dropped (closing the channel)
/// when the guest closes its end.
struct ChunkSink(mpsc::UnboundedSender<String>);

impl<D: 'static> StreamConsumer<D> for ChunkSink {
    type Item = String;

    fn poll_consume(
        self: Pin<&mut Self>,
        _cx: &mut TaskContext<'_>,
        mut store: StoreContextMut<D>,
        mut source: Source<'_, String>,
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

struct ResultSink(Option<oneshot::Sender<ToolResult>>);

impl<D: 'static> FutureConsumer<D> for ResultSink {
    type Item = ToolResult;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        _cx: &mut TaskContext<'_>,
        mut store: StoreContextMut<D>,
        mut source: Source<'_, ToolResult>,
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
