//! `$PDH_HOME/settings.toml` (ADR 0024): what the Settings page changes,
//! written whole by the daemon. It is a profile layer composed right after
//! `profile.patch.toml` (which stays yours to edit by hand), and skipped in
//! `--safe`.
//!
//! - `[[plugin]]` entries, like a patch: `remove = true` for plugins you
//!   switched off (built-in ones too), and the `model` slot's budgets;
//! - `patches`: patches every new session starts with;
//! - `default_profile`, `aws` (Bedrock's region and profile), `clis` (a
//!   command per CLI when it is not the one on `PATH`);
//! - `models`: the `provider/model` ids model pickers show (none: all);
//! - `[codemax]`: the plan and implement models, and whether new sessions
//!   start with codemax on (ADR 0025).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::DaemonError;
use crate::profile::PatchEntry;

const HEADER: &str = "# Written by PDH's Settings page (ADR 0024); edits here are kept but the\n\
# page rewrites the whole file. Hand-written changes belong in profile.patch.toml.\n\n";

/// The router budget keys the Settings page sets on the `model` slot.
pub const BUDGET_KEYS: [&str; 4] = ["daily_budget", "session_budget", "budget", "ask_to_extend"];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UserSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    /// The mode new sessions start in, and open ones switch to (ask or
    /// auto; ADR 0027): the header's mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_mode: Option<String>,
    /// Patch names (or paths) every new session starts with.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub patches: Vec<String>,
    #[serde(skip_serializing_if = "Aws::is_empty")]
    pub aws: Aws,
    /// A command per CLI (`claude`, `codex`, `devin`) when not on `PATH`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub clis: BTreeMap<String, Vec<String>>,
    /// The `provider/model` ids model pickers show; empty shows them all.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(skip_serializing_if = "Codemax::is_empty")]
    pub codemax: Codemax,
    /// A model server of your own (OpenAI-compatible): Settings → Local
    /// model.
    #[serde(skip_serializing_if = "Local::is_empty")]
    pub local: Local,
    #[serde(rename = "plugin", skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<PatchEntry>,
}

/// Plan on a bigger model, implement on a cheaper one (ADR 0025).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Codemax {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub on_by_default: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub implement: Option<String>,
}

/// The local server's address when none is set.
pub const LOCAL_URL: &str = "http://127.0.0.1:8080/v1";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Local {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Tokens of context it serves (what compaction plans for).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

impl Local {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

pub const PLAN_MODEL: &str = "claude-plan/claude-opus-5-5";
pub const IMPLEMENT_MODEL: &str = "claude-plan/claude-sonnet-5-5";

impl Codemax {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The model plan mode routes to.
    pub fn plan_model(&self) -> String {
        self.plan.clone().unwrap_or_else(|| PLAN_MODEL.into())
    }

    /// The model the other modes route to.
    pub fn implement_model(&self) -> String {
        self.implement
            .clone()
            .unwrap_or_else(|| IMPLEMENT_MODEL.into())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Aws {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

impl Aws {
    fn is_empty(&self) -> bool {
        self.region.is_none() && self.profile.is_none()
    }
}

pub fn path(home: &Path) -> PathBuf {
    home.join("settings.toml")
}

impl UserSettings {
    /// The saved settings; none saved yet is the default.
    pub fn load(home: &Path) -> Result<Self, DaemonError> {
        let file = path(home);
        match std::fs::read_to_string(&file) {
            Ok(text) => toml::from_str(&text)
                .map_err(|e| DaemonError::Profile(format!("{}: {e}", file.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(DaemonError::Profile(format!("{}: {e}", file.display()))),
        }
    }

    pub fn save(&self, home: &Path) -> Result<(), DaemonError> {
        let text = toml::to_string(self).map_err(|e| DaemonError::Profile(e.to_string()))?;
        let file = path(home);
        let tmp = home.join(".settings.toml.tmp");
        std::fs::create_dir_all(home).map_err(|e| DaemonError::Profile(e.to_string()))?;
        std::fs::write(&tmp, format!("{HEADER}{text}"))
            .map_err(|e| DaemonError::Profile(e.to_string()))?;
        std::fs::rename(&tmp, &file).map_err(|e| DaemonError::Profile(e.to_string()))
    }

    /// Slots switched off.
    pub fn disabled(&self) -> Vec<String> {
        self.plugins
            .iter()
            .filter(|p| p.remove)
            .map(|p| p.slot.clone())
            .collect()
    }

    pub fn set_plugin(&mut self, slot: &str, enabled: bool) {
        self.plugins.retain(|p| !(p.remove && p.slot == slot));
        if !enabled {
            self.plugins.push(PatchEntry {
                slot: slot.to_owned(),
                remove: true,
                ..PatchEntry::default()
            });
        }
    }

    pub fn set_patch(&mut self, name: &str, on: bool) {
        self.patches.retain(|p| p != name);
        if on {
            self.patches.push(name.to_owned());
        }
    }

    /// Sets the local model server and rebuilds what it adds to every
    /// session: a `local` provider slot (the OpenAI-compatible plugin at
    /// `plugin`) and its catalog entry (the context window). Without a
    /// model there is no provider. The model is ticked for the pickers when
    /// any are ticked.
    pub fn set_local(&mut self, local: Local, plugin: &Path) {
        self.plugins
            .retain(|p| p.slot != "local" && p.slot != "catalog");
        let old = self.local.model.clone();
        self.local = local;
        if let Some(m) = old {
            self.models.retain(|x| *x != format!("local/{m}"));
        }
        let (Some(model), base) = (self.local.model.clone(), self.local.base_url.clone()) else {
            return;
        };
        let base = base.unwrap_or_else(|| LOCAL_URL.to_owned());
        self.plugins.push(PatchEntry {
            slot: "local".into(),
            wasm: Some(plugin.to_path_buf()),
            provide_as: Some("model-provider@1".into()),
            env: Some(vec!["LOCAL_API_KEY".into()]),
            config: Some(serde_json::json!({ "base_url": base, "model": model, "api_key_env": "LOCAL_API_KEY" })),
            ..PatchEntry::default()
        });
        let mut entry = serde_json::json!({ "provider": "local", "model": model, "tools": true,
                                            "input": 0.0, "output": 0.0 });
        if let Some(c) = self.local.context_window {
            entry["context_window"] = serde_json::json!(c);
        }
        self.plugins.push(PatchEntry {
            slot: "catalog".into(),
            config: Some(serde_json::json!({ "models": [entry] })),
            ..PatchEntry::default()
        });
        if !self.models.is_empty() {
            self.models.push(format!("local/{model}"));
        }
    }

    /// Ticks or unticks model ids for the pickers, keeping their order.
    pub fn pick(&mut self, ids: &[String], on: bool) {
        for id in ids {
            self.models.retain(|m| m != id);
            if on {
                self.models.push(id.clone());
            }
        }
    }

    /// The budgets set here (the `model` slot's [`BUDGET_KEYS`]).
    pub fn budgets(&self) -> Value {
        let mut out = Map::new();
        if let Some(config) = self.model_config() {
            for key in BUDGET_KEYS {
                if let Some(v) = config.get(key) {
                    out.insert(key.into(), v.clone());
                }
            }
        }
        Value::Object(out)
    }

    /// Sets the budgets: each [`BUDGET_KEYS`] key in `budgets` replaces the
    /// saved one (`null` or `{}` clears it).
    pub fn set_budgets(&mut self, budgets: &Value) {
        let entry = match self
            .plugins
            .iter_mut()
            .find(|p| p.slot == "model" && !p.remove)
        {
            Some(e) => e,
            None => {
                self.plugins.push(PatchEntry {
                    slot: "model".into(),
                    config: Some(Value::Object(Map::new())),
                    ..PatchEntry::default()
                });
                let last = self.plugins.len() - 1;
                &mut self.plugins[last]
            }
        };
        let config = entry
            .config
            .get_or_insert_with(|| Value::Object(Map::new()));
        for key in BUDGET_KEYS {
            let Some(v) = budgets.get(key) else { continue };
            let empty = v.is_null()
                || v.as_object()
                    .is_some_and(|o| o.values().all(Value::is_null));
            if let Some(obj) = config.as_object_mut() {
                if empty {
                    obj.remove(key);
                } else {
                    obj.insert(key.into(), v.clone());
                }
            }
        }
        // Nothing left on the model slot: drop the entry.
        self.plugins.retain(|p| {
            !(p.slot == "model"
                && !p.remove
                && p.config
                    .as_ref()
                    .is_none_or(|c| c.as_object().is_some_and(Map::is_empty)))
        });
    }

    fn model_config(&self) -> Option<&Map<String, Value>> {
        self.plugins
            .iter()
            .find(|p| p.slot == "model" && !p.remove)
            .and_then(|p| p.config.as_ref())
            .and_then(Value::as_object)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use serde_json::json;

    #[test]
    fn settings_round_trip_and_toggles_undo_themselves() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = UserSettings::load(dir.path()).unwrap();
        assert_eq!(s, UserSettings::default(), "none saved yet");
        s.set_plugin("web-search", false);
        s.set_plugin("budgets", false);
        s.set_patch("rust-hooks", true);
        s.set_budgets(&json!({ "daily_budget": { "dollars": 5.0 }, "ask_to_extend": false }));
        s.default_profile = Some("codemaxing".into());
        s.aws.region = Some("us-west-2".into());
        s.pick(&["openrouter/a".into(), "openrouter/b".into()], true);
        s.codemax.on_by_default = true;
        s.codemax.implement = Some("openrouter/b".into());
        s.save(dir.path()).unwrap();
        let text = std::fs::read_to_string(path(dir.path())).unwrap();
        assert!(text.starts_with("# Written by PDH's Settings page"));
        let back = UserSettings::load(dir.path()).unwrap();
        assert_eq!(back, s);
        assert_eq!(back.disabled(), ["web-search", "budgets"]);
        assert_eq!(back.budgets()["daily_budget"]["dollars"], 5.0);
        assert_eq!(back.models, ["openrouter/a", "openrouter/b"]);
        assert_eq!(back.codemax.plan_model(), PLAN_MODEL, "the default");
        assert_eq!(back.codemax.implement_model(), "openrouter/b");
        // Undo each: nothing is left.
        s.set_plugin("web-search", true);
        s.set_plugin("budgets", true);
        s.set_patch("rust-hooks", false);
        s.set_budgets(&json!({ "daily_budget": null, "ask_to_extend": null }));
        s.pick(&["openrouter/a".into(), "openrouter/b".into()], false);
        assert!(s.models.is_empty());
        assert!(s.plugins.is_empty(), "{:?}", s.plugins);
        assert!(s.patches.is_empty());
    }

    #[test]
    fn a_local_model_adds_its_provider_and_context_window() {
        let mut s = UserSettings {
            models: vec!["commandcode/x".into()],
            ..UserSettings::default()
        };
        let plugin = Path::new("/pdh/plugins-dist/model-openai-compat");
        s.set_local(
            Local {
                base_url: Some("http://192.168.1.227:8080/v1".into()),
                model: Some("inkling-2-mini".into()),
                context_window: Some(128_000),
            },
            plugin,
        );
        let local = s.plugins.iter().find(|p| p.slot == "local").unwrap();
        assert_eq!(local.wasm.as_deref(), Some(plugin));
        assert_eq!(local.provide_as.as_deref(), Some("model-provider@1"));
        assert_eq!(
            local.config.as_ref().unwrap()["base_url"],
            "http://192.168.1.227:8080/v1"
        );
        let catalog = s.plugins.iter().find(|p| p.slot == "catalog").unwrap();
        assert_eq!(
            catalog.config.as_ref().unwrap()["models"][0]["context_window"],
            128_000
        );
        assert!(
            s.models.contains(&"local/inkling-2-mini".to_owned()),
            "ticked for the pickers"
        );
        // Round trip, then no model: no provider, and its tick goes.
        let dir = tempfile::tempdir().unwrap();
        s.save(dir.path()).unwrap();
        assert_eq!(UserSettings::load(dir.path()).unwrap(), s);
        s.set_local(
            Local {
                model: None,
                ..s.local.clone()
            },
            plugin,
        );
        assert!(s.plugins.is_empty());
        assert_eq!(s.models, ["commandcode/x"]);
    }
}
