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
//! - `code_mode`: new sessions start with code mode on (ADR 0030);
//! - `automation_auto_merge`: automations with Auto-merge on approve their
//!   own `self.merge` / `task.merge` (ADR 0041);
//! - `auto_update`: release builds install new PDH releases by themselves
//!   (ADR 0046; unset = on);
//! - `context_limits`: tokens above which the compactor compacts, per
//!   `provider/model` (Settings → Models; ADR 0031 decision 3);
//! - `[codemax]`: the plan, implement and review models, whether new
//!   sessions start with codemax on (ADR 0025), its stages and limits, and
//!   `[codemax.friction]` (ADR 0029).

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
    /// Global number of steps before asking to continue, above agent defaults.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_step_limit: Option<std::num::NonZeroU64>,
    /// The mode new sessions start in, and open ones switch to (ask or
    /// auto; ADR 0027): the header's mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_mode: Option<String>,
    /// Days without activity before a session archives itself (ADR 0036);
    /// 0 never. Unset: 14.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_after_days: Option<u32>,
    /// Code mode on for new sessions (ADR 0030).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub code_mode: bool,
    /// Automations whose Auto-merge chip is on approve their own
    /// self.merge / task.merge (ADR 0041). Off by default.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub automation_auto_merge: bool,
    /// Release builds download and install new PDH releases by themselves
    /// (ADR 0046). `None` = on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_update: Option<bool>,
    /// Patch names (or paths) every new session starts with.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub patches: Vec<String>,
    /// Web search and fetch (ADR 0024 addendum): `None` is on; `false`
    /// removes every web slot from new sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web: Option<bool>,
    /// Kept (old files load) but no longer shown: Bedrock's region and profile.
    #[serde(skip_serializing_if = "Aws::is_empty")]
    pub aws: Aws,
    /// A command per CLI (`claude`, `codex`, `devin`) when not on `PATH`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub clis: BTreeMap<String, Vec<String>>,
    /// The `provider/model` ids model pickers show; empty shows them all.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// The compactor's `max_context_tokens` per `provider/model` (ADR 0031).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub context_limits: BTreeMap<String, u64>,
    /// Settings → Skills (ADR 0035): skills outside the profile's own
    /// folders that the skills index lists.
    #[serde(skip_serializing_if = "SkillsSettings::is_empty")]
    pub skills: SkillsSettings,
    #[serde(skip_serializing_if = "Codemax::is_empty")]
    pub codemax: Codemax,
    /// A model server of your own (OpenAI-compatible): Settings → Local
    /// model.
    #[serde(skip_serializing_if = "Local::is_empty")]
    pub local: Local,
    /// A local server that speaks the Anthropic Messages API.
    #[serde(skip_serializing_if = "Local::is_empty")]
    pub local_anthropic: Local,
    /// A work router or gateway speaking the Anthropic Messages API, each
    /// a provider slot (ADR 0024 addendum).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub custom_providers: Vec<CustomProvider>,
    /// `claude -p` with a gateway's variables, like a shell function that
    /// sets them and runs `claude`: each a provider slot with Opus, Sonnet
    /// and Haiku (ADR 0024 addendum).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub claude_clis: Vec<ClaudeCli>,
    #[serde(rename = "plugin", skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<PatchEntry>,
}

/// The slots that make up web search and fetch.
pub const WEB_SLOTS: [&str; 7] = [
    "web-search",
    "web-search-tavily",
    "web-search-exa",
    "web-search-firecrawl",
    "web-fetch",
    "web-fetch-jina",
    "web-fetch-firecrawl",
];

/// `[[custom_providers]]`: an Anthropic-compatible endpoint with a bearer key.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CustomProvider {
    pub name: String,
    pub base_url: String,
    pub models: Vec<CustomModel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CustomModel {
    pub id: String,
    pub name: String,
}

impl CustomProvider {
    /// The name, lowercased, other characters as `-`: how Settings and the
    /// keychain know the provider.
    pub fn slug(&self) -> String {
        slug(&self.name)
    }

    /// The profile slot (and model-id prefix): `custom-<slug>`, so it can
    /// never be a core slot such as `tasks` or `budgets`.
    pub fn slot(&self) -> String {
        custom_slot(&self.slug())
    }

    /// The env name its key is saved under.
    pub fn env(&self) -> String {
        custom_env(&self.slug())
    }
}

/// `[[claude_clis]]`: Claude Code run with a gateway's environment. The
/// model ids are `claude-<slug>/opus|sonnet|haiku` (`--model opus`, which
/// `ANTHROPIC_DEFAULT_OPUS_MODEL` maps to the gateway's id), shown as
/// `<slug>-opus`, ….
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClaudeCli {
    pub name: String,
    /// `ANTHROPIC_BASE_URL`; empty leaves Claude Code's own.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub base_url: String,
    /// The gateway's model id behind each alias; an empty one is left out.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub opus: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sonnet: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub haiku: String,
    /// The command Claude Code runs for its key, as `apiKeyHelper` in
    /// its settings.json; empty uses the one in `~/.claude/settings.json`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub api_key_helper: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// More variables, set last.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl ClaudeCli {
    pub fn slug(&self) -> String {
        slug(&self.name)
    }

    /// `claude-<slug>`: its profile slot and model-id prefix.
    pub fn slot(&self) -> String {
        format!("claude-{}", self.slug())
    }

    /// `(alias, gateway id)` for each model it has.
    pub fn models(&self) -> Vec<(&'static str, &str)> {
        [
            ("opus", self.opus.trim()),
            ("sonnet", self.sonnet.trim()),
            ("haiku", self.haiku.trim()),
        ]
        .into_iter()
        .filter(|(_, id)| !id.is_empty())
        .collect()
    }

    /// What `claude` runs with: the base URL, each alias's model, the
    /// default (Sonnet, else the first) and the small fast one (Haiku,
    /// else the default), then `env`.
    pub fn env_vars(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        if !self.base_url.trim().is_empty() {
            out.insert("ANTHROPIC_BASE_URL".into(), self.base_url.trim().to_owned());
        }
        let models = self.models();
        for (alias, id) in &models {
            out.insert(
                format!("ANTHROPIC_DEFAULT_{}_MODEL", alias.to_ascii_uppercase()),
                (*id).to_owned(),
            );
        }
        let pick = |alias: &str| models.iter().find(|(a, _)| *a == alias).map(|(_, id)| *id);
        if let Some(default) = pick("sonnet").or_else(|| models.first().map(|(_, id)| *id)) {
            out.insert("ANTHROPIC_MODEL".into(), default.to_owned());
            let fast = pick("haiku").unwrap_or(default);
            out.insert("ANTHROPIC_SMALL_FAST_MODEL".into(), fast.to_owned());
        }
        for (k, v) in &self.env {
            out.insert(k.clone(), v.clone());
        }
        out
    }

    /// The `model-claude-sdk` config: `env`, the default model and the
    /// key helper (its own, else the user's settings.json's, read by the
    /// plugin at each start).
    pub fn config(&self) -> Value {
        let model = self.models().first().map_or("sonnet", |(a, _)| *a);
        let mut config = serde_json::json!({ "model": model, "env": self.env_vars() });
        match self.api_key_helper.trim() {
            "" => config["user_api_key_helper"] = Value::Bool(true),
            helper => config["api_key_helper"] = Value::String(helper.to_owned()),
        }
        config
    }
}

/// `work-router` → `custom-work-router`, the profile slot of a custom provider.
pub fn custom_slot(slug: &str) -> String {
    format!("custom-{slug}")
}

/// `Work Router!` → `work-router`.
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_owned()
}

/// `work-router` → `ANTHROPIC_CUSTOM_WORK_ROUTER_API_KEY`.
pub fn custom_env(slot: &str) -> String {
    format!(
        "ANTHROPIC_CUSTOM_{}_API_KEY",
        slot.to_ascii_uppercase().replace('-', "_")
    )
}

/// `[skills]`: `allow` names skills from `~/.claude/skills`,
/// `~/.agents/skills` and workspaces that the index lists.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkillsSettings {
    pub allow: Vec<String>,
}

impl SkillsSettings {
    pub fn is_empty(&self) -> bool {
        self.allow.is_empty()
    }

    /// Lists (`on`) or unlists a skill, keeping the order.
    pub fn set(&mut self, name: &str, on: bool) {
        self.allow.retain(|n| n != name);
        if on {
            self.allow.push(name.to_owned());
        }
    }
}

/// Plan on a bigger model, implement on a cheaper one (ADR 0025); hand a
/// stuck implementer back to the planner and review its work (ADR 0029,
/// decision 7). Unset fields take the defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Codemax {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub on_by_default: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub implement: Option<String>,
    /// Reviews implemented turns; unset, the plan model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_model: Option<String>,
    /// Stages, each on unless set off: start in plan mode, switch to the
    /// implement model on approval, hand back, review.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_first: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_on_approval: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handback: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_handbacks: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_rounds: Option<u64>,
    #[serde(skip_serializing_if = "Friction::is_empty")]
    pub friction: Friction,
}

/// What counts as a stuck implementer (ADR 0029, decision 2): a
/// sensitivity preset, and each threshold set by hand on top (0 or `false`
/// turns a signal off).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Friction {
    /// `low`, `medium` (the default) or `high`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sensitivity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repeat: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub churn_edits: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub churn_revert: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub same_failure: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_streak: Option<u64>,
    /// Share of the turn's steps, 0 to 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked: Option<bool>,
}

/// The friction thresholds' names, as the guard's config has them.
pub const FRICTION_COUNTS: [&str; 4] = ["repeat", "churn_edits", "same_failure", "error_streak"];
pub const FRICTION_SWITCHES: [&str; 2] = ["churn_revert", "asked"];
pub const SENSITIVITIES: [&str; 3] = ["low", "medium", "high"];

impl Friction {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The guard's config keys for what is set.
    pub fn json(&self) -> Map<String, Value> {
        let mut out = Map::new();
        if let Some(s) = &self.sensitivity {
            out.insert("sensitivity".into(), Value::from(s.as_str()));
        }
        for (key, v) in [
            ("repeat", self.repeat),
            ("churn_edits", self.churn_edits),
            ("same_failure", self.same_failure),
            ("error_streak", self.error_streak),
        ] {
            if let Some(v) = v {
                out.insert(key.into(), Value::from(v));
            }
        }
        for (key, v) in [("churn_revert", self.churn_revert), ("asked", self.asked)] {
            if let Some(v) = v {
                out.insert(key.into(), Value::from(v));
            }
        }
        if let Some(b) = self.budget {
            out.insert("budget".into(), Value::from(b));
        }
        out
    }

    /// Sets what `v` names (the page's `friction` object); `null` or an
    /// empty string unsets a key, so it takes the preset again.
    pub fn set(&mut self, v: &Value) -> Result<(), DaemonError> {
        let Some(o) = v.as_object() else {
            return Ok(());
        };
        let bad = |key: &str, v: &Value| {
            DaemonError::Profile(format!("codemax friction {key}: {v} is not a valid value"))
        };
        let unset = |v: &Value| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty());
        for (key, val) in o {
            match key.as_str() {
                "sensitivity" => {
                    self.sensitivity = if unset(val) {
                        None
                    } else {
                        match val.as_str() {
                            Some(s) if SENSITIVITIES.contains(&s) => Some(s.to_owned()),
                            _ => return Err(bad(key, val)),
                        }
                    }
                }
                "repeat" | "churn_edits" | "same_failure" | "error_streak" => {
                    let n = if unset(val) {
                        None
                    } else {
                        Some(
                            val.as_u64()
                                .or_else(|| val.as_str().and_then(|s| s.trim().parse().ok()))
                                .or_else(|| (val == &Value::Bool(false)).then_some(0))
                                .ok_or_else(|| bad(key, val))?,
                        )
                    };
                    match key.as_str() {
                        "repeat" => self.repeat = n,
                        "churn_edits" => self.churn_edits = n,
                        "same_failure" => self.same_failure = n,
                        _ => self.error_streak = n,
                    }
                }
                "churn_revert" | "asked" => {
                    let b = if unset(val) {
                        None
                    } else {
                        Some(val.as_bool().ok_or_else(|| bad(key, val))?)
                    };
                    if key == "asked" {
                        self.asked = b;
                    } else {
                        self.churn_revert = b;
                    }
                }
                "budget" => {
                    self.budget = if unset(val) {
                        None
                    } else {
                        let b = val
                            .as_f64()
                            .or_else(|| val.as_str().and_then(|s| s.trim().parse().ok()))
                            .or_else(|| (val == &Value::Bool(false)).then_some(0.0))
                            .filter(|b| (0.0..=1.0).contains(b))
                            .ok_or_else(|| bad(key, val))?;
                        Some(b)
                    }
                }
                other => {
                    return Err(DaemonError::Profile(format!(
                        "codemax friction has no {other:?}"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// The local server's address when none is set.
pub const LOCAL_URL: &str = "http://127.0.0.1:8080/v1";

/// The local Anthropic-style server's address when none is set.
pub const LOCAL_ANTHROPIC_URL: &str = "http://127.0.0.1:8080";

/// Where a local Anthropic server's key goes.
pub const LOCAL_ANTHROPIC_ENV: &str = "ANTHROPIC_LOCAL_API_KEY";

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
    pub fn is_empty(&self) -> bool {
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

    /// The model that reviews implemented turns.
    pub fn review_model(&self) -> String {
        self.review_model
            .clone()
            .unwrap_or_else(|| self.plan_model())
    }

    /// A new codemax session starts in plan mode.
    pub fn plan_first(&self) -> bool {
        self.plan_first.unwrap_or(true)
    }

    /// Approving the plan moves to the implement model; off, the plan model
    /// implements too.
    pub fn switch_on_approval(&self) -> bool {
        self.switch_on_approval.unwrap_or(true)
    }

    pub fn handback(&self) -> bool {
        self.handback.unwrap_or(true)
    }

    pub fn review(&self) -> bool {
        self.review.unwrap_or(true)
    }

    /// The model the modes other than plan route to: the implement model,
    /// or the plan model when approval doesn't switch.
    pub fn working_model(&self) -> String {
        if self.switch_on_approval() {
            self.implement_model()
        } else {
            self.plan_model()
        }
    }

    /// What the Settings page shows: every value, defaults filled in, and
    /// the friction keys set by hand.
    pub fn page(&self) -> Value {
        serde_json::json!({
            "on_by_default": self.on_by_default,
            "plan": self.plan_model(),
            "implement": self.implement_model(),
            "review_model": self.review_model.clone().unwrap_or_default(),
            "plan_first": self.plan_first(),
            "switch_on_approval": self.switch_on_approval(),
            "handback": self.handback(),
            "review": self.review(),
            "max_handbacks": self.max_handbacks.unwrap_or(2),
            "review_rounds": self.review_rounds.unwrap_or(2),
            "friction": Value::Object(self.friction.json()),
        })
    }

    /// Applies the page's `codemax` object: models (an empty one is the
    /// default), stage switches, limits and `friction`.
    pub fn set(&mut self, c: &Value) -> Result<(), DaemonError> {
        let text = |v: &Value| {
            v.as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        };
        if let Some(on) = c.get("on_by_default").and_then(Value::as_bool) {
            self.on_by_default = on;
        }
        for (key, slot) in [
            ("plan", &mut self.plan),
            ("implement", &mut self.implement),
            ("review_model", &mut self.review_model),
        ] {
            if let Some(m) = c.get(key) {
                *slot = text(m);
            }
        }
        for (key, slot) in [
            ("plan_first", &mut self.plan_first),
            ("switch_on_approval", &mut self.switch_on_approval),
            ("handback", &mut self.handback),
            ("review", &mut self.review),
        ] {
            if let Some(v) = c.get(key) {
                // Saved only when off: on is the default.
                *slot = v.as_bool().filter(|on| !on);
            }
        }
        for (key, slot) in [
            ("max_handbacks", &mut self.max_handbacks),
            ("review_rounds", &mut self.review_rounds),
        ] {
            if let Some(v) = c.get(key) {
                *slot = if v.is_null() {
                    None
                } else {
                    Some(
                        v.as_u64()
                            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                            .filter(|n| *n <= 20)
                            .ok_or_else(|| {
                                DaemonError::Profile(format!(
                                    "codemax {key}: {v} is not a number from 0 to 20"
                                ))
                            })?,
                    )
                };
            }
        }
        if let Some(f) = c.get("friction") {
            self.friction.set(f)?;
        }
        Ok(())
    }

    /// The guard's config past its two models: the stage switches, limits
    /// and friction rules (`implement` and `plan` are the caller's).
    pub fn guard_config(&self) -> Map<String, Value> {
        let mut out = self.friction.json();
        out.insert("handback".into(), Value::from(self.handback()));
        out.insert("review".into(), Value::from(self.review()));
        if let Some(m) = &self.review_model {
            out.insert("review_model".into(), Value::from(m.as_str()));
        }
        if let Some(n) = self.max_handbacks {
            out.insert("max_handbacks".into(), Value::from(n));
        }
        if let Some(n) = self.review_rounds {
            out.insert("review_rounds".into(), Value::from(n));
        }
        out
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
    pub fn set_agent_step_limit(&mut self, value: &Value) -> Result<(), DaemonError> {
        self.agent_step_limit = match value {
            Value::Null => None,
            Value::String(s) if s.trim().is_empty() => None,
            _ => Some(
                value.as_u64()
                    .or_else(|| value.as_str()?.trim().parse().ok())
                    .filter(|n| *n <= i64::MAX as u64)
                    .and_then(std::num::NonZeroU64::new)
                    .ok_or_else(|| DaemonError::Profile(
                        "agent step limit must be a positive whole number (or blank for defaults)".into(),
                    ))?,
            ),
        };
        Ok(())
    }

    /// The saved settings; none saved yet is the default. A file that fails
    /// to parse is an error (see [`Self::load_or_default`] for callers that
    /// must keep running).
    pub fn load(home: &Path) -> Result<Self, DaemonError> {
        let file = path(home);
        match std::fs::read_to_string(&file) {
            Ok(text) => toml::from_str(&text)
                .map_err(|e| DaemonError::Profile(format!("{}: {e}", file.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(DaemonError::Profile(format!("{}: {e}", file.display()))),
        }
    }

    /// The saved settings without failing: `None` (with a warning) when the
    /// file can't be read or parsed, so a hand-edit mistake can't take a
    /// session down.
    pub fn load_or_default(home: &Path) -> Option<Self> {
        match Self::load(home) {
            Ok(u) => Some(u),
            Err(e) => {
                tracing::warn!(%e, "settings.toml unreadable; running as unconfigured");
                None
            }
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
        self.plugins.retain(|p| p.slot != "local");
        let old = self.local.model.clone();
        self.local = local;
        if let Some(m) = old {
            self.models.retain(|x| *x != format!("local/{m}"));
        }
        if let Some(model) = self.local.model.clone() {
            let base = self
                .local
                .base_url
                .clone()
                .unwrap_or_else(|| LOCAL_URL.to_owned());
            self.plugins.push(PatchEntry {
                slot: "local".into(),
                wasm: Some(plugin.to_path_buf()),
                provide_as: Some("model-provider@1".into()),
                env: Some(vec!["LOCAL_API_KEY".into()]),
                config: Some(serde_json::json!({ "base_url": base, "model": model, "api_key_env": "LOCAL_API_KEY" })),
                ..PatchEntry::default()
            });
            if !self.models.is_empty() {
                self.models.push(format!("local/{model}"));
            }
        }
        self.rebuild_catalog();
    }

    /// Like [`Self::set_local`] for a server that speaks the Anthropic
    /// Messages API: slot `local-anthropic` (the Anthropic plugin at
    /// `plugin`, key `ANTHROPIC_LOCAL_API_KEY` sent as `x-api-key`).
    pub fn set_local_anthropic(&mut self, local: Local, plugin: &Path) {
        self.plugins.retain(|p| p.slot != "local-anthropic");
        let old = self.local_anthropic.model.clone();
        self.local_anthropic = local;
        if let Some(m) = old {
            self.models.retain(|x| *x != format!("local-anthropic/{m}"));
        }
        if let Some(model) = self.local_anthropic.model.clone() {
            let base = self
                .local_anthropic
                .base_url
                .clone()
                .unwrap_or_else(|| LOCAL_ANTHROPIC_URL.to_owned());
            self.plugins.push(PatchEntry {
                slot: "local-anthropic".into(),
                wasm: Some(plugin.to_path_buf()),
                provide_as: Some("model-provider@1".into()),
                env: Some(vec![LOCAL_ANTHROPIC_ENV.into()]),
                config: Some(serde_json::json!({ "base_url": base, "model": model,
                                                 "api_key_env": LOCAL_ANTHROPIC_ENV })),
                ..PatchEntry::default()
            });
            if !self.models.is_empty() {
                self.models.push(format!("local-anthropic/{model}"));
            }
        }
        self.rebuild_catalog();
    }

    /// Replaces the custom providers: one slot of the Anthropic plugin at
    /// `plugin` per provider (bearer auth, its key in the env name
    /// [`CustomProvider::env`]) and a catalog entry per model. Models that
    /// are gone leave the pickers; new ones join them when any are ticked.
    pub fn set_custom_providers(
        &mut self,
        providers: Vec<CustomProvider>,
        plugin: &Path,
    ) -> Result<(), DaemonError> {
        let mut seen = Vec::new();
        for p in &providers {
            let slot = p.slot();
            let bad = |m: &str| DaemonError::Profile(format!("custom provider {:?}: {m}", p.name));
            if p.slug().is_empty() {
                return Err(bad("the name needs letters or digits"));
            }
            if seen.contains(&slot) {
                return Err(bad("two providers share this name"));
            }
            let url = p.base_url.trim();
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err(bad("the base URL starts with http:// or https://"));
            }
            if p.models.iter().any(|m| m.id.trim().is_empty()) {
                return Err(bad("a model needs an id"));
            }
            seen.push(slot);
        }
        let ids = |list: &[CustomProvider]| -> Vec<String> {
            list.iter()
                .flat_map(|p| {
                    let slot = p.slot();
                    p.models.iter().map(move |m| format!("{slot}/{}", m.id))
                })
                .collect()
        };
        let before = ids(&self.custom_providers);
        let after = ids(&providers);
        let old_slots: Vec<String> = self
            .custom_providers
            .iter()
            .map(CustomProvider::slot)
            .collect();
        self.plugins.retain(|p| !old_slots.contains(&p.slot));
        self.models
            .retain(|m| !before.contains(m) || after.contains(m));
        if !self.models.is_empty() {
            for id in after.iter().filter(|id| !before.contains(id)) {
                self.models.push(id.clone());
            }
        }
        for p in &providers {
            let first = p.models.first().map(|m| m.id.clone()).unwrap_or_default();
            self.plugins.push(PatchEntry {
                slot: p.slot(),
                wasm: Some(plugin.to_path_buf()),
                provide_as: Some("model-provider@1".into()),
                env: Some(vec![p.env()]),
                config: Some(
                    serde_json::json!({ "base_url": p.base_url.trim(), "model": first,
                                                 "auth": "bearer", "api_key_env": p.env() }),
                ),
                ..PatchEntry::default()
            });
        }
        self.custom_providers = providers;
        self.rebuild_catalog();
        Ok(())
    }

    /// Replaces the custom Claude CLIs: one `model-claude-sdk` slot at
    /// `plugin` per CLI and a catalog entry per model; pickers follow as
    /// for custom providers.
    pub fn set_claude_clis(
        &mut self,
        clis: Vec<ClaudeCli>,
        plugin: &Path,
    ) -> Result<(), DaemonError> {
        let mut seen = Vec::new();
        for c in &clis {
            let bad = |m: &str| DaemonError::Profile(format!("Claude CLI {:?}: {m}", c.name));
            let slug = c.slug();
            if slug.is_empty() {
                return Err(bad("the name needs letters or digits"));
            }
            // claude-plan and claude_code are PDH's own.
            if matches!(slug.as_str(), "plan" | "code" | "sdk") {
                return Err(bad("this name is PDH's own; pick another"));
            }
            if seen.contains(&slug) {
                return Err(bad("two Claude CLIs share this name"));
            }
            let url = c.base_url.trim();
            if !url.is_empty() && !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err(bad("the base URL starts with http:// or https://"));
            }
            if c.models().is_empty() {
                return Err(bad("give at least one of opus, sonnet and haiku"));
            }
            if let Some(k) = c.env.keys().find(|k| {
                k.is_empty() || !k.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            }) {
                return Err(bad(&format!("{k:?} is not a variable name")));
            }
            seen.push(slug);
        }
        let ids = |list: &[ClaudeCli]| -> Vec<String> {
            list.iter()
                .flat_map(|c| {
                    let slot = c.slot();
                    c.models()
                        .into_iter()
                        .map(move |(alias, _)| format!("{slot}/{alias}"))
                })
                .collect()
        };
        let before = ids(&self.claude_clis);
        let after = ids(&clis);
        let old_slots: Vec<String> = self.claude_clis.iter().map(ClaudeCli::slot).collect();
        self.plugins.retain(|p| !old_slots.contains(&p.slot));
        self.models
            .retain(|m| !before.contains(m) || after.contains(m));
        if !self.models.is_empty() {
            for id in after.iter().filter(|id| !before.contains(id)) {
                self.models.push(id.clone());
            }
        }
        for c in &clis {
            self.plugins.push(PatchEntry {
                slot: c.slot(),
                process: Some(plugin.to_path_buf()),
                provide_as: Some("model-provider@1".into()),
                config: Some(c.config()),
                ..PatchEntry::default()
            });
        }
        self.claude_clis = clis;
        self.rebuild_catalog();
        Ok(())
    }

    /// Turns web search and fetch on (the default) or off: off removes
    /// every web slot from new sessions.
    pub fn set_web(&mut self, on: bool) {
        self.web = (!on).then_some(false);
        for slot in WEB_SLOTS {
            self.set_plugin(slot, on);
        }
    }

    /// The one `catalog` entry that carries every Settings-made model:
    /// the local servers' and the custom providers' (price 0, tools on,
    /// context window when known).
    fn rebuild_catalog(&mut self) {
        self.plugins.retain(|p| p.slot != "catalog");
        let mut models = Vec::new();
        let mut add = |provider: &str, model: &str, name: Option<&str>, window: Option<u64>| {
            let mut entry = serde_json::json!({ "provider": provider, "model": model,
                                                "tools": true, "input": 0.0, "output": 0.0 });
            if let Some(c) = window {
                entry["context_window"] = serde_json::json!(c);
            }
            if let Some(n) = name.filter(|n| !n.trim().is_empty()) {
                entry["name"] = serde_json::json!(n.trim());
            }
            models.push(entry);
        };
        if let Some(m) = &self.local.model {
            add("local", m, None, self.local.context_window);
        }
        if let Some(m) = &self.local_anthropic.model {
            add(
                "local-anthropic",
                m,
                None,
                self.local_anthropic.context_window,
            );
        }
        for p in &self.custom_providers {
            for m in &p.models {
                add(&p.slot(), &m.id, Some(&m.name), p.context_window);
            }
        }
        for c in &self.claude_clis {
            for (alias, _) in c.models() {
                let name = format!("{}-{alias}", c.slug());
                add(&c.slot(), alias, Some(&name), c.context_window);
            }
        }
        if !models.is_empty() {
            self.plugins.push(PatchEntry {
                slot: "catalog".into(),
                config: Some(serde_json::json!({ "models": models })),
                ..PatchEntry::default()
            });
        }
    }

    /// Sets or clears (`null`, `0` or `""`) the compaction limit of each
    /// `provider/model` in `limits`; a string may use `_` or `,`.
    pub fn set_context_limits(&mut self, limits: &Value) -> Result<(), DaemonError> {
        let Some(map) = limits.as_object() else {
            return Err(DaemonError::Profile(format!(
                "context_limits is {{\"provider/model\": tokens}}, not {limits}"
            )));
        };
        for (id, v) in map {
            if !id.contains('/') {
                return Err(DaemonError::Profile(format!(
                    "context_limits keys are provider/model, not {id:?}"
                )));
            }
            let n = match v {
                Value::Null => None,
                Value::Number(n) => n.as_u64(),
                Value::String(t) if t.trim().is_empty() => None,
                Value::String(t) => {
                    Some(t.trim().replace(['_', ','], "").parse().map_err(|_| {
                        DaemonError::Profile(format!(
                            "context limit for {id}: {t:?} is not a number"
                        ))
                    })?)
                }
                other => {
                    return Err(DaemonError::Profile(format!(
                        "context limit for {id}: {other} is not a number"
                    )));
                }
            };
            match n.filter(|&n| n > 0) {
                Some(n) if n < 1_000 => {
                    return Err(DaemonError::Profile(format!(
                        "context limit for {id}: {n} is too small (at least 1000 tokens)"
                    )));
                }
                Some(n) => {
                    self.context_limits.insert(id.clone(), n);
                }
                None => {
                    self.context_limits.remove(id);
                }
            }
        }
        Ok(())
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
    fn a_custom_provider_named_tasks_does_not_clobber_a_core_slot() {
        let mut s = UserSettings::default();
        s.set_plugin("tasks", false);
        let core = s.plugins.clone();
        let p = |name: &str| CustomProvider {
            name: name.into(),
            base_url: "https://x.example.com".into(),
            models: vec![CustomModel {
                id: "m".into(),
                name: "m".into(),
            }],
            context_window: None,
        };
        s.set_custom_providers(vec![p("Tasks"), p("Budgets")], Path::new("/p"))
            .unwrap();
        assert!(s.plugins.iter().any(|e| e.slot == "custom-tasks"));
        assert!(
            s.plugins
                .iter()
                .all(|e| e.slot != "tasks" || core.iter().any(|c| c == e))
        );
        assert!(
            core.iter().all(|c| s.plugins.contains(c)),
            "core entries kept"
        );
        s.set_custom_providers(vec![], Path::new("/p")).unwrap();
        assert!(
            core.iter().all(|c| s.plugins.contains(c)),
            "removal keeps core entries"
        );
        assert!(s.plugins.iter().all(|e| !e.slot.starts_with("custom-")));
    }

    fn promise() -> ClaudeCli {
        ClaudeCli {
            name: "Promise".into(),
            base_url: "https://gw.example/sub".into(),
            opus: "gov.opus[1m]".into(),
            sonnet: "gov.sonnet[1m]".into(),
            haiku: "gov.haiku[1m]".into(),
            ..ClaudeCli::default()
        }
    }

    #[test]
    fn a_claude_cli_is_a_claude_sdk_slot_with_three_models() {
        let mut s = UserSettings {
            models: vec!["claude-plan/claude-opus-5-5".into()],
            ..UserSettings::default()
        };
        s.set_claude_clis(vec![promise()], Path::new("/dist/model-claude-sdk"))
            .unwrap();
        let entry = s
            .plugins
            .iter()
            .find(|p| p.slot == "claude-promise")
            .unwrap();
        assert_eq!(
            entry.process.as_deref(),
            Some(Path::new("/dist/model-claude-sdk"))
        );
        let config = entry.config.clone().unwrap();
        assert_eq!(config["model"], "opus");
        assert_eq!(config["user_api_key_helper"], true);
        assert_eq!(
            config["env"],
            json!({ "ANTHROPIC_BASE_URL": "https://gw.example/sub",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL": "gov.opus[1m]",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL": "gov.sonnet[1m]",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "gov.haiku[1m]",
                    "ANTHROPIC_MODEL": "gov.sonnet[1m]",
                    "ANTHROPIC_SMALL_FAST_MODEL": "gov.haiku[1m]" })
        );
        let catalog = s.plugins.iter().find(|p| p.slot == "catalog").unwrap();
        let names: Vec<&str> = catalog.config.as_ref().unwrap()["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["promise-opus", "promise-sonnet", "promise-haiku"]);
        assert!(
            s.models.contains(&"claude-promise/haiku".to_owned()),
            "ticked lists gain them"
        );

        // Its own helper and env; an alias left empty leaves its model out.
        let mut own = promise();
        own.api_key_helper = "~/bin/key.sh".into();
        own.haiku = String::new();
        own.env.insert("ANTHROPIC_MODEL".into(), "custom".into());
        s.set_claude_clis(vec![own], Path::new("/p")).unwrap();
        let config = s
            .plugins
            .iter()
            .find(|p| p.slot == "claude-promise")
            .unwrap()
            .config
            .clone()
            .unwrap();
        assert_eq!(config["api_key_helper"], "~/bin/key.sh");
        assert_eq!(config.get("user_api_key_helper"), None);
        assert_eq!(config["env"]["ANTHROPIC_MODEL"], "custom");
        assert_eq!(
            config["env"]["ANTHROPIC_SMALL_FAST_MODEL"],
            "gov.sonnet[1m]"
        );
        assert!(!s.models.contains(&"claude-promise/haiku".to_owned()));

        s.set_claude_clis(vec![], Path::new("/p")).unwrap();
        assert!(
            s.plugins
                .iter()
                .all(|p| p.slot != "claude-promise" && p.slot != "catalog")
        );
        assert_eq!(s.models, ["claude-plan/claude-opus-5-5"]);
    }

    #[test]
    fn claude_clis_are_checked() {
        let mut s = UserSettings::default();
        let with = |f: fn(&mut ClaudeCli)| {
            let mut c = promise();
            f(&mut c);
            vec![c]
        };
        for bad in [
            with(|c| c.name = "Plan".into()),
            with(|c| c.name = "!!".into()),
            with(|c| c.base_url = "gw.example".into()),
            with(|c| {
                c.opus.clear();
                c.sonnet.clear();
                c.haiku.clear();
            }),
            with(|c| {
                c.env.insert("NOT A NAME".into(), "x".into());
            }),
            vec![promise(), promise()],
        ] {
            assert!(s.set_claude_clis(bad, Path::new("/p")).is_err());
        }
        assert!(s.plugins.is_empty());
        let text = {
            s.set_claude_clis(vec![promise()], Path::new("/p")).unwrap();
            toml::to_string(&s).unwrap()
        };
        assert!(
            text.contains("[[claude_clis]]") && !text.contains("\napi_key_helper"),
            "{text}"
        );
        let back: UserSettings = toml::from_str(&text).unwrap();
        assert_eq!(back.claude_clis, [promise()]);
    }

    #[test]
    fn automation_auto_merge_is_written_only_when_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = UserSettings::default();
        let text = toml::to_string(&s).unwrap();
        assert!(!text.contains("automation_auto_merge"), "{text}");
        s.automation_auto_merge = true;
        s.save(dir.path()).unwrap();
        let text = std::fs::read_to_string(path(dir.path())).unwrap();
        assert!(text.contains("automation_auto_merge = true"), "{text}");
        assert!(
            UserSettings::load(dir.path())
                .unwrap()
                .automation_auto_merge
        );
    }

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
        s.code_mode = true;
        s.save(dir.path()).unwrap();
        let text = std::fs::read_to_string(path(dir.path())).unwrap();
        assert!(text.starts_with("# Written by PDH's Settings page"));
        assert!(text.contains("code_mode = true"), "{text}");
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
        s.code_mode = false;
        s.codemax = Codemax::default();
        s.default_profile = None;
        s.aws = Aws::default();
        let text = toml::to_string(&s).unwrap();
        assert!(!text.contains("code_mode"), "off is not written: {text}");
        assert!(s.models.is_empty());
        assert!(s.plugins.is_empty(), "{:?}", s.plugins);
        assert!(s.patches.is_empty());
    }

    #[test]
    fn skills_allow_sets_clears_and_round_trips() {
        let mut s = UserSettings::default();
        s.skills.set("grilling", true);
        s.skills.set("tdd", true);
        s.skills.set("grilling", true);
        assert_eq!(s.skills.allow, ["tdd", "grilling"]);
        let home = tempfile::TempDir::new().unwrap();
        s.save(home.path()).unwrap();
        let text = std::fs::read_to_string(path(home.path())).unwrap();
        assert!(text.contains("[skills]"), "{text}");
        assert_eq!(UserSettings::load(home.path()).unwrap(), s);
        s.skills.set("tdd", false);
        assert_eq!(s.skills.allow, ["grilling"]);
    }

    #[test]
    fn context_limits_set_clear_and_round_trip() {
        let mut s = UserSettings::default();
        s.set_context_limits(&serde_json::json!({
            "claude-plan/claude-opus-5-5": "120_000", "commandcode/glm": 90000
        }))
        .unwrap();
        assert_eq!(s.context_limits["claude-plan/claude-opus-5-5"], 120_000);
        let home = tempfile::TempDir::new().unwrap();
        s.save(home.path()).unwrap();
        let back = UserSettings::load(home.path()).unwrap();
        assert_eq!(back, s);
        s.set_context_limits(
            &serde_json::json!({ "commandcode/glm": null, "claude-plan/claude-opus-5-5": "" }),
        )
        .unwrap();
        assert!(s.context_limits.is_empty());
        assert!(
            s.set_context_limits(&serde_json::json!({ "nomodel": 5000 }))
                .is_err()
        );
        assert!(
            s.set_context_limits(&serde_json::json!({ "a/b": 10 }))
                .is_err()
        );
        assert!(
            s.set_context_limits(&serde_json::json!({ "a/b": "lots" }))
                .is_err()
        );
        assert!(s.set_context_limits(&serde_json::json!([1])).is_err());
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

    /// The page's codemax object round-trips: on is the default and isn't
    /// written, off is; a friction key set to null takes the preset again.
    #[test]
    fn codemax_settings_round_trip_and_reject_bad_values() {
        let mut c = Codemax::default();
        c.set(
            &json!({ "plan_first": false, "review": true, "review_rounds": "3",
                       "review_model": " ", "friction": { "budget": 0.5, "asked": false } }),
        )
        .unwrap();
        assert_eq!(
            (c.plan_first, c.review, c.review_rounds),
            (Some(false), None, Some(3))
        );
        assert_eq!(c.review_model(), PLAN_MODEL, "empty is the plan model");
        let text = toml::to_string(&UserSettings {
            codemax: c.clone(),
            ..Default::default()
        })
        .unwrap();
        assert!(text.contains("[codemax.friction]"), "{text}");
        let back: UserSettings = toml::from_str(&text).unwrap();
        assert_eq!(back.codemax, c);
        let page = c.page();
        assert_eq!(
            (page["plan_first"].clone(), page["review"].clone()),
            (json!(false), json!(true))
        );
        assert_eq!(page["friction"], json!({ "budget": 0.5, "asked": false }));

        c.set(&json!({ "friction": { "budget": null } })).unwrap();
        assert_eq!(c.friction.budget, None);
        assert!(
            c.set(&json!({ "friction": { "sensitivity": "max" } }))
                .is_err()
        );
        assert!(c.set(&json!({ "friction": { "budget": 2 } })).is_err());
        assert!(c.set(&json!({ "friction": { "nope": 1 } })).is_err());
        assert!(c.set(&json!({ "max_handbacks": 99 })).is_err());
    }
}
