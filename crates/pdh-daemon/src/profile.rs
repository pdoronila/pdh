use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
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
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    #[serde(rename = "plugin", default)]
    pub plugins: Vec<Entry>,
    #[serde(default)]
    pub redaction: Redaction,
}

/// Extra redaction patterns on top of the built-in ones:
/// `[[redaction.patterns]] kind = "internal_token", regex = "itok_[a-z0-9]{24}"`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Redaction {
    #[serde(default)]
    pub patterns: Vec<RedactionPattern>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RedactionPattern {
    pub kind: String,
    pub regex: String,
    /// Capture group holding the secret (default: the whole match).
    #[serde(default)]
    pub group: usize,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// Stable name for this position in the profile; changing what fills a
    /// slot swaps the plugin in place.
    pub slot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wasm: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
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

impl Source {
    /// `wasm:<dir>`, `process:<dir>` or `native:<name>`.
    pub fn describe(&self) -> String {
        match self {
            Self::Wasm(dir) => format!("wasm:{}", dir.display()),
            Self::Process(dir) => format!("process:{}", dir.display()),
            Self::Native(name) => format!("native:{name}"),
        }
    }
}

impl Entry {
    fn absolute(&mut self, base: &Path) {
        for path in [&mut self.wasm, &mut self.process].into_iter().flatten() {
            if path.is_relative() {
                *path = base.join(&*path);
            }
        }
    }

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

    /// The same profile with `wasm`/`process` paths made absolute, so it can
    /// be written anywhere.
    pub fn absolute(mut self, base: &Path) -> Self {
        for entry in &mut self.plugins {
            entry.absolute(base);
        }
        self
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
