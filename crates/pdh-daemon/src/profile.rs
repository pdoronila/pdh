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
    /// Provide this service instead of what the manifest says (e.g. a model
    /// plugin as one of several `model-provider@1`s behind the router). The
    /// slot name labels the provider.
    #[serde(default, rename = "as", skip_serializing_if = "Option::is_none")]
    pub provide_as: Option<String>,
    /// Directories a WASM plugin may read, mounted read-only at `/dirs/0`,
    /// `/dirs/1`, ... in this order (its manifest must allow `dirs:ro`).
    /// Relative to the profile file, like `wasm`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirs: Vec<PathBuf>,
    /// A WASM plugin's writable folder (`/data`), when its manifest allows
    /// `data:rw`. Default: `$PDH_HOME/data/<plugin id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<PathBuf>,
    /// A host grant: lets a plugin whose manifest says `net_public_only`
    /// reach loopback, private and link-local addresses (ADR 0028). Off by
    /// default; never read from the plugin's config.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub private_net: bool,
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
        for dir in self.dirs.iter_mut().chain(self.data.as_mut()) {
            if dir.is_relative() {
                *dir = normalize(&base.join(&*dir));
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
        let mut profile: Self = toml::from_str(&text)
            .map_err(|e| DaemonError::Profile(format!("{}: {e}", path.display())))?;
        profile.migrate();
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

    /// Rewrites plugins that moved out of the daemon into WASM (ADR 0015),
    /// so older profiles, patches and the snapshots resumed sessions keep
    /// still load. Each is looked for next to the profile's other WASM
    /// plugins (see [`Profile::dist_for`]):
    /// - `native = "compactor-summarize" | "compactor-truncate"` → the
    ///   `compactor` with a matching `strategy`;
    /// - `native = "skills"` → the `skills` plugin, its `config.dirs` moved
    ///   to the slot's `dirs` grant;
    /// - `native = "catalog" | "budget-ledger"` → the plugin, with the
    ///   folder it kept its files in (`config.home`, else `$PDH_HOME`) as its
    ///   `data`;
    /// - `prompt-assembler`, `hooks`, `session-store`, `router` and
    ///   `otel-exporter` → the plugin of the same name.
    fn migrate(&mut self) {
        const MOVED: [&str; 9] = [
            "compactor",
            "prompt-assembler",
            "skills",
            "hooks",
            "session-store",
            "router",
            "catalog",
            "budget-ledger",
            "otel-exporter",
        ];
        let dists: std::collections::HashMap<&str, PathBuf> =
            MOVED.into_iter().map(|p| (p, self.dist_for(p))).collect();
        for entry in &mut self.plugins {
            let Some(native) = entry.native.clone() else {
                continue;
            };
            let (plugin, strategy) = match native.as_str() {
                "compactor-summarize" => ("compactor", Some("summarize")),
                "compactor-truncate" => ("compactor", Some("truncate")),
                "skills" => {
                    // Its folders move from config to the slot's `dirs` grant.
                    if let Some(dirs) = entry.config.as_object_mut().and_then(|c| c.remove("dirs"))
                    {
                        entry.dirs.extend(
                            dirs.as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(Value::as_str)
                                .map(PathBuf::from),
                        );
                    }
                    ("skills", None)
                }
                "catalog" | "budget-ledger" => {
                    let home = entry
                        .config
                        .as_object_mut()
                        .and_then(|c| c.remove("home"))
                        .and_then(|h| h.as_str().map(PathBuf::from))
                        .unwrap_or_else(crate::pdh_home);
                    let folder = if native == "catalog" {
                        "catalog"
                    } else {
                        "budgets"
                    };
                    entry.data.get_or_insert_with(|| home.join(folder));
                    (
                        if native == "catalog" {
                            "catalog"
                        } else {
                            "budget-ledger"
                        },
                        None,
                    )
                }
                other => match MOVED.iter().find(|m| **m == other) {
                    Some(m) => (*m, None),
                    None => continue,
                },
            };
            entry.native = None;
            entry.wasm = dists.get(plugin).map(|d| d.join(plugin));
            if let (Some(strategy), Some(config)) = (strategy, entry.config.as_object_mut()) {
                config.entry("strategy").or_insert_with(|| strategy.into());
            }
        }
    }

    /// Where to find the WASM plugin `name`: the folder of the profile's
    /// other WASM plugins that holds it, else one named `plugins-dist`,
    /// else the repo layout relative to the profile file.
    pub(crate) fn dist_for(&self, name: &str) -> PathBuf {
        let parents: Vec<&Path> = self
            .plugins
            .iter()
            .filter_map(|e| e.wasm.as_ref()?.parent())
            .collect();
        parents
            .iter()
            .find(|d| d.join(name).join("pdh-plugin.toml").is_file())
            .or_else(|| {
                parents
                    .iter()
                    .find(|d| d.file_name().is_some_and(|n| n == "plugins-dist"))
            })
            .map_or_else(|| PathBuf::from("../plugins-dist"), |d| d.to_path_buf())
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

/// The data folder of the app bundle `exe` runs from: `<X>.app/Contents/Resources`
/// when `exe` is `<X>.app/Contents/MacOS/<bin>` and that folder holds a
/// `profiles/` (a release's PDH.app). `None` for any other binary.
pub fn bundle_resources(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    if macos.file_name()? != "MacOS" || contents.file_name()? != "Contents" {
        return None;
    }
    let resources = contents.join("Resources");
    resources.join("profiles").is_dir().then_some(resources)
}

/// Where the daemon should work when its working directory has no
/// `profiles/`: the daemon reads `profiles/`, `agents/`, `pipelines/` and
/// `plugins-dist/` relative to it, and a client may start it anywhere (a
/// Rex pane in `~`, an app opened from Finder in `/`). The nearest folder
/// above `exe` with a `profiles/` (a checkout for `target/debug/pdh`, the
/// unpacked release for its `pdh`), else `home` if it has one (a release
/// installed into `$PDH_HOME`). `None`: stay (the working directory is
/// already one, or nothing better is known). An app bundle's binary uses
/// `Contents/Resources` (see `bundle_resources`), before the working directory.
pub fn data_root(cwd: &Path, exe: &Path, home: &Path) -> Option<PathBuf> {
    // An app bundle's daemon works in its own Resources, whatever folder Finder
    // or a terminal started it in. `$PDH_HOME` still comes first: every lookup
    // tries it by absolute path before the relative one.
    if let Some(resources) = bundle_resources(exe) {
        return (cwd != resources.as_path()).then_some(resources);
    }
    let has_profiles = |d: &Path| d.join("profiles").is_dir();
    if has_profiles(cwd) {
        return None;
    }
    exe.ancestors()
        .skip(1)
        .find(|d| has_profiles(d))
        .map(Path::to_path_buf)
        .or_else(|| has_profiles(home).then(|| home.to_path_buf()))
}

/// `--profile` takes a path, or a name looked up in `$PDH_HOME/profiles`,
/// `./profiles`, then `./profiles/test` (the scripted-model profiles, kept
/// out of the New session list).
pub fn locate(profile: &str, home: &Path) -> Result<PathBuf, DaemonError> {
    let as_path = PathBuf::from(profile);
    if as_path.extension().is_some() || as_path.components().count() > 1 {
        return Ok(as_path);
    }
    let file = format!("{profile}.toml");
    [
        home.join("profiles").join(&file),
        PathBuf::from("profiles").join(&file),
        PathBuf::from("profiles/test").join(&file),
    ]
    .into_iter()
    .find(|p| p.is_file())
    .ok_or_else(|| DaemonError::Profile(format!("no profile named {profile:?}")))
}

/// Profile names kept as aliases: `codemaxing` is now `coding` with codemax
/// on (ADR 0025).
pub fn alias(name: &str) -> Option<(&'static str, bool)> {
    (name == "codemaxing").then_some(("coding", true))
}

/// A profile a session can start with.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub name: String,
    pub path: PathBuf,
    /// The file's leading comment, as one line.
    pub description: String,
}

/// Where profiles are looked up, in order: `$PDH_HOME/profiles`, the
/// workspace's `profiles/` and `.pdh/profiles/`, then `./profiles`.
pub fn dirs(home: &Path, workspace: Option<&Path>) -> Vec<PathBuf> {
    let mut out = vec![home.join("profiles")];
    if let Some(ws) = workspace {
        out.push(ws.join("profiles"));
        out.push(ws.join(".pdh/profiles"));
    }
    out.push(PathBuf::from("profiles"));
    out
}

/// Every profile in [`dirs`], the first of each name winning, with
/// absolute paths.
pub fn list(home: &Path, workspace: Option<&Path>) -> Vec<Listed> {
    let mut out: Vec<Listed> = Vec::new();
    for dir in dirs(home, workspace) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "toml"))
            .collect();
        paths.sort();
        for path in paths {
            let Some(name) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
                continue;
            };
            if out.iter().any(|o| o.name == name) {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            out.push(Listed {
                name,
                path: std::path::absolute(&path).unwrap_or(path),
                description: leading_comment(&text),
            });
        }
    }
    out
}

/// The first comment paragraph of a TOML file, joined into one line.
fn leading_comment(text: &str) -> String {
    text.lines()
        .map_while(|l| l.strip_prefix('#'))
        .map(str::trim)
        .take_while(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

// ---- layering ---------------------------------------------------------------

/// The slots every session needs, under every profile. The WASM ones
/// ([`BUILT_IN_WASM`]) are added after composing, from the profile's own
/// `plugins-dist`, when no layer fills them.
const BUILT_IN: &str = r#"
[[plugin]]
slot = "registry"
native = "tool-registry"

[[plugin]]
slot = "exec"
native = "host-exec"

[[plugin]]
slot = "credentials"
native = "credentials"
"#;

/// Built-in slots filled by WASM plugins (ADR 0015): slot, plugin, the
/// folder under `$PDH_HOME` it keeps its files in.
const BUILT_IN_WASM: [(&str, &str, Option<&str>); 4] = [
    ("prompt", "prompt-assembler", None),
    ("session", "session-store", None),
    ("catalog", "catalog", Some("catalog")),
    ("budgets", "budget-ledger", Some("budgets")),
];

/// One patch entry: like [`Entry`] but every field optional, plus `remove`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PatchEntry {
    pub slot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wasm: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<Vec<String>>,
    #[serde(default, rename = "as", skip_serializing_if = "Option::is_none")]
    pub provide_as: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirs: Option<Vec<PathBuf>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_net: Option<bool>,
    /// Drop this slot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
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
    /// The mode a new session starts in (a profile's top-level
    /// `default_mode`, the nearest file in its `extends` chain winning).
    pub default_mode: Option<String>,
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
    compose_with(profile, home, patches, false)
}

static SAFE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Turns on `pdh --safe` for this process (children get `PDH_SAFE=1`).
pub fn set_safe() {
    SAFE.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Is `pdh --safe` in effect (the flag, or `PDH_SAFE=1` from a parent)?
pub fn safe_mode() -> bool {
    SAFE.load(std::sync::atomic::Ordering::SeqCst)
        || std::env::var("PDH_SAFE").is_ok_and(|v| v == "1")
}

/// [`compose`]; with `safe`, built-in plugins only: no `$PDH_HOME` patch, no
/// `--patch` files, and no slot whose plugin lives under `$PDH_HOME/plugins`
/// or `$PDH_HOME/creator` (user-installed or self-created).
pub fn compose_with(
    profile: &Path,
    home: &Path,
    patches: &[PathBuf],
    safe: bool,
) -> Result<Composed, DaemonError> {
    let patches: &[PathBuf] = if safe { &[] } else { patches };
    let mut layers = vec![Layer {
        source: "built-in".into(),
        hash: hash(BUILT_IN),
    }];
    let mut out = parse_patch(BUILT_IN, "built-in", Path::new("/"))?.into_profile()?;

    let (main, default_mode) = profile_layers(profile, home, &mut layers, &mut Vec::new())?;
    for patch in main {
        apply(&mut out, patch);
    }

    let home_file = home_patch(home);
    let files = (home_file.is_file() && !safe)
        .then_some(home_file)
        .into_iter()
        .chain(patches.iter().cloned());
    // The Settings page's layer (ADR 0024) comes after the home patch and
    // before `--patch` files.
    let settings_file = crate::user_settings::path(home);
    let mut switched_off: Vec<String> = Vec::new();
    // Settings' config for a built-in slot that isn't there yet (the
    // catalog's entry for a local model): merged when it is added below.
    let mut for_built_ins: Vec<(String, Value)> = Vec::new();
    let mut files: Vec<PathBuf> = files.collect();
    let cli_patches = files.split_off(usize::from(home_patch(home).is_file() && !safe));
    for file in files {
        let text = read(&file)?;
        layers.push(Layer {
            source: file.display().to_string(),
            hash: hash(&text),
        });
        let patch = parse_patch(&text, &file.display().to_string(), &absolute_dir(&file))?;
        apply(&mut out, patch);
    }
    if !safe && settings_file.is_file() {
        let text = read(&settings_file)?;
        // Settings unreadable: skip its layer and carry on — the warn comes from load_or_default.
        let settings = crate::user_settings::UserSettings::load_or_default(home);
        if let Some(settings) = settings {
            layers.push(Layer {
                source: settings_file.display().to_string(),
                hash: hash(&text),
            });
            switched_off = settings.disabled();
            let (later, now): (Vec<PatchEntry>, Vec<PatchEntry>) =
                settings.plugins.into_iter().partition(|p| {
                    !p.remove
                        && p.wasm.is_none()
                        && p.process.is_none()
                        && p.native.is_none()
                        && out.entry(&p.slot).is_none()
                        && BUILT_IN_WASM.iter().any(|(slot, _, _)| *slot == p.slot)
                });
            for_built_ins = later
                .into_iter()
                .filter_map(|p| p.config.map(|c| (p.slot, c)))
                .collect();
            apply(
                &mut out,
                Patch {
                    plugins: now,
                    redaction: Redaction::default(),
                },
            );
        }
    }
    for file in cli_patches {
        let text = read(&file)?;
        layers.push(Layer {
            source: file.display().to_string(),
            hash: hash(&text),
        });
        let patch = parse_patch(&text, &file.display().to_string(), &absolute_dir(&file))?;
        apply(&mut out, patch);
    }
    if safe {
        let user = [home.join("plugins"), home.join("creator")];
        let before: Vec<String> = out.plugins.iter().map(|e| e.slot.clone()).collect();
        out.plugins.retain(|e| {
            let path = e.wasm.as_ref().or(e.process.as_ref());
            !path.is_some_and(|p| user.iter().any(|u| p.starts_with(u)))
        });
        let dropped: Vec<String> = before
            .into_iter()
            .filter(|s| out.entry(s).is_none())
            .collect();
        layers.push(Layer {
            source: format!("--safe (dropped: {})", dropped.join(", ")),
            hash: String::new(),
        });
    }
    out.migrate();
    // The no-web build loads no web plugin, whatever a profile or patch asks.
    if !crate::WEB_ENABLED {
        out.plugins.retain(|e| !is_web_entry(e));
    }
    // The no-selfhost build mounts no `self.*` tools, whatever a patch asks
    // (a patch file passed by path included).
    if !crate::SELFHOST_ENABLED {
        out.plugins
            .retain(|e| e.native.as_deref() != Some("selfhost"));
    }
    for (slot, plugin, folder) in BUILT_IN_WASM {
        let dist = out.dist_for(plugin);
        // A built-in switched off in Settings stays off.
        if switched_off.iter().any(|s| s == slot) {
            continue;
        }
        if out.entry(slot).is_none() && dist.is_absolute() {
            let mut config = empty_object();
            for (_, c) in for_built_ins.iter().filter(|(s, _)| s == slot) {
                merge(&mut config, c.clone());
            }
            out.plugins.push(Entry {
                slot: slot.into(),
                wasm: Some(dist.join(plugin)),
                process: None,
                native: None,
                config,
                env: Vec::new(),
                provide_as: None,
                dirs: Vec::new(),
                data: folder.map(|f| home.join(f)),
                private_net: false,
            });
        }
    }
    grant_catalog_keys(&mut out);
    for entry in &out.plugins {
        entry.source(Path::new("/"))?;
    }
    Ok(Composed {
        profile: out,
        layers,
        default_mode,
    })
}

/// Is `e` a web search or fetch plugin (slot or plugin folder `web-*`)?
fn is_web_entry(e: &Entry) -> bool {
    let folder = e
        .wasm
        .as_ref()
        .or(e.process.as_ref())
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    e.slot.starts_with("web-") || folder.starts_with("web-")
}

/// How deep `extends` may chain.
const MAX_EXTENDS: usize = 4;

/// A profile file as layers: its `extends` parent's first (a name looked up
/// like `--profile`, next to the file first, or a path relative to it),
/// then the file itself, which over a parent is a patch (same merge rules).
/// Also returns the nearest `default_mode`.
fn profile_layers(
    path: &Path,
    home: &Path,
    layers: &mut Vec<Layer>,
    seen: &mut Vec<PathBuf>,
) -> Result<(Vec<Patch>, Option<String>), DaemonError> {
    let err = |m: String| DaemonError::Profile(format!("{}: {m}", path.display()));
    let me = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    if seen.contains(&me) {
        return Err(err("extends itself (a cycle)".into()));
    }
    if seen.len() >= MAX_EXTENDS {
        return Err(err(format!("extends more than {MAX_EXTENDS} levels deep")));
    }
    seen.push(me);
    let text = read(path)?;
    let mut table: toml::Table = toml::from_str(&text).map_err(|e| err(e.to_string()))?;
    let take = |table: &mut toml::Table, key: &str| -> Result<Option<String>, DaemonError> {
        match table.remove(key) {
            None => Ok(None),
            Some(toml::Value::String(s)) => Ok(Some(s)),
            Some(_) => Err(err(format!("`{key}` must be a string"))),
        }
    };
    let extends = take(&mut table, "extends")?;
    let mode = take(&mut table, "default_mode")?;
    if let Some(m) = &mode
        && !crate::mode::MODES.contains(&m.as_str())
    {
        return Err(err(format!(
            "default_mode {m:?} is not one of {}",
            crate::mode::MODES.join(", ")
        )));
    }
    let base = absolute_dir(path);
    let rest = toml::to_string(&table).map_err(|e| err(e.to_string()))?;
    let mut out = Vec::new();
    let mut default_mode = None;
    match extends {
        Some(parent) => {
            let sibling = base.join(format!("{parent}.toml"));
            let parent_path = if sibling.is_file() {
                sibling
            } else if Path::new(&parent).extension().is_some() {
                base.join(&parent)
            } else {
                locate(&parent, home)?
            };
            if !parent_path.is_file() {
                return Err(err(format!("extends {parent:?}, which was not found")));
            }
            let (parents, m) = profile_layers(&parent_path, home, layers, seen)?;
            out.extend(parents);
            default_mode = m;
            layers.push(Layer {
                source: path.display().to_string(),
                hash: hash(&text),
            });
            out.push(parse_patch(&rest, &path.display().to_string(), &base)?);
        }
        None => {
            layers.push(Layer {
                source: path.display().to_string(),
                hash: hash(&text),
            });
            let main: Profile = toml::from_str(&rest).map_err(|e| err(e.to_string()))?;
            let mut main = main.absolute(&base);
            for entry in &mut main.plugins {
                absolutize_config(&mut entry.config, &base);
            }
            check_slots(&main, path)?;
            out.push(Patch::from_profile(main));
        }
    }
    Ok((out, mode.or(default_mode)))
}

/// The catalog fetches each provider's model list with that provider's key
/// (its `config.api_key_env`), so a WASM catalog slot without its own `env`
/// is granted the keys the profile grants the providers.
fn grant_catalog_keys(profile: &mut Profile) {
    let mut keys: Vec<String> = Vec::new();
    for e in &profile.plugins {
        if let Some(k) = e.config["api_key_env"].as_str()
            && e.env.iter().any(|g| g == k)
            && !keys.iter().any(|x| x == k)
        {
            keys.push(k.to_owned());
        }
    }
    if let Some(catalog) = profile.plugins.iter_mut().find(|e| e.slot == "catalog") {
        let is_wasm_catalog = catalog
            .wasm
            .as_ref()
            .is_some_and(|w| w.file_name().is_some_and(|n| n == "catalog"));
        if catalog.env.is_empty() && is_wasm_catalog {
            catalog.env = keys;
        }
    }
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
                    provide_as: e.provide_as,
                    dirs: Some(e.dirs),
                    data: e.data,
                    private_net: e.private_net.then_some(true),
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
                if p.provide_as.is_some() {
                    existing.provide_as = p.provide_as;
                }
                if let Some(dirs) = p.dirs {
                    existing.dirs = dirs;
                }
                if p.data.is_some() {
                    existing.data = p.data;
                }
                if let Some(private_net) = p.private_net {
                    existing.private_net = private_net;
                }
            }
            None => out.plugins.push(Entry {
                slot: p.slot,
                wasm: p.wasm,
                process: p.process,
                native: p.native,
                config: p.config.unwrap_or_else(empty_object),
                env: p.env.unwrap_or_default(),
                provide_as: p.provide_as,
                dirs: p.dirs.unwrap_or_default(),
                data: p.data,
                private_net: p.private_net.unwrap_or(false),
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
        for dir in p.dirs.iter_mut().flatten().chain(p.data.as_mut()) {
            if dir.is_relative() {
                *dir = normalize(&base.join(&*dir));
            }
        }
        if let Some(config) = &mut p.config {
            absolutize_config(config, base);
        }
    }
    Ok(patch)
}

/// Config strings that start with `./` or `../` are paths relative to the
/// layer file; make them absolute so they survive the composed profile
/// being written elsewhere.
fn absolutize_config(value: &mut Value, base: &Path) {
    match value {
        Value::String(s) if s.starts_with("./") || s.starts_with("../") => {
            let joined = base.join(&*s);
            *s = normalize(&joined).display().to_string();
        }
        Value::Array(items) => items.iter_mut().for_each(|v| absolutize_config(v, base)),
        Value::Object(map) => map.values_mut().for_each(|v| absolutize_config(v, base)),
        _ => {}
    }
}

/// Resolves `.` and `..` components without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn read(text: &str) -> Profile {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("p.toml");
        std::fs::write(&path, text).unwrap();
        Profile::read(&path).unwrap()
    }

    #[test]
    fn moved_native_plugins_become_wasm_next_to_the_others() {
        // A resumed session's snapshot: absolute plugins-dist paths.
        let p = read(
            r#"
[[plugin]]
slot = "loop"
wasm = "/repo/plugins-dist/loop-react"

[[plugin]]
slot = "compactor"
native = "compactor-truncate"
config = { threshold = 0.5 }
"#,
        );
        let c = p.entry("compactor").unwrap();
        assert_eq!(c.native, None);
        assert_eq!(
            c.wasm.as_deref(),
            Some(Path::new("/repo/plugins-dist/compactor"))
        );
        assert_eq!(c.config["strategy"], "truncate");
        assert_eq!(c.config["threshold"], 0.5);

        // No other plugins to go by: the repo layout, relative to the file.
        let p = read("[[plugin]]\nslot = \"compactor\"\nnative = \"compactor-summarize\"\n");
        let c = p.entry("compactor").unwrap();
        assert_eq!(
            c.wasm.as_deref(),
            Some(Path::new("../plugins-dist/compactor"))
        );
        assert_eq!(c.config["strategy"], "summarize");

        let p = read(
            "[[plugin]]\nslot = \"loop\"\nwasm = \"/repo/plugins-dist/loop-react\"\n\n[[plugin]]\nslot = \"prompt\"\nnative = \"prompt-assembler\"\n",
        );
        let c = p.entry("prompt").unwrap();
        assert_eq!(
            (c.native.as_deref(), c.wasm.as_deref()),
            (None, Some(Path::new("/repo/plugins-dist/prompt-assembler")))
        );
    }

    #[test]
    fn the_rest_of_the_moved_natives_become_wasm_with_their_folders_as_data() {
        let p = read(
            r#"
[[plugin]]
slot = "loop"
wasm = "/repo/plugins-dist/loop-react"

[[plugin]]
slot = "session"
native = "session-store"

[[plugin]]
slot = "model"
native = "router"
config = { models = ["a"] }

[[plugin]]
slot = "catalog"
native = "catalog"
config = { home = "/h", models = [] }

[[plugin]]
slot = "budgets"
native = "budget-ledger"
config = { home = "/h" }

[[plugin]]
slot = "otel"
native = "otel-exporter"
config = { endpoint = "http://localhost:4318" }
"#,
        );
        for (slot, plugin) in [
            ("session", "session-store"),
            ("model", "router"),
            ("catalog", "catalog"),
            ("budgets", "budget-ledger"),
            ("otel", "otel-exporter"),
        ] {
            let e = p.entry(slot).unwrap();
            assert_eq!(e.native, None, "{slot}");
            let want = Path::new("/repo/plugins-dist").join(plugin);
            assert_eq!(e.wasm.as_deref(), Some(want.as_path()), "{slot}");
        }
        assert_eq!(p.entry("model").unwrap().config["models"][0], "a");
        let catalog = p.entry("catalog").unwrap();
        assert_eq!(catalog.data.as_deref(), Some(Path::new("/h/catalog")));
        assert_eq!(
            catalog.config,
            serde_json::json!({ "models": [] }),
            "home leaves the config"
        );
        let budgets = p.entry("budgets").unwrap();
        assert_eq!(budgets.data.as_deref(), Some(Path::new("/h/budgets")));
    }

    #[test]
    fn native_skills_become_wasm_with_their_folders_as_dirs() {
        let p = read(
            r#"
[[plugin]]
slot = "loop"
wasm = "/repo/plugins-dist/loop-react"

[[plugin]]
slot = "skills"
native = "skills"
config = { dirs = ["/repo/skills", "/home/me/.pdh/skills"] }
"#,
        );
        let c = p.entry("skills").unwrap();
        assert_eq!(
            (c.native.as_deref(), c.wasm.as_deref()),
            (None, Some(Path::new("/repo/plugins-dist/skills")))
        );
        assert_eq!(
            c.dirs,
            [
                PathBuf::from("/repo/skills"),
                PathBuf::from("/home/me/.pdh/skills")
            ]
        );
        assert_eq!(c.config, serde_json::json!({}), "dirs leave the config");
    }

    /// The no-selfhost build (releases, ADR 0043) drops the `selfhost`
    /// native, even from a patch passed by path.
    #[test]
    fn the_selfhost_native_follows_the_build() {
        let dir = tempfile::TempDir::new().unwrap();
        let profiles = dir.path().join("profiles");
        std::fs::create_dir(&profiles).unwrap();
        let path = profiles.join("p.toml");
        std::fs::write(
            &path,
            "[[plugin]]\nslot = \"loop\"\nwasm = \"../plugins-dist/loop-react\"\n\n\
             [[plugin]]\nslot = \"selfhost\"\nnative = \"selfhost\"\n",
        )
        .unwrap();
        let composed = compose_with(&path, dir.path(), &[], false).unwrap();
        assert_eq!(
            composed.profile.entry("selfhost").is_some(),
            crate::SELFHOST_ENABLED
        );
        assert!(composed.profile.entry("loop").is_some());
    }

    /// The no-web build drops every web plugin a profile asks for; the
    /// normal build keeps them unless Settings switched web off.
    #[test]
    fn web_slots_follow_the_build_and_the_settings_switch() {
        let dir = tempfile::TempDir::new().unwrap();
        let profiles = dir.path().join("profiles");
        std::fs::create_dir(&profiles).unwrap();
        let path = profiles.join("p.toml");
        std::fs::write(
            &path,
            "[[plugin]]\nslot = \"loop\"\nwasm = \"../plugins-dist/loop-react\"\n\n\
             [[plugin]]\nslot = \"web-search\"\nwasm = \"../plugins-dist/web-search\"\n\n\
             [[plugin]]\nslot = \"web-fetch-jina\"\nwasm = \"../plugins-dist/web-fetch-jina\"\nas = \"web-fetcher@1\"\n",
        )
        .unwrap();
        let has_web = |c: &Composed| c.profile.plugins.iter().any(is_web_entry);
        let composed = compose_with(&path, dir.path(), &[], false).unwrap();
        assert_eq!(has_web(&composed), crate::WEB_ENABLED);
        // Settings' switch: a layer that removes the slots.
        let mut s = crate::user_settings::UserSettings::default();
        s.set_web(false);
        s.save(dir.path()).unwrap();
        let composed = compose_with(&path, dir.path(), &[], false).unwrap();
        assert!(!has_web(&composed), "web off removes every web slot");
        assert!(composed.profile.entry("loop").is_some());
    }

    #[test]
    fn composed_profiles_get_the_prompt_assembler_from_their_plugins_dist() {
        let dir = tempfile::TempDir::new().unwrap();
        let profiles = dir.path().join("profiles");
        std::fs::create_dir(&profiles).unwrap();
        let path = profiles.join("p.toml");
        std::fs::write(
            &path,
            "[[plugin]]\nslot = \"loop\"\nwasm = \"../plugins-dist/loop-react\"\n",
        )
        .unwrap();
        let composed = compose_with(&path, dir.path(), &[], false).unwrap();
        let prompt = composed.profile.entry("prompt").unwrap();
        assert_eq!(
            prompt.wasm.as_deref(),
            Some(profiles.join("../plugins-dist/prompt-assembler").as_path())
        );
        // A profile's own prompt slot wins.
        std::fs::write(
            &path,
            "[[plugin]]\nslot = \"loop\"\nwasm = \"../plugins-dist/loop-react\"\n\n[[plugin]]\nslot = \"prompt\"\nwasm = \"/elsewhere/assembler\"\n",
        )
        .unwrap();
        let composed = compose_with(&path, dir.path(), &[], false).unwrap();
        assert_eq!(
            composed.profile.entry("prompt").unwrap().wasm.as_deref(),
            Some(Path::new("/elsewhere/assembler"))
        );
    }

    #[test]
    fn the_daemon_works_where_its_data_is() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        let exe = repo.join("target/debug/pdh");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::create_dir_all(repo.join("profiles")).unwrap();
        let elsewhere = t.path().join("home-folder");
        let pdh_home = t.path().join("pdh-home");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::create_dir_all(&pdh_home).unwrap();
        // Started in a folder without profiles: the checkout above the binary.
        assert_eq!(data_root(&elsewhere, &exe, &pdh_home), Some(repo.clone()));
        // Already in one: stay.
        assert_eq!(data_root(&repo, &exe, &pdh_home), None);
        // A binary with no data above it: $PDH_HOME, if it holds profiles.
        let lone = t.path().join("bin/pdh");
        assert_eq!(data_root(&elsewhere, &lone, &pdh_home), None);
        std::fs::create_dir_all(pdh_home.join("profiles")).unwrap();
        assert_eq!(data_root(&elsewhere, &lone, &pdh_home), Some(pdh_home));
    }

    #[test]
    fn an_app_bundles_daemon_works_in_its_resources() {
        let t = tempfile::tempdir().unwrap();
        let contents = t.path().join("Applications/PDH.app/Contents");
        let exe = contents.join("MacOS/pdh");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let resources = contents.join("Resources");
        let elsewhere = t.path().join("home-folder");
        let pdh_home = t.path().join("pdh-home");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::create_dir_all(pdh_home.join("profiles")).unwrap();
        assert_eq!(bundle_resources(&exe), None);
        assert_eq!(
            data_root(&elsewhere, &exe, &pdh_home),
            Some(pdh_home.clone())
        );
        std::fs::create_dir_all(resources.join("profiles")).unwrap();
        assert_eq!(bundle_resources(&exe), Some(resources.clone()));
        assert_eq!(
            data_root(&elsewhere, &exe, &pdh_home),
            Some(resources.clone())
        );
        let repo = t.path().join("repo");
        std::fs::create_dir_all(repo.join("profiles")).unwrap();
        assert_eq!(data_root(&repo, &exe, &pdh_home), Some(resources.clone()));
        assert_eq!(data_root(&resources, &exe, &pdh_home), None);
        assert_eq!(
            dirs(&pdh_home, None),
            vec![pdh_home.join("profiles"), PathBuf::from("profiles")]
        );
        assert_eq!(bundle_resources(&t.path().join("x/MacOS/pdh")), None);
    }
}
