//! Skills: on-demand knowledge. Each skill is a directory with a `SKILL.md`
//! whose front matter names it:
//!
//! ```text
//! ---
//! name: pdh-plugin-authoring
//! description: How to write, build, trial and promote PDH plugins.
//! ---
//! (body, Markdown)
//! ```
//!
//! This plugin provides `skill@1` (`list`, `get {name}`), a
//! `prompt-section@1` index with only names and descriptions, and the
//! `load_skill {name}` tool, which returns the body and logs
//! `context.injected {kind: "skill", name, bytes}`.

use std::path::PathBuf;
use std::sync::Arc;

use pdh_kernel::{BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceObj};
use serde_json::{Value, json};

use crate::svc;

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub dir: PathBuf,
}

impl Skill {
    pub fn body(&self) -> std::io::Result<String> {
        let text = std::fs::read_to_string(self.dir.join("SKILL.md"))?;
        Ok(split_front_matter(&text).1.to_owned())
    }
}

/// Skills under `dirs` (each a directory containing skill directories).
/// Later directories override earlier ones by name.
pub fn discover(dirs: &[PathBuf]) -> Vec<Skill> {
    let mut out: Vec<Skill> = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut found: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        found.sort();
        for path in found {
            let Ok(text) = std::fs::read_to_string(path.join("SKILL.md")) else {
                continue;
            };
            let (front, _) = split_front_matter(&text);
            let field = |k: &str| {
                front
                    .lines()
                    .find_map(|l| l.strip_prefix(&format!("{k}:")))
                    .map(|v| v.trim().trim_matches('"').to_owned())
            };
            let Some(name) = field("name") else { continue };
            let skill = Skill {
                description: field("description").unwrap_or_default(),
                name,
                dir: path,
            };
            out.retain(|s| s.name != skill.name);
            out.push(skill);
        }
    }
    out
}

fn split_front_matter(text: &str) -> (&str, &str) {
    let Some(rest) = text.strip_prefix("---\n") else {
        return ("", text);
    };
    match rest.find("\n---") {
        Some(end) => {
            let body = &rest[end + 4..];
            (&rest[..end], body.strip_prefix('\n').unwrap_or(body))
        }
        None => ("", text),
    }
}

pub struct Skills {
    manifest: Manifest,
    dirs: Vec<PathBuf>,
}

impl Skills {
    /// Config: `dirs = ["../skills", ...]` (absolute after profile compose).
    pub fn new(config: &Value) -> Self {
        let dirs = config["dirs"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(PathBuf::from))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            manifest: Manifest::new("pdh.skills", env!("CARGO_PKG_VERSION"))
                .provides(svc("skill@1"))
                .provides(svc("prompt-section@1"))
                .provides(svc("tool@1")),
            dirs,
        }
    }
}

impl Plugin for Skills {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let service = Arc::new(Service {
            ctx: ctx.clone(),
            dirs: self.dirs.clone(),
        });
        ctx.provide(svc("skill@1"), Arc::clone(&service) as _)?;
        ctx.provide(svc("prompt-section@1"), Arc::clone(&service) as _)?;
        ctx.provide(svc("tool@1"), service)?;
        Ok(())
    }
}

struct Service {
    ctx: Context,
    dirs: Vec<PathBuf>,
}

impl ServiceObj for Service {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            // Read the directories on every call: a skill written mid-session
            // is visible at once.
            let skills = discover(&self.dirs);
            match method {
                // skill@1
                "list" => Ok(json!(
                    skills
                        .iter()
                        .map(|s| json!({ "name": s.name, "description": s.description }))
                        .collect::<Vec<_>>()
                )),
                "get" => {
                    let name = args["name"].as_str().unwrap_or_default();
                    let skill = skills
                        .iter()
                        .find(|s| s.name == name)
                        .ok_or_else(|| ServiceError::Failed(format!("no skill {name}")))?;
                    let body = skill
                        .body()
                        .map_err(|e| ServiceError::Failed(e.to_string()))?;
                    Ok(
                        json!({ "name": skill.name, "description": skill.description, "body": body }),
                    )
                }
                // prompt-section@1
                "sections" => {
                    if skills.is_empty() {
                        return Ok(json!([]));
                    }
                    let mut text = String::from(
                        "Skills hold detailed instructions for specific tasks. Before such a task, \
                         call load_skill with the skill's name to read it.\n",
                    );
                    for s in &skills {
                        text.push_str(&format!("- {}: {}\n", s.name, s.description));
                    }
                    Ok(
                        json!([{ "plugin": "pdh.skills", "id": "skills", "order": 800, "priority": 40, "optional": true, "text": text }]),
                    )
                }
                // tool@1
                "specs" => Ok(json!([{
                    "name": "load_skill",
                    "description": "Read a skill's full instructions (names are listed in the system prompt).",
                    "input_schema": {
                        "type": "object",
                        "properties": { "name": { "type": "string" } },
                        "required": ["name"],
                    },
                }])),
                "invoke" => {
                    let name = args["input"]["name"].as_str().unwrap_or_default();
                    let Some(skill) = skills.iter().find(|s| s.name == name) else {
                        let known: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
                        return Ok(
                            json!({ "result": { "status": "error", "message": format!("no skill {name:?}; known: {}", known.join(", ")) } }),
                        );
                    };
                    match skill.body() {
                        Ok(body) => {
                            let payload = json!({ "kind": "skill", "name": skill.name, "bytes": body.len(), "call_id": args["call_id"] });
                            let _ = match args["cause"].as_u64() {
                                Some(c) => self.ctx.emit_caused("context.injected", payload, c),
                                None => self.ctx.emit("context.injected", payload),
                            };
                            Ok(json!({ "result": { "status": "ok", "output": body } }))
                        }
                        Err(e) => {
                            Ok(json!({ "result": { "status": "error", "message": e.to_string() } }))
                        }
                    }
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}
