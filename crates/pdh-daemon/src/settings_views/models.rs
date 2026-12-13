//! Settings → Models (which ones the pickers show, when each compacts) and
//! Codemax (ADR 0025, ADR 0029 decision 7).

use serde_json::{Map, Value, json};

use super::general::on;
use super::sections::{Change, Listing, changed, text, whole};
use crate::user_settings::{FRICTION_COUNTS, FRICTION_SWITCHES};

/// Models drawn of a provider's list; a filter finds the others.
const SHOWN: usize = 60;

/// The stage switches: (key, label, what it does).
const STAGES: [(&str, &str, &str); 4] = [
    (
        "plan_first",
        "Plan first",
        "A codemax session starts in plan mode; the work waits for an approved plan.",
    ),
    (
        "switch_on_approval",
        "Switch on approval",
        "Approving the plan moves to the implement model. Off: the plan model implements too.",
    ),
    (
        "handback",
        "Hand back when stuck",
        "When the implementer loops, churns or keeps failing, the plan model takes the turn.",
    ),
    (
        "review",
        "Review the work",
        "After an implemented turn that changed files, the review model checks it against the plan.",
    ),
];

/// [`FRICTION_COUNTS`] and [`FRICTION_SWITCHES`], as people read them.
const COUNT_LABELS: [&str; 4] = [
    "Same call, same result",
    "Edits to one file without a passing check",
    "A check failing the same way",
    "Tool errors in a row",
];
const SWITCH_LABELS: [&str; 2] = [
    "An edit that undoes an earlier one",
    "The implementer may ask for help (codemax.escalate)",
];

/// The sensitivity presets as the guard has them: the counts, and the share
/// of the turn's steps.
fn preset(sensitivity: &str) -> ([u64; 4], f64) {
    match sensitivity {
        "low" => ([4, 8, 4, 7], 0.85),
        "high" => ([2, 4, 2, 3], 0.5),
        _ => ([3, 6, 3, 5], 0.7),
    }
}

fn ids(page: &Value) -> Vec<String> {
    let listed = page["models"].as_array().into_iter().flatten();
    listed
        .filter_map(|m| m.as_str().map(str::to_owned))
        .collect()
}

pub(super) fn models(page: &Value, listing: &Listing) -> Value {
    let ticked = ids(page);
    let mut out = vec![text(if ticked.is_empty() {
        "The model pickers show every model. Switch some on below to show only those."
    } else {
        "The model pickers show these. A model whose provider a profile lacks brings that provider into new sessions when its key is saved."
    })];
    if !ticked.is_empty() {
        let fields: Vec<Value> = ticked
            .iter()
            .map(|id| json!({ "name": id, "id": format!("ticked-{id}"), "kind": "toggle", "value": "true" }))
            .collect();
        out.push(
            json!({ "type": "form", "id": "ticked", "submit": "pick", "submit_label": "Save",
                         "submit_on": "change", "fields": fields }),
        );
        let default = page["context_limit_default"].as_u64().unwrap_or(512_000);
        let limits: Vec<Value> = ticked
            .iter()
            .map(|id| {
                json!({ "name": id, "id": format!("limit-{id}"), "kind": "number", "min": 1000, "step": 10_000,
                        "value": page["context_limits"][id.as_str()].as_u64().map(|n| n.to_string()).unwrap_or_default(),
                        "placeholder": format!("{default} (default)") })
            })
            .collect();
        out.push(json!({ "type": "details", "id": "limits", "summary": "When each compacts its context (tokens)",
            "children": [ { "type": "form", "id": "context-limits", "submit": "context_limits",
                            "submit_label": "Save limits", "fields": limits } ] }));
    }
    out.push(add_models(page, &ticked, listing));
    json!({ "type": "panel", "children": out })
}

/// The providers whose models can be listed: (id, title).
fn providers(page: &Value) -> Vec<(String, String)> {
    let mut out = vec![("claude-plan".into(), "Claude Code on your plan".into())];
    let name = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    for p in page["providers"].as_array().into_iter().flatten() {
        // A server of your own may need no key.
        let local = match p["id"].as_str() {
            Some("local") => page["general"]["local"]["base_url"].is_string(),
            Some("local-anthropic") => page["general"]["local_anthropic"]["base_url"].is_string(),
            _ => false,
        };
        if p["stored"] == true || local {
            out.push((name(&p["id"]), name(&p["title"])));
        }
    }
    for c in page["custom_providers"].as_array().into_iter().flatten() {
        out.push((format!("custom:{}", name(&c["slot"])), name(&c["name"])));
    }
    out
}

fn add_models(page: &Value, ticked: &[String], listing: &Listing) -> Value {
    let mut options = vec![json!({ "value": "", "label": "Pick one" })];
    options.extend(
        providers(page)
            .into_iter()
            .map(|(value, label)| json!({ "value": value, "label": label })),
    );
    let mut out = vec![
        json!({ "type": "form", "id": "provider", "submit": "provider", "submit_label": "List",
                "submit_on": "change", "fields": [
            { "name": "provider", "label": "List the models of", "kind": "select",
              "value": listing.provider, "options": options,
              "help": "Providers with a saved key (Providers & keys)." } ] }),
    ];
    match &listing.answer {
        _ if listing.provider.is_empty() => {}
        None => out.push(text("Listing models…")),
        Some(a) if a["ok"] != true => out.push(json!({ "type": "text", "tone": "error",
            "text": a["error"].as_str().unwrap_or("The models could not be listed.") })),
        Some(_) => {
            let found = matching(listing);
            let fields: Vec<Value> = found
                .iter()
                .take(SHOWN)
                .map(|m| {
                    let id = m["id"].as_str().unwrap_or_default();
                    json!({ "name": id, "id": format!("pick-{id}"), "kind": "toggle",
                            "value": on(&json!(ticked.iter().any(|t| t == id))), "help": facts(m) })
                })
                .collect();
            out.push(json!({ "type": "form", "id": "filter", "submit": "filter", "submit_label": "Filter", "fields": [
                { "name": "filter", "label": "Only those with", "value": listing.filter } ] }));
            out.push(text(match found.len() {
                0 => "No model matches.".to_owned(),
                n if n > SHOWN => {
                    format!("{n} models; the first {SHOWN} are shown. Filter to find the others.")
                }
                n => format!("{n} models"),
            }));
            if !fields.is_empty() {
                out.push(
                    json!({ "type": "form", "id": "listed", "submit": "pick", "submit_label": "Save",
                                 "submit_on": "change", "fields": fields }),
                );
                for (label, on) in [("Tick these", true), ("Untick these", false)] {
                    out.push(json!({ "type": "button", "label": label, "command": "pick_shown", "args": { "on": on } }));
                }
            }
        }
    }
    json!({ "type": "panel", "title": "Add models", "children": out })
}

/// The listed models the filter leaves.
fn matching(listing: &Listing) -> Vec<&Value> {
    let needle = listing.filter.trim().to_lowercase();
    let listed = listing.answer.as_ref().and_then(|a| a["models"].as_array());
    listed
        .into_iter()
        .flatten()
        .filter(|m| {
            m["id"]
                .as_str()
                .is_some_and(|id| id.to_lowercase().contains(&needle))
        })
        .collect()
}

/// A model's context and prices.
fn facts(m: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(c) = m["context_window"].as_u64() {
        parts.push(format!("{}k context", c / 1000));
    }
    if let (Some(i), Some(o)) = (m["input"].as_f64(), m["output"].as_f64()) {
        parts.push(format!("${i} in / ${o} out per M tokens"));
    }
    parts.join(" · ")
}

/// Ticks and unticks what a form of `{model: on}` changed.
pub(super) fn pick(args: &Map<String, Value>, page: &Value) -> Vec<Change> {
    let ticked = ids(page);
    let differ = |want: bool| -> Vec<String> {
        args.iter()
            .filter(|(id, v)| **v == want && ticked.contains(id) != want)
            .map(|(id, _)| id.clone())
            .collect()
    };
    [true, false]
        .into_iter()
        .map(|on| Change::Pick {
            ids: differ(on),
            on,
        })
        .filter(|c| !matches!(c, Change::Pick { ids, .. } if ids.is_empty()))
        .collect()
}

/// The buttons over every model shown.
pub(super) fn pick_shown(on: bool, page: &Value, listing: &Listing) -> Vec<Change> {
    let all: Map<String, Value> = matching(listing)
        .into_iter()
        .take(SHOWN)
        .filter_map(|m| Some((m["id"].as_str()?.to_owned(), json!(on))))
        .collect();
    pick(&all, page)
}

pub(super) fn set_limits(args: &Map<String, Value>, page: &Value) -> Result<Vec<Change>, String> {
    let mut typed = Map::new();
    for (id, v) in args {
        typed.insert(id.clone(), json!(whole(id, v)?));
    }
    let new = changed(&typed, &page["context_limits"]);
    Ok(if new.is_empty() {
        Vec::new()
    } else {
        vec![Change::General(json!({ "context_limits": new }))]
    })
}

/// What codemax's pickers offer: the ticked models (Claude's on the plan
/// when none are), and the current choices.
fn choices(page: &Value) -> Vec<String> {
    let mut out = ids(page);
    if out.is_empty() {
        out = [
            "claude-plan/claude-opus-5-5",
            "claude-plan/claude-sonnet-5-5",
            "claude-plan/claude-haiku-5-5",
        ]
        .map(str::to_owned)
        .to_vec();
    }
    for role in ["plan", "implement", "review_model"] {
        let now = page["codemax"][role].as_str().unwrap_or_default();
        if !now.is_empty() && !out.iter().any(|o| o == now) {
            out.push(now.to_owned());
        }
    }
    out
}

pub(super) fn codemax(page: &Value, stats: &Value) -> Value {
    let cm = &page["codemax"];
    let friction = &cm["friction"];
    let sensitivity = friction["sensitivity"].as_str().unwrap_or("medium");
    let models = choices(page);
    let mut or_plan = vec![json!({ "value": "", "label": "Same as plan" })];
    or_plan.extend(models.iter().map(|m| json!(m)));
    let mut fields = vec![
        json!({ "name": "on_by_default", "label": "On for new sessions", "kind": "toggle", "value": on(&cm["on_by_default"]) }),
        json!({ "name": "plan", "label": "Plan model", "kind": "select", "value": cm["plan"], "options": models,
                "help": "Plans, and takes over a stuck turn." }),
        json!({ "name": "implement", "label": "Implement model", "kind": "select", "value": cm["implement"], "options": models,
                "help": "Does the work." }),
        json!({ "name": "review_model", "label": "Review model", "kind": "select", "value": cm["review_model"], "options": or_plan,
                "help": "Checks implemented turns." }),
    ];
    for (key, label, help) in STAGES {
        fields.push(
            json!({ "name": key, "label": label, "kind": "toggle", "help": help,
                            "value": on(&json!(cm[key] != false)) }),
        );
    }
    fields.push(json!({ "name": "sensitivity", "label": "When to hand back", "kind": "select", "value": sensitivity,
        "options": [ { "value": "low", "label": "Patient" }, { "value": "medium", "label": "Medium" }, { "value": "high", "label": "Eager" } ] }));

    let (counts, budget) = preset(sensitivity);
    let mut rules = Vec::new();
    for ((key, label), n) in FRICTION_COUNTS.iter().zip(COUNT_LABELS).zip(counts) {
        rules.push(
            json!({ "name": key, "label": label, "kind": "number", "min": 0, "placeholder": n.to_string(),
                           "value": friction[*key].as_u64().map(|n| n.to_string()).unwrap_or_default() }),
        );
    }
    let percent = |share: f64| format!("{:.0}", share * 100.0);
    rules.push(json!({ "name": "budget", "label": "Share of the turn's steps, in percent", "kind": "number", "min": 0, "max": 100, "step": 5,
                       "placeholder": percent(budget), "value": friction["budget"].as_f64().map(percent).unwrap_or_default() }));
    for (key, label) in FRICTION_SWITCHES.iter().zip(SWITCH_LABELS) {
        rules.push(json!({ "name": key, "label": label, "kind": "toggle", "value": on(&json!(friction[*key] != false)) }));
    }

    let limit = |key: &str, label: &str| {
        json!({ "name": key, "label": label, "kind": "number", "min": 0, "max": 20,
                "value": cm[key].as_u64().unwrap_or(2).to_string() })
    };
    json!({ "type": "panel", "children": [
        text("Plan on a bigger model, implement on a cheaper one. When the implementer gets stuck the plan model takes over, and the review model checks the finished work. Open codemax sessions follow a change after their turn."),
        { "type": "form", "id": "codemax", "submit": "codemax", "submit_label": "Save", "submit_on": "change", "fields": fields },
        { "type": "form", "id": "codemax-limits", "submit": "codemax_limits", "submit_label": "Save limits", "fields": [
            limit("max_handbacks", "Handbacks per turn"), limit("review_rounds", "Review rounds per request") ] },
        { "type": "details", "id": "friction", "summary": "What counts as stuck", "children": [
            text("Empty follows \"When to hand back\"; 0 turns a signal off."),
            { "type": "form", "id": "friction-rules", "submit": "friction", "submit_label": "Save rules", "fields": rules } ] },
        handbacks(stats) ] })
}

/// Handbacks per implement model, from every session's ledger.
fn handbacks(stats: &Value) -> Value {
    let n = |v: &Value| v.as_u64().unwrap_or(0).to_string();
    let counts = |v: &Value| {
        let each = v.as_object().into_iter().flatten();
        each.map(|(k, c)| format!("{k} {}", n(c)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let rows: Vec<Value> = stats["models"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            json!([
                m["implement"].as_str().unwrap_or("?"),
                n(&m["turns"]),
                format!(
                    "{} ({:.0}%)",
                    n(&m["with_handback"]),
                    m["rate"].as_f64().unwrap_or(0.0) * 100.0
                ),
                n(&m["planner_finished"]),
                counts(&m["signals"]),
                counts(&m["reviews"])
            ])
        })
        .collect();
    let body = if rows.is_empty() {
        text("Nothing recorded yet. Each turn an implement model drives adds a line.")
    } else {
        json!({ "type": "table", "id": "handbacks", "rows": rows,
                "columns": ["Implement model", "Turns", "Handed back", "Planner finished", "Signals", "Reviews"] })
    };
    json!({ "type": "panel", "title": "Handbacks per implement model", "children": [
        body, text("pdh codemax stats --since <date> filters by day.") ] })
}

pub(super) fn set_codemax(args: &Map<String, Value>, page: &Value) -> Vec<Change> {
    let mut now = page["codemax"].clone();
    now["sensitivity"] = match &now["friction"]["sensitivity"] {
        Value::Null => json!("medium"),
        s => s.clone(),
    };
    let mut new = changed(args, &now);
    if let Some(s) = new.remove("sensitivity") {
        new.insert("friction".into(), json!({ "sensitivity": s }));
    }
    save(Value::Object(new))
}

/// Number fields as whole numbers; an empty one takes the default again.
pub(super) fn set_codemax_limits(args: &Map<String, Value>) -> Result<Vec<Change>, String> {
    let mut out = Map::new();
    for (key, v) in args {
        out.insert(key.clone(), json!(whole(key, v)?));
    }
    Ok(save(Value::Object(out)))
}

pub(super) fn set_friction(args: &Map<String, Value>, page: &Value) -> Result<Vec<Change>, String> {
    let mut out = Map::new();
    for (key, v) in args {
        let v = if FRICTION_SWITCHES.contains(&key.as_str()) {
            // On is the default: saved only when it differs.
            let was = page["codemax"]["friction"][key.as_str()] != false;
            if *v == was {
                continue;
            }
            v.clone()
        } else if key == "budget" {
            match whole("Share of the turn's steps", v)? {
                Some(p) if p > 100 => return Err(format!("{p} is more than all of the steps")),
                p => json!(p.map(|p| p as f64 / 100.0)),
            }
        } else {
            json!(whole(key, v)?)
        };
        out.insert(key.clone(), v);
    }
    Ok(save(json!({ "friction": out })))
}

fn save(codemax: Value) -> Vec<Change> {
    if codemax.as_object().is_none_or(Map::is_empty) {
        return Vec::new();
    }
    vec![Change::General(json!({ "codemax": codemax }))]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::super::sections::check;
    use super::*;

    fn args(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn page() -> Value {
        json!({ "models": ["a/1", "b/2"], "context_limits": { "a/1": 90000 },
            "providers": [ { "id": "anthropic", "title": "Anthropic API", "stored": false },
                           { "id": "commandcode", "title": "Command Code", "stored": true },
                           { "id": "local", "title": "Local model", "stored": false } ],
            "custom_providers": [ { "slot": "work", "name": "Work" } ],
            "general": { "local": { "base_url": "http://127.0.0.1:8080/v1" } },
            "codemax": { "on_by_default": false, "plan": "a/1", "implement": "c/3", "review_model": "",
                         "plan_first": true, "switch_on_approval": true, "handback": true, "review": false,
                         "max_handbacks": 2, "review_rounds": 2, "friction": { "sensitivity": "high", "repeat": 5 } } })
    }

    fn listed(filter: &str) -> Listing {
        Listing {
            provider: "commandcode".into(),
            filter: filter.into(),
            answer: Some(json!({ "ok": true, "models": [
                { "id": "b/2", "context_window": 200000, "input": 3.0, "output": 15.0 },
                { "id": "b/three" }, { "id": "b/four" } ] })),
        }
    }

    #[test]
    fn models_are_ticked_listed_and_filtered() {
        let s = check(&models(&page(), &Listing::default()));
        assert!(s.contains("a/1: [x]"), "{s}");
        assert!(!s.contains("Listing models"), "{s}");
        let names: Vec<String> = providers(&page()).into_iter().map(|(id, _)| id).collect();
        assert_eq!(
            names,
            ["claude-plan", "commandcode", "local", "custom:work"],
            "only those that can be listed"
        );
        let s = check(&models(&page(), &listed("T")));
        assert!(s.contains("b/three: [ ]") && !s.contains("b/four"), "{s}");
        assert!(check(&models(&page(), &listed(""))).contains("200k context · $3 in / $15 out"));

        assert_eq!(
            pick(
                &args(json!({ "a/1": true, "b/2": false, "b/four": true })),
                &page()
            ),
            [
                Change::Pick {
                    ids: vec!["b/four".into()],
                    on: true
                },
                Change::Pick {
                    ids: vec!["b/2".into()],
                    on: false
                }
            ]
        );
        assert_eq!(
            pick_shown(true, &page(), &listed("t")),
            [Change::Pick {
                ids: vec!["b/three".into()],
                on: true
            }]
        );
        assert!(
            set_limits(&args(json!({ "a/1": 90000, "b/2": "" })), &page())
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            set_limits(&args(json!({ "a/1": "", "b/2": "120,000" })), &page()).unwrap(),
            [Change::General(
                json!({ "context_limits": { "a/1": null, "b/2": 120000 } })
            )]
        );
        assert!(set_limits(&args(json!({ "a/1": 1.5 })), &page()).is_err());
    }

    #[test]
    fn codemax_draws_its_presets_and_saves_what_changed() {
        let stats = json!({ "models": [ { "implement": "c/3", "turns": 5, "with_handback": 2, "rate": 0.4,
            "planner_finished": 1, "signals": { "churn": 2 }, "reviews": {} } ] });
        let tree = codemax(&page(), &stats);
        let s = check(&tree);
        assert!(s.contains("Implement model: c/3"), "{s}");
        assert!(s.contains("Review the work: [ ]"), "{s}");
        assert!(s.contains("2 (40%)") && s.contains("churn 2"), "{s}");
        let rules = &tree["children"][3]["children"][1]["fields"];
        assert_eq!(rules[0]["value"], "5", "set by hand");
        assert_eq!(rules[1]["placeholder"], "4", "the eager preset's");
        assert_eq!(rules[4]["placeholder"], "50");

        let same = json!({ "on_by_default": false, "plan": "a/1", "review": false, "sensitivity": "high" });
        assert!(set_codemax(&args(same), &page()).is_empty());
        assert_eq!(
            set_codemax(
                &args(json!({ "plan": "b/2", "review": true, "sensitivity": "low" })),
                &page()
            ),
            [Change::General(
                json!({ "codemax": { "plan": "b/2", "review": true,
                                                  "friction": { "sensitivity": "low" } } })
            )]
        );
        assert_eq!(
            set_codemax_limits(&args(json!({ "max_handbacks": 4, "review_rounds": "" }))).unwrap(),
            [Change::General(
                json!({ "codemax": { "max_handbacks": 4, "review_rounds": null } })
            )]
        );
        assert_eq!(
            set_friction(
                &args(
                    json!({ "repeat": "", "churn_edits": 0, "budget": 65, "asked": true, "churn_revert": false })
                ),
                &page()
            )
            .unwrap(),
            [Change::General(json!({ "codemax": { "friction": {
                "repeat": null, "churn_edits": 0, "budget": 0.65, "churn_revert": false } } }))]
        );
        assert!(set_friction(&args(json!({ "budget": 120 })), &page()).is_err());
    }
}
