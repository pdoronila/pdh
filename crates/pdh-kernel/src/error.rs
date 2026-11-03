use pdh_log::ScopeId;

use crate::{PluginId, ServiceName};

/// Error type plugins return from [`crate::Plugin::apply`].
pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

#[derive(Debug, thiserror::Error)]
pub enum KernelError {
    #[error("invalid service name {0:?}: expected name@major, e.g. model@1")]
    InvalidServiceName(String),

    #[error("invalid topic {0:?}: expected dotted segments of [A-Za-z0-9_-]")]
    InvalidTopic(String),

    #[error("invalid topic pattern {0:?}: expected a topic, prefix.*, or *")]
    InvalidPattern(String),

    #[error("plugin {0} is already mounted")]
    DuplicatePlugin(PluginId),

    #[error("plugin {0} is not mounted")]
    UnknownPlugin(PluginId),

    #[error("service {service} is already provided by {existing}")]
    ServiceConflict {
        service: ServiceName,
        existing: PluginId,
    },

    #[error("dependency cycle: {}", .path.join(" -> "))]
    Cycle { path: Vec<String> },

    #[error("plugin {plugin} does not declare {service} under {section}")]
    Undeclared {
        plugin: PluginId,
        service: ServiceName,
        section: &'static str,
    },

    #[error("services can only be provided from a plugin's root context")]
    ChildProvide,

    #[error("only child contexts can be disposed directly")]
    RootDispose,

    #[error("scope {0:?} is closed")]
    ScopeClosed(ScopeId),

    #[error("the kernel must be started inside a tokio runtime")]
    NoRuntime,

    #[error("the kernel has shut down")]
    Shutdown,

    #[error(transparent)]
    Log(#[from] pdh_log::LogError),
}

/// Error returned by [`crate::ServiceObj::call`].
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("unknown method {0:?}")]
    UnknownMethod(String),

    #[error("{0}")]
    Failed(String),
}
