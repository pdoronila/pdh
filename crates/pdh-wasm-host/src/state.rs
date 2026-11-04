use pdh_kernel::{Context, ServiceName};
use pdh_wit::{host, types};
use serde_json::{Value, json};
use wasmtime::StoreLimits;
use wasmtime::component::{Accessor, HasSelf, ResourceTable};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};

/// Per-store data for one plugin instance. Guest calls to `pdh:core/host`
/// land here and go through the plugin's kernel [`Context`].
pub(crate) struct HostState {
    pub(crate) ctx: Context,
    pub(crate) config: String,
    pub(crate) wasi: WasiCtx,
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
    /// reachable; `Context::inject` enforces that.
    async fn call_service(
        accessor: &Accessor<HostState, Self>,
        service: String,
        method: String,
        args: String,
    ) -> Result<String, String> {
        let ctx = accessor.with(|mut access| access.get().ctx.clone());
        let name = ServiceName::new(service).map_err(|e| e.to_string())?;
        let target = ctx
            .inject(&name)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no provider for {name}"))?;
        let args: Value =
            serde_json::from_str(&args).map_err(|e| format!("args are not JSON: {e}"))?;
        let out = target
            .call(&method, args)
            .await
            .map_err(|e| e.to_string())?;
        Ok(out.to_string())
    }
}
