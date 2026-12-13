//! Settings → Providers & keys. A key is typed into a `credential` field:
//! the client hands it to `settings.credential` itself and leaves it out of
//! the form's values, so it never comes through here (ADR 0045).

use std::collections::{BTreeMap, BTreeSet};

use pdh_client::pdh_protocol::SettingsCustomProvider;
use serde_json::{Map, Value, json};

use super::sections::{Change, text, whole};
use crate::server::settings_page::WEB_PRESETS;

/// Tests of a key by provider: `None` while one runs.
pub(super) type Tests = BTreeMap<String, Option<Value>>;

/// The providers that are a server of your own: (id, settings key, address
/// hint).
const LOCAL: [(&str, &str, &str); 2] = [
    ("local", "local", "http://127.0.0.1:8080/v1"),
    (
        "local-anthropic",
        "local_anthropic",
        "http://127.0.0.1:8080",
    ),
];

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn rows<'a>(page: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    page[key].as_array().into_iter().flatten()
}

/// Marks the keys in `found` as saved: those the keychain has though this
/// home has no record of saving them.
pub(super) fn with_found(page: &mut Value, found: &BTreeSet<String>) {
    for list in ["providers", "credentials", "custom_providers"] {
        for row in page[list].as_array_mut().into_iter().flatten() {
            if row["env"].as_str().is_some_and(|e| found.contains(e)) {
                row["stored"] = json!(true);
            }
        }
    }
}

/// The key names the page asks about and has no record of.
pub(super) fn unknown(page: &Value) -> Vec<String> {
    ["providers", "credentials", "custom_providers"]
        .iter()
        .flat_map(|list| rows(page, list))
        .filter(|r| r["stored"] != true)
        .map(|r| s(&r["env"]).to_owned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// A field whose value goes to the keychain as `env`.
fn key_field(env: &str, stored: bool, required: bool) -> Value {
    json!({ "name": "key", "id": format!("key-{env}"), "kind": "secret", "credential": env,
            "label": if stored { "New key" } else { "Key" }, "placeholder": "Paste a key",
            "help": if stored { "Replaces the saved one." } else { "" },
            "required": required })
}

fn remove_key(env: &str, title: &str) -> Value {
    json!({ "type": "button", "label": "Remove key", "tone": "danger", "command": "remove_key",
            "args": { "name": env }, "confirm": format!("Remove the key for {title}?") })
}

fn state(stored: bool) -> Value {
    json!({ "type": "text", "tone": if stored { "ok" } else { "quiet" },
            "text": if stored { "A key is saved." } else { "No key saved." } })
}

/// The Test button, and what the last test said.
fn test(id: &str, tests: &Tests, out: &mut Vec<Value>) {
    out.push(
        json!({ "type": "button", "label": "Test", "command": "test", "args": { "provider": id } }),
    );
    match tests.get(id) {
        None => {}
        Some(None) => out.push(text("Testing…")),
        Some(Some(r)) if r["ok"] == true => {
            let n = r["count"].as_u64().unwrap_or(0);
            let sample: Vec<&str> = r["sample"].as_array().into_iter().flatten().map(s).collect();
            let more = if n > sample.len() as u64 { ", …" } else { "" };
            out.push(json!({ "type": "text", "tone": "ok",
                             "text": format!("It works: {n} models ({}{more})", sample.join(", ")) }));
        }
        Some(Some(r)) => out.push(json!({ "type": "text", "tone": "error",
                                          "text": r["error"].as_str().unwrap_or("The test failed.") })),
    }
}

pub(super) fn keys(page: &Value, tests: &Tests) -> Value {
    let mut out = vec![text(
        "Keys go straight to the keychain and are never shown again. Test lists the models a key reaches; Models picks which ones show.",
    )];
    let keychain = page["keychain"] == true;
    if !keychain {
        out.push(json!({ "type": "text", "tone": "warn", "text": "This daemon has no keychain: keys can't be saved here." }));
    }
    for p in rows(page, "providers") {
        out.push(provider(page, p, tests));
    }
    out.push(custom(page, tests));
    let own: BTreeSet<&str> = rows(page, "providers").map(|p| s(&p["env"])).collect();
    let (web, other): (Vec<&Value>, Vec<&Value>) = rows(page, "credentials")
        .filter(|c| !own.contains(s(&c["env"])))
        .partition(|c| WEB_PRESETS.contains(&s(&c["provider"])));
    if !web.is_empty() && page["web"] != "compiled-out" {
        let about = if page["web"] == false {
            "Web search and fetch are switched off in General."
        } else {
            "For web search and fetch; any one will do."
        };
        out.push(others("Web search and fetch", about, &web));
    }
    if !other.is_empty() {
        out.push(others("Other keys", "", &other));
    }
    json!({ "type": "panel", "children": out })
}

fn provider(page: &Value, p: &Value, tests: &Tests) -> Value {
    let (id, env, title) = (s(&p["id"]), s(&p["env"]), s(&p["title"]));
    let stored = p["stored"] == true;
    let mut body = vec![state(stored)];
    match LOCAL.iter().find(|l| l.0 == id) {
        Some((_, key, address)) => {
            let now = &page["general"][*key];
            let window = now["context_window"].as_u64();
            let field = |name: &str, label: &str, value: String, hint: &str| json!({ "name": name, "id": format!("{key}-{name}"), "label": label, "value": value, "placeholder": hint });
            body.push(json!({ "type": "form", "id": format!("form-{key}"), "submit": key, "submit_label": "Save", "fields": [
                field("base_url", "Server address", s(&now["base_url"]).to_owned(), address),
                field("model", "Model id", s(&now["model"]).to_owned(), ""),
                json!({ "name": "context_window", "id": format!("{key}-context_window"), "label": "Context window in tokens",
                        "kind": "number", "min": 0, "step": 1000, "placeholder": "128000",
                        "value": window.map(|n| n.to_string()).unwrap_or_default() }),
                key_field(env, stored, false) ] }));
        }
        None => body.push(key_form(env, stored)),
    }
    test(id, tests, &mut body);
    if stored {
        body.push(remove_key(env, title));
    }
    json!({ "type": "panel", "title": title, "children": body })
}

/// A form with one key and nothing else.
fn key_form(env: &str, stored: bool) -> Value {
    json!({ "type": "form", "id": format!("form-{env}"), "submit": "keys_saved", "submit_label": "Save key",
            "fields": [ key_field(env, stored, true) ] })
}

/// Keys without a provider card, each folded away.
fn others(title: &str, about: &str, list: &[&Value]) -> Value {
    let mut out = Vec::new();
    if !about.is_empty() {
        out.push(text(about));
    }
    for c in list {
        let (env, name) = (s(&c["env"]), s(&c["provider"]));
        let stored = c["stored"] == true;
        let mut body = vec![text(s(&c["help"])), key_form(env, stored)];
        if stored {
            body.push(remove_key(env, name));
        }
        out.push(
            json!({ "type": "details", "id": format!("other-{env}"), "children": body,
            "summary": format!("{name} · {}", if stored { "key saved" } else { "no key" }) }),
        );
    }
    json!({ "type": "panel", "title": title, "children": out })
}

fn custom(page: &Value, tests: &Tests) -> Value {
    let fields = |slug: &str, p: &Value| {
        let window = p["context_window"].as_u64();
        let id = |name: &str| format!("custom-{slug}-{name}");
        vec![
            json!({ "name": "base_url", "id": id("base_url"), "label": "Base URL", "value": s(&p["base_url"]), "required": true,
                    "placeholder": "https://router.example.com, with or without /v1" }),
            json!({ "name": "context_window", "id": id("context_window"), "label": "Context window in tokens (optional)", "kind": "number", "min": 0, "step": 1000,
                    "value": window.map(|n| n.to_string()).unwrap_or_default() }),
            json!({ "name": "models", "id": id("models"), "label": "Models", "kind": "multiline", "value": lines(p),
                    "help": "One per line: the model id, then the name the pickers show." }),
        ]
    };
    let mut out = vec![text(
        "Any endpoint that speaks the Anthropic Messages API with a bearer key.",
    )];
    for p in rows(page, "custom_providers") {
        let (slug, env, name) = (s(&p["slot"]), s(&p["env"]), s(&p["name"]));
        let stored = p["stored"] == true;
        let mut body = vec![
            json!({ "type": "form", "id": format!("custom-{slug}"), "submit": format!("custom:{slug}"),
                    "submit_label": "Save", "fields": fields(slug, p) }),
            state(stored),
            key_form(env, stored),
        ];
        test(&format!("custom:{slug}"), tests, &mut body);
        if stored {
            body.push(remove_key(env, name));
        }
        body.push(json!({ "type": "button", "label": "Remove provider", "tone": "danger", "command": "remove_custom",
                          "args": { "slug": slug }, "confirm": format!("Remove {name} and its key?") }));
        out.push(json!({ "type": "details", "id": format!("provider-{slug}"), "children": body,
            "summary": format!("{name} · {} · {}", s(&p["base_url"]), if stored { "key saved" } else { "no key" }) }));
    }
    // ":" is in no slug, so these fields are nobody else's.
    let mut add = vec![
        json!({ "name": "name", "id": "custom-:-name", "label": "Name", "required": true, "placeholder": "Work router" }),
    ];
    add.extend(fields(":", &Value::Null));
    out.push(json!({ "type": "details", "id": "add-custom", "summary": "Add a custom provider", "children": [
        text("Its key is asked for once it is added."),
        { "type": "form", "id": "custom-add", "submit": "add_custom", "submit_label": "Add", "fields": add } ] }));
    json!({ "type": "panel", "title": "Custom providers", "children": out })
}

/// A custom provider's models as its form shows them.
fn lines(p: &Value) -> String {
    rows(p, "models")
        .map(|m| match (s(&m["id"]), s(&m["name"])) {
            (id, name) if name.is_empty() || name == id => id.to_owned(),
            (id, name) => format!("{id} {name}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn set_local(key: &str, args: &Map<String, Value>) -> Result<Vec<Change>, String> {
    let mut local = args.clone();
    let window = whole(
        "Context window",
        args.get("context_window").unwrap_or(&Value::Null),
    )?;
    local.insert("context_window".into(), json!(window));
    Ok(vec![Change::General(json!({ key: local }))])
}

/// Saves a custom provider: a new one, or (`slug`) one of the page's.
pub(super) fn set_custom(
    slug: Option<&str>,
    args: &Map<String, Value>,
    page: &Value,
) -> Result<Vec<Change>, String> {
    let typed = |key: &str| args.get(key).map(s).unwrap_or_default().trim().to_owned();
    let name = match slug {
        Some(slug) => saved_name(slug, page)?,
        None => {
            let name = typed("name");
            let new = crate::user_settings::slug(&name);
            if rows(page, "custom_providers").any(|p| s(&p["slot"]) == new) {
                return Err(format!("there is a custom provider {name} already"));
            }
            name
        }
    };
    let models = typed("models")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| {
            let (id, name) = l.split_once(char::is_whitespace).unwrap_or((l, ""));
            json!({ "id": id, "name": name.trim() })
        })
        .collect();
    Ok(vec![Change::Custom(SettingsCustomProvider {
        name,
        base_url: typed("base_url"),
        models,
        context_window: whole(
            "Context window",
            args.get("context_window").unwrap_or(&Value::Null),
        )?,
        api_key: None,
        remove: false,
    })])
}

pub(super) fn remove_custom(slug: &str, page: &Value) -> Result<Vec<Change>, String> {
    Ok(vec![Change::Custom(SettingsCustomProvider {
        name: saved_name(slug, page)?,
        base_url: String::new(),
        models: Vec::new(),
        context_window: None,
        api_key: None,
        remove: true,
    })])
}

fn saved_name(slug: &str, page: &Value) -> Result<String, String> {
    rows(page, "custom_providers")
        .find(|p| s(&p["slot"]) == slug)
        .map(|p| s(&p["name"]).to_owned())
        .ok_or_else(|| format!("no custom provider {slug}"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::super::sections::check;
    use super::*;

    fn page() -> Value {
        json!({ "keychain": true, "web": true,
            "providers": [
                { "id": "local", "title": "Local model", "env": "LOCAL_API_KEY", "stored": false },
                { "id": "anthropic", "title": "Anthropic API", "env": "ANTHROPIC_API_KEY", "stored": true } ],
            "credentials": [
                { "provider": "anthropic", "env": "ANTHROPIC_API_KEY", "stored": true, "help": "" },
                { "provider": "exa", "env": "EXA_API_KEY", "stored": false, "help": "exa.ai" },
                { "provider": "github", "env": "GITHUB_TOKEN", "stored": false, "help": "a token" } ],
            "custom_providers": [ { "name": "Work router", "slot": "work-router", "env": "ANTHROPIC_CUSTOM_WORK_ROUTER_API_KEY",
                "base_url": "https://r.example.com", "stored": false,
                "models": [ { "id": "m1", "name": "Model one" }, { "id": "m2", "name": "m2" } ] } ],
            "general": { "local": { "base_url": "http://box:1/v1", "context_window": 9000 } } })
    }

    fn args(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn every_key_has_one_field_and_shows_whether_it_is_saved() {
        let mut tests = Tests::new();
        tests.insert(
            "anthropic".into(),
            Some(json!({ "ok": true, "count": 3, "sample": ["a", "b"] })),
        );
        tests.insert(
            "custom:work-router".into(),
            Some(json!({ "ok": false, "error": "HTTP 401" })),
        );
        let tree = keys(&page(), &tests);
        let drawn = check(&tree);
        assert!(drawn.contains("Server address: http://box:1/v1"), "{drawn}");
        assert!(drawn.contains("It works: 3 models (a, b, …)"), "{drawn}");
        assert!(drawn.contains("github · no key"), "{drawn}");
        let all = tree.to_string();
        for env in [
            "LOCAL_API_KEY",
            "ANTHROPIC_API_KEY",
            "EXA_API_KEY",
            "GITHUB_TOKEN",
            "ANTHROPIC_CUSTOM_WORK_ROUTER_API_KEY",
        ] {
            assert_eq!(
                all.matches(&format!("\"credential\":\"{env}\"")).count(),
                1,
                "{env}"
            );
        }
        assert!(
            all.contains("HTTP 401") && all.contains("m1 Model one\\nm2"),
            "{all}"
        );
        assert_eq!(unknown(&page()).len(), 4);
        let mut found = page();
        with_found(&mut found, &BTreeSet::from(["GITHUB_TOKEN".to_owned()]));
        assert!(check(&keys(&found, &tests)).contains("github · key saved"));
    }

    #[test]
    fn custom_providers_are_added_edited_and_removed() {
        let form = args(
            json!({ "name": "Other", "base_url": " https://o ", "context_window": "200,000", "models": "a/b Name here\n\nc" }),
        );
        let Change::Custom(new) = set_custom(None, &form, &page()).unwrap().remove(0) else {
            panic!("a provider")
        };
        assert_eq!(
            (new.name.as_str(), new.base_url.as_str(), new.context_window),
            ("Other", "https://o", Some(200_000))
        );
        assert_eq!(
            new.models,
            [
                json!({ "id": "a/b", "name": "Name here" }),
                json!({ "id": "c", "name": "" })
            ]
        );
        let Change::Custom(old) = set_custom(Some("work-router"), &form, &page())
            .unwrap()
            .remove(0)
        else {
            panic!("a provider")
        };
        assert_eq!(old.name, "Work router", "a saved one keeps its name");
        assert!(set_custom(None, &args(json!({ "name": "work Router" })), &page()).is_err());
        assert!(set_custom(Some("gone"), &form, &page()).is_err());
        assert!(
            matches!(&remove_custom("work-router", &page()).unwrap()[0], Change::Custom(c) if c.remove)
        );
    }
}
