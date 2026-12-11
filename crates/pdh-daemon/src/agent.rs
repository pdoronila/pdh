//! Agent profiles: a named bundle of models, prompt, tools, policy and
//! budget, applied as a layer over a session's profile.
//!
//! ```toml
//! # agents/planner.toml
//! [agent]
//! description = "Plans and delegates; Claude first, Bedrock as fallback"
//! models = ["anthropic/claude-opus-5-5", "bedrock/us.anthropic.claude-opus-5-5"]
//! tools = ["fs.*", "search.*", "agent.run", "claude_code.task"]   # omit = the profile's; "!x.*" excludes
//! persona = "You are the planner ..."     # replaces prompt-base's persona
//! instructions = "Delegate ..."           # an extra prompt section
//! policy = [{ tool = "agent.run", action = "allow" }]   # ahead of the profile's rules
//! budget = { tokens = 2_000_000, dollars = 5.0 }
//! session_budget = { dollars = 20.0 }
//! max_steps = 40
//! continue_timeout_s = 300                # the loop's continue ask times out (pauses the turn)
//! patches = ["rust-hooks"]                # profile patches it brings (by name)
//! ```
//!
//! A self-improvement agent (Phase 10) adds hard limits the router enforces:
//!
//! ```toml
//! kind = "self-improvement"
//! task_budget = { tokens = 3_000_000 }     # per task (the session, with its subagents)
//! daily_budget = { tokens = 20_000_000 }   # across sessions, per day
//! ```
//!
//! Applying an agent sets the router's `models`, `agent` and budgets, the
//! registry's tool allowlist, prompt-base's persona and instructions, the
//! policy rules and the loop's `max_steps` and `continue_timeout_s`. Agents are found by name under
//! `$PDH_HOME/agents`, `<workspace>/agents`, `<workspace>/.pdh/agents` and
//! `./agents`, or by path.
//!
//! An agent without `models` (and no mode or codemax of its own) runs on
//! the session's current choices: its picked model, mode, codemax and code
//! mode. Agents that set `models` pin them.
//!
//! Built in, in `./agents`: `default` (the profile as it is),
//! `self-improve` (changes PDH itself; refused by a `no-selfhost` build,
//! as every release is, ADR 0043) and `plugin-maker` (makes plugins
//! with the Creator tools, for people with only the downloaded binary);
//! agents you make (`$PDH_HOME/agents`, the workspace's) list after them.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::DaemonError;
use crate::profile::Profile;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Agent {
    pub name: String,
    pub description: String,
    pub models: Vec<String>,
    pub tools: Option<Vec<String>>,
    pub persona: Option<String>,
    pub instructions: Option<String>,
    pub policy: Vec<Value>,
    pub budget: Value,
    pub session_budget: Value,
    pub max_steps: Option<u64>,
    /// Seconds the loop waits for approval to go past `max_steps` before it
    /// pauses the turn; for agents that run unattended (the reviewer).
    pub continue_timeout_s: Option<u64>,
    /// `self-improvement` turns on the router's hard limits.
    pub kind: Option<String>,
    pub task_budget: Value,
    pub daily_budget: Value,
    /// Profile patches (by name or path) a session gets while on this
    /// agent: `self-improve` brings `selfhost`.
    pub patches: Vec<String>,
}

impl Agent {
    pub fn self_improvement(&self) -> bool {
        self.kind.as_deref() == Some("self-improvement")
    }
}

fn err(msg: String) -> DaemonError {
    DaemonError::Profile(msg)
}

/// Directories agents are looked up in, most specific first.
pub fn dirs(home: &Path, workspace: Option<&Path>) -> Vec<PathBuf> {
    let mut out = vec![home.join("agents")];
    if let Some(ws) = workspace {
        out.push(ws.join("agents"));
        out.push(ws.join(".pdh/agents"));
    }
    out.push(PathBuf::from("agents"));
    out
}

/// Old agent names that still work.
fn renamed(name: &str) -> Option<&'static str> {
    (name == "selfhost").then_some("self-improve")
}

/// The self-hosting agent's names (the current one and the old one).
fn self_hosting_name(name: &str) -> bool {
    name == "self-improve" || renamed(name).is_some()
}

pub fn locate(name: &str, home: &Path, workspace: Option<&Path>) -> Result<PathBuf, DaemonError> {
    // A no-selfhost build (releases, ADR 0043) has no self-improve agent.
    if !crate::SELFHOST_ENABLED && self_hosting_name(name) {
        return Err(err(format!(
            "no agent {name:?}: {}",
            crate::SELFHOST_COMPILED_OUT
        )));
    }
    if let Some(to) = renamed(name)
        && let Ok(p) = locate(to, home, workspace)
        && !dirs(home, workspace)
            .iter()
            .any(|d| d.join(format!("{name}.toml")).is_file())
    {
        return Ok(p);
    }
    let as_path = PathBuf::from(name);
    if as_path.extension().is_some() || as_path.components().count() > 1 {
        return Ok(as_path);
    }
    // Then the factory's agents (ADR 0026), kept out of the picker.
    let dirs = dirs(home, workspace);
    dirs.iter()
        .map(|d| d.join(format!("{name}.toml")))
        .chain(
            dirs.iter()
                .map(|d| d.join("factory").join(format!("{name}.toml"))),
        )
        .find(|p| p.is_file())
        .ok_or_else(|| {
            err(format!(
                "no agent named {name:?} (looked in $PDH_HOME/agents, <workspace>/agents, ./agents)"
            ))
        })
}

pub fn load(path: &Path) -> Result<Agent, DaemonError> {
    let agent = read(path)?;
    // A no-selfhost build refuses every self-improvement agent, not only
    // the built-in one: they exist to run `self.*`.
    if !crate::SELFHOST_ENABLED && agent.self_improvement() {
        return Err(err(format!(
            "{}: a self-improvement agent: {}",
            path.display(),
            crate::SELFHOST_COMPILED_OUT
        )));
    }
    Ok(agent)
}

/// An agent file as it is, whatever this build allows.
fn read(path: &Path) -> Result<Agent, DaemonError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| err(format!("reading {}: {e}", path.display())))?;
    let table: toml::Table = text
        .parse()
        .map_err(|e| err(format!("{}: {e}", path.display())))?;
    let v = serde_json::to_value(table).map_err(|e| err(e.to_string()))?;
    let a = &v["agent"];
    if !a.is_object() {
        return Err(err(format!("{}: needs an [agent] table", path.display())));
    }
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str().map(str::to_owned))
            .collect()
    };
    let name = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(Agent {
        name: a["name"].as_str().map(str::to_owned).unwrap_or(name),
        description: a["description"].as_str().unwrap_or_default().to_owned(),
        models: strings(&a["models"]),
        tools: a.get("tools").map(strings),
        persona: a["persona"].as_str().map(str::to_owned),
        instructions: a["instructions"].as_str().map(str::to_owned),
        policy: a["policy"].as_array().cloned().unwrap_or_default(),
        budget: a["budget"].clone(),
        session_budget: a["session_budget"].clone(),
        max_steps: a["max_steps"].as_u64(),
        continue_timeout_s: a["continue_timeout_s"].as_u64(),
        kind: a["kind"].as_str().map(str::to_owned),
        task_budget: a["task_budget"].clone(),
        daily_budget: a["daily_budget"].clone(),
        patches: strings(&a["patches"]),
    })
}

/// Every agent found, by name (the first directory wins).
pub fn list(home: &Path, workspace: Option<&Path>) -> Vec<Agent> {
    listed(home, workspace)
        .into_iter()
        .map(|(a, _)| a)
        .collect()
}

/// Every agent found, the built-in ones (`./agents`) first, each with
/// whether it is built in; the first directory wins a name.
pub fn listed(home: &Path, workspace: Option<&Path>) -> Vec<(Agent, bool)> {
    let builtin_dir = PathBuf::from("agents");
    let mut out: Vec<(Agent, bool)> = Vec::new();
    for dir in dirs(home, workspace) {
        let builtin = dir == builtin_dir;
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "toml"))
            .collect();
        paths.sort();
        for p in paths {
            if let Ok(a) = load(&p)
                && (crate::SELFHOST_ENABLED || !self_hosting_name(&a.name))
                && !out.iter().any(|(o, _)| o.name == a.name)
            {
                out.push((a, builtin));
            }
        }
    }
    // Stable: built-in first, each group in the order found.
    out.sort_by_key(|(_, builtin)| !*builtin);
    out
}

fn ensure_object(v: &mut Value) {
    if !v.is_object() {
        *v = json!({});
    }
}

/// Overlays the user's Settings budgets (`$PDH_HOME/settings.toml`, see
/// [`crate::user_settings::UserSettings::budgets`]) on the router slot, after
/// the agent layer: for the budget objects (`budget`, `session_budget`,
/// `daily_budget`) each field set in Settings replaces the slot's (the
/// agent's fields Settings leaves unset stay); other keys (`ask_to_extend`)
/// are replaced whole. A profile without the router is left as it is.
pub fn overlay_settings_budgets(profile: &mut Profile, budgets: &Value) {
    let Some(budgets) = budgets.as_object().filter(|b| !b.is_empty()) else {
        return;
    };
    let Some(e) = profile.plugins.iter_mut().find(|e| e.slot == "model") else {
        return;
    };
    let is_router = e.native.as_deref() == Some("router")
        || e.wasm.as_ref().is_some_and(|w| w.ends_with("router"));
    if !is_router {
        return;
    }
    ensure_object(&mut e.config);
    let Some(obj) = e.config.as_object_mut() else {
        return;
    };
    for key in crate::user_settings::BUDGET_KEYS {
        let Some(from_settings) = budgets.get(key).filter(|v| !v.is_null()) else {
            continue;
        };
        match (
            from_settings.as_object(),
            obj.get_mut(key).and_then(Value::as_object_mut),
        ) {
            (Some(fields), Some(existing)) => {
                for (field, v) in fields {
                    existing.insert(field.clone(), v.clone());
                }
            }
            _ => {
                obj.insert(key.into(), from_settings.clone());
            }
        }
    }
}

/// [`apply`], then [`overlay_settings_budgets`]: what every place that applies
/// an agent to a session's profile calls, so a Settings limit survives any
/// agent, subagent or switch.
pub fn apply_with_settings(
    profile: &mut Profile,
    agent: &Agent,
    settings_budgets: &Value,
) -> Result<(), DaemonError> {
    apply(profile, agent)?;
    overlay_settings_budgets(profile, settings_budgets);
    Ok(())
}

/// Applies `agent` to `profile` in place.
pub fn apply(profile: &mut Profile, agent: &Agent) -> Result<(), DaemonError> {
    let is_wasm =
        |e: &crate::profile::Entry, name: &str| e.wasm.as_ref().is_some_and(|w| w.ends_with(name));
    // Models and budgets: the router.
    match profile.plugins.iter_mut().find(|e| e.slot == "model") {
        Some(e) if e.native.as_deref() == Some("router") || is_wasm(e, "router") => {
            ensure_object(&mut e.config);
            if !agent.models.is_empty() {
                e.config["models"] = json!(agent.models);
            }
            e.config["agent"] = json!(agent.name);
            if let Some(obj) = e.config.as_object_mut() {
                // Agent layers replace each other (the profile may already
                // carry one: a subagent's parent, a switch). TOML has no
                // null: an agent without a budget removes it. The user's
                // Settings budgets go on last (`overlay_settings_budgets`).
                match agent.budget.is_null() {
                    true => obj.remove("budget"),
                    false => obj.insert("budget".into(), agent.budget.clone()),
                };
                if !agent.session_budget.is_null() {
                    obj.insert("session_budget".into(), agent.session_budget.clone());
                }
                // Self-improvement: the task budget is the session budget,
                // plus a per-day ledger; the router refuses without them.
                obj.remove("self_improvement");
                obj.remove("daily_budget");
                if agent.self_improvement() {
                    obj.insert("self_improvement".into(), json!(true));
                    obj.insert("ledger".into(), json!("self-improvement"));
                    if !agent.task_budget.is_null() {
                        obj.insert("session_budget".into(), agent.task_budget.clone());
                    }
                }
                if !agent.daily_budget.is_null() {
                    obj.insert("daily_budget".into(), agent.daily_budget.clone());
                }
            }
        }
        _ if !agent.models.is_empty() => {
            return Err(err(format!(
                "agent {} names models, but the profile's model slot is not the router (plugins-dist/router)",
                agent.name
            )));
        }
        _ => {}
    }
    // Tools: the registry's allowlist; without one the profile's stays
    // (coding's leaves out terminal.* and ui.*, ADR 0031).
    if let (Some(tools), Some(e)) = (
        &agent.tools,
        profile.plugins.iter_mut().find(|e| e.slot == "registry"),
    ) {
        ensure_object(&mut e.config);
        e.config["tools"] = json!(tools);
    }
    // Prompt: prompt-base's persona and an instructions section.
    if let Some(e) = profile
        .plugins
        .iter_mut()
        .find(|e| is_wasm(e, "prompt-base"))
    {
        ensure_object(&mut e.config);
        if let Some(obj) = e.config.as_object_mut() {
            match &agent.persona {
                Some(p) => {
                    obj.insert("persona".into(), json!(p));
                }
                None => {
                    obj.remove("persona");
                }
            }
            match &agent.instructions {
                Some(i) => {
                    obj.insert("instructions".into(), json!(i));
                }
                None => {
                    obj.remove("instructions");
                }
            }
        }
    }
    // Policy: the agent's rules first.
    if !agent.policy.is_empty()
        && let Some(e) = profile.plugins.iter_mut().find(|e| e.slot == "policy")
    {
        ensure_object(&mut e.config);
        let mut rules = agent.policy.clone();
        rules.extend(e.config["rules"].as_array().cloned().unwrap_or_default());
        e.config["rules"] = json!(rules);
    }
    if let Some(n) = agent.max_steps
        && let Some(e) = profile.plugins.iter_mut().find(|e| e.slot == "loop")
    {
        ensure_object(&mut e.config);
        e.config["max_steps"] = json!(n);
    }
    if let Some(s) = agent.continue_timeout_s
        && let Some(e) = profile.plugins.iter_mut().find(|e| e.slot == "loop")
    {
        ensure_object(&mut e.config);
        e.config["continue_timeout_s"] = json!(s);
    }
    Ok(())
}

/// The agent a profile carries (the router's `agent`), if any.
pub fn active(profile: &Profile) -> Option<String> {
    profile.plugins.iter().find(|e| e.slot == "model")?.config["agent"]
        .as_str()
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn agents_load_and_apply() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("planner.toml");
        std::fs::write(
            &path,
            "[agent]\ndescription = \"plans\"\nmodels = [\"a/x\", \"b\"]\ntools = [\"fs.*\"]\ninstructions = \"Delegate.\"\npolicy = [{ tool = \"agent.run\", action = \"allow\" }]\nbudget = { dollars = 5.0 }\nmax_steps = 7\ncontinue_timeout_s = 90\n",
        )
        .unwrap();
        let agent = load(&path).unwrap();
        assert_eq!((agent.name.as_str(), agent.models.len()), ("planner", 2));
        let text = r#"
[[plugin]]
slot = "model"
native = "router"
config = { models = ["c"] }

[[plugin]]
slot = "registry"
native = "tool-registry"

[[plugin]]
slot = "policy"
wasm = "/d/policy-basic"
config = { rules = [{ tool = "fs.*", action = "allow" }] }

[[plugin]]
slot = "prompt-base"
wasm = "/d/prompt-base"

[[plugin]]
slot = "loop"
wasm = "/d/loop-react"
"#;
        let mut p: Profile = toml::from_str(text).unwrap();
        apply(&mut p, &agent).unwrap();
        let cfg = |slot: &str| {
            p.plugins
                .iter()
                .find(|e| e.slot == slot)
                .unwrap()
                .config
                .clone()
        };
        assert_eq!(cfg("model")["models"], json!(["a/x", "b"]));
        assert_eq!(cfg("model")["agent"], "planner");
        assert_eq!(cfg("model")["budget"]["dollars"], 5.0);
        assert_eq!(cfg("registry")["tools"], json!(["fs.*"]));
        assert_eq!(cfg("policy")["rules"][0]["tool"], "agent.run");
        assert_eq!(cfg("policy")["rules"][1]["tool"], "fs.*");
        assert_eq!(cfg("prompt-base")["instructions"], "Delegate.");
        assert_eq!(cfg("loop")["max_steps"], 7);
        assert_eq!(agent.continue_timeout_s, Some(90));
        assert_eq!(cfg("loop")["continue_timeout_s"], 90);
        assert_eq!(active(&p).as_deref(), Some("planner"));
        // Without the router, an agent naming models is refused.
        let mut direct: Profile =
            toml::from_str("[[plugin]]\nslot = \"model\"\nwasm = \"/d/model-mock\"\n").unwrap();
        assert!(apply(&mut direct, &agent).is_err());
    }

    fn router_profile(config: &str) -> Profile {
        toml::from_str(&format!(
            "[[plugin]]\nslot = \"model\"\nnative = \"router\"\nconfig = {config}\n"
        ))
        .unwrap()
    }

    fn router_cfg(p: &Profile) -> Value {
        p.plugins
            .iter()
            .find(|e| e.slot == "model")
            .unwrap()
            .config
            .clone()
    }

    fn self_improve() -> Agent {
        read(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../agents/self-improve.toml")).unwrap()
    }

    #[test]
    fn plugin_maker_agent_brings_creator_and_runs_on_the_sessions_model() {
        let agent =
            load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../agents/plugin-maker.toml"))
                .unwrap();
        assert_eq!(agent.name, "plugin-maker");
        assert!(agent.models.is_empty());
        assert_eq!(agent.patches, vec!["creator".to_owned()]);
        assert_eq!(agent.kind, None);
        assert!(!agent.self_improvement());
        assert_eq!(agent.max_steps, Some(80));
        let allowed: Vec<&str> = agent
            .policy
            .iter()
            .filter_map(|r| r["tool"].as_str())
            .collect();
        assert!(allowed.contains(&"plugin_trial"));
        assert!(!allowed.contains(&"plugin_promote"));
        assert!(!allowed.contains(&"plugin_rollback"));
    }

    fn named(name: &str, budget: Value) -> Agent {
        Agent {
            name: name.into(),
            budget,
            ..Agent::default()
        }
    }

    #[test]
    fn self_improve_without_settings_budgets_has_tokens_only() {
        let agent = self_improve();
        assert!(agent.self_improvement());
        let mut p = router_profile("{ models = [\"c\"] }");
        apply_with_settings(&mut p, &agent, &json!({})).unwrap();
        let cfg = router_cfg(&p);
        assert_eq!(cfg["self_improvement"], true);
        assert_eq!(cfg["session_budget"], json!({ "tokens": 10_000_000 }));
        assert_eq!(cfg["daily_budget"], json!({ "tokens": 50_000_000 }));
    }

    #[test]
    fn settings_budget_fields_win_and_self_improve_fills_the_gaps() {
        let settings = json!({ "daily_budget": { "dollars": 5.0 } });
        let mut p = router_profile("{ daily_budget = { dollars = 5.0 } }");
        apply_with_settings(&mut p, &self_improve(), &settings).unwrap();
        let cfg = router_cfg(&p);
        assert_eq!(
            cfg["daily_budget"],
            json!({ "dollars": 5.0, "tokens": 50_000_000 })
        );
        assert_eq!(cfg["session_budget"], json!({ "tokens": 10_000_000 }));
        // A Settings field the agent also sets keeps the Settings value.
        let settings = json!({ "daily_budget": { "tokens": 7 } });
        let mut p = router_profile("{ daily_budget = { tokens = 7 } }");
        apply_with_settings(&mut p, &self_improve(), &settings).unwrap();
        assert_eq!(router_cfg(&p)["daily_budget"], json!({ "tokens": 7 }));
    }

    #[test]
    fn default_agent_keeps_settings_budgets() {
        let settings = json!({
            "budget": { "dollars": 1.0 },
            "session_budget": { "tokens": 2, "dollars": 3.0 },
            "daily_budget": { "dollars": 4.0 },
            "ask_to_extend": false,
        });
        let mut p = router_profile(
            "{ budget = { dollars = 1.0 }, session_budget = { tokens = 2, dollars = 3.0 }, daily_budget = { dollars = 4.0 } }",
        );
        apply_with_settings(&mut p, &named("default", Value::Null), &settings).unwrap();
        let cfg = router_cfg(&p);
        assert_eq!(cfg["budget"], json!({ "dollars": 1.0 }));
        assert_eq!(
            cfg["session_budget"],
            json!({ "tokens": 2, "dollars": 3.0 })
        );
        assert_eq!(cfg["daily_budget"], json!({ "dollars": 4.0 }));
        assert_eq!(cfg["ask_to_extend"], false);
        assert!(cfg.get("self_improvement").is_none());
    }

    #[test]
    fn a_later_agent_budget_replaces_an_earlier_one() {
        let mut p = router_profile("{ models = [\"c\"] }");
        apply(&mut p, &named("a", json!({ "tokens": 1 }))).unwrap();
        apply(&mut p, &named("b", json!({ "tokens": 2 }))).unwrap();
        assert_eq!(router_cfg(&p)["budget"], json!({ "tokens": 2 }));
    }

    #[test]
    fn an_agent_without_a_budget_clears_the_previous_one() {
        let mut p = router_profile("{ models = [\"c\"] }");
        apply(&mut p, &named("a", json!({ "tokens": 1 }))).unwrap();
        apply(&mut p, &self_improve()).unwrap();
        apply(&mut p, &named("default", Value::Null)).unwrap();
        let cfg = router_cfg(&p);
        assert!(cfg.get("budget").is_none());
        assert!(cfg.get("daily_budget").is_none());
        assert!(cfg.get("self_improvement").is_none());
    }

    #[test]
    fn settings_dollars_survive_agent_layers() {
        let settings = json!({ "daily_budget": { "dollars": 5.0 } });
        // (a) A then B, each with a budget: B's tokens, Settings' dollars.
        let mut p = router_profile("{ models = [\"c\"] }");
        let a = Agent {
            daily_budget: json!({ "tokens": 1 }),
            ..named("a", json!({ "tokens": 1 }))
        };
        let b = Agent {
            daily_budget: json!({ "tokens": 2 }),
            ..named("b", json!({ "tokens": 2 }))
        };
        apply_with_settings(&mut p, &a, &settings).unwrap();
        apply_with_settings(&mut p, &b, &settings).unwrap();
        let cfg = router_cfg(&p);
        assert_eq!(cfg["budget"], json!({ "tokens": 2 }));
        assert_eq!(cfg["daily_budget"], json!({ "tokens": 2, "dollars": 5.0 }));
        // (b) then the default agent: its budgets go, Settings' stay.
        apply_with_settings(&mut p, &named("default", Value::Null), &settings).unwrap();
        let cfg = router_cfg(&p);
        assert!(cfg.get("budget").is_none());
        assert_eq!(cfg["daily_budget"], json!({ "dollars": 5.0 }));
    }

    #[test]
    fn self_improve_ships_only_where_selfhosting_is_built_in() {
        // The repo's own agents/ and patches, as a workspace.
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let home = tempfile::TempDir::new().unwrap();
        let file = repo.join("agents/self-improve.toml");
        let listed: Vec<String> = list(home.path(), Some(&repo))
            .into_iter()
            .map(|a| a.name)
            .collect();
        assert!(listed.iter().any(|n| n == "plugin-maker"), "{listed:?}");
        let patch_dirs = [repo.join("profiles/patches")];
        let patch = crate::settings::find_patch("selfhost", &patch_dirs);
        if crate::SELFHOST_ENABLED {
            assert!(listed.iter().any(|n| n == "self-improve"), "{listed:?}");
            assert!(locate("self-improve", home.path(), Some(&repo)).is_ok());
            assert!(load(&file).unwrap().self_improvement());
            assert!(patch.is_ok());
        } else {
            assert!(!listed.iter().any(|n| n == "self-improve"), "{listed:?}");
            for name in ["self-improve", "selfhost"] {
                let e = locate(name, home.path(), Some(&repo)).unwrap_err();
                assert!(e.to_string().contains("not in this build"), "{e}");
            }
            // By path, or as a copy under another name: refused too.
            let e = load(&file).unwrap_err();
            assert!(e.to_string().contains("not in this build"), "{e}");
            let e = patch.unwrap_err();
            assert!(e.to_string().contains("not in this build"), "{e}");
        }
    }

    #[test]
    fn your_agents_list_after_built_in_ones_and_selfhost_is_self_improve() {
        let home = tempfile::TempDir::new().unwrap();
        let agents = home.path().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("self-improve.toml"),
            "[agent]\ndescription = \"improves\"\n",
        )
        .unwrap();
        std::fs::write(
            agents.join("mine.toml"),
            "[agent]\ndescription = \"mine\"\n",
        )
        .unwrap();
        // The old name finds the new file (a no-selfhost build has neither).
        if crate::SELFHOST_ENABLED {
            assert_eq!(
                locate("selfhost", home.path(), None).unwrap(),
                agents.join("self-improve.toml")
            );
        }
        // From $PDH_HOME: yours, not built in.
        let listed = listed(home.path(), None);
        let mine = listed.iter().find(|(a, _)| a.name == "mine").unwrap();
        assert!(!mine.1);
        let first_yours = listed.iter().position(|(_, b)| !b).unwrap_or(listed.len());
        assert!(
            listed[first_yours..].iter().all(|(_, b)| !b),
            "built-in first"
        );
    }
}
