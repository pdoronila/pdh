//! Skills (world `service-plugin`): on-demand knowledge. Each skill is a
//! directory with a `SKILL.md` whose front matter names it:
//!
//! ```text
//! ---
//! name: pdh-plugin-authoring
//! description: How to write, build, trial and promote PDH plugins.
//! ---
//! (body, Markdown)
//! ```
//!
//! The folders holding skill directories are the slot's `dirs` in the
//! profile, mounted read-only at `/dirs/0`, `/dirs/1`, ... (later ones
//! override earlier ones by name). They are read on every call, so a skill
//! written mid-session is visible at once.
//!
//! One component provides three services, told apart by method:
//! - `skill@1`: `list` → `[{name, description}]`, `get {name}` →
//!   `{name, description, body}`;
//! - `prompt-section@1`: `sections` → an index of names and descriptions;
//! - `tool@1`: `specs`, and `invoke` of `load_skill {name}`, which returns
//!   the body and logs `context.injected {kind: "skill", name, bytes}`.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "service-plugin",
});

use std::path::{Path, PathBuf};

use exports::pdh::core::service::Guest;
use pdh::core::host;
use serde_json::{Value, json};

const MOUNTS: &str = "/dirs";

struct Skills;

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

/// Most folders a profile can grant that the plugin will look at.
const MAX_DIRS: usize = 32;

/// The granted folders in profile order (`/dirs/0`, `/dirs/1`, ...). Each
/// is its own preopen, so `/dirs` itself cannot be listed; a missing host
/// folder leaves a gap.
fn mounted() -> Vec<PathBuf> {
    (0..MAX_DIRS)
        .map(|i| PathBuf::from(format!("{MOUNTS}/{i}")))
        .filter(|p| p.is_dir())
        .collect()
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
            if let Some(skill) = read_skill(&path) {
                out.retain(|s| s.name != skill.name);
                out.push(skill);
            }
        }
    }
    out
}

fn read_skill(path: &Path) -> Option<Skill> {
    let text = std::fs::read_to_string(path.join("SKILL.md")).ok()?;
    let (front, _) = split_front_matter(&text);
    let field = |k: &str| {
        front
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{k}:")))
            .map(|v| v.trim().trim_matches('"').to_owned())
    };
    Some(Skill {
        name: field("name")?,
        description: field("description").unwrap_or_default(),
        dir: path.to_owned(),
    })
}

pub fn split_front_matter(text: &str) -> (&str, &str) {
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

/// The prompt section listing every skill, or none without skills.
pub fn index(skills: &[Skill]) -> Value {
    if skills.is_empty() {
        return json!([]);
    }
    let mut text = String::from(
        "Skills hold detailed instructions for specific tasks. Before such a task, \
         call load_skill with the skill's name to read it.\n",
    );
    for s in skills {
        text.push_str(&format!("- {}: {}\n", s.name, s.description));
    }
    json!([{ "plugin": "pdh.skills", "id": "skills", "order": 800, "priority": 40, "optional": true, "text": text }])
}

fn load_skill(skills: &[Skill], args: &Value) -> Value {
    let name = args["input"]["name"].as_str().unwrap_or_default();
    let Some(skill) = skills.iter().find(|s| s.name == name) else {
        let known: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        return json!({ "result": { "status": "error", "message": format!("no skill {name:?}; known: {}", known.join(", ")) } });
    };
    match skill.body() {
        Ok(body) => {
            // The host links this to the tool call (the registry's `cause`).
            host::emit(
                "context.injected",
                &json!({ "kind": "skill", "name": skill.name, "bytes": body.len(), "call_id": args["call_id"] })
                    .to_string(),
            );
            json!({ "result": { "status": "ok", "output": body } })
        }
        Err(e) => json!({ "result": { "status": "error", "message": e.to_string() } }),
    }
}

fn dispatch(method: &str, args: &Value) -> Result<Value, String> {
    let skills = discover(&mounted());
    Ok(match method {
        // skill@1
        "list" => json!(
            skills
                .iter()
                .map(|s| json!({ "name": s.name, "description": s.description }))
                .collect::<Vec<_>>()
        ),
        "get" => {
            let name = args["name"].as_str().unwrap_or_default();
            let skill = skills
                .iter()
                .find(|s| s.name == name)
                .ok_or_else(|| format!("no skill {name}"))?;
            let body = skill.body().map_err(|e| e.to_string())?;
            json!({ "name": skill.name, "description": skill.description, "body": body })
        }
        // prompt-section@1
        "sections" => index(&skills),
        // tool@1
        "specs" => json!([{
            "name": "load_skill",
            "description": "Read a skill's full instructions (names are listed in the system prompt).",
            "input_schema": {
                "type": "object",
                "properties": { "name": { "type": "string" } },
                "required": ["name"],
            },
        }]),
        "invoke" => load_skill(&skills, args),
        other => return Err(format!("unknown method {other}")),
    })
}

impl Guest for Skills {
    async fn call(method: String, args: String) -> Result<String, String> {
        let args: Value = serde_json::from_str(&args).unwrap_or_default();
        dispatch(&method, &args).map(|v| v.to_string())
    }
}

export!(Skills);

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn skill(root: &Path, dir: &str, name: &str, description: &str) {
        let d = root.join(dir);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: \"{description}\"\n---\nBody of {name}.\n"),
        )
        .unwrap();
    }

    #[test]
    fn later_folders_override_earlier_ones_by_name() {
        let tmp = std::env::temp_dir().join(format!("pdh-skills-{}", std::process::id()));
        let (a, b) = (tmp.join("a"), tmp.join("b"));
        skill(&a, "one", "one", "first");
        skill(&a, "two", "two", "second");
        skill(&b, "x", "two", "replaced");
        std::fs::create_dir_all(a.join("not-a-skill")).unwrap();
        let skills = discover(&[a, b, tmp.join("missing")]);
        let names: Vec<_> = skills
            .iter()
            .map(|s| (s.name.as_str(), s.description.as_str()))
            .collect();
        assert_eq!(names, [("one", "first"), ("two", "replaced")]);
        assert_eq!(skills[1].body().unwrap(), "Body of two.\n");
        let section = index(&skills);
        assert!(
            section[0]["text"]
                .as_str()
                .unwrap()
                .contains("- two: replaced")
        );
        assert_eq!(index(&[]), json!([]));
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn front_matter_splits_from_the_body() {
        assert_eq!(
            split_front_matter("---\nname: a\n---\nbody"),
            ("name: a", "body")
        );
        assert_eq!(split_front_matter("no front"), ("", "no front"));
    }
}
