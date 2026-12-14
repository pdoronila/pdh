//! Settings → Plugins (and patches) and Agent CLIs.

use serde_json::{Map, Value, json};

use super::general::on;
use super::sections::{Change, text};

fn name(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn rows<'a>(page: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    page[key].as_array().into_iter().flatten()
}

pub(super) fn plugins(page: &Value) -> Value {
    let profile = page["general"]["default_profile"]
        .as_str()
        .unwrap_or("coding");
    let mut out = vec![text(format!(
        "What new sessions on the {profile} profile start with. /refresh applies a change to an open session."
    ))];
    for e in rows(page, "plugins").filter_map(|p| p["error"].as_str()) {
        out.push(json!({ "type": "text", "tone": "error", "text": format!("The profile can't be read: {e}") }));
    }
    let (needed, free): (Vec<&Value>, Vec<&Value>) = rows(page, "plugins")
        .filter(|p| p["error"].is_null())
        .partition(|p| p["required"] == true);
    if !free.is_empty() {
        let fields: Vec<Value> = free
            .iter()
            .map(|p| {
                let slot = name(&p["slot"]);
                json!({ "name": slot, "id": format!("plugin-{slot}"), "kind": "toggle",
                        "value": on(&p["enabled"]), "help": p["source"] })
            })
            .collect();
        out.push(json!({ "type": "panel", "title": "Plugins", "children": [
            { "type": "form", "id": "plugins", "submit": "plugins", "submit_label": "Save", "submit_on": "change", "fields": fields } ] }));
    }
    if !needed.is_empty() {
        let names: Vec<&str> = needed.iter().map(|p| name(&p["slot"])).collect();
        out.push(json!({ "type": "text", "tone": "quiet",
            "text": format!("Every session needs {}.", names.join(", ")) }));
    }
    let fields: Vec<Value> = rows(page, "patches")
        .map(|p| {
            let patch = name(&p["name"]);
            json!({ "name": patch, "id": format!("patch-{patch}"), "kind": "toggle",
                    "value": on(&p["on"]), "help": p["about"] })
        })
        .collect();
    if !fields.is_empty() {
        out.push(json!({ "type": "panel", "title": "Patches", "children": [
            { "type": "form", "id": "patches", "submit": "patches", "submit_label": "Save", "submit_on": "change", "fields": fields } ] }));
    }
    json!({ "type": "panel", "children": out })
}

/// What a form of `{name: on}` switches, given the page's rows.
fn switched<'a>(
    args: &'a Map<String, Value>,
    page: &'a Value,
    (list, key, state): (&'a str, &'a str, &'a str),
) -> impl Iterator<Item = (String, bool)> + 'a {
    rows(page, list).filter_map(move |r| {
        let n = name(&r[key]);
        let want = args.get(n)?.as_bool()?;
        (r[state].as_bool() != Some(want)).then(|| (n.to_owned(), want))
    })
}

pub(super) fn set_plugins(args: &Map<String, Value>, page: &Value) -> Vec<Change> {
    switched(args, page, ("plugins", "slot", "enabled"))
        .map(|(slot, enabled)| Change::Plugin { slot, enabled })
        .collect()
}

pub(super) fn set_patches(args: &Map<String, Value>, page: &Value) -> Vec<Change> {
    switched(args, page, ("patches", "name", "on"))
        .map(|(name, on)| Change::Patch { name, on })
        .collect()
}

/// The agent CLIs as last probed (`None`: not yet).
/// `custom` (Settings' custom Claude CLIs) goes last.
pub(super) fn clis(probed: Option<&[Value]>, custom: Value) -> Value {
    let Some(probed) = probed else {
        return json!({ "type": "panel", "children": [ text("Looking for the agent CLIs…"),
            { "type": "button", "label": "Check", "command": "check" }, custom ] });
    };
    let mut out = vec![text(
        "The command-line agents PDH drives. Log in runs the CLI's own sign-in in a terminal.",
    )];
    for c in probed {
        let installed = c["installed"] == true;
        let (tone, state) = match c["logged_in"].as_bool() {
            _ if !installed => ("warn", "not installed".to_owned()),
            Some(true) => (
                "ok",
                match c["login_detail"].as_str() {
                    Some(d) => format!("logged in ({d})"),
                    None => "logged in".into(),
                },
            ),
            Some(false) => ("warn", "not logged in".into()),
            None => ("quiet", "can't tell if it is logged in".into()),
        };
        let version = c["version"].as_str().filter(|_| installed);
        let mut children = vec![
            json!({ "type": "text", "tone": tone,
                    "text": version.map_or_else(|| state.clone(), |v| format!("{v} · {state}")) }),
            json!({ "type": "text", "tone": "quiet", "text": format!("Used by {}.", name(&c["used_by"])) }),
        ];
        if installed {
            children.push(json!({ "type": "button", "label": "Log in", "open": { "kind": "login", "id": c["name"] } }));
        } else {
            let install = name(&c["install"]);
            children.push(text(format!("Install: {install}")));
            children.push(json!({ "type": "button", "label": "Copy", "open": { "kind": "copy", "text": install } }));
        }
        children.push(json!({ "type": "button", "label": "Check again", "command": "check", "args": { "cli": c["name"] },
                              "tone": "quiet" }));
        out.push(json!({ "type": "panel", "title": c["title"], "children": children }));
    }
    out.push(custom);
    json!({ "type": "panel", "children": out })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::super::sections::check;
    use super::*;

    #[test]
    fn plugins_and_patches_switch_one_at_a_time() {
        let page = json!({ "general": { "default_profile": "coding" },
            "plugins": [ { "slot": "model", "source": "native router", "enabled": true, "required": true },
                         { "slot": "web", "source": "web-search", "enabled": true, "required": false },
                         { "slot": "cost", "source": "", "enabled": false, "required": false } ],
            "patches": [ { "name": "web", "about": "Search the web.", "on": false } ] });
        // A plugin and a patch of one name: their fields stay apart.
        let s = check(&plugins(&page));
        assert!(s.contains("Every session needs model."), "{s}");
        let a = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(
            set_plugins(
                &a(json!({ "web": false, "cost": false, "model": true })),
                &page
            ),
            [Change::Plugin {
                slot: "web".into(),
                enabled: false
            }]
        );
        assert_eq!(
            set_patches(&a(json!({ "web": true })), &page),
            [Change::Patch {
                name: "web".into(),
                on: true
            }]
        );
        let broken = json!({ "plugins": [ { "error": "no such file" } ] });
        assert!(check(&plugins(&broken)).contains("can't be read: no such file"));
    }

    #[test]
    fn clis_offer_to_log_in_or_install() {
        assert!(
            check(&clis(None, json!({ "type": "text", "text": "custom" }))).contains("Looking for")
        );
        let s = check(&clis(
            Some(&[
                json!({ "name": "claude", "title": "Claude Code", "installed": true, "version": "2.1", "logged_in": false,
                    "used_by": "claude-plan", "install": "" }),
                json!({ "name": "codex", "title": "Codex", "installed": false, "logged_in": null,
                    "used_by": "the codex agent", "install": "brew install codex" }),
            ]),
            json!({ "type": "text", "text": "custom" }),
        ));
        assert!(
            s.contains("2.1 · not logged in") && s.contains("[ Log in"),
            "{s}"
        );
        assert!(s.contains("Install: brew install codex"), "{s}");
    }
}
