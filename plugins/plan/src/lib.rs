//! Plan mode (world `service-plugin`, docs/adr/0018).
//!
//! While the session is in plan mode (the daemon sets `config.mode`), the
//! policy only allows reading, this plugin's prompt section tells the model
//! to explore and then call `plan.submit {title, markdown}`, and nothing
//! changes until a person approves.
//!
//! Each plan is a Markdown file, `/data/<session>/plan-<n>.md` (by default
//! under `$PDH_HOME/data/pdh.plan`), so it can be edited in any editor. A
//! "Plan" view in the `main` region (a tab beside the chat) shows the latest
//! one, read fresh on every render, with buttons:
//! - **Approve & run** / **Approve & run (auto)**: `[{action: mode ask|auto},
//!   {submit: the plan as it is now}]`, and `plan.approved` is logged. The
//!   GUI carries the pair out as one `session.mode_submit` (ADR 0019), so
//!   the plan is never sent while the mode change failed;
//! - **Edit**: `{action: {kind: "open", path}}` opens the file;
//! - **Send back**: `{insert: "Revise the plan: "}`.
//!
//! The plugin provides `ui@1` itself (it emits `ui.view.updated`, the way a
//! `ui-plugin`'s host adapter does), so one plugin owns the tool, the
//! prompt and the view.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "service-plugin",
});

use std::path::{Path, PathBuf};

use exports::pdh::core::service::Guest;
use pdh::core::host;
use serde_json::{Value, json};

const DATA: &str = "/data";
const ID: &str = "pdh.plan";
const VIEW: &str = "plan";

pub const SECTION: &str = "You are in PLAN MODE. You may read, search and look things up, but you \
cannot change files or run commands until the user approves a plan. Explore what you need, then \
call plan.submit with a title and a Markdown plan:\n\
- **Context**: what is being changed and why;\n\
- **Steps**: in order, naming the files you will touch and the functions or patterns you will \
reuse;\n\
- **Verification**: how you will check it works (tests, commands).\n\
Keep it concise enough to scan, specific enough to follow. After plan.submit, stop and wait: the \
user approves it (and you will be told to implement it), edits it, or sends it back. If they \
send it back, revise and call plan.submit again with the whole new plan.";

fn config() -> Value {
    serde_json::from_str(&host::config()).unwrap_or_default()
}

fn in_plan_mode() -> bool {
    config()["mode"] == "plan"
}

fn session() -> String {
    let info: Value = serde_json::from_str(&host::session_info()).unwrap_or_default();
    let s = info["session"].as_str().unwrap_or_default();
    if s.is_empty() || !s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        "no-session".into()
    } else {
        s.to_owned()
    }
}

/// The session's plan folder inside `/data` (`root` in tests).
fn folder(root: &Path, session: &str) -> PathBuf {
    root.join(session)
}

/// Plans in `dir`, oldest first: `(n, path)`.
pub fn plans(dir: &Path) -> Vec<(u64, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(u64, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter_map(|p| {
            let n = p
                .file_name()?
                .to_str()?
                .strip_prefix("plan-")?
                .strip_suffix(".md")?
                .parse()
                .ok()?;
            Some((n, p))
        })
        .collect();
    out.sort();
    out
}

/// Writes plan `n + 1` and returns `(n, path)`.
pub fn write_plan(dir: &Path, title: &str, markdown: &str) -> Result<(u64, PathBuf), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let n = plans(dir).last().map_or(1, |(n, _)| n + 1);
    let path = dir.join(format!("plan-{n}.md"));
    let body = markdown.trim();
    let text = if body.starts_with("# ") || title.trim().is_empty() {
        format!("{body}\n")
    } else {
        format!("# {}\n\n{body}\n", title.trim())
    };
    std::fs::write(&path, text).map_err(|e| e.to_string())?;
    Ok((n, path))
}

/// The host path of a file under `/data`, when the daemon said where it is.
fn host_path(path: &Path) -> Option<String> {
    let base = config()["data_path"].as_str()?.to_owned();
    let rel = path.strip_prefix(DATA).ok()?;
    Some(Path::new(&base).join(rel).display().to_string())
}

/// The view tree: the latest plan, its buttons, and earlier versions.
pub fn tree(dir: &Path, mode: &str) -> Value {
    let all = plans(dir);
    let Some((n, latest)) = all.last() else {
        let text = if mode == "plan" {
            "**Plan mode is on.** The agent can read but not change anything. When it has a \
             plan it shows up here for you to approve, edit or send back."
        } else {
            "No plan yet. Switch to plan mode (`/plan <task>` or Shift-Tab) to have the agent \
             plan before it changes anything."
        };
        return json!({ "type": "panel", "title": "Plan", "children": [{ "type": "markdown", "text": text }] });
    };
    let text = std::fs::read_to_string(latest)
        .unwrap_or_else(|e| format!("(could not read the plan: {e})"));
    let mut badges = vec![json!({ "label": format!("Plan {n}"), "tone": "" })];
    if mode == "plan" {
        badges.push(json!({ "label": "waiting for your approval", "tone": "warn" }));
    }
    // The header and buttons stay put; the plan scrolls under them in a
    // card (ADR 0033).
    let mut children = vec![
        json!({ "type": "badges", "items": badges }),
        json!({ "type": "button", "label": "Approve & run", "command": "approve", "args": { "n": n, "mode": "ask" }, "tone": "primary" }),
        json!({ "type": "button", "label": "Approve & run (auto)", "command": "approve", "args": { "n": n, "mode": "auto" } }),
        json!({ "type": "button", "label": "Edit", "command": "edit", "args": { "n": n } }),
        json!({ "type": "button", "label": "Send back", "command": "revise", "args": { "n": n }, "tone": "quiet" }),
        json!({ "type": "scroll", "id": "plan", "follow": "none", "children": [
            { "type": "panel", "title": "", "children": [{ "type": "markdown", "text": text }] }
        ] }),
    ];
    if all.len() > 1 {
        let earlier: Vec<String> = all[..all.len() - 1]
            .iter()
            .rev()
            .map(|(k, _)| format!("plan {k}"))
            .collect();
        children
            .push(json!({ "type": "text", "text": format!("Earlier: {}", earlier.join(", ")) }));
    }
    json!({ "type": "panel", "title": "", "children": children })
}

/// The last tree emitted, so an unchanged view is not logged again.
static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

fn publish(dir: &Path) {
    let mode = config()["mode"].as_str().unwrap_or("ask").to_owned();
    let tree = tree(dir, &mode).to_string();
    let mut last = LAST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *last == tree {
        return;
    }
    host::emit(
        "ui.view.updated",
        &format!(
            r#"{{"plugin":"{ID}","view":"{VIEW}","tree":{tree},"region":"main","title":"Plan"}}"#
        ),
    );
    *last = tree;
}

/// What a button asks the client to do.
pub fn command(dir: &Path, name: &str, args: &Value) -> Result<Value, String> {
    let all = plans(dir);
    let n = args["n"].as_u64();
    let (n, path) = all
        .iter()
        .rev()
        .find(|(k, _)| n.is_none_or(|n| *k == n))
        .cloned()
        .ok_or("there is no plan yet")?;
    Ok(match name {
        "approve" => {
            let mode = match args["mode"].as_str() {
                Some("auto") => "auto",
                _ => "ask",
            };
            let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
            json!([
                { "action": { "kind": "mode", "mode": mode } },
                { "submit": format!("The plan is approved. Implement it now, step by step, and verify it as it says.\n\n{}", text.trim()) }
            ])
        }
        "edit" => match host_path(&path) {
            Some(p) => json!({ "action": { "kind": "open", "path": p } }),
            None => json!({ "note": format!("The plan is {}", path.display()) }),
        },
        "revise" => json!({ "insert": format!("Revise plan {n}: ") }),
        other => return Err(format!("unknown plan command {other}")),
    })
}

fn dispatch(method: &str, args: &Value) -> Result<Value, String> {
    let dir = folder(Path::new(DATA), &session());
    Ok(match method {
        "sections" => {
            // The view follows the mode; it is cheap, so keep it current.
            publish(&dir);
            if in_plan_mode() {
                json!([{ "plugin": ID, "id": "plan-mode", "order": 150, "priority": 95, "optional": false, "text": SECTION }])
            } else {
                json!([])
            }
        }
        "specs" => {
            if !in_plan_mode() {
                return Ok(json!([]));
            }
            json!([{
                "name": "plan.submit",
                "description": "Submit your plan for the user to review (plan mode). Stop after calling it.",
                "input_schema": { "type": "object", "properties": {
                    "title": { "type": "string" },
                    "markdown": { "type": "string", "description": "The whole plan in Markdown" }
                }, "required": ["title", "markdown"] }
            }])
        }
        "invoke" => {
            let input = &args["input"];
            let markdown = input["markdown"].as_str().unwrap_or_default();
            if markdown.trim().is_empty() {
                return Ok(
                    json!({ "result": { "status": "error", "message": "the plan is empty" } }),
                );
            }
            let title = input["title"].as_str().unwrap_or_default();
            let (n, path) = write_plan(&dir, title, markdown)?;
            host::emit(
                "plan.proposed",
                &json!({ "n": n, "title": title, "path": host_path(&path), "bytes": markdown.len() }).to_string(),
            );
            publish(&dir);
            json!({ "result": { "status": "ok", "output": format!(
                "Plan {n} saved for review. Stop here: the user will approve it, edit it, or send it back."
            ) } })
        }
        // ui@1
        "views" => json!([VIEW]),
        "render" => tree(&dir, config()["mode"].as_str().unwrap_or("ask")),
        "command" => {
            if args["plugin"] != ID {
                return Ok(Value::Null);
            }
            let name = args["name"].as_str().unwrap_or_default();
            let out = command(&dir, name, &args["args"])?;
            if name == "approve" {
                host::emit(
                    "plan.approved",
                    &json!({ "n": args["args"]["n"], "mode": args["args"]["mode"] }).to_string(),
                );
            }
            // ui@1 answers `{result}` (what the ui-plugin adapter does).
            json!({ "result": out })
        }
        "state" => Value::Null,
        // A subscribed event (a mode change, a session start): redraw.
        "event" => {
            publish(&dir);
            Value::Null
        }
        other => return Err(format!("unknown method {other}")),
    })
}

struct Plan;

impl Guest for Plan {
    async fn call(method: String, args: String) -> Result<String, String> {
        let args: Value = serde_json::from_str(&args).unwrap_or_default();
        dispatch(&method, &args).map(|v| v.to_string())
    }
}

export!(Plan);

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn plans_number_up_and_buttons_carry_the_file_as_it_is_now() {
        let root = std::env::temp_dir().join(format!("pdh-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = folder(&root, "s1");
        assert!(tree(&dir, "plan").to_string().contains("Plan mode is on"));
        assert!(command(&dir, "approve", &json!({})).is_err());
        let (n, path) = write_plan(&dir, "Add --version", "## Steps\n1. flag").unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# Add --version\n\n## Steps\n1. flag\n"
        );
        let (n2, path2) = write_plan(&dir, "ignored", "# Own title\nbody").unwrap();
        assert_eq!(n2, 2);
        assert!(
            std::fs::read_to_string(&path2)
                .unwrap()
                .starts_with("# Own title")
        );
        // An outside edit is what gets approved.
        std::fs::write(&path2, "# Own title\nedited body\n").unwrap();
        let approve = command(&dir, "approve", &json!({ "n": 2, "mode": "auto" })).unwrap();
        assert_eq!(approve[0]["action"]["mode"], "auto");
        assert!(
            approve[1]["submit"]
                .as_str()
                .unwrap()
                .contains("edited body")
        );
        assert_eq!(
            command(&dir, "approve", &json!({ "n": 1 })).unwrap()[0]["action"]["mode"],
            "ask"
        );
        assert_eq!(
            command(&dir, "revise", &json!({})).unwrap()["insert"],
            "Revise plan 2: "
        );
        let t = tree(&dir, "plan").to_string();
        assert!(
            t.contains("edited body")
                && t.contains("Earlier: plan 1")
                && t.contains("waiting for your approval")
        );
        // One row of buttons above a scroll region holding the plan.
        let shown = tree(&dir, "plan");
        let kinds: Vec<&str> = shown["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "badges", "button", "button", "button", "button", "scroll", "text"
            ]
        );
        assert_eq!(shown["children"][1]["tone"], "primary");
        assert_eq!(shown["children"][4]["tone"], "quiet");
        assert_eq!(shown["children"][5]["id"], "plan");
        assert!(!tree(&dir, "ask").to_string().contains("waiting"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
