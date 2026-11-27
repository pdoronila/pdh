//! The built-in composer commands (world `command-plugin`, docs/adr/0014):
//! session commands (`/new`, `/title`, `/fork`, `/retry`, `/undo`,
//! `/rewind`, `/agent`, `/model`, `/stop`, `/copy`, `/clear`, `/panels`),
//! settings (`/mode`, `/patch`, `/refresh`, docs/adr/0018; `/codemode`,
//! docs/adr/0030), plan mode
//! (`/plan`), `/memory`, prompt shortcuts (`/review`, `/diff`, `/init`),
//! every skill as `/<skill>`, `/help`, and `@file` completion over the
//! workspace.
//!
//! A result may be a list, carried out in order (`/plan <task>` is
//! "switch to plan mode, then send the task").
//!
//! Commands only describe what the client should do; they never act.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "command-plugin",
});

use exports::pdh::core::commands::Guest;
use pdh::core::host;
use serde_json::{Value, json};

struct Commands;

/// (name, aliases, args hint, summary, category).
const BUILT_IN: &[(&str, &[&str], &str, &str, &str)] = &[
    (
        "new",
        &["reset"],
        "[title]",
        "Start a new session in this workspace",
        "session",
    ),
    (
        "title",
        &["rename"],
        "<title>",
        "Rename this session",
        "session",
    ),
    (
        "fork",
        &["branch"],
        "[turn]",
        "Copy this session up to a turn (default: all) into a new one",
        "session",
    ),
    (
        "retry",
        &[],
        "",
        "Fork before your last message and send it again",
        "session",
    ),
    (
        "undo",
        &[],
        "",
        "Fork without your last message and its answer",
        "session",
    ),
    (
        "rewind",
        &[],
        "<turn>",
        "Fork before a turn and put its message back in the composer",
        "session",
    ),
    (
        "agent",
        &[],
        "[name]",
        "Switch the agent (no name: pick one)",
        "session",
    ),
    (
        "model",
        &[],
        "[provider/model]",
        "Switch the model (no name: pick one)",
        "session",
    ),
    ("stop", &["cancel"], "", "Stop the running turn", "session"),
    ("copy", &[], "", "Copy the last answer", "session"),
    (
        "clear",
        &[],
        "",
        "Start a fresh session (same as /new)",
        "session",
    ),
    ("panels", &[], "", "Show or hide the side panels", "view"),
    (
        "mode",
        &[],
        "[ask|auto|plan]",
        "Set the permission mode (no argument: the next one, like Shift-Tab)",
        "settings",
    ),
    (
        "patch",
        &[],
        "[name]",
        "Turn a profile patch on or off for this session (no name: pick one)",
        "settings",
    ),
    (
        "refresh",
        &[],
        "",
        "Re-read this session's profile and patches (picks up new plugins)",
        "settings",
    ),
    (
        "plan",
        &[],
        "[task]",
        "Plan mode: read-only until you approve a plan (with a task: plan it)",
        "settings",
    ),
    (
        "codemode",
        &[],
        "[on|off]",
        "Code mode: batch tool calls in one code.run script (no argument: switch it)",
        "settings",
    ),
    (
        "memory",
        &[],
        "",
        "Show what PDH remembers about you and this project",
        "settings",
    ),
    (
        "review",
        &[],
        "[focus]",
        "Review the uncommitted changes",
        "prompts",
    ),
    (
        "diff",
        &[],
        "",
        "Summarize the uncommitted changes",
        "prompts",
    ),
    (
        "init",
        &[],
        "[notes]",
        "Create or update AGENTS.md from the repository",
        "prompts",
    ),
    ("help", &["?"], "", "List the commands", "help"),
];

/// `/memory`: what the memory plugin holds, as a note.
async fn memory() -> Value {
    match host::call_service("memory@1".into(), "list".into(), "{}".into()).await {
        Ok(out) => {
            let v: Value = serde_json::from_str(&out).unwrap_or_default();
            json!({ "note": v["markdown"].as_str().unwrap_or("Nothing remembered yet.") })
        }
        Err(_) => json!({ "note": "No memory plugin in this session's profile." }),
    }
}

fn info(name: &str, aliases: &[&str], args: &str, summary: &str, category: &str) -> Value {
    json!({ "name": name, "aliases": aliases, "args": args, "summary": summary, "category": category })
}

async fn skills() -> Vec<(String, String)> {
    let Ok(out) = host::call_service("skill@1".into(), "list".into(), "{}".into()).await else {
        return Vec::new();
    };
    let list: Value = serde_json::from_str(&out).unwrap_or_default();
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            Some((
                s["name"].as_str()?.to_owned(),
                s["description"].as_str().unwrap_or_default().to_owned(),
            ))
        })
        .collect()
}

fn action(kind: &str, mut fields: Value) -> Value {
    if let Some(o) = fields.as_object_mut() {
        o.insert("kind".into(), kind.into());
    }
    json!({ "action": fields })
}

/// The user message of turn `n` in the client's context.
fn user_text(context: &Value, n: u64) -> Option<String> {
    context["turns"]
        .as_array()?
        .iter()
        .find(|t| t["number"].as_u64() == Some(n))?["user"]
        .as_str()
        .map(str::to_owned)
}

fn last_turn(context: &Value) -> u64 {
    context["turns"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["number"].as_u64())
        .max()
        .unwrap_or(0)
}

fn run_built_in(name: &str, args: &str, context: &Value) -> Result<Value, String> {
    let last = last_turn(context);
    let need_turns = || {
        if last == 0 {
            Err("there are no messages in this session yet".to_owned())
        } else {
            Ok(())
        }
    };
    Ok(match name {
        "new" | "clear" => action(
            "new",
            json!({ "title": (!args.is_empty()).then_some(args) }),
        ),
        "title" => {
            if args.is_empty() {
                return Err("usage: /title <title>".into());
            }
            action("rename", json!({ "title": args }))
        }
        "fork" => {
            let turn = if args.is_empty() {
                last
            } else {
                args.parse::<u64>()
                    .map_err(|_| "usage: /fork [turn number]".to_owned())?
            };
            action("fork", json!({ "turn": turn }))
        }
        "retry" => {
            need_turns()?;
            let text = user_text(context, last).unwrap_or_default();
            action("fork", json!({ "turn": last - 1, "submit": text }))
        }
        "undo" => {
            need_turns()?;
            action("fork", json!({ "turn": last - 1 }))
        }
        "rewind" => {
            need_turns()?;
            let n = if args.is_empty() {
                last
            } else {
                args.parse::<u64>()
                    .map_err(|_| "usage: /rewind <turn number>".to_owned())?
            };
            let text = user_text(context, n).ok_or_else(|| format!("there is no turn {n}"))?;
            action(
                "fork",
                json!({ "turn": n.saturating_sub(1), "insert": text }),
            )
        }
        "agent" => action(
            "agent",
            json!({ "name": (!args.is_empty()).then_some(args) }),
        ),
        "model" => {
            if args.is_empty() {
                action("model", json!({}))
            } else {
                let (provider, model) = match args.split_once('/') {
                    Some((p, m)) => (p, Some(m)),
                    None => (args, None),
                };
                action("model", json!({ "provider": provider, "model": model }))
            }
        }
        "stop" => action("cancel", json!({})),
        "copy" => {
            let text = context["last_answer"].as_str().unwrap_or_default();
            if text.is_empty() {
                return Err("there is no answer to copy yet".into());
            }
            action("copy", json!({ "text": text }))
        }
        "panels" => action("panel", json!({})),
        "mode" => match args {
            "" => action("mode", json!({})),
            "ask" | "auto" | "plan" => action("mode", json!({ "mode": args })),
            other => return Err(format!("unknown mode {other:?}: /mode ask|auto|plan")),
        },
        "patch" => match args {
            "" => action("patch", json!({})),
            name => action("patch", json!({ "name": name })),
        },
        "refresh" => action("refresh", json!({})),
        "codemode" => match args {
            "" => action("code_mode", json!({})),
            "on" => action("code_mode", json!({ "on": true })),
            "off" => action("code_mode", json!({ "on": false })),
            other => return Err(format!("unknown argument {other:?}: /codemode [on|off]")),
        },
        "plan" => {
            let mode = action("mode", json!({ "mode": "plan" }));
            if args.is_empty() {
                mode
            } else {
                json!([mode, { "submit": args }])
            }
        }
        "review" => {
            let focus = if args.is_empty() {
                String::new()
            } else {
                format!(" Focus on: {args}.")
            };
            json!({ "submit": format!(
                "Review the uncommitted changes in this repository (git status and git diff). Report bugs, risky changes and missing tests, most important first, with file and line.{focus} Don't change any files."
            ) })
        }
        "diff" => {
            json!({ "submit": "Run git status and git diff, and summarize what changed and why it matters, file by file. Don't change any files." })
        }
        "init" => {
            let notes = if args.is_empty() {
                String::new()
            } else {
                format!("\n\nNotes: {args}")
            };
            json!({ "submit": format!(
                "Create or update AGENTS.md at the workspace root: how to build, test and lint this project, its layout, and the conventions an agent should follow. Read the repository first; keep it short and specific.{notes}"
            ) })
        }
        _ => return Err(format!("unknown command /{name}")),
    })
}

fn help(skills: &[(String, String)]) -> Value {
    let mut text = String::from("**Commands**\n\n");
    for (name, aliases, args, summary, _) in BUILT_IN {
        let alias = if aliases.is_empty() {
            String::new()
        } else {
            format!(" (also /{})", aliases.join(", /"))
        };
        let args = if args.is_empty() {
            String::new()
        } else {
            format!(" {args}")
        };
        text.push_str(&format!("- `/{name}{args}`{alias}: {summary}\n"));
    }
    if !skills.is_empty() {
        text.push_str("\n**Skills**\n\n");
        for (name, description) in skills {
            text.push_str(&format!("- `/{name} [task]`: {description}\n"));
        }
    }
    text.push_str("\nType `@` to mention a file.");
    json!({ "note": text })
}

impl Guest for Commands {
    async fn available() -> String {
        let mut list: Vec<Value> = BUILT_IN
            .iter()
            .map(|(n, a, args, s, c)| info(n, a, args, s, c))
            .collect();
        for (name, description) in skills().await {
            if !BUILT_IN.iter().any(|(n, ..)| *n == name) {
                list.push(info(&name, &[], "[task]", &description, "skills"));
            }
        }
        Value::Array(list).to_string()
    }

    async fn run(name: String, args: String, context: String) -> Result<String, String> {
        let context: Value = serde_json::from_str(&context).unwrap_or_default();
        let args = args.trim();
        let name = BUILT_IN
            .iter()
            .find(|(n, aliases, ..)| *n == name || aliases.contains(&name.as_str()))
            .map(|(n, ..)| (*n).to_owned())
            .unwrap_or(name);
        let out = match name.as_str() {
            "help" => help(&skills().await),
            "memory" => memory().await,
            n if BUILT_IN.iter().any(|(b, ..)| *b == n) => run_built_in(n, args, &context)?,
            skill => {
                if !skills().await.iter().any(|(s, _)| s == skill) {
                    return Err(format!("unknown command /{skill}"));
                }
                let task = if args.is_empty() {
                    String::new()
                } else {
                    format!(": {args}")
                };
                json!({ "submit": format!("Use the {skill} skill{task}") })
            }
        };
        Ok(out.to_string())
    }

    fn complete(prefix: String, query: String) -> String {
        if prefix != "@" {
            return "[]".to_owned();
        }
        let config: Value = serde_json::from_str(&host::config()).unwrap_or_default();
        Value::Array(files::complete(&query, &config)).to_string()
    }
}

mod files {
    //! `@file` completion: walk `/workspace` (bounded), rank matches.

    use serde_json::{Value, json};

    const ROOT: &str = "/workspace";
    const DEFAULT_SKIP: &[&str] = &[
        ".git",
        "target",
        "node_modules",
        "plugins-dist",
        ".pdh",
        ".venv",
        "__pycache__",
        "dist",
        "build",
    ];
    const LIMIT: usize = 20;

    pub fn complete(query: &str, config: &Value) -> Vec<Value> {
        let max = config["max_files"].as_u64().unwrap_or(20_000) as usize;
        let mut skip: Vec<String> = DEFAULT_SKIP.iter().map(|s| (*s).to_owned()).collect();
        skip.extend(
            config["skip_dirs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned)),
        );
        let paths = walk(&skip, max);
        let q = query.to_lowercase();
        let mut scored: Vec<(u32, &String)> = paths
            .iter()
            .filter_map(|p| score(p, &q).map(|s| (s, p)))
            .collect();
        scored.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.len().cmp(&b.1.len()))
                .then(a.1.cmp(b.1))
        });
        scored
            .into_iter()
            .take(LIMIT)
            .map(|(_, p)| {
                let name = p.rsplit('/').next().unwrap_or(p);
                json!({ "label": name, "detail": p, "insert": format!("@{p} ") })
            })
            .collect()
    }

    /// Lower is better; None if `q` doesn't match.
    pub fn score(path: &str, q: &str) -> Option<u32> {
        if q.is_empty() {
            return Some(3);
        }
        let lower = path.to_lowercase();
        let name = lower.rsplit('/').next().unwrap_or(&lower);
        if name.starts_with(q) {
            Some(0)
        } else if name.contains(q) {
            Some(1)
        } else if lower.contains(q) {
            Some(2)
        } else {
            // In order, not necessarily adjacent (`gsrs` → gui/src/...rs).
            let mut chars = lower.chars();
            q.chars().all(|c| chars.any(|x| x == c)).then_some(4)
        }
    }

    fn walk(skip: &[String], max: usize) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![String::new()];
        let mut seen = 0usize;
        while let Some(rel) = stack.pop() {
            let dir = if rel.is_empty() {
                ROOT.to_owned()
            } else {
                format!("{ROOT}/{rel}")
            };
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                seen += 1;
                if seen > max {
                    return out;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = if rel.is_empty() {
                    name.clone()
                } else {
                    format!("{rel}/{name}")
                };
                match entry.file_type() {
                    Ok(t) if t.is_dir() => {
                        if !skip.contains(&name) {
                            stack.push(path);
                        }
                    }
                    Ok(t) if t.is_file() => out.push(path),
                    _ => {}
                }
            }
        }
        out
    }
}

export!(Commands);

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Value {
        json!({ "turns": [{ "number": 1, "user": "first" }, { "number": 2, "user": "second" }], "last_answer": "done" })
    }

    #[test]
    fn session_commands_describe_actions() {
        let c = ctx();
        assert_eq!(
            run_built_in("retry", "", &c).unwrap(),
            json!({ "action": { "kind": "fork", "turn": 1, "submit": "second" } })
        );
        assert_eq!(
            run_built_in("undo", "", &c).unwrap(),
            json!({ "action": { "kind": "fork", "turn": 1 } })
        );
        assert_eq!(
            run_built_in("rewind", "1", &c).unwrap(),
            json!({ "action": { "kind": "fork", "turn": 0, "insert": "first" } })
        );
        assert_eq!(
            run_built_in("model", "claude-plan/opus", &c).unwrap(),
            json!({ "action": { "kind": "model", "provider": "claude-plan", "model": "opus" } })
        );
        assert_eq!(
            run_built_in("copy", "", &c).unwrap(),
            json!({ "action": { "kind": "copy", "text": "done" } })
        );
        assert!(run_built_in("title", "", &c).is_err());
        assert!(run_built_in("retry", "", &json!({})).is_err());
        // /plan <task>: plan mode, then the task; alone: just the mode.
        assert_eq!(
            run_built_in("plan", "add mul", &c).unwrap(),
            json!([{ "action": { "kind": "mode", "mode": "plan" } }, { "submit": "add mul" }])
        );
        assert_eq!(
            run_built_in("plan", "", &c).unwrap()["action"]["mode"],
            "plan"
        );
        assert_eq!(
            run_built_in("mode", "auto", &c).unwrap()["action"]["mode"],
            "auto"
        );
        assert!(
            run_built_in("mode", "", &c).unwrap()["action"]
                .get("mode")
                .is_none()
        );
        assert!(run_built_in("mode", "yolo", &c).is_err());
        assert_eq!(
            run_built_in("patch", "rust-hooks", &c).unwrap()["action"]["name"],
            "rust-hooks"
        );
        assert_eq!(
            run_built_in("refresh", "", &c).unwrap()["action"]["kind"],
            "refresh"
        );
    }

    #[test]
    fn codemode_switches_or_sets_code_mode() {
        let c = ctx();
        assert_eq!(
            run_built_in("codemode", "", &c).unwrap(),
            json!({ "action": { "kind": "code_mode" } })
        );
        assert_eq!(
            run_built_in("codemode", "on", &c).unwrap(),
            json!({ "action": { "kind": "code_mode", "on": true } })
        );
        assert_eq!(
            run_built_in("codemode", "off", &c).unwrap(),
            json!({ "action": { "kind": "code_mode", "on": false } })
        );
        assert!(run_built_in("codemode", "maybe", &c).is_err());
    }

    #[test]
    fn file_matches_rank_names_first() {
        let s = |p: &str, q: &str| files::score(p, q);
        assert_eq!(s("src/main.rs", "main"), Some(0));
        assert_eq!(s("src/domain.rs", "main"), Some(1));
        assert_eq!(s("main/lib.rs", "main"), Some(2));
        assert_eq!(s("clients/gui/src/window.rs", "gsw"), Some(4));
        assert_eq!(s("README.md", "xyz"), None);
    }
}
