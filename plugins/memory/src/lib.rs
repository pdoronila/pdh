//! Memory across sessions (world `service-plugin`, docs/adr/0018).
//!
//! Two scopes, each a folder of Markdown files with front matter
//! (`name`, `description`) plus a generated `MEMORY.md` index:
//! - `user`: about the person (`/data/user/`), in every session;
//! - `project`: about this workspace (`/data/projects/<key>/`), where the key
//!   is the workspace's host path made safe for a folder name.
//!
//! The folder is the plugin's own (`/data`, by default
//! `$PDH_HOME/data/pdh.memory`), never the workspace, so nothing lands in
//! the repository.
//!
//! Services, told apart by method:
//! - `prompt-section@1` `sections`: one optional section with both indexes
//!   (capped) and when to save or not;
//! - `tool@1`: `memory.save {scope, name, description, text}`,
//!   `memory.read {scope, name}`, `memory.forget {scope, name}`; writes log
//!   `memory.saved` / `memory.forgot`;
//! - `memory@1` `list` → `{user, project, markdown}` for `/memory`.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "service-plugin",
});

use std::path::{Path, PathBuf};

use exports::pdh::core::service::Guest;
use pdh::core::host;
use serde_json::{Value, json};

const DATA: &str = "/data";
const DEFAULT_CAP: usize = 8000;

/// A folder name for a workspace path: `/Users/me/git/pdh` → `-Users-me-git-pdh`.
pub fn project_key(workspace: &str) -> String {
    let key: String = workspace
        .trim_end_matches('/')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if key.is_empty() { "-".into() } else { key }
}

/// A memory's file name: lowercase letters, digits and dashes.
pub fn slug(name: &str) -> Result<String, String> {
    let s: String = name
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if s.is_empty() || s.len() > 80 {
        return Err(format!(
            "bad memory name {name:?} (1-80 letters, digits, dashes)"
        ));
    }
    Ok(s)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Memory {
    pub name: String,
    pub description: String,
    pub text: String,
}

pub fn render(m: &Memory) -> String {
    format!(
        "---\nname: {}\ndescription: {}\n---\n{}\n",
        m.name,
        m.description.replace('\n', " "),
        m.text.trim_end()
    )
}

pub fn parse(text: &str) -> Option<Memory> {
    let rest = text.strip_prefix("---\n")?;
    let end = rest.find("\n---")?;
    let (front, body) = (&rest[..end], &rest[end + 4..]);
    let field = |k: &str| {
        front
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{k}:")))
            .map(|v| v.trim().to_owned())
    };
    Some(Memory {
        name: field("name")?,
        description: field("description").unwrap_or_default(),
        text: body
            .strip_prefix('\n')
            .unwrap_or(body)
            .trim_end()
            .to_owned(),
    })
}

/// Every memory in `dir`, by name.
pub fn all(dir: &Path) -> Vec<Memory> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Memory> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "md") && !p.ends_with("MEMORY.md"))
        .filter_map(|p| parse(&std::fs::read_to_string(p).ok()?))
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The `MEMORY.md` index: one line per memory.
pub fn index(memories: &[Memory]) -> String {
    memories
        .iter()
        .map(|m| format!("- {}: {}\n", m.name, m.description))
        .collect()
}

pub fn save(dir: &Path, m: &Memory) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join(format!("{}.md", m.name)), render(m)).map_err(|e| e.to_string())?;
    reindex(dir)
}

pub fn forget(dir: &Path, name: &str) -> Result<bool, String> {
    let path = dir.join(format!("{name}.md"));
    if !path.is_file() {
        return Ok(false);
    }
    std::fs::remove_file(path).map_err(|e| e.to_string())?;
    reindex(dir)?;
    Ok(true)
}

fn reindex(dir: &Path) -> Result<(), String> {
    std::fs::write(dir.join("MEMORY.md"), index(&all(dir))).map_err(|e| e.to_string())
}

/// The prompt section's text from both scopes, cut to `cap` characters.
pub fn section(user: &[Memory], project: &[Memory], cap: usize) -> String {
    let mut text = String::from(
        "You have a memory that lasts across sessions (tools memory.save, memory.read, \
         memory.forget). Save a short memory when you learn something durable that will \
         matter in later sessions: who the user is and how they like to work (scope \
         \"user\"), or decisions, conventions and context about this project that the code \
         and its docs don't already say (scope \"project\"). Update an existing memory \
         instead of adding a near-duplicate, forget ones that turn out wrong, and never \
         save secrets or one-off details of the current task. Read a memory's text with \
         memory.read when its description is relevant.\n",
    );
    for (title, list) in [("About the user", user), ("About this project", project)] {
        if list.is_empty() {
            continue;
        }
        text.push_str(&format!("\n{title}:\n{}", index(list)));
    }
    if text.len() > cap {
        let mut end = cap;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n(more memories; list them with memory.read {scope, name: \"*\"})\n");
    }
    text
}

fn config() -> Value {
    serde_json::from_str(&host::config()).unwrap_or_default()
}

fn dir(scope: &str) -> Result<PathBuf, String> {
    match scope {
        "user" => Ok(PathBuf::from(DATA).join("user")),
        "project" => {
            let info: Value = serde_json::from_str(&host::session_info()).unwrap_or_default();
            let ws = info["workspace"].as_str().unwrap_or_default();
            Ok(PathBuf::from(DATA).join("projects").join(project_key(ws)))
        }
        other => Err(format!(
            "scope must be \"user\" or \"project\", not {other:?}"
        )),
    }
}

fn ok(output: Value) -> Value {
    json!({ "result": { "status": "ok", "output": output } })
}

fn fail(message: String) -> Value {
    json!({ "result": { "status": "error", "message": message } })
}

fn invoke(args: &Value) -> Value {
    let input = &args["input"];
    let scope = input["scope"].as_str().unwrap_or("project");
    let dir = match dir(scope) {
        Ok(d) => d,
        Err(e) => return fail(e),
    };
    let name = input["name"].as_str().unwrap_or_default();
    match args["name"].as_str().unwrap_or_default() {
        "memory.save" => {
            let m = match slug(name) {
                Ok(name) => Memory {
                    name,
                    description: input["description"]
                        .as_str()
                        .unwrap_or_default()
                        .trim()
                        .to_owned(),
                    text: input["text"].as_str().unwrap_or_default().to_owned(),
                },
                Err(e) => return fail(e),
            };
            if m.text.trim().is_empty() {
                return fail("a memory needs text".into());
            }
            let existed = dir.join(format!("{}.md", m.name)).is_file();
            if let Err(e) = save(&dir, &m) {
                return fail(e);
            }
            host::emit(
                "memory.saved",
                &json!({ "scope": scope, "name": m.name, "description": m.description, "updated": existed, "bytes": m.text.len() })
                    .to_string(),
            );
            ok(json!(format!(
                "{} {scope} memory {:?}",
                if existed { "updated" } else { "saved" },
                m.name
            )))
        }
        "memory.read" => {
            if name == "*" {
                return ok(json!(index(&all(&dir))));
            }
            let Ok(slugged) = slug(name) else {
                return fail(format!("no {scope} memory {name:?}"));
            };
            match all(&dir).into_iter().find(|m| m.name == slugged) {
                Some(m) => ok(json!(m.text)),
                None => fail(format!(
                    "no {scope} memory {name:?}; known:\n{}",
                    index(&all(&dir))
                )),
            }
        }
        "memory.forget" => {
            let Ok(slugged) = slug(name) else {
                return fail(format!("no {scope} memory {name:?}"));
            };
            match forget(&dir, &slugged) {
                Ok(true) => {
                    host::emit(
                        "memory.forgot",
                        &json!({ "scope": scope, "name": slugged }).to_string(),
                    );
                    ok(json!(format!("forgot {scope} memory {slugged:?}")))
                }
                Ok(false) => fail(format!("no {scope} memory {name:?}")),
                Err(e) => fail(e),
            }
        }
        other => fail(format!("unknown tool {other}")),
    }
}

fn specs() -> Value {
    let scope = json!({ "type": "string", "enum": ["user", "project"], "description": "user: about the person, every project; project: about this workspace" });
    json!([
        {
            "name": "memory.save",
            "description": "Save (or update, by name) a memory that later sessions will see.",
            "input_schema": { "type": "object", "properties": {
                "scope": scope,
                "name": { "type": "string", "description": "Short kebab-case name" },
                "description": { "type": "string", "description": "One line: what it is, used to decide relevance" },
                "text": { "type": "string" }
            }, "required": ["scope", "name", "description", "text"] }
        },
        {
            "name": "memory.read",
            "description": "Read a memory's text (name \"*\" lists the scope's memories).",
            "input_schema": { "type": "object", "properties": { "scope": scope, "name": { "type": "string" } }, "required": ["scope", "name"] }
        },
        {
            "name": "memory.forget",
            "description": "Delete a memory that is wrong or no longer useful.",
            "input_schema": { "type": "object", "properties": { "scope": scope, "name": { "type": "string" } }, "required": ["scope", "name"] }
        }
    ])
}

fn dispatch(method: &str, args: &Value) -> Result<Value, String> {
    let scopes = || -> Result<(Vec<Memory>, Vec<Memory>), String> {
        Ok((all(&dir("user")?), all(&dir("project")?)))
    };
    Ok(match method {
        "sections" => {
            let (user, project) = scopes()?;
            let cap = config()["max_section_chars"]
                .as_u64()
                .map_or(DEFAULT_CAP, |c| c as usize);
            json!([{ "plugin": "pdh.memory", "id": "memory", "order": 700, "priority": 50,
                     "optional": true, "text": section(&user, &project, cap) }])
        }
        "specs" => specs(),
        "invoke" => invoke(args),
        "list" => {
            let (user, project) = scopes()?;
            let part = |title: &str, list: &[Memory]| {
                if list.is_empty() {
                    format!("**{title}:** nothing yet\n")
                } else {
                    format!("**{title}:**\n{}", index(list))
                }
            };
            json!({
                "user": user.iter().map(|m| json!({ "name": m.name, "description": m.description })).collect::<Vec<_>>(),
                "project": project.iter().map(|m| json!({ "name": m.name, "description": m.description })).collect::<Vec<_>>(),
                "markdown": format!("{}\n{}", part("About you", &user), part("About this project", &project)),
            })
        }
        other => return Err(format!("unknown method {other}")),
    })
}

struct MemoryPlugin;

impl Guest for MemoryPlugin {
    async fn call(method: String, args: String) -> Result<String, String> {
        let args: Value = serde_json::from_str(&args).unwrap_or_default();
        dispatch(&method, &args).map(|v| v.to_string())
    }
}

export!(MemoryPlugin);

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn keys_and_names_are_safe() {
        assert_eq!(project_key("/Users/me/git/pdh/"), "-Users-me-git-pdh");
        assert_eq!(project_key("C:\\work\\x"), "C--work-x");
        assert_eq!(
            slug(" Prefers Terse Answers! ").unwrap(),
            "prefers-terse-answers"
        );
        assert!(slug("../../etc").unwrap() == "etc");
        assert!(slug("!!!").is_err());
    }

    #[test]
    fn save_update_forget_and_index() {
        let dir = std::env::temp_dir().join(format!("pdh-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let m = |name: &str, d: &str, t: &str| Memory {
            name: name.into(),
            description: d.into(),
            text: t.into(),
        };
        save(&dir, &m("style", "answer style", "terse")).unwrap();
        save(&dir, &m("build", "how to build", "just build")).unwrap();
        save(&dir, &m("style", "answer style", "very terse")).unwrap();
        let got = all(&dir);
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].text, "very terse");
        assert_eq!(
            std::fs::read_to_string(dir.join("MEMORY.md")).unwrap(),
            "- build: how to build\n- style: answer style\n"
        );
        assert!(forget(&dir, "build").unwrap());
        assert!(!forget(&dir, "build").unwrap());
        assert_eq!(all(&dir).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_section_lists_both_scopes_within_the_cap() {
        let user = vec![Memory {
            name: "style".into(),
            description: "terse answers".into(),
            text: String::new(),
        }];
        let project: Vec<Memory> = (0..500)
            .map(|i| Memory {
                name: format!("fact-{i}"),
                description: "x".repeat(40),
                text: String::new(),
            })
            .collect();
        let s = section(&user, &[], 8000);
        assert!(s.contains("About the user:\n- style: terse answers"));
        assert!(!s.contains("About this project"));
        let s = section(&user, &project, 2000);
        assert!(
            s.len() < 2200 && s.contains("(more memories"),
            "{}",
            s.len()
        );
    }
}
