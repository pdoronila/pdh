use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::DaemonError;

/// A profile: the plugins a session runs, by slot.
///
/// ```toml
/// [[plugin]]
/// slot = "model"
/// wasm = "../plugins-dist/model-openai-compat"   # relative to this file
/// env = ["DEEPSEEK_API_KEY"]
/// config = { base_url = "https://api.deepseek.com", model = "deepseek-chat", api_key_env = "DEEPSEEK_API_KEY" }
///
/// [[plugin]]
/// slot = "registry"
/// native = "tool-registry"
/// ```
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    #[serde(rename = "plugin", default)]
    pub plugins: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// Stable name for this position in the profile; changing what fills a
    /// slot swaps the plugin in place.
    pub slot: String,
    #[serde(default)]
    pub wasm: Option<PathBuf>,
    #[serde(default)]
    pub process: Option<PathBuf>,
    #[serde(default)]
    pub native: Option<String>,
    #[serde(default = "empty_object")]
    pub config: Value,
    /// Env var names to pass to the plugin (must fit its manifest's ceiling).
    #[serde(default)]
    pub env: Vec<String>,
}

fn empty_object() -> Value {
    Value::Object(Default::default())
}

/// Where a slot's plugin comes from, with paths resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Wasm(PathBuf),
    Process(PathBuf),
    Native(String),
}

impl Entry {
    pub fn source(&self, base: &Path) -> Result<Source, DaemonError> {
        match (&self.wasm, &self.process, &self.native) {
            (Some(dir), None, None) => Ok(Source::Wasm(base.join(dir))),
            (None, Some(dir), None) => Ok(Source::Process(base.join(dir))),
            (None, None, Some(name)) => Ok(Source::Native(name.clone())),
            _ => Err(DaemonError::Profile(format!(
                "slot {:?} needs exactly one of wasm, process or native",
                self.slot
            ))),
        }
    }
}

impl Profile {
    pub fn read(path: &Path) -> Result<Self, DaemonError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| DaemonError::Profile(format!("reading {}: {e}", path.display())))?;
        let profile: Self = toml::from_str(&text)
            .map_err(|e| DaemonError::Profile(format!("{}: {e}", path.display())))?;
        let mut slots = std::collections::HashSet::new();
        for entry in &profile.plugins {
            if !slots.insert(entry.slot.as_str()) {
                return Err(DaemonError::Profile(format!(
                    "duplicate slot {:?}",
                    entry.slot
                )));
            }
        }
        Ok(profile)
    }

    pub fn entry(&self, slot: &str) -> Option<&Entry> {
        self.plugins.iter().find(|e| e.slot == slot)
    }
}

/// `--profile` takes a path, or a name looked up in `$PDH_HOME/profiles`
/// and then `./profiles`.
pub fn locate(profile: &str, home: &Path) -> Result<PathBuf, DaemonError> {
    let as_path = PathBuf::from(profile);
    if as_path.extension().is_some() || as_path.components().count() > 1 {
        return Ok(as_path);
    }
    let file = format!("{profile}.toml");
    [
        home.join("profiles").join(&file),
        PathBuf::from("profiles").join(&file),
    ]
    .into_iter()
    .find(|p| p.is_file())
    .ok_or_else(|| DaemonError::Profile(format!("no profile named {profile:?}")))
}
