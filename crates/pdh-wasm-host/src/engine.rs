use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use wasmtime::component::{HasSelf, Linker};
use wasmtime::{Cache, CacheConfig, Config, Engine};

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
    /// Directory for wasmtime's on-disk compilation cache (an absolute
    /// path), so compiled plugins survive a daemon restart. `None` keeps
    /// compiled code in memory only.
    ///
    /// The engine is shared by the whole process and built on first use, so
    /// only the first [`WasmHost::new`] caller's value takes effect.
    /// [`CACHE_ENV`], when set, replaces it.
    pub cache_dir: Option<PathBuf>,
}

/// Overrides [`HostConfig::cache_dir`] for the whole process when set to a
/// non-empty absolute path. The test suites set it (.cargo/config.toml) so
/// every test, each with its own `PDH_HOME`, shares one compilation cache
/// instead of compiling every plugin again.
pub const CACHE_ENV: &str = "PDH_WASM_CACHE";

impl HostConfig {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            default_fuel: 10_000_000_000,
            max_fuel: 100_000_000_000,
            default_memory_mb: 64,
            max_memory_mb: 1024,
            chunk_batch: std::time::Duration::from_millis(50),
            cache_dir: None,
        }
    }
}

/// The process-wide engine and linker: the engine config is the same for
/// every session, and sharing it lets compiled components be reused.
struct Shared {
    engine: Engine,
    linker: Arc<Linker<HostState>>,
}

static SHARED: OnceLock<Shared> = OnceLock::new();

/// The shared engine, built on first use. A failed build is not cached:
/// the next call tries again.
fn shared(cache_dir: Option<&PathBuf>) -> Result<&'static Shared, LoadError> {
    if let Some(shared) = SHARED.get() {
        return Ok(shared);
    }
    let from_env = std::env::var_os(CACHE_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let built = build_shared(from_env.as_ref().or(cache_dir))?;
    // Another thread may have won the race; either engine is equivalent.
    let _ = SHARED.set(built);
    SHARED
        .get()
        .ok_or_else(|| LoadError::Engine("the shared engine was not stored".into()))
}

fn build_shared(cache_dir: Option<&PathBuf>) -> Result<Shared, LoadError> {
    let engine_err = |e: wasmtime::Error| LoadError::Engine(format!("{e:#}"));
    let mut c = Config::new();
    c.wasm_component_model(true)
        .wasm_component_model_async(true)
        .concurrency_support(true)
        .consume_fuel(true);
    if let Some(dir) = cache_dir {
        let mut cache_config = CacheConfig::new();
        cache_config.with_directory(dir);
        match Cache::new(cache_config) {
            Ok(cache) => {
                c.cache(Some(cache));
            }
            Err(error) => tracing::warn!(
                dir = %dir.display(),
                error = %format!("{error:#}"),
                "no on-disk wasm compilation cache"
            ),
        }
    }
    let engine = Engine::new(&c).map_err(engine_err)?;

    let mut linker = Linker::new(&engine);
    // Both WASI versions are linked so std-using guests resolve their
    // imports; what they can reach is still decided by the WasiCtx.
    wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(engine_err)?;
    wasmtime_wasi::p3::add_to_linker(&mut linker).map_err(engine_err)?;
    // HTTP is linked for every plugin; the `net` capability gates each request.
    wasmtime_wasi_http::p2::add_only_http_to_linker_async(&mut linker).map_err(engine_err)?;
    wasmtime_wasi_http::p3::add_to_linker(&mut linker).map_err(engine_err)?;
    pdh_wit::tool::ToolPlugin::add_to_linker::<HostState, HasSelf<HostState>>(&mut linker, |s| s)
        .map_err(engine_err)?;
    Ok(Shared {
        engine,
        linker: Arc::new(linker),
    })
}

/// A wasmtime engine and linker shared by every WASM plugin in the process,
/// with this host's own settings (workspace, limits). Cheap to clone.
#[derive(Clone)]
pub struct WasmHost {
    pub(crate) engine: Engine,
    pub(crate) linker: Arc<Linker<HostState>>,
    pub(crate) config: Arc<HostConfig>,
}

impl WasmHost {
    pub fn new(config: HostConfig) -> Result<Self, LoadError> {
        let shared = shared(config.cache_dir.as_ref())?;
        Ok(Self {
            engine: shared.engine.clone(),
            linker: Arc::clone(&shared.linker),
            config: Arc::new(config),
        })
    }

    pub fn config(&self) -> &HostConfig {
        &self.config
    }
}
