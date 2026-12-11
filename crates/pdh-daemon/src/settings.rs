//! A session's settings (`sessions/<id>/settings.json`): the profile it was
//! made from, its patches, agent and mode. The session's effective
//! `profile.toml` is always [`compose`]d from them, so changing any of them
//! mid-session (or refreshing after the source profile changed) rewrites
//! the profile and reloads only the slots that differ.
//!
//! Sessions made before settings existed have none; their first change
//! starts from `profile.base.toml` (the profile without the agent), with the
//! patches they were created with still in it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::DaemonError;
use crate::profile::{Layer, Profile};

pub const FILE: &str = "settings.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// The profile file the session was made from; `None` for older
    /// sessions, which build on `profile.base.toml`.
    #[serde(default)]
    pub source: Option<PathBuf>,
    #[serde(default)]
    pub patches: Vec<PathBuf>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default = "ask")]
    pub mode: String,
    #[serde(default)]
    pub safe: bool,
    /// Codemax (ADR 0025): plan mode routes to the plan model, the other
    /// modes to the implement model (both from `settings.toml`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub codemax: bool,
    /// Code mode (ADR 0030): the `code-mode` patch, `code.run` allowed and
    /// the prompt hint. Not one of `patches`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub code_mode: bool,
    /// An unattended background session (an orchestrator child started
    /// with `notify: false`): nobody watches it, so the loop's continue ask
    /// times out after [`UNATTENDED_CONTINUE_TIMEOUT_S`] and pauses the turn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unattended: bool,
    /// A subagent's session (`agent.run`): every rebuild keeps what its
    /// start set, see [`ChildLimits`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child: Option<ChildLimits>,
}

/// What a subagent's rebuilt profile keeps (a mode switch, a codemax
/// refresh): no `subagent` slot (no recursion), and the step limit its
/// task pinned, over the agent's and the global one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChildLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<u64>,
    /// Where its agent is looked up: the parent's workspace (a worktree
    /// child's own checkout lacks the parent's uncommitted agents).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    /// The global agent step limit stays out (eval runs).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_global_step_limit: bool,
}

/// How long an unattended session's loop waits for approval to go past
/// `max_steps` before it pauses the turn.
pub const UNATTENDED_CONTINUE_TIMEOUT_S: u64 = 300;

fn ask() -> String {
    "ask".into()
}

/// A change to apply (`session.configure`); `None` fields stay.
#[derive(Debug, Clone, Default)]
pub struct Change {
    pub mode: Option<String>,
    pub patches: Option<Vec<PathBuf>>,
    pub agent: Option<String>,
    /// A patch to turn on or off, by name (`rust-hooks`) or path; names are
    /// looked up in [`patch_dirs`].
    pub toggle_patch: Option<String>,
    /// Codemax on or off; turning it on also enters plan mode.
    pub codemax: Option<bool>,
    /// Code mode on or off.
    pub code_mode: Option<bool>,
}

/// Where patches are found by name, first wins: `$PDH_HOME/patches`, then
/// `patches/` next to the source profile, then `./profiles/patches`.
pub fn patch_dirs(home: &Path, source: Option<&Path>) -> Vec<PathBuf> {
    let mut out = vec![home.join("patches")];
    if let Some(dir) = source.and_then(Path::parent) {
        out.push(dir.join("patches"));
        // External agents (Claude Code, Codex, Devin) are patches too.
        out.push(dir.join("agents-external"));
    }
    out.push(PathBuf::from("profiles/patches"));
    out.push(PathBuf::from("profiles/agents-external"));
    out
}

/// A patch file by name or path.
pub fn find_patch(name: &str, dirs: &[PathBuf]) -> Result<PathBuf, DaemonError> {
    // A no-selfhost build (releases, ADR 0043) has no selfhost patch.
    if !crate::SELFHOST_ENABLED && name == "selfhost" {
        return Err(DaemonError::Profile(format!(
            "no patch \"selfhost\": {}",
            crate::SELFHOST_COMPILED_OUT
        )));
    }
    let as_path = Path::new(name);
    if as_path.extension().is_some() || as_path.components().count() > 1 {
        return std::path::absolute(as_path).map_err(|e| DaemonError::Profile(e.to_string()));
    }
    dirs.iter()
        .map(|d| d.join(format!("{name}.toml")))
        .find(|p| p.is_file())
        .map(|p| std::path::absolute(&p).unwrap_or(p))
        .ok_or_else(|| DaemonError::Profile(format!("no patch named {name:?}")))
}

impl Settings {
    pub fn load(dir: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(dir.join(FILE)).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// The saved settings, or those of an older session: its current agent
    /// and mode `ask`, on its base profile.
    pub fn load_or_legacy(dir: &Path) -> Result<Self, DaemonError> {
        if let Some(s) = Self::load(dir) {
            return Ok(s);
        }
        let current = Profile::read(&dir.join("profile.toml"))?;
        Ok(Self {
            source: None,
            patches: Vec::new(),
            agent: crate::agent::active(&current).filter(|a| a != "default"),
            mode: ask(),
            safe: false,
            codemax: false,
            code_mode: false,
            unattended: false,
            child: None,
        })
    }

    pub fn save(&self, dir: &Path) -> Result<(), DaemonError> {
        let text =
            serde_json::to_string_pretty(self).map_err(|e| DaemonError::Profile(e.to_string()))?;
        std::fs::write(dir.join(FILE), text)
            .map_err(|e| DaemonError::Profile(format!("writing {FILE}: {e}")))
    }

    pub fn apply(&mut self, change: Change, home: &Path) -> Result<(), DaemonError> {
        if let Some(name) = &change.toggle_patch {
            let path = find_patch(name, &patch_dirs(home, self.source.as_deref()))?;
            let same = |p: &PathBuf| p == &path || p.file_stem() == path.file_stem();
            if self.patches.iter().any(same) {
                self.patches.retain(|p| !same(p));
            } else {
                self.patches.push(path);
            }
        }
        if let Some(on) = change.codemax {
            // Codemax on plans first unless Settings turned that stage off.
            if on && !self.codemax && change.mode.is_none() && self.plans_first(home) {
                self.mode = "plan".into();
            }
            self.codemax = on;
        }
        if let Some(on) = change.code_mode {
            // Safe sessions mount no patches, so code mode stays off there.
            self.code_mode = on && !self.safe;
        }
        if let Some(mode) = change.mode {
            if !crate::mode::MODES.contains(&mode.as_str()) {
                return Err(DaemonError::Profile(format!(
                    "unknown mode {mode:?} (one of {})",
                    crate::mode::MODES.join(", ")
                )));
            }
            self.mode = mode;
        }
        if let Some(patches) = change.patches {
            self.patches = patches;
        }
        if let Some(agent) = change.agent {
            self.agent = Some(agent).filter(|a| a != "default");
        }
        Ok(())
    }

    /// Whether codemax starts in plan mode (Settings → Codemax).
    fn plans_first(&self, home: &Path) -> bool {
        self.safe
            || crate::user_settings::UserSettings::load_or_default(home)
                .map(|u| u.codemax.plan_first())
                .unwrap_or(true)
    }

    /// What clients show: `session.settings` and `session.settings.changed`.
    pub fn json(&self) -> Value {
        json!({
            "mode": self.mode,
            "patches": self.patches,
            "agent": self.agent.as_deref().unwrap_or("default"),
            "source": self.source,
            "codemax": self.codemax,
            "code_mode": self.code_mode,
        })
    }
}

/// A session's profile built from its settings.
pub struct Built {
    /// Before the agent and mode (`profile.base.toml`).
    pub base: Profile,
    pub effective: Profile,
    pub layers: Vec<Layer>,
    /// The source profile's `default_mode`, for new sessions.
    pub default_mode: Option<String>,
}

/// The session's profile from its settings. `workspace` is where agents are
/// also looked up.
pub fn compose(
    settings: &Settings,
    dir: &Path,
    home: &Path,
    workspace: Option<&Path>,
) -> Result<Built, DaemonError> {
    let source = match &settings.source {
        Some(s) => s.clone(),
        None => {
            let base = dir.join("profile.base.toml");
            if !base.is_file() {
                std::fs::copy(dir.join("profile.toml"), &base)
                    .map_err(|e| DaemonError::Profile(format!("saving the base profile: {e}")))?;
            }
            base
        }
    };
    let workspace = settings
        .child
        .as_ref()
        .and_then(|c| c.workspace.as_deref())
        .or(workspace);
    let agent = match &settings.agent {
        Some(name) => Some(crate::agent::load(&crate::agent::locate(
            name, home, workspace,
        )?)?),
        None => None,
    };
    // The agent's patches join while it is on (self-improve: selfhost); they
    // are not saved with the session's own patches.
    // So does code mode's (ADR 0030).
    let mut patches = settings.patches.clone();
    let extra: Vec<&str> = agent
        .as_ref()
        .map(|a| a.patches.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let dirs = patch_dirs(home, settings.source.as_deref());
    let mut found = Vec::new();
    for name in extra {
        found.push(find_patch(name, &dirs)?);
    }
    // Code mode's effects (rule, hint) follow its patch: only when mounted.
    let code_mode_on = match code_mode_patch(settings, &dirs) {
        Some(p) => {
            found.push(p);
            true
        }
        None => false,
    };
    for p in found {
        if !patches
            .iter()
            .any(|q| q == &p || q.file_stem() == p.file_stem())
        {
            patches.push(p);
        }
    }
    let composed = crate::profile::compose_with(&source, home, &patches, settings.safe)?;
    // The base is the session without its agent and code mode, so without
    // their patches too.
    let mut base = if patches.len() == settings.patches.len() {
        composed.profile.clone()
    } else {
        crate::profile::compose_with(&source, home, &settings.patches, settings.safe)?.profile
    };
    let mut effective = composed.profile;
    // Settings are loaded once: used for budgets, codemax and context limits.
    // A file that fails to parse warns and runs as if unconfigured, so a
    // hand-edit mistake cannot take a session down.
    let user = if settings.safe {
        None
    } else {
        crate::user_settings::UserSettings::load_or_default(home)
    };
    if let Some(a) = &agent {
        let budgets = user
            .as_ref()
            .map(|u| u.budgets())
            .unwrap_or(serde_json::json!({}));
        crate::agent::apply_with_settings(&mut effective, a, &budgets)?;
    }
    if settings.codemax {
        let picks = codemax_picks(settings, user.as_ref());
        codemax(&mut effective, &picks, home);
    }
    if code_mode_on {
        code_mode(&mut effective);
    }
    if let Some(u) = &user {
        context_limits(&mut effective, &u.context_limits);
        skills_allow(&mut effective, &u.skills.allow);
        if !settings
            .child
            .as_ref()
            .is_some_and(|c| c.no_global_step_limit)
        {
            global_agent_step_limit(&mut effective, u.agent_step_limit);
        }
    }
    if settings.unattended {
        unattended_continue_timeout(&mut effective);
    }
    if let Some(child) = &settings.child {
        let no_subagent = |e: &crate::profile::Entry| e.native.as_deref() != Some("subagent");
        base.plugins.retain(no_subagent);
        effective.plugins.retain(no_subagent);
        if child.max_steps.is_some() {
            agent_step_limit(&mut effective, child.max_steps);
        }
    }
    crate::mode::apply(&mut effective, &settings.mode)?;
    Ok(Built {
        base,
        effective,
        layers: composed.layers,
        default_mode: composed.default_mode,
    })
}

/// Codemax's picks for a session: the settings.toml ones, with the review
/// turned off for a child session (`agent.run`). A child returns its final
/// answer when its turn ends, so a review turn queued afterwards would
/// change the branch after the parent already has the result; the parent's
/// own review and the factory's merge review still cover it. Handback is
/// unchanged.
fn codemax_picks(
    settings: &Settings,
    user: Option<&crate::user_settings::UserSettings>,
) -> crate::user_settings::Codemax {
    let mut picks = user.map(|u| u.codemax.clone()).unwrap_or_default();
    if settings.child.is_some() {
        picks.review = Some(false);
    }
    picks
}

/// Codemax's routing: `mode_models` with the plan model first in plan mode
/// and the implement model first in the others, the profile's own models
/// after each as fallbacks.
pub fn codemax(profile: &mut Profile, picks: &crate::user_settings::Codemax, home: &Path) {
    let Some(e) = profile.plugins.iter_mut().find(|e| e.slot == "model") else {
        return;
    };
    if !e.config.is_object() {
        e.config = json!({});
    }
    let rest: Vec<String> = e.config["models"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| m.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let first = |m: String| {
        let mut list = vec![m.clone()];
        list.extend(rest.iter().filter(|r| **r != m).cloned());
        list
    };
    let mut modes = serde_json::Map::new();
    for mode in crate::mode::MODES {
        let model = if mode == "plan" {
            picks.plan_model()
        } else {
            picks.working_model()
        };
        modes.insert(mode.into(), json!(first(model)));
    }
    e.config["mode_models"] = Value::Object(modes);
    handoff(profile, picks);
    guard(profile, picks, home);
}

/// When approval switches to a different model, the plan plugin learns
/// which one (`handoff`): its prompt tells the planner a smaller model
/// implements the plan without its context, and the approval tells the
/// implementer to work from the plan instead of re-exploring (ADR 0029).
fn handoff(profile: &mut Profile, picks: &crate::user_settings::Codemax) {
    let implement = picks.working_model();
    if picks.plan_model() == implement {
        return;
    }
    let Some(e) = profile.plugins.iter_mut().find(|e| e.slot == "plan") else {
        return;
    };
    if !e.config.is_object() {
        e.config = json!({});
    }
    e.config["handoff"] = json!(implement);
}

/// The codemax guard (ADR 0029): watches the implement model, hands a
/// stuck turn to the plan model and reviews implemented turns. Mounted when
/// the profile has a loop to call it and there is something to do: a
/// handback (on, and the two models differ) or a review (on). Its tools
/// never ask.
fn guard(profile: &mut Profile, picks: &crate::user_settings::Codemax, home: &Path) {
    let (plan, implement) = (picks.plan_model(), picks.working_model());
    let handback = picks.handback() && plan != implement;
    if !(handback || picks.review())
        || profile.entry("loop").is_none()
        || profile.entry(GUARD).is_some()
    {
        return;
    }
    let mut entry: crate::profile::Entry = match toml::from_str(&format!("slot = {GUARD:?}")) {
        Ok(entry) => entry,
        Err(_) => return,
    };
    entry.wasm = Some(profile.dist_for("codemax-guard").join("codemax-guard"));
    let mut config = picks.guard_config();
    config.insert("plan".into(), json!(plan));
    config.insert("implement".into(), json!(implement));
    config.insert("handback".into(), json!(handback));
    entry.config = Value::Object(config);
    // The handback ledger, shared by this home's sessions (decision 9).
    entry.data = codemax_ledger(home).parent().map(Path::to_owned);
    profile.plugins.push(entry);
    // The review turn is queued through sessions@1 (decision 6), so the
    // slot is there only for a review (handback needs no sessions).
    if picks.review()
        && profile.entry("sessions").is_none()
        && let Ok(sessions) =
            toml::from_str::<crate::profile::Entry>("slot = \"sessions\"\nnative = \"sessions\"")
    {
        profile.plugins.push(sessions);
    }
    if let Some(policy) = profile.plugins.iter_mut().find(|e| e.slot == "policy") {
        if !policy.config.is_object() {
            policy.config = json!({});
        }
        let mut rules = policy.config["rules"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        rules.insert(0, json!({ "tool": "codemax.*", "action": "allow" }));
        policy.config["rules"] = json!(rules);
    }
}

/// The patch the Code mode switch mounts (`profiles/patches/code-mode.toml`).
pub const CODE_MODE_PATCH: &str = "code-mode";

/// The code-mode patch to mount, if code mode is on and can be: not in
/// safe sessions (they mount no patches), and not when no patch dir has it
/// (warned and skipped, so sessions still start).
fn code_mode_patch(settings: &Settings, dirs: &[PathBuf]) -> Option<PathBuf> {
    if !settings.code_mode || settings.safe {
        return None;
    }
    match find_patch(CODE_MODE_PATCH, dirs) {
        Ok(p) => Some(p),
        Err(error) => {
            tracing::warn!(%error, "the code-mode patch is missing; code mode is off");
            None
        }
    }
}

/// Code mode's profile edits (ADR 0030): `code.run` is allowed first in the
/// policy (decision 4: each nested call is decided on its own), and
/// prompt-base adds its hint.
pub fn code_mode(profile: &mut Profile) {
    if let Some(policy) = profile.plugins.iter_mut().find(|e| e.slot == "policy") {
        if !policy.config.is_object() {
            policy.config = json!({});
        }
        let mut rules = policy.config["rules"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        rules.insert(0, json!({ "tool": "code.run", "action": "allow" }));
        policy.config["rules"] = json!(rules);
    }
    if let Some(e) = profile
        .plugins
        .iter_mut()
        .find(|e| e.wasm.as_ref().is_some_and(|w| w.ends_with("prompt-base")))
    {
        if !e.config.is_object() {
            e.config = json!({});
        }
        e.config["code_mode"] = json!(true);
    }
}

/// An optional override after the agent's profile. A profile without a loop
/// is left alone, and `None` preserves the profile's configured default.
pub fn agent_step_limit(profile: &mut Profile, limit: Option<u64>) {
    if let Some(limit) = limit
        && let Some(entry) = profile.plugins.iter_mut().find(|e| e.slot == "loop")
    {
        if !entry.config.is_object() {
            entry.config = json!({});
        }
        entry.config["max_steps"] = json!(limit);
    }
}

/// Unattended sessions: the loop's continue ask times out after
/// [`UNATTENDED_CONTINUE_TIMEOUT_S`] unless the profile or agent already set
/// a positive `continue_timeout_s`. A profile without a loop is left alone.
pub fn unattended_continue_timeout(profile: &mut Profile) {
    let Some(entry) = profile.plugins.iter_mut().find(|e| e.slot == "loop") else {
        return;
    };
    if !entry.config.is_object() {
        entry.config = json!({});
    }
    if entry.config["continue_timeout_s"]
        .as_u64()
        .is_none_or(|s| s == 0)
    {
        entry.config["continue_timeout_s"] = json!(UNATTENDED_CONTINUE_TIMEOUT_S);
    }
}

/// Record the inherited loop default before baking the setting into the
/// effective profile. A child may start after the global setting changed,
/// without its parent having refreshed. An empty snapshot means no max_steps
/// was configured (use the loop plugin's own default).
pub fn global_agent_step_limit(profile: &mut Profile, limit: Option<std::num::NonZeroU64>) {
    let Some(limit) = limit else { return };
    let mut snapshot = json!({});
    if let Some(steps) = profile
        .entry("loop")
        .and_then(|e| e.config.get("max_steps"))
    {
        snapshot["max_steps"] = steps.clone();
    }
    if let Some(entry) = profile
        .plugins
        .iter_mut()
        .find(|e| e.native.as_deref() == Some("subagent"))
    {
        if !entry.config.is_object() {
            entry.config = json!({});
        }
        entry.config["inherited_loop_default"] = snapshot;
    }
    agent_step_limit(profile, Some(limit.get()));
}

/// Restore the parent loop's default before applying the child's agent or
/// the current global setting. Other effective parent settings stay intact.
pub(crate) fn restore_inherited_step_limit(profile: &mut Profile) {
    let snapshot = profile
        .plugins
        .iter()
        .find(|e| e.native.as_deref() == Some("subagent"))
        .and_then(|e| e.config.get("inherited_loop_default"))
        .cloned();
    if let Some(snapshot) = snapshot
        && let Some(config) = profile
            .plugins
            .iter_mut()
            .find(|e| e.slot == "loop")
            .and_then(|e| e.config.as_object_mut())
    {
        config.remove("max_steps");
        if let Some(steps) = snapshot.get("max_steps") {
            config.insert("max_steps".into(), steps.clone());
        }
    }
}

/// Settings → Models' compaction limits (ADR 0031 decision 3) as the
/// compactor's `model_limits`, under any the profile sets itself. A profile
/// without a compactor is left alone.
pub fn context_limits(profile: &mut Profile, limits: &BTreeMap<String, u64>) {
    if limits.is_empty() {
        return;
    }
    let Some(e) = profile.plugins.iter_mut().find(|e| e.slot == "compactor") else {
        return;
    };
    if !e.config.is_object() {
        e.config = json!({});
    }
    let mut merged: serde_json::Map<String, Value> =
        limits.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    if let Some(own) = e.config["model_limits"].as_object() {
        merged.extend(own.clone());
    }
    e.config["model_limits"] = Value::Object(merged);
}

/// Settings → Skills (ADR 0035) as the skills slot's `allow`, after any the
/// profile names. A profile without a skills slot is left alone.
pub fn skills_allow(profile: &mut Profile, allow: &[String]) {
    if allow.is_empty() {
        return;
    }
    let Some(e) = profile.plugins.iter_mut().find(|e| e.slot == "skills") else {
        return;
    };
    if !e.config.is_object() {
        e.config = json!({});
    }
    let mut names: Vec<Value> = e.config["allow"].as_array().cloned().unwrap_or_default();
    for a in allow {
        if !names.iter().any(|n| n == a) {
            names.push(json!(a));
        }
    }
    e.config["allow"] = Value::Array(names);
}

/// The guard's slot.
pub const GUARD: &str = "codemax_guard";

/// The handback ledger every session of this home writes (decision 9).
pub fn codemax_ledger(home: &Path) -> PathBuf {
    home.join("data")
        .join("pdh.codemax-guard")
        .join(pdh_codemax::LEDGER)
}

/// The ledger summed per implement model (`since` a `YYYY-MM-DD` day); no
/// ledger yet sums to nothing.
pub fn codemax_stats(home: &Path, since: Option<&str>) -> Value {
    let text = std::fs::read_to_string(codemax_ledger(home)).unwrap_or_default();
    pdh_codemax::sum(&text, since, None)
}

/// Composes the session's profile from `settings` and writes it: what a
/// settings change does, and what a stale stored profile is rebuilt with on
/// resume.
pub fn recompose(
    settings: &Settings,
    dir: &Path,
    home: &Path,
    workspace: Option<&Path>,
) -> Result<Built, DaemonError> {
    let built = compose(settings, dir, home, workspace)?;
    write(dir, settings, &built)?;
    Ok(built)
}

/// Writes `profile.toml` (and, for sessions with a source, the pre-agent
/// `profile.base.toml`).
pub fn write(dir: &Path, settings: &Settings, built: &Built) -> Result<(), DaemonError> {
    let (base, effective) = (&built.base, &built.effective);
    let text = |p: &Profile| toml::to_string(p).map_err(|e| DaemonError::Profile(e.to_string()));
    if settings.source.is_some() {
        std::fs::write(dir.join("profile.base.toml"), text(base)?)
            .map_err(|e| DaemonError::Profile(format!("writing the base profile: {e}")))?;
    }
    std::fs::write(dir.join("profile.toml"), text(effective)?)
        .map_err(|e| DaemonError::Profile(format!("writing the profile: {e}")))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn changes_apply_and_round_trip() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut s = Settings {
            source: Some("/p/coding.toml".into()),
            patches: vec![],
            agent: None,
            mode: ask(),
            safe: false,
            codemax: false,
            code_mode: false,
            unattended: false,
            child: None,
        };
        let home = dir.path();
        s.apply(
            Change {
                mode: Some("plan".into()),
                patches: Some(vec!["/p/patches/yes.toml".into()]),
                agent: Some("selfhost".into()),
                toggle_patch: None,
                codemax: None,
                code_mode: None,
            },
            home,
        )
        .unwrap();
        assert!(
            s.apply(
                Change {
                    mode: Some("yolo".into()),
                    ..Change::default()
                },
                home
            )
            .is_err()
        );
        // Toggling by name: on from $PDH_HOME/patches, then off again.
        std::fs::create_dir_all(home.join("patches")).unwrap();
        std::fs::write(home.join("patches/hooks.toml"), "").unwrap();
        let toggle = || Change {
            toggle_patch: Some("hooks".into()),
            ..Change::default()
        };
        s.apply(toggle(), home).unwrap();
        assert_eq!(s.patches.len(), 2);
        s.apply(toggle(), home).unwrap();
        assert_eq!(s.patches, [PathBuf::from("/p/patches/yes.toml")]);
        assert!(
            s.apply(
                Change {
                    toggle_patch: Some("nope".into()),
                    ..Change::default()
                },
                home
            )
            .is_err()
        );
        s.save(dir.path()).unwrap();
        let back = Settings::load(dir.path()).unwrap();
        assert_eq!(back, s);
        assert_eq!(back.json()["agent"], "selfhost");
        s.apply(
            Change {
                agent: Some("default".into()),
                ..Change::default()
            },
            home,
        )
        .unwrap();
        assert_eq!(s.agent, None);
        // Codemax on enters plan mode; off leaves the mode alone.
        s.mode = ask();
        let codemax = |on| Change {
            codemax: Some(on),
            ..Change::default()
        };
        s.apply(codemax(true), home).unwrap();
        assert_eq!((s.codemax, s.mode.as_str()), (true, "plan"));
        assert_eq!(s.json()["codemax"], true);
        s.apply(codemax(false), home).unwrap();
        assert_eq!((s.codemax, s.mode.as_str()), (false, "plan"));
        // Code mode on and off, saved and shown.
        s.apply(
            Change {
                code_mode: Some(true),
                ..Change::default()
            },
            home,
        )
        .unwrap();
        assert!(s.code_mode);
        assert_eq!(s.json()["code_mode"], true);
        s.save(dir.path()).unwrap();
        assert_eq!(Settings::load(dir.path()).unwrap(), s);
        s.apply(
            Change {
                code_mode: Some(false),
                ..Change::default()
            },
            home,
        )
        .unwrap();
        assert_eq!(s.json()["code_mode"], false);
        s.save(dir.path()).unwrap();
        let text = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
        assert!(!text.contains("code_mode"), "off is not written");
    }

    #[test]
    fn unattended_sessions_get_a_continue_timeout() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path();
        let session = home.join("session");
        std::fs::create_dir(&session).unwrap();
        let write_profile = |config: &str| {
            let source = home.join("profile.toml");
            std::fs::write(
                &source,
                format!(
                    "[[plugin]]\nslot = \"loop\"\nwasm = \"/d/loop-react\"\nconfig = {config}\n"
                ),
            )
            .unwrap();
            source
        };
        let mut s = Settings {
            source: Some(write_profile("{ max_steps = 12 }")),
            patches: vec![],
            agent: None,
            mode: ask(),
            safe: false,
            codemax: false,
            code_mode: false,
            unattended: true,
            child: None,
        };
        let timeout = |s: &Settings| {
            compose(s, &session, home, None)
                .unwrap()
                .effective
                .entry("loop")
                .unwrap()
                .config
                .get("continue_timeout_s")
                .cloned()
        };
        assert_eq!(timeout(&s), Some(json!(UNATTENDED_CONTINUE_TIMEOUT_S)));
        assert_eq!(UNATTENDED_CONTINUE_TIMEOUT_S, 300);
        s.unattended = false;
        assert_eq!(timeout(&s), None, "off leaves the key absent");
        // An explicit positive value in the profile is kept; 0 is not one.
        s.unattended = true;
        s.source = Some(write_profile("{ continue_timeout_s = 60 }"));
        assert_eq!(timeout(&s), Some(json!(60)));
        s.source = Some(write_profile("{ continue_timeout_s = 0 }"));
        assert_eq!(timeout(&s), Some(json!(300)));
    }

    #[test]
    fn unattended_round_trips_and_off_is_not_written() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut s = Settings {
            source: None,
            patches: vec![],
            agent: None,
            mode: ask(),
            safe: false,
            codemax: false,
            code_mode: false,
            unattended: false,
            child: None,
        };
        s.save(dir.path()).unwrap();
        let text = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
        assert!(!text.contains("unattended"), "off is not written");
        assert!(!Settings::load(dir.path()).unwrap().unattended);
        s.unattended = true;
        s.save(dir.path()).unwrap();
        assert_eq!(Settings::load(dir.path()).unwrap(), s);
    }

    #[test]
    fn agent_step_limit_uses_saved_override_or_agent_default() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path();
        let source = home.join("profile.toml");
        std::fs::write(
            &source,
            "[[plugin]]\nslot = \"loop\"\nwasm = \"/d/loop-react\"\nconfig = { max_steps = 12 }\n[[plugin]]\nslot = \"children\"\nnative = \"subagent\"\n",
        )
        .unwrap();
        std::fs::create_dir(home.join("agents")).unwrap();
        std::fs::write(home.join("agents/custom.toml"), "[agent]\nmax_steps = 40\n").unwrap();
        let session = home.join("session");
        std::fs::create_dir(&session).unwrap();
        let mut settings = Settings {
            source: Some(source),
            patches: vec![],
            agent: None,
            mode: ask(),
            safe: false,
            codemax: false,
            code_mode: false,
            unattended: false,
            child: None,
        };
        let limit = |s: &Settings| {
            compose(s, &session, home, None)
                .unwrap()
                .effective
                .entry("loop")
                .unwrap()
                .config["max_steps"]
                .clone()
        };
        assert_eq!(limit(&settings), 12);
        settings.agent = Some("custom".into());
        assert_eq!(limit(&settings), 40);
        let mut saved = crate::user_settings::UserSettings::default();
        assert!(saved.set_agent_step_limit(&json!(0)).is_err());
        saved.set_agent_step_limit(&json!("5")).unwrap();
        saved.save(home).unwrap();
        assert_eq!(limit(&settings), 5);
        let built = compose(&settings, &session, home, None).unwrap();
        write(&session, &settings, &built).unwrap();
        saved.set_agent_step_limit(&json!("")).unwrap();
        saved.save(home).unwrap();
        assert_eq!(limit(&settings), 40);
        let mut inherited = Profile::read(&session.join("profile.toml")).unwrap();
        assert_eq!(inherited.entry("loop").unwrap().config["max_steps"], 5);
        restore_inherited_step_limit(&mut inherited);
        assert_eq!(inherited.entry("loop").unwrap().config["max_steps"], 40);

        // Profiles that omit max_steps go back to the loop plugin's default.
        inherited
            .plugins
            .iter_mut()
            .find(|e| e.slot == "loop")
            .unwrap()
            .config
            .as_object_mut()
            .unwrap()
            .remove("max_steps");
        global_agent_step_limit(&mut inherited, std::num::NonZeroU64::new(5));
        restore_inherited_step_limit(&mut inherited);
        assert!(
            inherited
                .entry("loop")
                .unwrap()
                .config
                .get("max_steps")
                .is_none()
        );
    }

    /// The Code mode switch (ADR 0030): the code-mode patch while it is on,
    /// `code.run` allowed first, prompt-base's hint; none of it in the base
    /// or among the session's own patches.
    #[test]
    fn code_mode_mounts_its_patch_while_it_is_on() {
        let home = tempfile::TempDir::new().unwrap();
        let dir = home.path();
        std::fs::create_dir_all(dir.join("patches")).unwrap();
        std::fs::write(
            dir.join("patches/code-mode.toml"),
            "[[plugin]]\nslot = \"code\"\nwasm = \"/d/code-mode\"\n\n\
             [[plugin]]\nslot = \"registry\"\nconfig = { callable = [\"*\"] }\n",
        )
        .unwrap();
        let source = dir.join("p.toml");
        std::fs::write(
            &source,
            "[[plugin]]\nslot = \"registry\"\nnative = \"tool-registry\"\nconfig = { tools = [\"*\"] }\n\n\
             [[plugin]]\nslot = \"policy\"\nnative = \"policy\"\n\
             config = { rules = [{ tool = \"fs.read\", action = \"allow\" }] }\n\n\
             [[plugin]]\nslot = \"prompt-base\"\nwasm = \"/d/prompt-base\"\n",
        )
        .unwrap();
        let session = dir.join("s");
        std::fs::create_dir_all(&session).unwrap();
        let mut s = Settings {
            source: Some(source),
            patches: vec![],
            agent: None,
            mode: "auto".into(),
            safe: false,
            codemax: false,
            code_mode: true,
            unattended: false,
            child: None,
        };
        let built = compose(&s, &session, dir, None).unwrap();
        let p = &built.effective;
        assert_eq!(
            p.entry("code").unwrap().wasm.as_deref(),
            Some(Path::new("/d/code-mode"))
        );
        let registry = p.entry("registry").unwrap();
        assert_eq!(registry.native.as_deref(), Some("tool-registry"), "merged");
        assert_eq!(registry.config["callable"], json!(["*"]));
        assert_eq!(registry.config["tools"], json!(["*"]));
        let rules = p.entry("policy").unwrap().config["rules"].clone();
        assert_eq!(rules[0], json!({ "tool": "code.run", "action": "allow" }));
        assert_eq!(rules[1]["tool"], "fs.read");
        assert_eq!(p.entry("prompt-base").unwrap().config["code_mode"], true);
        assert!(built.base.entry("code").is_none(), "not in the base");
        assert!(s.patches.is_empty(), "not saved as the session's own");

        s.code_mode = false;
        let built = compose(&s, &session, dir, None).unwrap();
        let p = &built.effective;
        assert!(p.entry("code").is_none());
        assert!(
            p.entry("registry")
                .unwrap()
                .config
                .get("callable")
                .is_none()
        );
        assert_eq!(
            p.entry("policy").unwrap().config["rules"][0]["tool"],
            "fs.read"
        );
        assert!(
            p.entry("prompt-base")
                .unwrap()
                .config
                .get("code_mode")
                .is_none()
        );
    }

    /// A source profile with a policy and prompt-base, in `dir`.
    fn code_mode_source(dir: &Path) -> PathBuf {
        let source = dir.join("p.toml");
        std::fs::write(
            &source,
            "[[plugin]]\nslot = \"policy\"\nnative = \"policy\"\n\
             config = { rules = [{ tool = \"fs.read\", action = \"allow\" }] }\n\n\
             [[plugin]]\nslot = \"prompt-base\"\nwasm = \"/d/prompt-base\"\n",
        )
        .unwrap();
        source
    }

    fn assert_no_code_mode(p: &Profile) {
        assert!(p.entry("code").is_none(), "no code slot");
        assert_eq!(
            p.entry("policy").unwrap().config["rules"][0]["tool"],
            "fs.read",
            "no code.run rule"
        );
        assert!(
            p.entry("prompt-base")
                .unwrap()
                .config
                .get("code_mode")
                .is_none(),
            "no prompt hint"
        );
    }

    /// Safe sessions mount no patches, so code mode stays off: `apply`
    /// refuses it and `compose` adds none of its effects.
    #[test]
    fn code_mode_stays_off_in_safe_sessions() {
        let home = tempfile::TempDir::new().unwrap();
        let dir = home.path();
        std::fs::create_dir_all(dir.join("patches")).unwrap();
        std::fs::write(
            dir.join("patches/code-mode.toml"),
            "[[plugin]]\nslot = \"code\"\nwasm = \"/d/code-mode\"\n",
        )
        .unwrap();
        let session = dir.join("s");
        std::fs::create_dir_all(&session).unwrap();
        let mut s = Settings {
            source: Some(code_mode_source(dir)),
            patches: vec![],
            agent: None,
            mode: "auto".into(),
            safe: true,
            codemax: false,
            code_mode: false,
            unattended: false,
            child: None,
        };
        s.apply(
            Change {
                code_mode: Some(true),
                ..Change::default()
            },
            dir,
        )
        .unwrap();
        assert!(!s.code_mode);
        assert_eq!(s.json()["code_mode"], false, "the chip shows off");
        // Even if a saved settings.json says on.
        s.code_mode = true;
        let built = compose(&s, &session, dir, None).unwrap();
        assert_no_code_mode(&built.effective);
    }

    /// A missing code-mode patch is warned about and skipped, with its rule
    /// and hint, so the session still starts.
    #[test]
    fn a_missing_code_mode_patch_composes_without_it() {
        let home = tempfile::TempDir::new().unwrap();
        let src = tempfile::TempDir::new().unwrap();
        let session = home.path().join("s");
        std::fs::create_dir_all(&session).unwrap();
        let s = Settings {
            source: Some(code_mode_source(src.path())),
            patches: vec![],
            agent: None,
            mode: "auto".into(),
            safe: false,
            codemax: false,
            code_mode: true,
            unattended: false,
            child: None,
        };
        // The deciding helper, with dirs that surely lack the patch.
        assert_eq!(code_mode_patch(&s, &[home.path().join("patches")]), None);
        // compose, when cwd-relative profiles/ can't supply it either.
        if !Path::new("profiles/patches/code-mode.toml").exists() {
            let built = compose(&s, &session, home.path(), None).unwrap();
            assert_no_code_mode(&built.effective);
        }
    }

    /// ADR 0031 decision 3: Settings → Models' limits reach the compactor,
    /// under the profile's own, and only when there is a compactor.
    #[test]
    fn context_limits_reach_the_compactor_and_saved_ones_compose() {
        let mut p: Profile = toml::from_str(
            r#"
[[plugin]]
slot = "compactor"
wasm = "/d/compactor"
config = { threshold = 0.75, model_limits = { "a/m" = 5000 } }
"#,
        )
        .unwrap();
        let limits = BTreeMap::from([("a/m".to_owned(), 9000), ("b/n".to_owned(), 70_000)]);
        context_limits(&mut p, &limits);
        let c = &p.entry("compactor").unwrap().config;
        assert_eq!(c["model_limits"], json!({ "a/m": 5000, "b/n": 70_000 }));
        assert_eq!(c["threshold"], 0.75);
        let mut none: Profile = toml::from_str("").unwrap();
        context_limits(&mut none, &limits);
        assert!(none.plugins.is_empty(), "no compactor, nothing added");

        // Saved in settings.toml, they compose into a session's profile.
        let home = tempfile::TempDir::new().unwrap();
        let dir = home.path();
        let source = dir.join("p.toml");
        std::fs::write(
            &source,
            "[[plugin]]\nslot = \"compactor\"\nwasm = \"/d/compactor\"\n",
        )
        .unwrap();
        let mut us = crate::user_settings::UserSettings::default();
        us.set_context_limits(&json!({ "claude-plan/claude-opus-5-5": 120_000 }))
            .unwrap();
        us.save(dir).unwrap();
        let session = dir.join("s");
        std::fs::create_dir_all(&session).unwrap();
        let mut s = Settings {
            source: Some(source),
            patches: vec![],
            agent: None,
            mode: "auto".into(),
            safe: false,
            codemax: false,
            code_mode: false,
            unattended: false,
            child: None,
        };
        let built = compose(&s, &session, dir, None).unwrap();
        assert_eq!(
            built.effective.entry("compactor").unwrap().config["model_limits"],
            json!({ "claude-plan/claude-opus-5-5": 120_000 })
        );
        s.safe = true;
        let built = compose(&s, &session, dir, None).unwrap();
        assert!(
            built
                .effective
                .entry("compactor")
                .unwrap()
                .config
                .get("model_limits")
                .is_none()
        );
    }

    #[test]
    fn skills_allow_reaches_the_skills_slot() {
        let mut p: Profile = toml::from_str(
            "[[plugin]]\nslot = \"skills\"\nwasm = \"/d/skills\"\nconfig = { allow = [\"a\"] }\n",
        )
        .unwrap();
        skills_allow(&mut p, &["b".into(), "a".into()]);
        assert_eq!(
            p.entry("skills").unwrap().config["allow"],
            json!(["a", "b"])
        );
        let mut none: Profile = toml::from_str("").unwrap();
        skills_allow(&mut none, &["b".into()]);
        assert!(none.plugins.is_empty());
    }

    #[test]
    fn codemax_routes_plan_and_implement_with_the_profile_models_after() {
        let mut p: Profile = toml::from_str(
            r#"
[[plugin]]
slot = "model"
native = "router"
config = { models = ["claude-plan/claude-opus-5-5", "commandcode/x"] }
"#,
        )
        .unwrap();
        let picks = crate::user_settings::Codemax {
            implement: Some("openrouter/cheap".into()),
            ..Default::default()
        };
        codemax(&mut p, &picks, Path::new("/home"));
        let mut plan = p.clone();
        crate::mode::apply(&mut plan, "plan").unwrap();
        assert_eq!(
            plan.entry("model").unwrap().config["models"],
            json!(["claude-plan/claude-opus-5-5", "commandcode/x"])
        );
        crate::mode::apply(&mut p, "auto").unwrap();
        assert_eq!(
            p.entry("model").unwrap().config["models"],
            json!([
                "openrouter/cheap",
                "claude-plan/claude-opus-5-5",
                "commandcode/x"
            ])
        );
    }

    /// The plan plugin is told the implement model when approval switches
    /// to it, and nothing when the plan model keeps the turn.
    #[test]
    fn codemax_tells_the_plan_plugin_who_implements() {
        let base: Profile = toml::from_str(
            "[[plugin]]\nslot = \"model\"\nnative = \"router\"\n\n\
             [[plugin]]\nslot = \"plan\"\nwasm = \"/d/plan\"\n",
        )
        .unwrap();
        let mut picks = crate::user_settings::Codemax {
            implement: Some("openrouter/cheap".into()),
            ..Default::default()
        };
        let mut p = base.clone();
        codemax(&mut p, &picks, Path::new("/home"));
        crate::mode::apply(&mut p, "plan").unwrap();
        let plan = &p.entry("plan").unwrap().config;
        assert_eq!(plan["handoff"], "openrouter/cheap");
        assert_eq!(plan["mode"], "plan");

        picks.set(&json!({ "switch_on_approval": false })).unwrap();
        let mut p = base.clone();
        codemax(&mut p, &picks, Path::new("/home"));
        crate::mode::apply(&mut p, "plan").unwrap();
        assert!(p.entry("plan").unwrap().config.get("handoff").is_none());

        let mut none: Profile =
            toml::from_str("[[plugin]]\nslot = \"model\"\nnative = \"router\"\n").unwrap();
        codemax(&mut none, &picks, Path::new("/home"));
        assert!(none.entry("plan").is_none());
    }

    /// Settings → Codemax's stages and rules reach the guard (ADR 0029
    /// decision 7): switching off approval's switch routes every mode to the
    /// plan model and leaves only the review; both off mounts no guard.
    #[test]
    fn codemax_stages_and_friction_rules_reach_the_guard() {
        let base: Profile = toml::from_str(
            "[[plugin]]\nslot = \"model\"\nnative = \"router\"\n\n\
             [[plugin]]\nslot = \"loop\"\nwasm = \"/d/loop-react\"\n",
        )
        .unwrap();
        let guard = |picks: &crate::user_settings::Codemax| {
            let mut p = base.clone();
            codemax(&mut p, picks, Path::new("/home"));
            (p.entry(GUARD).map(|e| e.config.clone()), p)
        };
        let mut picks = crate::user_settings::Codemax {
            implement: Some("local/inkling".into()),
            ..Default::default()
        };
        picks
            .set(&json!({ "review_model": "openrouter/r", "max_handbacks": 1,
                          "friction": { "sensitivity": "high", "repeat": 0 } }))
            .unwrap();
        let (config, _) = guard(&picks);
        let config = config.expect("the guard");
        assert_eq!(config["implement"], "local/inkling");
        assert_eq!(config["review_model"], "openrouter/r");
        assert_eq!(
            (config["handback"].clone(), config["review"].clone()),
            (json!(true), json!(true))
        );
        assert_eq!(config["max_handbacks"], 1);
        assert_eq!(
            (config["sensitivity"].clone(), config["repeat"].clone()),
            (json!("high"), json!(0))
        );

        picks.set(&json!({ "switch_on_approval": false })).unwrap();
        let (config, mut p) = guard(&picks);
        let config = config.expect("still mounted, to review");
        assert_eq!(config["implement"], "claude-plan/claude-opus-5-5");
        assert_eq!(config["handback"], false, "nothing to hand back from");
        crate::mode::apply(&mut p, "auto").unwrap();
        assert_eq!(
            p.entry("model").unwrap().config["models"][0],
            "claude-plan/claude-opus-5-5"
        );

        picks.set(&json!({ "review": false })).unwrap();
        assert!(guard(&picks).0.is_none(), "no handback and no review");
        picks
            .set(&json!({ "switch_on_approval": true, "handback": false, "review": true }))
            .unwrap();
        assert_eq!(guard(&picks).0.unwrap()["handback"], false);
    }

    /// A child session's guard gets review off (agent.run returns the
    /// child's answer when its turn ends, so a review turn would change the
    /// branch after the parent has it) and no `sessions` slot, while
    /// handback stays. A top-level session keeps review and the slot.
    #[test]
    fn codemax_review_off_and_sessions_out_in_child_sessions() {
        let base: Profile = toml::from_str(
            "[[plugin]]\nslot = \"model\"\nnative = \"router\"\n\n\
             [[plugin]]\nslot = \"loop\"\nwasm = \"/d/loop-react\"\n",
        )
        .unwrap();
        let top = Settings {
            source: None,
            patches: vec![],
            agent: None,
            mode: ask(),
            safe: false,
            codemax: true,
            code_mode: false,
            unattended: false,
            child: None,
        };
        let child = Settings {
            child: Some(ChildLimits::default()),
            ..top.clone()
        };
        let picks = crate::user_settings::Codemax {
            implement: Some("local/inkling".into()),
            ..Default::default()
        };
        let user = crate::user_settings::UserSettings {
            codemax: picks,
            ..Default::default()
        };
        let top_picks = codemax_picks(&top, Some(&user));
        let child_picks = codemax_picks(&child, Some(&user));
        assert!(top_picks.review(), "top-level keeps review");
        assert!(!child_picks.review(), "child: review off");
        assert!(child_picks.handback(), "handback stays");
        assert_eq!(child_picks.working_model(), top_picks.working_model());

        let mounted = |picks: &crate::user_settings::Codemax| {
            let mut p = base.clone();
            codemax(&mut p, picks, Path::new("/home"));
            p
        };
        let with_review = mounted(&top_picks);
        assert!(
            with_review.entry("sessions").is_some(),
            "top-level review queues"
        );
        let no_review = mounted(&child_picks);
        assert!(
            no_review.entry("sessions").is_none(),
            "child review off: no sessions slot"
        );
        assert!(no_review.entry(GUARD).is_some(), "handback still mounted");
        // Safe sessions have no user settings either way.
        let safe = codemax_picks(&child, None);
        assert!(
            !safe.review(),
            "child with no user settings: review still off"
        );
    }

    #[test]
    fn an_agent_brings_its_patches_while_it_is_on() {
        let home = tempfile::TempDir::new().unwrap();
        let dir = home.path();
        std::fs::create_dir_all(dir.join("agents")).unwrap();
        std::fs::create_dir_all(dir.join("patches")).unwrap();
        std::fs::write(
            dir.join("agents/fixer.toml"),
            "[agent]\ndescription = \"fixes\"\npatches = [\"extra\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("patches/extra.toml"),
            "[[plugin]]\nslot = \"extra\"\nnative = \"tasks\"\n",
        )
        .unwrap();
        let source = dir.join("p.toml");
        std::fs::write(
            &source,
            "[[plugin]]\nslot = \"model\"\nnative = \"router\"\n",
        )
        .unwrap();
        let session = dir.join("s");
        std::fs::create_dir_all(&session).unwrap();
        let mut s = Settings {
            source: Some(source),
            patches: vec![],
            agent: Some("fixer".into()),
            mode: ask(),
            safe: false,
            codemax: false,
            code_mode: false,
            unattended: false,
            child: None,
        };
        let built = compose(&s, &session, dir, None).unwrap();
        assert!(
            built.effective.entry("extra").is_some(),
            "the agent's patch"
        );
        assert!(built.base.entry("extra").is_none(), "not in the base");
        assert!(s.patches.is_empty(), "not saved as the session's own");
        s.agent = None;
        let built = compose(&s, &session, dir, None).unwrap();
        assert!(
            built.effective.entry("extra").is_none(),
            "gone with the agent"
        );
    }

    /// A settings.toml that does not parse must not take a session down:
    /// compose warns and runs as if unconfigured.
    #[test]
    fn a_broken_settings_toml_composes_as_unconfigured() {
        let home = tempfile::TempDir::new().unwrap();
        let dir = home.path();
        std::fs::write(dir.join("settings.toml"), "[[[ not toml").unwrap();
        let source = dir.join("p.toml");
        std::fs::write(
            &source,
            "[[plugin]]\nslot = \"model\"\nnative = \"router\"\nconfig = { budget = { dollars = 1 } }\n",
        )
        .unwrap();
        let session = dir.join("s");
        std::fs::create_dir_all(&session).unwrap();
        let s = Settings {
            source: Some(source),
            patches: vec![],
            agent: None,
            mode: "auto".into(),
            safe: false,
            codemax: false,
            code_mode: false,
            unattended: false,
            child: None,
        };
        let built = compose(&s, &session, dir, None).unwrap();
        assert_eq!(
            built.effective.entry("model").unwrap().config["budget"]["dollars"],
            json!(1),
            "the profile's own limits survive"
        );
    }
}
