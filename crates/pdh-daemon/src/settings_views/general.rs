//! Settings → General and Budgets.

use serde_json::{Map, Value, json};

use super::sections::{Change, changed, text, whole};

/// The limits that are numbers: (key, label, help, least, step).
const LIMITS: [(&str, &str, &str, u64, u64); 2] = [
    (
        "agent_step_limit",
        "Steps per turn before asking to continue",
        "New sessions, and a session you refresh. Empty: the profile's or agent's own limit.",
        1,
        10,
    ),
    (
        "archive_after_days",
        "Days without activity before a session archives itself",
        "Never one that is working or waiting; 0 never. Archived sessions stay on disk and can be restored.",
        0,
        1,
    ),
];

/// The budgets: (key, label, help).
const BUDGETS: [(&str, &str, &str); 3] = [
    (
        "daily_budget",
        "Per day",
        "All sessions together. A hard stop.",
    ),
    ("session_budget", "Per session", ""),
    ("budget", "Per agent run", ""),
];

pub(super) fn on(v: &Value) -> &'static str {
    if *v == true { "true" } else { "false" }
}

fn number(v: &Value) -> String {
    if v.is_number() {
        v.to_string()
    } else {
        String::new()
    }
}

pub(super) fn general(page: &Value) -> Value {
    let g = &page["general"];
    let mut switches = vec![
        json!({ "name": "default_profile", "label": "Profile for new sessions", "kind": "select",
                "value": g["default_profile"], "options": g["profiles"],
                "help": "Also the one whose plugins and patches Plugins shows." }),
        json!({ "name": "default_mode", "label": "Mode", "kind": "select", "value": g["default_mode"],
                "options": [ { "value": "ask", "label": "Ask" }, { "value": "auto", "label": "Auto" } ],
                "help": "Every session's, open ones too. Plan mode is per session." }),
        json!({ "name": "code_mode", "label": "Code mode for new sessions", "kind": "toggle",
                "value": on(&g["code_mode"]),
                "help": "The agent batches tool calls in one script. /codemode switches one session." }),
        json!({ "name": "automation_auto_merge", "label": "Auto-approve merges in automations", "kind": "toggle",
                "value": on(&g["automation_auto_merge"]),
                "help": "Only an automation with Auto-merge on, and only once checks, eval and review pass." }),
    ];
    let updates = page["update_enabled"] == true;
    if updates {
        switches.push(json!({ "name": "auto_update", "label": "Automatic updates", "kind": "toggle",
                "value": on(&g["auto_update"]),
                "help": "Download and install new PDH releases by themselves; sessions carry on." }));
    }
    // A build without the web has nothing to switch.
    if let Some(web) = page["web"].as_bool() {
        switches.push(
            json!({ "name": "web", "label": "Web search and fetch", "kind": "toggle",
                                "value": on(&json!(web)),
                                "help": "For new sessions. Its keys are under Providers & keys." }),
        );
    }
    let limits: Vec<Value> = LIMITS
        .iter()
        .map(|(key, label, help, min, step)| {
            json!({ "name": key, "label": label, "kind": "number", "help": help, "min": min, "step": step,
                    "value": number(&g[*key]) })
        })
        .collect();
    json!({ "type": "panel", "children": [
        update_block(page),
        { "type": "form", "id": "general", "submit": "general", "submit_label": "Save",
          "submit_on": "change", "fields": switches },
        { "type": "form", "id": "limits", "submit": "limits", "submit_label": "Save limits", "fields": limits },
        { "type": "text", "tone": "quiet", "text": format!(
            "Settings are kept in {}; keys are in the keychain.",
            page["file"].as_str().unwrap_or("settings.toml")) } ] })
}

/// Settings → General's Updates row (ADR 0046): the state, and Check /
/// Install buttons in a release build.
fn update_block(page: &Value) -> Value {
    if page["update_enabled"] != true {
        return json!({ "type": "text", "tone": "quiet",
            "text": "Built from source: PDH updates through self-hosting." });
    }
    let u = &page["update"];
    let mut line = format!(
        "PDH {} · {}",
        u["current"].as_str().unwrap_or("?"),
        u["message"]
            .as_str()
            .or(u["state"].as_str())
            .unwrap_or("idle")
            .replace('_', " ")
    );
    if let Some(latest) = u["latest"].as_str() {
        line.push_str(&format!(" · latest {latest}"));
    }
    if let Some(checked) = u["checked"].as_str() {
        line.push_str(&format!(" · checked {checked}"));
    }
    let mut row = vec![
        json!({ "type": "text", "text": line }),
        json!({ "type": "button", "label": "Check for updates", "command": "update_check" }),
    ];
    if u["state"] == "available"
        && let Some(latest) = u["latest"].as_str()
    {
        row.push(
            json!({ "type": "button", "label": format!("Install {latest}"),
            "command": "update_install" }),
        );
    }
    json!({ "type": "row", "id": "updates", "children": row })
}

/// What `set_general`'s form holds, as the page has it.
fn switches(page: &Value) -> Value {
    let mut now = page["general"].clone();
    now["web"] = page["web"].clone();
    now
}

pub(super) fn set_general(args: &Map<String, Value>, page: &Value) -> Vec<Change> {
    // The mode alone: it reaches the open sessions.
    let mut rest = changed(args, &switches(page));
    let mode = rest.remove("default_mode");
    let mut out = Vec::new();
    if let Some(m) = mode {
        out.push(Change::General(json!({ "default_mode": m })));
    }
    if !rest.is_empty() {
        out.push(Change::General(Value::Object(rest)));
    }
    out
}

pub(super) fn set_limits(args: &Map<String, Value>, page: &Value) -> Vec<Change> {
    let typed: Map<String, Value> = args
        .iter()
        .map(|(k, v)| {
            let empty = v.as_str().is_some_and(|s| s.trim().is_empty());
            (k.clone(), if empty { Value::Null } else { v.clone() })
        })
        .collect();
    let new = changed(&typed, &page["general"]);
    if new.is_empty() {
        Vec::new()
    } else {
        vec![Change::General(Value::Object(new))]
    }
}

pub(super) fn budgets(page: &Value) -> Value {
    let b = &page["budgets"];
    let mut fields = Vec::new();
    for (key, label, help) in BUDGETS {
        fields.push(
            json!({ "name": format!("{key}.dollars"), "label": format!("{label}, in dollars"),
                    "kind": "number", "min": 0, "step": 5, "value": number(&b[key]["dollars"]), "placeholder": "no limit",
                    "help": help }),
        );
        fields.push(
            json!({ "name": format!("{key}.tokens"), "label": format!("{label}, in tokens"),
                    "kind": "number", "min": 0, "step": 100_000, "value": number(&b[key]["tokens"]), "placeholder": "no limit" }),
        );
    }
    json!({ "type": "panel", "children": [
        text("For new sessions. Empty means no limit. When a session's or an agent run's budget is spent, PDH asks you before going on; the daily one stops."),
        { "type": "form", "id": "budgets", "submit": "budgets", "submit_label": "Save budgets", "fields": fields },
        { "type": "form", "id": "extend", "submit": "ask_to_extend", "submit_label": "Save", "submit_on": "change", "fields": [
            { "name": "ask_to_extend", "label": "Ask me to extend a spent budget", "kind": "toggle",
              "value": if b["ask_to_extend"] == false { "false" } else { "true" } } ] } ] })
}

pub(super) fn set_budgets(args: &Map<String, Value>) -> Result<Vec<Change>, String> {
    let none = Value::Null;
    let mut out = Map::new();
    for (key, label, _) in BUDGETS {
        let mut b = Map::new();
        if let Some(t) = whole(
            &format!("{label}, in tokens"),
            args.get(&format!("{key}.tokens")).unwrap_or(&none),
        )? {
            b.insert("tokens".into(), json!(t));
        }
        if let Some(d) = dollars(label, args.get(&format!("{key}.dollars")).unwrap_or(&none))? {
            b.insert("dollars".into(), json!(d));
        }
        out.insert(
            key.into(),
            if b.is_empty() {
                Value::Null
            } else {
                Value::Object(b)
            },
        );
    }
    Ok(vec![Change::Budgets(Value::Object(out))])
}

fn dollars(label: &str, v: &Value) -> Result<Option<f64>, String> {
    let typed = match v {
        Value::Null => return Ok(None),
        Value::String(s) => s.trim().trim_start_matches('$').replace(',', ""),
        other => other.to_string(),
    };
    if typed.is_empty() {
        return Ok(None);
    }
    match typed.parse::<f64>() {
        Ok(d) if d.is_finite() && d >= 0.0 => Ok(Some(d)),
        _ => Err(format!("{label}: {typed} is not an amount in dollars")),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::super::sections::check;
    use super::*;

    fn page() -> Value {
        json!({ "web": true, "file": "/h/settings.toml",
            "general": { "default_profile": "coding", "profiles": ["coding", "minimal"], "default_mode": "ask",
                "code_mode": false, "automation_auto_merge": true, "archive_after_days": 14, "agent_step_limit": null },
            "budgets": { "daily_budget": { "dollars": 3.5 } } })
    }

    fn args(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn general_draws_and_saves_only_what_changed() {
        let s = check(&general(&page()));
        assert!(s.contains("Auto-approve merges in automations: [x]"), "{s}");
        assert!(s.contains("archives itself: 14"), "{s}");
        let form = |mode: &str, code: bool, web: bool| {
            args(
                json!({ "default_profile": "coding", "default_mode": mode, "code_mode": code,
                    "automation_auto_merge": true, "web": web }),
            )
        };
        assert!(set_general(&form("ask", false, true), &page()).is_empty());
        assert_eq!(
            set_general(&form("auto", true, false), &page()),
            [
                Change::General(json!({ "default_mode": "auto" })),
                Change::General(json!({ "code_mode": true, "web": false }))
            ]
        );
        let mut no_web = page();
        no_web["web"] = json!("compiled-out");
        assert!(!check(&general(&no_web)).contains("Web search"));
    }

    #[test]
    fn general_shows_update_controls_when_enabled() {
        let s = check(&general(&page()));
        assert!(s.contains("self-hosting"), "{s}");
        assert!(!s.contains("Check for updates"), "{s}");
        let mut p = page();
        p["update_enabled"] = json!(true);
        p["general"]["auto_update"] = json!(true);
        p["update"] = json!({ "state": "available", "current": "0.5.0", "latest": "0.6.0" });
        let s = check(&general(&p));
        assert!(s.contains("Automatic updates: [x]"), "{s}");
        assert!(s.contains("PDH 0.5.0 · available · latest 0.6.0"), "{s}");
        assert!(s.contains("Check for updates"), "{s}");
        assert!(s.contains("Install 0.6.0"), "{s}");
        p["update"]["state"] = json!("up_to_date");
        assert!(!check(&general(&p)).contains("Install 0.6.0"));
    }

    #[test]
    fn an_empty_limit_is_the_default() {
        assert!(
            set_limits(
                &args(json!({ "agent_step_limit": "", "archive_after_days": 14 })),
                &page()
            )
            .is_empty()
        );
        assert_eq!(
            set_limits(
                &args(json!({ "agent_step_limit": 40, "archive_after_days": " " })),
                &page()
            ),
            [Change::General(
                json!({ "agent_step_limit": 40, "archive_after_days": null })
            )]
        );
    }

    #[test]
    fn budgets_take_amounts_and_clear_when_empty() {
        let s = check(&budgets(&page()));
        assert!(s.contains("Per day, in dollars: 3.5"), "{s}");
        assert!(s.contains("Per session, in tokens: no limit"), "{s}");
        assert_eq!(
            set_budgets(&args(
                json!({ "daily_budget.dollars": "$1,200.50", "daily_budget.tokens": "1_000_000",
                "session_budget.dollars": 2, "session_budget.tokens": "", "budget.dollars": "" })
            ))
            .unwrap(),
            [Change::Budgets(
                json!({ "daily_budget": { "dollars": 1200.5, "tokens": 1_000_000 },
                "session_budget": { "dollars": 2.0 }, "budget": null })
            )]
        );
        for bad in [
            json!({ "budget.tokens": 1.5 }),
            json!({ "budget.dollars": -1 }),
            json!({ "budget.dollars": "lots" }),
        ] {
            assert!(set_budgets(&args(bad)).is_err());
        }
    }
}
