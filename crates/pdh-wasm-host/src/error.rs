use std::path::PathBuf;

/// Why a plugin directory could not be turned into a mountable plugin.
/// Loading touches nothing in the kernel, so any of these leaves a running
/// version untouched.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("reading {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid manifest {path}: {message}")]
    Manifest { path: PathBuf, message: String },

    #[error("plugin kind {0:?} is not handled by the WASM host")]
    NotWasm(String),

    #[error("world {0} has no loader yet")]
    UnsupportedWorld(String),

    #[error(
        "capability {0:?} is not supported (expected workspace:ro, workspace:rw, or host:port)"
    )]
    Capability(String),

    #[error("invalid config schema {path}: {message}")]
    Schema { path: PathBuf, message: String },

    #[error("config does not match its schema: {}", .0.join("; "))]
    Config(Vec<String>),

    #[error("compiling component: {0}")]
    Compile(String),

    #[error("component does not satisfy world {world}: {message}")]
    Exports { world: String, message: String },

    #[error("setting up the WASM engine: {0}")]
    Engine(String),
}

impl LoadError {
    pub(crate) fn io(path: impl Into<PathBuf>) -> impl FnOnce(std::io::Error) -> Self {
        let path = path.into();
        move |source| Self::Io { path, source }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error(transparent)]
    Load(#[from] LoadError),

    #[error(transparent)]
    Kernel(#[from] pdh_kernel::KernelError),

    #[error("watching plugin directory: {0}")]
    Watch(#[from] notify::Error),
}
