use std::sync::Arc;

use pdh_kernel::{Context, ServiceName};
use pdh_wit::{host, types};
use serde_json::{Value, json};
use wasmtime::StoreLimits;
use wasmtime::component::{Accessor, HasSelf, ResourceTable};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};
use wasmtime_wasi_http::{
    Error as HttpError, RequestOptions, WasiBody, WasiHttpCtx, WasiHttpCtxView, WasiHttpHooks,
    WasiHttpView,
};

use crate::caps::NetRule;

/// Per-store data for one plugin instance. Guest calls to `pdh:core/host`
/// land here and go through the plugin's kernel [`Context`].
pub(crate) struct HostState {
    pub(crate) ctx: Context,
    pub(crate) config: String,
    pub(crate) exec: bool,
    /// Seq of the event that caused the current call (e.g. `tool.call.started`);
    /// forwarded to nested `call-service` calls that don't set their own.
    pub(crate) cause: Option<u64>,
    pub(crate) wasi: WasiCtx,
    pub(crate) http: WasiHttpCtx,
    pub(crate) http_gate: HttpGate,
    pub(crate) table: ResourceTable,
    pub(crate) limits: StoreLimits,
}

impl WasiView for HostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl WasiHttpView for HostState {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.http,
            table: &mut self.table,
            hooks: &mut self.http_gate,
        }
    }
}

/// Lets outgoing HTTP through only to authorities the manifest's `net`
/// capability lists.
pub(crate) struct HttpGate(pub(crate) Arc<Vec<NetRule>>);

type SendResult = Box<
    dyn Future<
            Output = Result<
                (
                    http::Response<WasiBody>,
                    Box<dyn Future<Output = Result<(), HttpError>> + Send>,
                ),
                HttpError,
            >,
        > + Send,
>;

impl WasiHttpHooks for HttpGate {
    fn send_request(
        &mut self,
        request: http::Request<WasiBody>,
        options: Option<RequestOptions>,
        fut: Box<dyn Future<Output = Result<(), HttpError>> + Send>,
    ) -> SendResult {
        drop(fut);
        let uri = request.uri();
        let https = uri.scheme_str() == Some("https");
        let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
        let allowed = uri
            .host()
            .is_some_and(|host| self.0.iter().any(|rule| rule.matches_authority(host, port)));
        if !allowed {
            tracing::warn!(uri = %uri, "outgoing HTTP denied by capabilities");
            return Box::new(async { Err(HttpError::HttpRequestDenied) });
        }
        Box::new(async move {
            let (response, io) = wasmtime_wasi_http::default_send_request(request, options).await?;
            let response = response.map(http_body_util_boxed);
            Ok((
                response,
                Box::new(io) as Box<dyn Future<Output = Result<(), HttpError>> + Send>,
            ))
        })
    }
}

fn http_body_util_boxed<B>(body: B) -> WasiBody
where
    B: http_body::Body<Data = bytes::Bytes, Error = HttpError> + Send + 'static,
{
    http_body_util::BodyExt::boxed_unsync(body)
}

impl types::Host for HostState {}

impl host::Host for HostState {
    fn emit(&mut self, topic: String, payload: String) {
        // Guests promise JSON; keep a malformed payload visible rather than drop it.
        let payload = serde_json::from_str(&payload).unwrap_or(Value::String(payload));
        if let Err(error) = self.ctx.emit(&topic, payload) {
            tracing::warn!(plugin = %self.ctx.plugin_id(), %topic, %error, "guest emit rejected");
        }
    }

    fn log(&mut self, level: String, msg: String) {
        let plugin = self.ctx.plugin_id();
        match level.as_str() {
            "error" => tracing::error!(%plugin, "{msg}"),
            "warn" => tracing::warn!(%plugin, "{msg}"),
            "debug" => tracing::debug!(%plugin, "{msg}"),
            "trace" => tracing::trace!(%plugin, "{msg}"),
            _ => tracing::info!(%plugin, "{msg}"),
        }
        if let Err(error) = self
            .ctx
            .emit("plugin.log", json!({ "level": level, "msg": msg }))
        {
            tracing::warn!(%plugin, %error, "could not log guest message");
        }
    }

    fn config(&mut self) -> String {
        self.config.clone()
    }
}

impl host::HostWithStore<HostState> for HasSelf<HostState> {
    /// Only services the manifest declares under `require`/`optional` are
    /// reachable (`Context::inject` enforces that); `exec@*` and `sandbox@*`
    /// additionally need the `exec` capability.
    async fn call_service(
        accessor: &Accessor<HostState, Self>,
        service: String,
        method: String,
        args: String,
    ) -> Result<String, String> {
        let (ctx, exec, cause) = accessor.with(|mut access| {
            let state = access.get();
            (state.ctx.clone(), state.exec, state.cause)
        });
        let name = ServiceName::new(service).map_err(|e| e.to_string())?;
        if !exec && (name.as_str().starts_with("exec@") || name.as_str().starts_with("sandbox@")) {
            return Err(format!("{name} needs the exec capability"));
        }
        let target = ctx
            .inject(&name)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no provider for {name}"))?;
        let mut args: Value =
            serde_json::from_str(&args).map_err(|e| format!("args are not JSON: {e}"))?;
        if let (Some(cause), Some(obj)) = (cause, args.as_object_mut()) {
            obj.entry("cause").or_insert(cause.into());
        }
        let out = target
            .call(&method, args)
            .await
            .map_err(|e| e.to_string())?;
        Ok(out.to_string())
    }
}
