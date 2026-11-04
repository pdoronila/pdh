use std::path::PathBuf;
use std::sync::Arc;

use wasmtime::component::{HasSelf, Linker};
use wasmtime::{Config, Engine};

use crate::LoadError;
use crate::state::HostState;

/// Host-wide settings. Per-plugin `[limits]` are clamped to the maximums.
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// Directory granted to plugins with an `fs` capability.
    pub workspace: PathBuf,
    pub default_fuel: u64,
    pub max_fuel: u64,
    pub default_memory_mb: u64,
    pub max_memory_mb: u64,
    /// How long streamed model text is collected into one `model.chunk`
    /// event; zero logs every chunk on its own.
    pub chunk_batch: std::time::Duration,
}

impl HostConfig {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            default_fuel: 10_000_000_000,
            max_fuel: 100_000_000_000,
            default_memory_mb: 64,
            max_memory_mb: 1024,
            chunk_batch: std::time::Duration::from_millis(50),
        }
    }
}

/// A wasmtime engine and linker shared by every WASM plugin. Cheap to clone.
#[derive(Clone)]
pub struct WasmHost {
    pub(crate) engine: Engine,
    pub(crate) linker: Arc<Linker<HostState>>,
    pub(crate) config: Arc<HostConfig>,
}

impl WasmHost {
    pub fn new(config: HostConfig) -> Result<Self, LoadError> {
        let engine_err = |e: wasmtime::Error| LoadError::Engine(format!("{e:#}"));
        let mut c = Config::new();
        c.wasm_component_model(true)
            .wasm_component_model_async(true)
            .concurrency_support(true)
            .consume_fuel(true);
        let engine = Engine::new(&c).map_err(engine_err)?;

        let mut linker = Linker::new(&engine);
        // Both WASI versions are linked so std-using guests resolve their
        // imports; what they can reach is still decided by the WasiCtx.
        wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(engine_err)?;
        wasmtime_wasi::p3::add_to_linker(&mut linker).map_err(engine_err)?;
        // HTTP is linked for every plugin; the `net` capability gates each request.
        wasmtime_wasi_http::p2::add_only_http_to_linker_async(&mut linker).map_err(engine_err)?;
        wasmtime_wasi_http::p3::add_to_linker(&mut linker).map_err(engine_err)?;
        pdh_wit::tool::ToolPlugin::add_to_linker::<HostState, HasSelf<HostState>>(
            &mut linker,
            |s| s,
        )
        .map_err(engine_err)?;

        Ok(Self {
            engine,
            linker: Arc::new(linker),
            config: Arc::new(config),
        })
    }

    pub fn config(&self) -> &HostConfig {
        &self.config
    }
}
