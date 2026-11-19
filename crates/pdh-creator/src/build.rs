//! Creator's build tree under `$PDH_HOME/creator/`: a cargo workspace for
//! `wasm32-wasip2` with its own copy of the WIT, plugins scaffolded from the
//! shared templates, builds packaged under the capability ceiling.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::CreatorError;

const WORKSPACE_TOML: &str = r#"# Plugins written by PDH's Creator mode. Built for wasm32-wasip2.
[workspace]
resolver = "3"
members = ["plugins/*"]

[workspace.package]
version = "0.1.0"
edition = "2024"
license = "MIT OR Apache-2.0"

[workspace.dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"
wasip3 = { version = "=0.10.0", features = ["http-compat"] }
wit-bindgen = { version = "=0.63.0", features = ["async-spawn"] }

[profile.release]
opt-level = "s"
lto = true
strip = true
"#;

/// The first-party plugins' lockfile: the creator workspace starts from the
/// same dependency versions (already in the local cargo cache).
const LOCK: &str = include_str!("../../../plugins/Cargo.lock");

pub struct Tree {
    pub root: PathBuf,
    /// Where builds compile (shared across sessions).
    target: PathBuf,
}

impl Tree {
    pub fn new(home: &Path, target: Option<PathBuf>) -> Self {
        let root = home.join("creator");
        Self {
            target: target.unwrap_or_else(|| root.join("target")),
            root,
        }
    }

    /// Creates the workspace files if missing; refreshes the WIT copy.
    pub fn ensure(&self) -> Result<(), CreatorError> {
        let io = |p: &Path| {
            let p = p.to_owned();
            move |e: std::io::Error| CreatorError::Io(format!("{}: {e}", p.display()))
        };
        std::fs::create_dir_all(self.root.join("plugins")).map_err(io(&self.root))?;
        std::fs::create_dir_all(self.root.join("wit")).map_err(io(&self.root))?;
        std::fs::create_dir_all(self.root.join(".cargo")).map_err(io(&self.root))?;
        let write_if_missing = |name: &str, text: &str| -> Result<(), CreatorError> {
            let p = self.root.join(name);
            if !p.exists() {
                std::fs::write(&p, text).map_err(io(&p))?;
            }
            Ok(())
        };
        write_if_missing("Cargo.toml", WORKSPACE_TOML)?;
        write_if_missing("Cargo.lock", LOCK)?;
        write_if_missing(
            ".cargo/config.toml",
            "[build]\ntarget = \"wasm32-wasip2\"\n",
        )?;
        let wit = self.root.join("wit/core.wit");
        std::fs::write(&wit, pdh_templates::WIT).map_err(io(&wit))?;
        Ok(())
    }

    pub fn plugin_dir(&self, name: &str) -> PathBuf {
        self.root.join("plugins").join(name)
    }

    pub fn scaffold(&self, name: &str, world: &str) -> Result<Value, CreatorError> {
        if !pdh_templates::valid_name(name) {
            return Err(CreatorError::Invalid(format!(
                "plugin name {name:?} must be kebab-case ([a-z][a-z0-9-]*)"
            )));
        }
        let files = pdh_templates::render(world, name, "../../wit").ok_or_else(|| {
            CreatorError::Invalid(format!(
                "unknown world {world}; one of {}",
                pdh_templates::WORLDS.join(", ")
            ))
        })?;
        self.ensure()?;
        let dir = self.plugin_dir(name);
        if dir.exists() {
            return Err(CreatorError::Invalid(format!(
                "{name} already exists; edit it with plugin_build {{files}}"
            )));
        }
        let mut out = BTreeMap::new();
        for (path, text) in files {
            write_file(&dir, path, &text)?;
            out.insert(path.to_owned(), text);
        }
        Ok(json!({ "name": name, "world": world, "files": out }))
    }

    /// Writes `files`, builds, packages. Errors from cargo come back as data
    /// (`ok: false`), not as a failure of the tool.
    pub async fn build(
        &self,
        name: &str,
        files: &BTreeMap<String, String>,
    ) -> Result<Value, CreatorError> {
        self.ensure()?;
        let dir = self.plugin_dir(name);
        if !dir.join("pdh-plugin.toml").is_file() {
            return Err(CreatorError::Invalid(format!(
                "no plugin {name}; scaffold it first"
            )));
        }
        for (path, text) in files {
            check_writable(path, text)?;
            write_file(&dir, path, text)?;
        }
        let manifest_text = std::fs::read_to_string(dir.join("pdh-plugin.toml"))
            .map_err(|e| CreatorError::Io(e.to_string()))?;
        let manifest: toml::Table = manifest_text
            .parse()
            .map_err(|e| CreatorError::Invalid(format!("pdh-plugin.toml: {e}")))?;
        let artifact = manifest
            .get("plugin")
            .and_then(|p| p.get("artifact"))
            .and_then(|a| a.as_str())
            .ok_or_else(|| CreatorError::Invalid("pdh-plugin.toml needs plugin.artifact".into()))?
            .to_owned();
        if manifest
            .get("plugin")
            .and_then(|p| p.get("kind"))
            .and_then(|k| k.as_str())
            != Some("wasm")
        {
            return Err(CreatorError::Invalid(
                "Creator builds WASM plugins only (kind = \"wasm\")".into(),
            ));
        }

        let target = self.target.clone();
        let out =
            tokio::process::Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
                .current_dir(&self.root)
                .args([
                    "build",
                    "--release",
                    "--message-format=json-diagnostic-short",
                    "-p",
                    name,
                ])
                .env("CARGO_TARGET_DIR", &target)
                .env_remove("RUSTFLAGS")
                .stdin(Stdio::null())
                .output()
                .await
                .map_err(|e| CreatorError::Io(format!("running cargo: {e}")))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut errors = Vec::new();
        let mut warnings = 0usize;
        for line in stdout.lines() {
            let Ok(msg) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if msg["reason"] != "compiler-message" {
                continue;
            }
            let m = &msg["message"];
            match m["level"].as_str() {
                Some("error") => {
                    let span = m["spans"]
                        .as_array()
                        .and_then(|s| s.iter().find(|s| s["is_primary"] == true));
                    errors.push(json!({
                        "file": span.and_then(|s| s["file_name"].as_str()),
                        "line": span.and_then(|s| s["line_start"].as_u64()),
                        "message": m["rendered"].as_str().unwrap_or(m["message"].as_str().unwrap_or("")).trim(),
                    }));
                }
                Some("warning") => warnings += 1,
                _ => {}
            }
        }
        if !out.status.success() {
            if errors.is_empty() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let tail: String = stderr
                    .lines()
                    .rev()
                    .take(20)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n");
                errors.push(json!({ "message": tail }));
            }
            return Ok(json!({ "ok": false, "errors": errors }));
        }

        let built = target.join("wasm32-wasip2/release").join(&artifact);
        let bytes = std::fs::read(&built)
            .map_err(|e| CreatorError::Io(format!("{}: {e}", built.display())))?;
        let artifact_hash = blake3::hash(&bytes).to_hex().to_string();
        let source_hash = source_hash(&dir)?;
        let (clamped, dropped) = clamp_capabilities(&manifest_text)?;
        let short = &artifact_hash[..12];
        let package = self.root.join("builds").join(name).join(short);
        std::fs::create_dir_all(&package).map_err(|e| CreatorError::Io(e.to_string()))?;
        std::fs::write(package.join("pdh-plugin.toml"), &clamped)
            .map_err(|e| CreatorError::Io(e.to_string()))?;
        std::fs::write(package.join(&artifact), &bytes)
            .map_err(|e| CreatorError::Io(e.to_string()))?;
        if dir.join("config.schema.json").is_file() {
            std::fs::copy(
                dir.join("config.schema.json"),
                package.join("config.schema.json"),
            )
            .map_err(|e| CreatorError::Io(e.to_string()))?;
        }
        let record = Build {
            build_id: format!("{name}@{short}"),
            name: name.to_owned(),
            package,
            artifact_hash: artifact_hash.clone(),
            source_hash: source_hash.clone(),
            dropped: dropped.clone(),
        };
        let mut builds = self.builds();
        builds.insert(record.build_id.clone(), record.clone());
        self.save_builds(&builds)?;
        let latest_path = self.root.join("latest.json");
        let mut latest: BTreeMap<String, String> = std::fs::read_to_string(&latest_path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        latest.insert(name.to_owned(), record.build_id.clone());
        std::fs::write(
            &latest_path,
            serde_json::to_string_pretty(&latest).unwrap_or_default(),
        )
        .map_err(|e| CreatorError::Io(e.to_string()))?;
        Ok(json!({
            "ok": true,
            "build_id": record.build_id,
            "artifact_hash": artifact_hash,
            "source_hash": source_hash,
            "warnings": warnings,
            "capabilities_dropped": dropped,
        }))
    }

    pub fn builds(&self) -> BTreeMap<String, Build> {
        std::fs::read_to_string(self.root.join("builds.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn save_builds(&self, builds: &BTreeMap<String, Build>) -> Result<(), CreatorError> {
        let text = serde_json::to_string_pretty(builds).unwrap_or_default();
        std::fs::write(self.root.join("builds.json"), text)
            .map_err(|e| CreatorError::Io(e.to_string()))
    }

    /// A build by id (`name@hash`), or a plugin name meaning its latest build.
    pub fn build_record(&self, build_id: &str) -> Result<Build, CreatorError> {
        let mut builds = self.builds();
        if let Some(b) = builds.remove(build_id) {
            return Ok(b);
        }
        let latest = std::fs::read_to_string(self.root.join("latest.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<BTreeMap<String, String>>(&t).ok())
            .and_then(|m| m.get(build_id).cloned());
        latest
            .and_then(|id| builds.remove(&id))
            .ok_or_else(|| CreatorError::Invalid(format!("no build {build_id}; run plugin_build")))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Build {
    pub build_id: String,
    pub name: String,
    /// The packaged plugin directory (clamped manifest + artifact).
    pub package: PathBuf,
    pub artifact_hash: String,
    pub source_hash: String,
    /// Capabilities the source asked for beyond the ceiling.
    pub dropped: Value,
}

/// What a created plugin may change. `cargo build` runs build scripts and
/// proc macros on the host, so the model may not add a `build.rs` or edit
/// `Cargo.toml` (which could pull in arbitrary dependencies): the template's
/// dependency set (serde, serde_json, wit-bindgen, wasip3) is fixed.
fn check_writable(rel: &str, text: &str) -> Result<(), CreatorError> {
    let name = Path::new(rel)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if name == "build.rs"
        || name == "Cargo.toml"
        || name == "Cargo.lock"
        || rel.starts_with(".cargo")
    {
        return Err(CreatorError::Invalid(format!(
            "{rel}: build scripts and Cargo manifests can't be changed by Creator (they run code on the host); use the template's dependencies"
        )));
    }
    if name == "pdh-plugin.toml" && text.contains("kind") && !text.contains("kind = \"wasm\"") {
        return Err(CreatorError::Invalid(
            "Creator builds WASM plugins only".into(),
        ));
    }
    Ok(())
}

/// Writes `rel` under `dir`, refusing paths that leave it.
fn write_file(dir: &Path, rel: &str, text: &str) -> Result<(), CreatorError> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute()
        || rel_path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(CreatorError::Invalid(format!(
            "{rel}: files must stay inside the plugin directory"
        )));
    }
    let path = dir.join(rel_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| CreatorError::Io(e.to_string()))?;
    }
    std::fs::write(&path, text).map_err(|e| CreatorError::Io(format!("{}: {e}", path.display())))
}

/// blake3 over the plugin's files (sorted paths and contents).
pub fn source_hash(dir: &Path) -> Result<String, CreatorError> {
    let mut files = Vec::new();
    collect(dir, dir, &mut files)?;
    files.sort();
    let mut h = blake3::Hasher::new();
    for rel in files {
        let bytes = std::fs::read(dir.join(&rel)).map_err(|e| CreatorError::Io(e.to_string()))?;
        h.update(rel.as_bytes());
        h.update(&[0]);
        h.update(&bytes);
    }
    Ok(h.finalize().to_hex().to_string())
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), CreatorError> {
    for entry in std::fs::read_dir(dir)
        .map_err(|e| CreatorError::Io(e.to_string()))?
        .flatten()
    {
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == "target") {
            continue;
        }
        if path.is_dir() {
            collect(root, &path, out)?;
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

/// The capability ceiling for created plugins: workspace-only filesystem,
/// no network, no env, no exec, no reading the session (`log`, or events
/// through `[events] subscribe`). Returns the clamped manifest and what was
/// dropped (so a human can be asked to widen it at promote).
pub fn clamp_capabilities(manifest: &str) -> Result<(String, Value), CreatorError> {
    let mut table: toml::Table = manifest
        .parse()
        .map_err(|e| CreatorError::Invalid(format!("pdh-plugin.toml: {e}")))?;
    let caps = table
        .entry("capabilities")
        .or_insert_with(|| toml::Value::Table(Default::default()));
    let Some(caps) = caps.as_table_mut() else {
        return Err(CreatorError::Invalid(
            "[capabilities] must be a table".into(),
        ));
    };
    let strings = |v: Option<&toml::Value>| -> Vec<String> {
        v.and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let fs = strings(caps.get("fs"));
    let (kept_fs, dropped_fs): (Vec<String>, Vec<String>) = fs
        .into_iter()
        .partition(|f| f == "workspace:ro" || f == "workspace:rw");
    let net = strings(caps.get("net"));
    let env = strings(caps.get("env"));
    let exec = caps.get("exec").and_then(|v| v.as_bool()).unwrap_or(false);
    let log = caps.get("log").and_then(|v| v.as_bool()).unwrap_or(false);
    caps.insert(
        "fs".into(),
        toml::Value::Array(kept_fs.into_iter().map(toml::Value::String).collect()),
    );
    caps.insert("net".into(), toml::Value::Array(Vec::new()));
    caps.insert("env".into(), toml::Value::Array(Vec::new()));
    caps.insert("exec".into(), toml::Value::Boolean(false));
    caps.insert("log".into(), toml::Value::Boolean(false));
    let events = table
        .get_mut("events")
        .and_then(|e| e.as_table_mut())
        .and_then(|e| e.remove("subscribe"))
        .map(|v| strings(Some(&v)))
        .unwrap_or_default();
    let dropped = json!({ "fs": dropped_fs, "net": net, "env": env, "exec": exec, "log": log, "events": events });
    let text = toml::to_string(&table).map_err(|e| CreatorError::Invalid(e.to_string()))?;
    Ok((text, dropped))
}

/// Applies a human-approved widening to a packaged manifest.
pub fn widen(manifest: &str, widen: &Value) -> Result<String, CreatorError> {
    let mut table: toml::Table = manifest
        .parse()
        .map_err(|e: toml::de::Error| CreatorError::Invalid(e.to_string()))?;
    if let Some(caps) = table.get_mut("capabilities").and_then(|c| c.as_table_mut()) {
        for key in ["fs", "net", "env"] {
            if let Some(list) = widen[key].as_array() {
                let extra: Vec<toml::Value> = list
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| toml::Value::String(s.to_owned())))
                    .collect();
                if let Some(arr) = caps.get_mut(key).and_then(|v| v.as_array_mut()) {
                    arr.extend(extra);
                }
            }
        }
        for key in ["exec", "log"] {
            if widen[key] == true {
                caps.insert(key.into(), toml::Value::Boolean(true));
            }
        }
    }
    if let Some(list) = widen["events"].as_array().filter(|l| !l.is_empty()) {
        let topics: Vec<toml::Value> = list
            .iter()
            .filter_map(|v| v.as_str().map(|s| toml::Value::String(s.to_owned())))
            .collect();
        let events = table
            .entry("events")
            .or_insert_with(|| toml::Value::Table(Default::default()));
        if let Some(events) = events.as_table_mut() {
            events.insert("subscribe".into(), toml::Value::Array(topics));
        }
    }
    toml::to_string(&table).map_err(|e| CreatorError::Invalid(e.to_string()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn the_ceiling_drops_network_env_exec_and_non_workspace_fs() {
        let m = "[plugin]\nid = \"x\"\n[capabilities]\nfs = [\"workspace:rw\", \"/etc\"]\nnet = [\"api.example.com:443\"]\nenv = [\"HOME\"]\nexec = true\n";
        let (clamped, dropped) = clamp_capabilities(m).unwrap();
        let t: toml::Table = clamped.parse().unwrap();
        let caps = t["capabilities"].as_table().unwrap();
        assert_eq!(caps["fs"].as_array().unwrap().len(), 1);
        assert!(caps["net"].as_array().unwrap().is_empty());
        assert!(caps["env"].as_array().unwrap().is_empty());
        assert_eq!(caps["exec"].as_bool(), Some(false));
        assert_eq!(dropped["net"][0], "api.example.com:443");
        assert_eq!(dropped["fs"][0], "/etc");
        let widened = widen(&clamped, &json!({ "net": ["api.example.com:443"] })).unwrap();
        assert!(widened.contains("api.example.com:443"));
    }

    #[test]
    fn the_ceiling_drops_reading_the_session_until_a_human_widens_it() {
        let m = "[plugin]\nid = \"x\"\n[capabilities]\nlog = true\nfs = [\"data:rw\"]\n[events]\nsubscribe = [\"*\"]\n";
        let (clamped, dropped) = clamp_capabilities(m).unwrap();
        let t: toml::Table = clamped.parse().unwrap();
        assert_eq!(t["capabilities"]["log"].as_bool(), Some(false));
        assert!(t["events"].get("subscribe").is_none());
        assert_eq!(
            (
                dropped["log"].as_bool(),
                dropped["events"][0].as_str(),
                dropped["fs"][0].as_str()
            ),
            (Some(true), Some("*"), Some("data:rw"))
        );
        let widened: toml::Table =
            widen(&clamped, &json!({ "log": true, "events": ["session.*"] }))
                .unwrap()
                .parse()
                .unwrap();
        assert_eq!(widened["capabilities"]["log"].as_bool(), Some(true));
        assert_eq!(
            widened["events"]["subscribe"][0].as_str(),
            Some("session.*")
        );
    }

    #[test]
    fn files_cannot_escape_the_plugin_dir() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(write_file(dir.path(), "../evil.rs", "x").is_err());
        assert!(write_file(dir.path(), "/etc/passwd", "x").is_err());
        assert!(write_file(dir.path(), "src/lib.rs", "x").is_ok());
        assert!(check_writable("build.rs", "fn main(){}").is_err());
        assert!(check_writable("Cargo.toml", "").is_err());
        assert!(check_writable("pdh-plugin.toml", "kind = \"native\"").is_err());
        assert!(check_writable("src/lib.rs", "").is_ok());
    }
}
