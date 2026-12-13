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
//! - `tool@1`: `specs`, and `invoke` of `load_skill {name, file?}`. Without
//!   `file` it returns the body, the skill's other files and where it lives
//!   on the host (so its scripts can be run); with `file` (relative, inside
//!   the skill) that file. Logs `context.injected {kind: "skill", name, bytes}`.
//!
//! The daemon adds the Agent Skills standard folders after the profile's
//! (`~/.claude/skills`, `~/.agents/skills`, the workspace's `.claude/skills`
//! and `.agents/skills`) and passes each mount's host path as
//! `config.locations`. A mount holding a `SKILL.md` itself is one skill (a
//! linked skill folder the daemon mounted on its own).
//!
//! The index (ADR 0035) lists only built-in skills (from the first
//! `config.builtin_mounts` mounts: the profile's own folders) and those
//! named in `config.allow`; without `builtin_mounts` it lists every skill.
//! `load_skill` and `skill@1` still reach every skill by name.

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
    /// Where `dir` is on the host, when the daemon said.
    pub location: Option<PathBuf>,
    /// The mount it came from (`/dirs/<mount>`).
    pub mount: usize,
}

impl Skill {
    pub fn body(&self) -> std::io::Result<String> {
        let text = std::fs::read_to_string(self.dir.join("SKILL.md"))?;
        Ok(split_front_matter(&text).1.to_owned())
    }
}

/// Most folders a profile can grant that the plugin will look at.
const MAX_DIRS: usize = 32;

/// The granted folders are `/dirs/0`, `/dirs/1`, ... in profile order. Each
/// is its own preopen, so `/dirs` itself cannot be listed.
/// Every mount index, present or not, so `/dirs/<i>` lines up with
/// `config.locations[i]` (a missing folder reads as empty).
fn mounted_all() -> Vec<PathBuf> {
    (0..MAX_DIRS)
        .map(|i| PathBuf::from(format!("{MOUNTS}/{i}")))
        .collect()
}

fn host_config() -> Value {
    serde_json::from_str(&host::config()).unwrap_or_default()
}

/// Skills under `dirs` (each a directory containing skill directories).
/// Later directories override earlier ones by name.
pub fn discover(dirs: &[PathBuf]) -> Vec<Skill> {
    discover_at(dirs, &[])
}

/// [`discover`], with each folder's host path (`locations[i]` for
/// `dirs[i]`) recorded on its skills.
pub fn discover_at(dirs: &[PathBuf], locations: &[Option<PathBuf>]) -> Vec<Skill> {
    let mut out: Vec<Skill> = Vec::new();
    let mut add = |skill: Skill| {
        out.retain(|s| s.name != skill.name);
        out.push(skill);
    };
    for (i, dir) in dirs.iter().enumerate() {
        let host = locations.get(i).cloned().flatten();
        // A mount that is itself a skill (a linked skill folder).
        if let Some(mut skill) = read_skill(dir) {
            skill.location = host;
            skill.mount = i;
            add(skill);
            continue;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut found: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        found.sort();
        for path in found {
            if let Some(mut skill) = read_skill(&path) {
                skill.location = host
                    .as_ref()
                    .and_then(|h| path.file_name().map(|n| h.join(n)));
                skill.mount = i;
                add(skill);
            }
        }
    }
    out
}

/// Files under a skill folder other than `SKILL.md`, relative, sorted,
/// at most 200 (hidden files and folders skipped).
pub fn files(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>, depth: usize) {
        if depth > 4 || out.len() >= 200 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            if p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            {
                continue;
            }
            if p.is_dir() {
                walk(root, &p, out, depth + 1);
            } else if let Ok(rel) = p.strip_prefix(root) {
                let rel = rel.to_string_lossy().into_owned();
                if rel != "SKILL.md" && out.len() < 200 {
                    out.push(rel);
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out, 0);
    out
}

/// A file inside a skill folder; `None` for paths that leave it.
pub fn file_in(dir: &Path, rel: &str) -> Option<PathBuf> {
    let rel = Path::new(rel);
    let safe = rel
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    (safe && !rel.as_os_str().is_empty()).then(|| dir.join(rel))
}

fn read_skill(path: &Path) -> Option<Skill> {
    let text = std::fs::read_to_string(path.join("SKILL.md")).ok()?;
    let (front, _) = split_front_matter(&text);
    let field = |k: &str| front_field(front, k);
    Some(Skill {
        name: field("name")?,
        description: field("description").unwrap_or_default(),
        dir: path.to_owned(),
        location: None,
        mount: 0,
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

/// A top-level field of a skill's front matter, on one line: `key: value`,
/// quoted or not, or a block (`key: |`, `key: >-`, or a plain value that goes
/// on in indented lines), its lines joined with single spaces.
pub fn front_field(front: &str, key: &str) -> Option<String> {
    let mut lines = front.lines();
    let first = lines
        .by_ref()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?
        .trim();
    let block = first.starts_with(['|', '>']);
    let more = lines.take_while(|l| l.trim().is_empty() || l.starts_with([' ', '\t']));
    let words: Vec<&str> = (!block)
        .then_some(first)
        .into_iter()
        .chain(more)
        .flat_map(str::split_whitespace)
        .collect();
    let value = words.join(" ");
    let unquoted = ['"', '\'']
        .iter()
        .find_map(|q| value.strip_prefix(*q)?.strip_suffix(*q))
        .unwrap_or(&value);
    Some(unquoted.to_owned())
}

/// The skills the index lists (ADR 0035): with `builtin_mounts` set, the
/// ones from those first mounts and the ones `allow` names; without it,
/// all of them.
pub fn listed<'a>(skills: &'a [Skill], config: &Value) -> Vec<&'a Skill> {
    let Some(builtin) = config["builtin_mounts"].as_u64() else {
        return skills.iter().collect();
    };
    let allow: Vec<&str> = config["allow"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    skills
        .iter()
        .filter(|s| (s.mount as u64) < builtin || allow.contains(&s.name.as_str()))
        .collect()
}

/// The prompt section listing every skill, or none without skills.
pub fn index(skills: &[&Skill]) -> Value {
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
    let text = match args["input"]["file"].as_str().filter(|f| !f.is_empty()) {
        Some(rel) => match file_in(&skill.dir, rel) {
            None => {
                return json!({ "result": { "status": "error", "message": format!("{rel:?} is not a path inside the skill") } });
            }
            Some(path) => std::fs::read_to_string(path).map_err(|e| format!("{rel}: {e}")),
        },
        None => skill.body().map_err(|e| e.to_string()).map(|body| {
            let mut text = body;
            let others = files(&skill.dir);
            if !others.is_empty() || skill.location.is_some() {
                text.push_str("\n\n---\n");
            }
            if let Some(at) = &skill.location {
                text.push_str(&format!(
                    "This skill lives at {} (run its scripts from there).\n",
                    at.display()
                ));
            }
            if !others.is_empty() {
                text.push_str("Its other files (read one with load_skill {name, file}):\n");
                for f in others {
                    text.push_str(&format!("- {f}\n"));
                }
            }
            text
        }),
    };
    match text {
        Ok(text) => {
            // The host links this to the tool call (the registry's `cause`).
            host::emit(
                "context.injected",
                &json!({ "kind": "skill", "name": skill.name, "file": args["input"]["file"], "bytes": text.len(), "call_id": args["call_id"] })
                    .to_string(),
            );
            json!({ "result": { "status": "ok", "output": text } })
        }
        Err(e) => json!({ "result": { "status": "error", "message": e } }),
    }
}

fn dispatch(method: &str, args: &Value) -> Result<Value, String> {
    let locations: Vec<Option<PathBuf>> = host_config()["locations"]
        .as_array()
        .map(|a| a.iter().map(|v| v.as_str().map(PathBuf::from)).collect())
        .unwrap_or_default();
    let skills = discover_at(&mounted_all(), &locations);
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
        "sections" => index(&listed(&skills, &host_config())),
        // tool@1
        "specs" => json!([{
            "name": "load_skill",
            "description": "Read a skill's full instructions (names are listed in the system prompt). The result lists the skill's other files; pass `file` (a path inside the skill, e.g. references/api.md) to read one.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "file": { "type": "string", "description": "A file inside the skill folder" }
                },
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
    fn a_skill_mount_its_files_and_paths_that_stay_inside() {
        let tmp = std::env::temp_dir().join(format!("pdh-skills-files-{}", std::process::id()));
        let linked = tmp.join("linked");
        skill(&tmp, "linked", "linked", "a linked skill folder");
        std::fs::create_dir_all(linked.join("references")).unwrap();
        std::fs::write(linked.join("references/api.md"), "API").unwrap();
        std::fs::write(linked.join(".hidden"), "x").unwrap();
        let found = discover_at(
            std::slice::from_ref(&linked),
            &[Some(PathBuf::from("/host/elsewhere/linked"))],
        );
        assert_eq!(found[0].name, "linked");
        assert_eq!(
            found[0].location.as_deref(),
            Some(Path::new("/host/elsewhere/linked"))
        );
        assert_eq!(files(&linked), ["references/api.md"]);
        assert_eq!(
            file_in(&linked, "references/api.md"),
            Some(linked.join("references/api.md"))
        );
        for bad in ["../x", "/etc/passwd", "a/../../b", ""] {
            assert_eq!(file_in(&linked, bad), None, "{bad}");
        }
        let _ = std::fs::remove_dir_all(&tmp);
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
        let section = index(&skills.iter().collect::<Vec<_>>());
        assert!(
            section[0]["text"]
                .as_str()
                .unwrap()
                .contains("- two: replaced")
        );
        assert_eq!(index(&[]), json!([]));
        // ADR 0035: with builtin_mounts, only those mounts and `allow`.
        assert_eq!(listed(&skills, &json!({})).len(), 2, "no config: all");
        let names = |config: Value| -> Vec<String> {
            listed(&skills, &config)
                .iter()
                .map(|s| s.name.clone())
                .collect()
        };
        assert_eq!(
            names(json!({ "builtin_mounts": 1 })),
            ["one"],
            "two came from mount 1"
        );
        assert_eq!(
            names(json!({ "builtin_mounts": 1, "allow": ["two"] })),
            ["one", "two"]
        );
        assert_eq!(names(json!({ "builtin_mounts": 0 })), Vec::<String>::new());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn front_fields_read_blocks_and_quotes_as_one_line() {
        let front = "name: gh-stack\ndescription: |\n    Manages stacked PRs.\n    Use for stacks.\n\nmetadata:\n    name: nested\nother: >-\n  folded\n  text\nplain: starts here\n  and goes on\nquoted: 'single'\nempty:";
        let f = |k| front_field(front, k);
        assert_eq!(f("name").as_deref(), Some("gh-stack"));
        assert_eq!(
            f("description").as_deref(),
            Some("Manages stacked PRs. Use for stacks.")
        );
        assert_eq!(f("other").as_deref(), Some("folded text"));
        assert_eq!(f("plain").as_deref(), Some("starts here and goes on"));
        assert_eq!(f("quoted").as_deref(), Some("single"));
        assert_eq!(f("empty").as_deref(), Some(""));
        assert_eq!(f("missing"), None);
        assert_eq!(f("nam"), None, "a key is matched whole");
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
