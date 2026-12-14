//! Settings → Agent CLIs → Custom Claude CLIs: Claude Code run with a
//! gateway's variables, like a shell function that sets them and calls
//! `claude` (ADR 0024 addendum). Saved as the whole `claude_clis` list
//! through `settings.general`.

use serde_json::{Map, Value, json};

use super::keys::Tests;
use super::sections::{Change, text, whole};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn rows(page: &Value) -> impl Iterator<Item = &Value> {
    page["claude_clis"].as_array().into_iter().flatten()
}

/// `env` as its form shows it: `NAME=value` a line.
fn env_lines(c: &Value) -> String {
    c["env"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| format!("{k}={}", s(v)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn fields(slug: &str, c: &Value) -> Vec<Value> {
    let id = |name: &str| format!("claude-cli-{slug}-{name}");
    let field = |name: &str, label: &str, hint: &str| json!({ "name": name, "id": id(name), "label": label, "value": s(&c[name]), "placeholder": hint });
    let window = c["context_window"].as_u64();
    vec![
        field(
            "base_url",
            "Base URL (ANTHROPIC_BASE_URL)",
            "https://gateway.example.com/…",
        ),
        field("opus", "Opus model id", "us.anthropic.claude-opus-5-5[1m]"),
        field(
            "sonnet",
            "Sonnet model id",
            "us.anthropic.claude-sonnet-5-5[1m]",
        ),
        field(
            "haiku",
            "Haiku model id",
            "us.anthropic.claude-haiku-5-5[1m]",
        ),
        json!({ "name": "api_key_helper", "id": id("api_key_helper"), "label": "Key helper (apiKeyHelper)",
                "value": s(&c["api_key_helper"]), "placeholder": "~/bin/work-key.sh",
                "help": "A command that prints the key, as apiKeyHelper in Claude Code's settings.json. Empty: the one in ~/.claude/settings.json." }),
        json!({ "name": "context_window", "id": id("context_window"), "label": "Context window in tokens (optional)",
                "kind": "number", "min": 0, "step": 1000, "value": window.map(|n| n.to_string()).unwrap_or_default() }),
        json!({ "name": "env", "id": id("env"), "label": "More variables (optional)", "kind": "multiline",
                "value": env_lines(c), "help": "One NAME=value a line, set after the others." }),
    ]
}

/// The Test button, and what the last test said.
fn test(slug: &str, tests: &Tests, out: &mut Vec<Value>) {
    let id = format!("claude-cli:{slug}");
    out.push(
        json!({ "type": "button", "label": "Test", "command": "test", "args": { "provider": id } }),
    );
    match tests.get(&id) {
        None => {}
        Some(None) => out.push(text("Testing… (one short claude -p turn)")),
        Some(Some(r)) if r["ok"] == true => out.push(json!({ "type": "text", "tone": "ok",
            "text": format!("It works: {} answered {:?}, with {}.", s(&r["model"]), s(&r["said"]), s(&r["helper"])) })),
        Some(Some(r)) => out.push(json!({ "type": "text", "tone": "error",
            "text": r["error"].as_str().unwrap_or("The test failed.") })),
    }
}

/// The card: one folded entry per CLI, and one to add.
pub(super) fn card(page: &Value, tests: &Tests) -> Value {
    let mut out = vec![text(
        "Claude Code with a gateway's variables, like a shell function that sets ANTHROPIC_BASE_URL and the model ids, then runs claude. Each gives <name>-opus, <name>-sonnet and <name>-haiku to the model pickers.",
    )];
    for c in rows(page) {
        let (slug, name) = (s(&c["slug"]), s(&c["name"]));
        let mut body = vec![json!({ "type": "form", "id": format!("claude-cli-{slug}"),
            "submit": format!("claude_cli:{slug}"), "submit_label": "Save", "fields": fields(slug, c) })];
        test(slug, tests, &mut body);
        body.push(json!({ "type": "button", "label": "Remove", "tone": "danger", "command": "remove_claude_cli",
                          "args": { "slug": slug }, "confirm": format!("Remove the Claude CLI {name}?") }));
        let at = match s(&c["base_url"]) {
            "" => "Claude Code's own endpoint",
            url => url,
        };
        out.push(
            json!({ "type": "details", "id": format!("claude-cli-{slug}-card"), "children": body,
                         "summary": format!("{name} · {at}") }),
        );
    }
    // ":" is in no slug, so these fields are nobody else's.
    let mut add = vec![
        json!({ "name": "name", "id": "claude-cli-:-name", "label": "Name", "required": true,
                               "placeholder": "promise", "help": "Prefixes its models: promise-opus, …" }),
    ];
    add.extend(fields(":", &Value::Null));
    out.push(json!({ "type": "details", "id": "add-claude-cli", "summary": "Add a Claude CLI", "children": [
        { "type": "form", "id": "claude-cli-add", "submit": "add_claude_cli", "submit_label": "Add", "fields": add } ] }));
    json!({ "type": "panel", "title": "Custom Claude CLIs", "children": out })
}

/// The saved list, as settings.toml holds it.
fn saved(page: &Value) -> Vec<Value> {
    rows(page)
        .map(|c| {
            let mut c = c.clone();
            if let Some(o) = c.as_object_mut() {
                o.remove("slug");
                o.remove("slot");
            }
            c
        })
        .collect()
}

/// Saves a Claude CLI: a new one, or (`slug`) one of the page's.
pub(super) fn set(
    slug: Option<&str>,
    args: &Map<String, Value>,
    page: &Value,
) -> Result<Vec<Change>, String> {
    let typed = |key: &str| args.get(key).map(s).unwrap_or_default().trim().to_owned();
    let mut list = saved(page);
    let at = match slug {
        Some(slug) => Some(
            rows(page)
                .position(|c| s(&c["slug"]) == slug)
                .ok_or_else(|| format!("no Claude CLI {slug}"))?,
        ),
        None => {
            let new = crate::user_settings::slug(&typed("name"));
            if rows(page).any(|c| s(&c["slug"]) == new) {
                return Err(format!("there is a Claude CLI {} already", typed("name")));
            }
            None
        }
    };
    let mut env = Map::new();
    for line in typed("env")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| format!("{line:?} is not NAME=value"))?;
        env.insert(k.trim().to_owned(), json!(v.trim()));
    }
    let name = match at {
        Some(i) => s(&list[i]["name"]).to_owned(),
        None => typed("name"),
    };
    let entry = json!({
        "name": name, "base_url": typed("base_url"), "opus": typed("opus"), "sonnet": typed("sonnet"),
        "haiku": typed("haiku"), "api_key_helper": typed("api_key_helper"),
        "context_window": whole("Context window", args.get("context_window").unwrap_or(&Value::Null))?,
        "env": env,
    });
    match at {
        Some(i) => list[i] = entry,
        None => list.push(entry),
    }
    Ok(vec![Change::General(json!({ "claude_clis": list }))])
}

pub(super) fn remove(slug: &str, page: &Value) -> Result<Vec<Change>, String> {
    let before = saved(page);
    let list: Vec<Value> = rows(page)
        .zip(before)
        .filter(|(c, _)| s(&c["slug"]) != slug)
        .map(|(_, saved)| saved)
        .collect();
    if list.len() == rows(page).count() {
        return Err(format!("no Claude CLI {slug}"));
    }
    Ok(vec![Change::General(json!({ "claude_clis": list }))])
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::super::sections::check;
    use super::*;

    fn page() -> Value {
        json!({ "claude_clis": [ { "name": "promise", "slug": "promise", "slot": "claude-promise",
            "base_url": "https://gw.example/sub", "opus": "gov.opus[1m]", "sonnet": "gov.sonnet[1m]",
            "env": { "DISABLE_TELEMETRY": "1" } } ] })
    }

    fn args(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn list(changes: Vec<Change>) -> Value {
        match changes.into_iter().next() {
            Some(Change::General(v)) => v["claude_clis"].clone(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_card_shows_each_cli_and_its_test() {
        let mut tests = Tests::new();
        tests.insert(
            "claude-cli:promise".into(),
            Some(json!({ "ok": true, "said": "OK", "model": "opus",
                         "helper": "the apiKeyHelper of ~/.claude/settings.json" })),
        );
        let drawn = check(&card(&page(), &tests));
        assert!(
            drawn.contains("promise · https://gw.example/sub"),
            "{drawn}"
        );
        assert!(drawn.contains("Add a Claude CLI"), "{drawn}");
        // Folded: the test's answer and the form are inside.
        let all = card(&page(), &tests).to_string();
        assert!(all.contains(r#"It works: opus answered \"OK\""#), "{all}");
        assert!(all.contains("DISABLE_TELEMETRY=1"), "{all}");
    }

    #[test]
    fn clis_are_added_edited_and_removed_as_the_whole_list() {
        let form = args(
            json!({ "name": "Work", "opus": " o ", "api_key_helper": "~/k.sh",
                                "context_window": "1,000,000", "env": "A=1\n\nB = two" }),
        );
        let new = list(set(None, &form, &page()).unwrap());
        assert_eq!(new.as_array().unwrap().len(), 2);
        assert_eq!(new[0]["name"], "promise");
        assert_eq!(new[0].get("slug"), None, "page-only fields stay out");
        assert_eq!(
            (&new[1]["opus"], &new[1]["context_window"], &new[1]["env"]),
            (
                &json!("o"),
                &json!(1_000_000),
                &json!({ "A": "1", "B": "two" })
            )
        );
        let edited = list(set(Some("promise"), &form, &page()).unwrap());
        assert_eq!(edited[0]["name"], "promise", "a saved one keeps its name");
        assert_eq!(edited[0]["api_key_helper"], "~/k.sh");
        assert!(set(None, &args(json!({ "name": "Promise" })), &page()).is_err());
        assert!(set(None, &args(json!({ "name": "x", "env": "nope" })), &page()).is_err());
        assert_eq!(list(remove("promise", &page()).unwrap()), json!([]));
        assert!(remove("gone", &page()).is_err());
        // What the form sends parses as settings.toml's entry.
        let parsed: Vec<crate::user_settings::ClaudeCli> = serde_json::from_value(new).unwrap();
        assert_eq!(parsed[1].env.get("B").map(String::as_str), Some("two"));
    }
}
