use std::fmt;

use pdh_log::PluginRef;
use serde::{Deserialize, Serialize};

use crate::{BoxError, Context, ProviderRef, ServiceName};

/// A plugin's stable id, e.g. `pdh.tool.shell`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PluginId(pub String);

impl PluginId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PluginId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for PluginId {
    fn from(id: &str) -> Self {
        Self::new(id)
    }
}

impl From<String> for PluginId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

/// What a plugin is and which services it provides, requires and optionally
/// uses. Hosts build this from `pdh-plugin.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub id: PluginId,
    pub version: String,
    #[serde(default)]
    pub provide: Vec<ServiceName>,
    #[serde(default)]
    pub require: Vec<ServiceName>,
    #[serde(default)]
    pub optional: Vec<ServiceName>,
    /// Set by the host from the loaded artifact; `None` for native plugins.
    #[serde(skip)]
    pub artifact_hash: Option<[u8; 32]>,
}

impl Manifest {
    pub fn new(id: impl Into<PluginId>, version: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            version: version.into(),
            provide: Vec::new(),
            require: Vec::new(),
            optional: Vec::new(),
            artifact_hash: None,
        }
    }

    pub fn provides(mut self, service: ServiceName) -> Self {
        self.provide.push(service);
        self
    }

    pub fn requires(mut self, service: ServiceName) -> Self {
        self.require.push(service);
        self
    }

    pub fn optionally(mut self, service: ServiceName) -> Self {
        self.optional.push(service);
        self
    }

    pub fn plugin_ref(&self) -> PluginRef {
        PluginRef {
            id: self.id.0.clone(),
            version: self.version.clone(),
            artifact_hash: self.artifact_hash,
        }
    }

    pub(crate) fn provider_ref(&self) -> ProviderRef {
        ProviderRef {
            plugin: self.id.clone(),
            version: self.version.clone(),
            artifact_hash: self.artifact_hash.map(hex::encode),
        }
    }
}

/// A plugin as the kernel sees it, whatever host it runs in.
///
/// `apply` may be called again after the plugin is disposed (remount), each
/// time with a fresh [`Context`]. It is synchronous: start async work with
/// [`Context::spawn`].
pub trait Plugin: Send + Sync + 'static {
    fn manifest(&self) -> &Manifest;
    fn apply(&self, ctx: &Context) -> Result<(), BoxError>;
}
