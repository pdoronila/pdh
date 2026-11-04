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

// ---- layering ---------------------------------------------------------------

/// The slots every session needs, under every profile.
const BUILT_IN: &str = r#"
[[plugin]]
slot = "registry"
native = "tool-registry"

[[plugin]]
slot = "session"
native = "session-store"

[[plugin]]
slot = "exec"
native = "host-exec"
"#;

/// One patch entry: like [`Entry`] but every field optional, plus `remove`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchEntry {
    pub slot: String,
    #[serde(default)]
    pub wasm: Option<PathBuf>,
    #[serde(default)]
    pub process: Option<PathBuf>,
    #[serde(default)]
    pub native: Option<String>,
    #[serde(default)]
    pub config: Option<Value>,
    #[serde(default)]
    pub env: Option<Vec<String>>,
    /// Drop this slot.
    #[serde(default)]
    pub remove: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    #[serde(rename = "plugin", default)]
    pub plugins: Vec<PatchEntry>,
    #[serde(default)]
    pub redaction: Redaction,
}

/// Where one layer came from and its content hash.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Layer {
    pub source: String,
    pub hash: String,
}

/// A profile composed from layers: built-in → profile → `$PDH_HOME`
/// patch → `--patch` files. Paths in each layer resolve against that
/// layer's own directory, so the result is absolute.
#[derive(Debug, Clone)]
pub struct Composed {
    pub profile: Profile,
    pub layers: Vec<Layer>,
}

impl Composed {
    pub fn layers_json(&self) -> Value {
        serde_json::to_value(&self.layers).unwrap_or(Value::Null)
    }
}

/// `$PDH_HOME/profile.patch.toml`, applied to every session if present.
pub fn home_patch(home: &Path) -> PathBuf {
    home.join("profile.patch.toml")
}

pub fn compose(profile: &Path, home: &Path, patches: &[PathBuf]) -> Result<Composed, DaemonError> {
    let mut layers = vec![Layer {
        source: "built-in".into(),
        hash: hash(BUILT_IN),
    }];
    let mut out = parse_patch(BUILT_IN, "built-in", Path::new("/"))?.into_profile()?;

    let text = read(profile)?;
    layers.push(Layer {
        source: profile.display().to_string(),
        hash: hash(&text),
    });
    let base = absolute_dir(profile);
    let main: Profile = toml::from_str(&text)
        .map_err(|e| DaemonError::Profile(format!("{}: {e}", profile.display())))?;
    let main = main.absolute(&base);
    check_slots(&main, profile)?;
    apply(&mut out, Patch::from_profile(main));

    let home_file = home_patch(home);
    let files = home_file
        .is_file()
        .then_some(home_file)
        .into_iter()
        .chain(patches.iter().cloned());
    for file in files {
        let text = read(&file)?;
        layers.push(Layer {
            source: file.display().to_string(),
            hash: hash(&text),
        });
        let patch = parse_patch(&text, &file.display().to_string(), &absolute_dir(&file))?;
        apply(&mut out, patch);
    }
    for entry in &out.plugins {
        entry.source(Path::new("/"))?;
    }
    Ok(Composed {
        profile: out,
        layers,
    })
}

impl Patch {
    fn from_profile(p: Profile) -> Self {
        Self {
            plugins: p
                .plugins
                .into_iter()
                .map(|e| PatchEntry {
                    slot: e.slot,
                    wasm: e.wasm,
                    process: e.process,
                    native: e.native,
                    config: Some(e.config),
                    env: Some(e.env),
                    remove: false,
                })
                .collect(),
            redaction: p.redaction,
        }
    }

    fn into_profile(self) -> Result<Profile, DaemonError> {
        let mut out = Profile {
            plugins: Vec::new(),
            redaction: Redaction::default(),
        };
        apply(&mut out, self);
        Ok(out)
    }
}

fn apply(out: &mut Profile, patch: Patch) {
    for p in patch.plugins {
        if p.remove {
            out.plugins.retain(|e| e.slot != p.slot);
            continue;
        }
        let has_source = p.wasm.is_some() || p.process.is_some() || p.native.is_some();
        match out.plugins.iter_mut().find(|e| e.slot == p.slot) {
            Some(existing) => {
                if has_source {
                    existing.wasm = p.wasm;
                    existing.process = p.process;
                    existing.native = p.native;
                }
                if let Some(config) = p.config {
                    merge(&mut existing.config, config);
                }
                if let Some(env) = p.env {
                    existing.env = env;
                }
            }
            None => out.plugins.push(Entry {
                slot: p.slot,
                wasm: p.wasm,
                process: p.process,
                native: p.native,
                config: p.config.unwrap_or_else(empty_object),
                env: p.env.unwrap_or_default(),
            }),
        }
    }
    out.redaction.patterns.extend(patch.redaction.patterns);
}

/// Deep-merges objects; anything else replaces.
fn merge(into: &mut Value, from: Value) {
    match (into, from) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                match a.get_mut(&k) {
                    Some(existing) => merge(existing, v),
                    None => {
                        a.insert(k, v);
                    }
                }
            }
        }
        (slot, v) => *slot = v,
    }
}

fn parse_patch(text: &str, source: &str, base: &Path) -> Result<Patch, DaemonError> {
    let mut patch: Patch =
        toml::from_str(text).map_err(|e| DaemonError::Profile(format!("{source}: {e}")))?;
    for p in &mut patch.plugins {
        for path in [&mut p.wasm, &mut p.process].into_iter().flatten() {
            if path.is_relative() {
                *path = base.join(&*path);
            }
        }
    }
    Ok(patch)
}

fn check_slots(profile: &Profile, path: &Path) -> Result<(), DaemonError> {
    let mut slots = std::collections::HashSet::new();
    for entry in &profile.plugins {
        if !slots.insert(entry.slot.as_str()) {
            return Err(DaemonError::Profile(format!(
                "{}: duplicate slot {:?}",
                path.display(),
                entry.slot
            )));
        }
    }
    Ok(())
}

fn read(path: &Path) -> Result<String, DaemonError> {
    std::fs::read_to_string(path)
        .map_err(|e| DaemonError::Profile(format!("reading {}: {e}", path.display())))
}

fn absolute_dir(path: &Path) -> PathBuf {
    std::path::absolute(path)
        .unwrap_or_else(|_| path.to_owned())
        .parent()
        .map(Path::to_owned)
        .unwrap_or_default()
}

fn hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex()[..16].to_owned()
}
