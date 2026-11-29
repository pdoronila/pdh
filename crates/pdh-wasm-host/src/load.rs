use std::path::{Path, PathBuf};
use std::sync::Arc;

use pdh_kernel::{Manifest, Plugin};
use serde_json::Value;

use crate::caps::Grants;
use crate::manifest::{Kind, PluginManifest, World};
use crate::plugin::WasmPlugin;
use crate::state::HostState;
use crate::{LoadError, WasmHost};

/// The world-specific pre-instantiated component.
pub(crate) enum Pre {
    Tool(pdh_wit::tool::ToolPluginPre<HostState>),
    Model(pdh_wit::model::ModelPluginPre<HostState>),
    Policy(pdh_wit::policy::PolicyPluginPre<HostState>),
    Loop(pdh_wit::agent_loop::LoopPluginPre<HostState>),
    Ui(pdh_wit::ui::UiPluginPre<HostState>),
    Prompt(pdh_wit::prompt::PromptPluginPre<HostState>),
    Command(pdh_wit::command::CommandPluginPre<HostState>),
    Service(pdh_wit::service::ServicePluginPre<HostState>),
}

/// The session's events so far that `keep` accepts, for replaying into a UI
/// plugin at mount, and the newest seq read (kept or not). The daemon
/// flushes the log before reading it, and hydrates only kept events.
pub type HistoryFn = dyn Fn(&dyn Fn(&pdh_kernel::Event) -> bool) -> HistoryRead + Send + Sync;

#[derive(Clone)]
pub struct History(pub std::sync::Arc<HistoryFn>);

/// What a [`History`] read returns.
#[derive(Debug, Default)]
pub struct HistoryRead {
    pub events: Vec<pdh_kernel::Event>,
    pub last: Option<u64>,
}

impl std::fmt::Debug for History {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("History(..)")
    }
}

/// The session's log, read by guests with `read-log` (the `log` capability).
pub trait LogSource: Send + Sync {
    /// Events after seq `after` (all with `None`) for which `keep(topic)`
    /// holds, in log order, and the newest seq read (kept or not). Every
    /// event emitted before the call is included.
    fn read(&self, after: Option<u64>, keep: &dyn Fn(&str) -> bool) -> Result<LogRead, String>;
}

/// What a [`LogSource::read`] returns.
#[derive(Debug, Default)]
pub struct LogRead {
    pub events: Vec<std::sync::Arc<pdh_kernel::Event>>,
    /// The newest seq the read covered; `None` for an empty log.
    pub last: Option<u64>,
}

/// A shared [`LogSource`].
#[derive(Clone)]
pub struct SessionLog(pub std::sync::Arc<dyn LogSource>);

impl std::fmt::Debug for SessionLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionLog(..)")
    }
}

/// What the profile supplies when loading a plugin.
#[derive(Debug, Clone, Default)]
pub struct LoadOptions {
    /// Plugin config, validated against the manifest's schema.
    pub config: Value,
    /// Env var names to pass in; each must match the manifest's `env` ceiling.
    pub env: Vec<String>,
    /// For UI plugins: the session's events so far (flushed first), replayed
    /// into the plugin when it mounts.
    pub history: Option<History>,
    /// Values for those names; a name missing here falls back to the
    /// process environment. The daemon fills this from the client that
    /// created the session.
    pub env_values: std::collections::BTreeMap<String, String>,
    /// Provide this service instead of the manifest's (one model plugin of
    /// several behind the router: `model-provider@1`).
    pub provide_as: Option<pdh_kernel::ServiceName>,
    /// The profile slot: names the provider in `model.*` events and `info`.
    pub label: Option<String>,
    /// Host directories granted read-only (`/dirs/<i>`; see [`Grants`]).
    pub dirs: Vec<PathBuf>,
    /// The plugin's writable folder (`/data`), if its manifest allows one.
    pub data: Option<PathBuf>,
    /// The session's log, for plugins with the `log` capability.
    pub log: Option<SessionLog>,
    /// The session id guests see in `session-info`.
    pub session: Option<String>,
    /// The profile's `private_net = true`: a plugin whose manifest says
    /// `net_public_only` may reach private addresses anyway (ADR 0028).
    pub private_net: bool,
    /// Resolves names for `net_public_only` checks; the system resolver when
    /// `None`. Tests inject their own.
    pub resolver: Option<crate::ssrf::SharedResolver>,
}

impl From<Value> for LoadOptions {
    fn from(config: Value) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }
}

/// A validated, compiled plugin that has not touched the kernel yet.
pub struct LoadedPlugin {
    pub(crate) host: WasmHost,
    pub(crate) dir: PathBuf,
    pub(crate) file: PluginManifest,
    pub(crate) manifest: Manifest,
    pub(crate) pre: Pre,
    pub(crate) options: LoadOptions,
    pub(crate) config: String,
    pub(crate) grants: Grants,
    pub(crate) fuel: u64,
    pub(crate) memory_bytes: usize,
}

impl std::fmt::Debug for LoadedPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedPlugin")
            .field("id", &self.manifest.id)
            .field("version", &self.manifest.version)
            .field("world", &self.file.plugin.world)
            .field("artifact_hash", &hex::encode(self.artifact_hash()))
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl LoadedPlugin {
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn file(&self) -> &PluginManifest {
        &self.file
    }

    pub fn artifact_hash(&self) -> [u8; 32] {
        self.manifest.artifact_hash.unwrap_or_default()
    }

    pub fn grants(&self) -> &Grants {
        &self.grants
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The options it was loaded with, for reloading it the same way.
    pub fn options(&self) -> &LoadOptions {
        &self.options
    }

    /// Fuel per call and memory cap, after clamping to the host maximums.
    pub fn limits(&self) -> (u64, usize) {
        (self.fuel, self.memory_bytes)
    }

    pub fn into_plugin(self) -> Arc<dyn Plugin> {
        Arc::new(WasmPlugin::new(self))
    }
}

impl WasmHost {
    /// Reads, validates and compiles the plugin in `dir`. Runs no guest code
    /// and changes nothing outside the returned value.
    ///
    /// Compiling is CPU-heavy; call from a blocking context.
    pub fn load(
        &self,
        dir: &Path,
        options: impl Into<LoadOptions>,
    ) -> Result<LoadedPlugin, LoadError> {
        let options = options.into();
        let file = PluginManifest::read(dir)?;
        if file.plugin.kind != Kind::Wasm {
            return Err(LoadError::NotWasm(
                format!("{:?}", file.plugin.kind).to_lowercase(),
            ));
        }
        let grants = Grants::resolve_with_dirs(
            &file.capabilities,
            &self.config.workspace,
            &options.env,
            &options.env_values,
            &options.dirs,
        )?
        .with_data(&file.capabilities, options.data.as_deref())?
        .with_private_net(&file.capabilities, options.private_net);
        if let Some(schema) = &file.config.schema {
            validate_config(&dir.join(schema), &options.config)?;
        }

        let artifact = dir.join(&file.plugin.artifact);
        let bytes = std::fs::read(&artifact).map_err(LoadError::io(&artifact))?;
        let hash = *blake3::hash(&bytes).as_bytes();
        let component = crate::cache::component(&self.engine, hash, &bytes)?;
        let world = file.plugin.world;
        let exports_err = |e: wasmtime::Error| LoadError::Exports {
            world: world.to_string(),
            message: format!("{e:#}"),
        };
        let instance_pre = self
            .linker
            .instantiate_pre(&component)
            .map_err(exports_err)?;
        let pre = match world {
            World::ToolPlugin => {
                Pre::Tool(pdh_wit::tool::ToolPluginPre::new(instance_pre).map_err(exports_err)?)
            }
            World::ModelPlugin => {
                Pre::Model(pdh_wit::model::ModelPluginPre::new(instance_pre).map_err(exports_err)?)
            }
            World::PolicyPlugin => Pre::Policy(
                pdh_wit::policy::PolicyPluginPre::new(instance_pre).map_err(exports_err)?,
            ),
            World::LoopPlugin => Pre::Loop(
                pdh_wit::agent_loop::LoopPluginPre::new(instance_pre).map_err(exports_err)?,
            ),
            World::UiPlugin => {
                Pre::Ui(pdh_wit::ui::UiPluginPre::new(instance_pre).map_err(exports_err)?)
            }
            World::PromptPlugin => Pre::Prompt(
                pdh_wit::prompt::PromptPluginPre::new(instance_pre).map_err(exports_err)?,
            ),
            World::CommandPlugin => Pre::Command(
                pdh_wit::command::CommandPluginPre::new(instance_pre).map_err(exports_err)?,
            ),
            World::ServicePlugin => Pre::Service(
                pdh_wit::service::ServicePluginPre::new(instance_pre).map_err(exports_err)?,
            ),
        };

        let limits = file.limits;
        let fuel = limits
            .fuel
            .unwrap_or(self.config.default_fuel)
            .min(self.config.max_fuel);
        let memory_mb = limits
            .memory_mb
            .unwrap_or(self.config.default_memory_mb)
            .min(self.config.max_memory_mb);
        Ok(LoadedPlugin {
            host: self.clone(),
            dir: dir.to_owned(),
            manifest: {
                let mut m = file.kernel_manifest(hash);
                if let Some(name) = &options.provide_as {
                    m.provide = vec![name.clone()];
                }
                // The same plugin can fill several slots (two providers):
                // the slot keeps their ids apart.
                if let Some(label) = &options.label {
                    m.id = pdh_kernel::PluginId::new(format!("{}/{label}", m.id.as_str()));
                }
                m
            },
            file,
            pre,
            config: options.config.to_string(),
            options,
            grants,
            fuel,
            memory_bytes: usize::try_from(memory_mb.saturating_mul(1 << 20)).unwrap_or(usize::MAX),
        })
    }
}

fn validate_config(schema_path: &Path, config: &Value) -> Result<(), LoadError> {
    let text = std::fs::read_to_string(schema_path).map_err(LoadError::io(schema_path))?;
    let schema_err = |message: String| LoadError::Schema {
        path: schema_path.to_owned(),
        message,
    };
    let schema: Value = serde_json::from_str(&text).map_err(|e| schema_err(e.to_string()))?;
    let validator = jsonschema::validator_for(&schema).map_err(|e| schema_err(e.to_string()))?;
    let errors: Vec<String> = validator
        .iter_errors(config)
        .map(|e| {
            let at = e.instance_path().to_string();
            format!("{}: {e}", if at.is_empty() { "/" } else { at.as_str() })
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(LoadError::Config(errors))
    }
}
