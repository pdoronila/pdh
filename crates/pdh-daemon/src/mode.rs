//! Session modes: a layer applied last when a session's profile is composed
//! (after the agent), so a mode change never needs a new session.
//!
//! - `ask`: the profile's policy as it is.
//! - `auto`: everything the policy would ask about runs; deny rules stand.
//!   The loop also continues past `max_steps` without asking: the native
//!   tool-registry gets `auto_continue = true` and approves `loop.continue`
//!   asks itself. (Not the loop's own config: a loop plugin's schema may not
//!   know the key, and an older or third-party loop would fail to mount.)
//! - `plan`: read-only. Reading, searching, web lookups, skills, memory and
//!   `plan.submit` are allowed; everything else is denied until the plan is
//!   approved (which switches the mode). Plan and ask still ask a person
//!   before going past `max_steps`.
//!
//! Guarded tools (`self.merge`, `plugin_promote`, budget extensions, ...)
//! ask a human in every mode: the registry overrides policy for them.
//!
//! The router's `mode_models = { plan = [...] }` picks the model list for a
//! mode (the `models` list otherwise), and the `plan` plugin's config gets
//! `mode` so its prompt section knows when to speak.

use serde_json::{Value, json};

use crate::DaemonError;
use crate::profile::Profile;

pub const MODES: [&str; 3] = ["ask", "auto", "plan"];

/// Tools plan mode allows: they read, or record the plan.
pub const PLAN_ALLOWED: [&str; 15] = [
    "fs.read",
    "fs.list",
    "fs.search",
    "search.*",
    "git.status",
    "git.diff",
    "git.log",
    "web.*",
    "load_skill",
    "memory.*",
    "pdh_inspect",
    "pdh_log_query",
    "plan.submit",
    "ui.screenshot",
    "code.run",
];

pub const PLAN_DENIED: &str =
    "plan mode: read-only until the plan is approved (call plan.submit with your plan)";

/// Applies `mode` to `profile` in place.
pub fn apply(profile: &mut Profile, mode: &str) -> Result<(), DaemonError> {
    if !MODES.contains(&mode) {
        return Err(DaemonError::Profile(format!(
            "unknown mode {mode:?} (one of {})",
            MODES.join(", ")
        )));
    }
    for e in &mut profile.plugins {
        if !e.config.is_object() {
            e.config = json!({});
        }
        match e.slot.as_str() {
            "policy" => policy(&mut e.config, mode),
            "plan" | crate::settings::GUARD => e.config["mode"] = json!(mode),
            "model" => {
                if let Some(models) = e.config["mode_models"].get(mode).cloned() {
                    e.config["models"] = models;
                }
            }
            _ => {}
        }
        if e.native.as_deref() == Some("tool-registry") {
            registry(&mut e.config, mode);
        }
    }
    Ok(())
}

/// Scripts run by `code.run` may call only plan-allowed tools in plan mode:
/// the registry filters its catalog and refuses nested calls by
/// `mode_callable`. Other modes clear it, so switching back lifts it.
/// In `auto` the registry approves the loop's continue ask past
/// `max_steps` (`auto_continue`); `ask` and `plan` clear it so switching
/// back asks again.
fn registry(config: &mut Value, mode: &str) {
    let Some(c) = config.as_object_mut() else {
        return;
    };
    if mode == "plan" {
        c.insert("mode_callable".into(), json!(PLAN_ALLOWED));
    } else {
        c.remove("mode_callable");
    }
    if mode == "auto" {
        c.insert("auto_continue".into(), json!(true));
    } else {
        c.remove("auto_continue");
    }
}

fn policy(config: &mut Value, mode: &str) {
    let rules: Vec<Value> = config["rules"].as_array().cloned().unwrap_or_default();
    let is = |r: &Value, a: &str| r["action"].as_str() == Some(a);
    match mode {
        "auto" => {
            config["rules"] = json!(
                rules
                    .into_iter()
                    .filter(|r| !is(r, "ask"))
                    .collect::<Vec<_>>()
            );
            config["default"] = json!("allow");
        }
        "plan" => {
            let mut out: Vec<Value> = rules.into_iter().filter(|r| is(r, "deny")).collect();
            out.extend(
                PLAN_ALLOWED
                    .iter()
                    .map(|t| json!({ "tool": t, "action": "allow" })),
            );
            out.push(json!({ "tool": "*", "action": "deny", "reason": PLAN_DENIED }));
            config["rules"] = json!(out);
            config["default"] = json!("deny");
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn profile() -> Profile {
        toml::from_str(
            r#"
[[plugin]]
slot = "policy"
wasm = "/d/policy-basic"
config = { default = "ask", rules = [
  { tool = "fs.read", action = "allow" },
  { tool = "edit.*", action = "allow" },
  { tool = "shell.*", action = "ask" },
  { tool = "git.push", action = "deny" },
] }

[[plugin]]
slot = "model"
wasm = "/d/router"
config = { models = ["p/sonnet"], mode_models = { plan = ["p/opus"] } }

[[plugin]]
slot = "plan"
wasm = "/d/plan"

[[plugin]]
slot = "registry"
native = "tool-registry"
config = { callable = ["*"] }

[[plugin]]
slot = "loop"
wasm = "/d/loop-react"
config = { max_steps = 24 }
"#,
        )
        .unwrap()
    }

    fn rules(p: &Profile) -> Vec<(String, String)> {
        p.entry("policy").unwrap().config["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["tool"].as_str().unwrap().into(),
                    r["action"].as_str().unwrap().into(),
                )
            })
            .collect()
    }

    #[test]
    fn ask_changes_nothing_but_the_plan_slot() {
        let mut p = profile();
        let before = p.entry("policy").unwrap().config.clone();
        apply(&mut p, "ask").unwrap();
        assert_eq!(p.entry("policy").unwrap().config, before);
        assert_eq!(p.entry("plan").unwrap().config["mode"], "ask");
        assert_eq!(
            p.entry("model").unwrap().config["models"],
            json!(["p/sonnet"])
        );
    }

    #[test]
    fn auto_allows_what_would_ask_and_keeps_denies() {
        let mut p = profile();
        apply(&mut p, "auto").unwrap();
        let c = &p.entry("policy").unwrap().config;
        assert_eq!(c["default"], "allow");
        assert!(!rules(&p).iter().any(|(_, a)| a == "ask"));
        assert!(rules(&p).contains(&("git.push".into(), "deny".into())));
    }

    #[test]
    fn plan_is_read_only_and_routes_to_the_plan_models() {
        let mut p = profile();
        apply(&mut p, "plan").unwrap();
        let r = rules(&p);
        assert_eq!(r[0], ("git.push".into(), "deny".into()));
        assert!(r.contains(&("fs.read".into(), "allow".into())));
        assert!(r.contains(&("plan.submit".into(), "allow".into())));
        assert!(!r.contains(&("edit.*".into(), "allow".into())));
        assert_eq!(r.last().unwrap(), &("*".into(), "deny".into()));
        assert_eq!(
            p.entry("model").unwrap().config["models"],
            json!(["p/opus"])
        );
        assert_eq!(p.entry("plan").unwrap().config["mode"], "plan");
        assert!(apply(&mut p, "yolo").is_err());
    }

    #[test]
    fn plan_allows_code_run_and_limits_what_scripts_call() {
        let mut p = profile();
        apply(&mut p, "plan").unwrap();
        assert!(rules(&p).contains(&("code.run".into(), "allow".into())));
        let reg = &p.entry("registry").unwrap().config;
        assert_eq!(reg["mode_callable"], json!(PLAN_ALLOWED));
        assert_eq!(reg["callable"], json!(["*"]));
        for mode in ["ask", "auto"] {
            let mut q = p.clone();
            apply(&mut q, mode).unwrap();
            let reg = &q.entry("registry").unwrap().config;
            assert!(reg.get("mode_callable").is_none(), "{mode}");
            assert_eq!(reg["callable"], json!(["*"]), "{mode}");
        }
    }

    #[test]
    fn mode_auto_continues_past_max_steps_and_others_ask() {
        let mut p = profile();
        apply(&mut p, "auto").unwrap();
        assert_eq!(p.entry("registry").unwrap().config["auto_continue"], true);
        // The loop's config is left as it is: its schema may not allow
        // extra keys (an older loop-react, a loop from the template).
        assert_eq!(p.entry("loop").unwrap().config, json!({ "max_steps": 24 }));
        for mode in ["ask", "plan"] {
            let mut q = p.clone();
            apply(&mut q, mode).unwrap();
            let reg = &q.entry("registry").unwrap().config;
            assert!(reg.get("auto_continue").is_none(), "{mode}");
            assert_eq!(
                q.entry("loop").unwrap().config,
                json!({ "max_steps": 24 }),
                "{mode}"
            );
        }
    }
}
