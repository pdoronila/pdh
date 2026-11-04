use std::path::{Path, PathBuf};
use std::sync::Arc;

use pdh_kernel::{Manifest, Plugin};
use pdh_wit::tool::ToolPluginPre;
use serde_json::Value;
use wasmtime::component::Component;

use crate::caps::Grants;
use crate::manifest::{Kind, PluginManifest, World};
use crate::state::HostState;
use crate::tool::WasmToolPlugin;
use crate::{LoadError, WasmHost};

/// A validated, compiled plugin that has not touched the kernel yet.
pub struct LoadedPlugin {
    pub(crate) host: WasmHost,
    pub(crate) dir: PathBuf,
    pub(crate) file: PluginManifest,
    pub(crate) manifest: Manifest,
    pub(crate) pre: ToolPluginPre<HostState>,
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

    /// Fuel per call and memory cap, after clamping to the host maximums.
    pub fn limits(&self) -> (u64, usize) {
        (self.fuel, self.memory_bytes)
    }

    pub fn into_plugin(self) -> Arc<dyn Plugin> {
        Arc::new(WasmToolPlugin::new(self))
    }
}

impl WasmHost {
    /// Reads, validates and compiles the plugin in `dir`. Runs no guest code
    /// and changes nothing outside the returned value.
    ///
    /// Compiling is CPU-heavy; call from a blocking context.
    pub fn load(&self, dir: &Path, config: Value) -> Result<LoadedPlugin, LoadError> {
        let file = PluginManifest::read(dir)?;
        if file.plugin.kind != Kind::Wasm {
            return Err(LoadError::NotWasm(
                format!("{:?}", file.plugin.kind).to_lowercase(),
            ));
        }
        if file.plugin.world != World::ToolPlugin {
            return Err(LoadError::UnsupportedWorld(file.plugin.world.to_string()));
        }
        let grants = Grants::resolve(&file.capabilities, &self.config.workspace)?;
        if let Some(schema) = &file.config.schema {
            validate_config(&dir.join(schema), &config)?;
        }

        let artifact = dir.join(&file.plugin.artifact);
        let bytes = std::fs::read(&artifact).map_err(LoadError::io(&artifact))?;
        let hash = *blake3::hash(&bytes).as_bytes();
        let component = Component::new(&self.engine, &bytes)
            .map_err(|e| LoadError::Compile(format!("{e:#}")))?;
        let exports_err = |e: wasmtime::Error| LoadError::Exports {
            world: file.plugin.world.to_string(),
            message: format!("{e:#}"),
        };
        let pre = self
            .linker
            .instantiate_pre(&component)
            .map_err(exports_err)?;
        let pre = ToolPluginPre::new(pre).map_err(exports_err)?;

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
            manifest: file.kernel_manifest(hash),
            file,
            pre,
            config: config.to_string(),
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
