use std::fmt;
use std::path::Path;

use pdh_kernel::{Manifest, ServiceName};
use serde::Deserialize;

use crate::LoadError;

pub(crate) const MANIFEST_FILE: &str = "pdh-plugin.toml";

/// `pdh-plugin.toml`, as shipped next to a plugin's artifact.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    pub plugin: PluginSection,
    #[serde(default)]
    pub services: Services,
    #[serde(default)]
    pub capabilities: Capabilities,
    #[serde(default)]
    pub config: ConfigSection,
    #[serde(default)]
    pub limits: Limits,
    /// Where a `ui-plugin`'s views go (docs/adr/0014).
    #[serde(default)]
    pub ui: UiSection,
    /// Bus events a `service-plugin` receives (docs/adr/0015).
    #[serde(default)]
    pub events: EventsSection,
}

/// `[events]`: topics delivered to a `service-plugin` as
/// `call("event", {seq, ts, topic, source, payload})`, live and in order.
/// Other worlds ignore it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsSection {
    /// Topic globs (`*` matches any run of characters).
    #[serde(default)]
    pub subscribe: Vec<String>,
}

/// `[ui.views.<view>]`: placement hints for clients.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiSection {
    #[serde(default)]
    pub views: std::collections::BTreeMap<String, ViewMeta>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewMeta {
    /// `right` (default), `bottom`, `status` or `main`; clients put unknown regions
    /// on the right.
    pub region: Option<String>,
    /// Tab title; defaults to the view id.
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginSection {
    pub id: String,
    pub version: String,
    pub kind: Kind,
    /// Artifact path, relative to the manifest.
    pub artifact: String,
    pub world: World,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Wasm,
    Process,
    Native,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum World {
    ToolPlugin,
    ModelPlugin,
    PolicyPlugin,
    LoopPlugin,
    UiPlugin,
    PromptPlugin,
    CommandPlugin,
    ServicePlugin,
}

impl fmt::Display for World {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ToolPlugin => "tool-plugin",
            Self::ModelPlugin => "model-plugin",
            Self::PolicyPlugin => "policy-plugin",
            Self::LoopPlugin => "loop-plugin",
            Self::UiPlugin => "ui-plugin",
            Self::PromptPlugin => "prompt-plugin",
            Self::CommandPlugin => "command-plugin",
            Self::ServicePlugin => "service-plugin",
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Services {
    #[serde(default)]
    pub provide: Vec<ServiceName>,
    #[serde(default)]
    pub require: Vec<ServiceName>,
    #[serde(default)]
    pub optional: Vec<ServiceName>,
}

/// What the host may grant. Everything is denied by default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    /// `workspace:ro` or `workspace:rw`; `dirs:ro` (the profile's `dirs`);
    /// `data:rw` (the plugin's own folder at `/data`).
    #[serde(default)]
    pub fs: Vec<String>,
    /// `host:port` entries; `*` matches any host or port.
    #[serde(default)]
    pub net: Vec<String>,
    /// With `net`, outgoing HTTP is also refused to any address that is not
    /// public (loopback, private, link-local, metadata, ...), judged on the
    /// addresses the host resolves and connects to (ADR 0028). A profile
    /// lifts it for one plugin with `private_net = true`.
    #[serde(default)]
    pub net_public_only: bool,
    /// Ceiling of env var name globs (`*` wildcard) a profile may grant.
    #[serde(default)]
    pub env: Vec<String>,
    /// WASI cannot spawn processes; this allows calling `exec@*` /
    /// `sandbox@*` services instead (see ADR 0003).
    #[serde(default)]
    pub exec: bool,
    /// Allows reading the session's events with `read-log`.
    #[serde(default)]
    pub log: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigSection {
    /// JSON Schema path, relative to the manifest.
    pub schema: Option<String>,
}

/// Per-plugin resource limits, clamped to the host's maximums.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// Fuel available to each call into the plugin.
    pub fuel: Option<u64>,
    pub memory_mb: Option<u64>,
}

impl PluginManifest {
    pub fn parse(text: &str, path: &Path) -> Result<Self, LoadError> {
        toml::from_str(text).map_err(|e| LoadError::Manifest {
            path: path.to_owned(),
            message: e.to_string(),
        })
    }

    pub fn read(dir: &Path) -> Result<Self, LoadError> {
        let path = dir.join(MANIFEST_FILE);
        let text = std::fs::read_to_string(&path).map_err(LoadError::io(&path))?;
        Self::parse(&text, &path)
    }

    /// The kernel's view: id, version, services and the artifact hash.
    pub fn kernel_manifest(&self, artifact_hash: [u8; 32]) -> Manifest {
        let mut manifest = Manifest::new(self.plugin.id.as_str(), self.plugin.version.as_str());
        manifest.provide = self.services.provide.clone();
        manifest.require = self.services.require.clone();
        manifest.optional = self.services.optional.clone();
        manifest.artifact_hash = Some(artifact_hash);
        manifest
    }
}
