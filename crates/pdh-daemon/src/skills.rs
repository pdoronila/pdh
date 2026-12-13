//! Where the skills plugin looks: the profile's folders plus the Agent
//! Skills standard ones (`~/.claude/skills`, `~/.agents/skills`, and the
//! workspace's `.claude/skills` and `.agents/skills`). Later folders win by
//! skill name, so the workspace overrides the user, who overrides PDH.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// The most folders mounted for one skills slot (the plugin reads 32).
const MAX: usize = 32;

/// The standard folders after the profile's own, in override order.
pub fn standard(home: Option<&Path>, workspace: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(home) = home {
        out.push(home.join(".claude/skills"));
        out.push(home.join(".agents/skills"));
    }
    out.push(workspace.join(".claude/skills"));
    out.push(workspace.join(".agents/skills"));
    out
}

/// The folders to mount: `profile_dirs`, then (unless the slot's config says
/// `standard_dirs = false`) the standard ones. A skill folder that is a
/// symlink to a place no mounted folder covers is mounted on its own right
/// after its parent: WASI mounts cannot follow links out of themselves.
pub fn dirs(
    profile_dirs: &[PathBuf],
    config: &Value,
    home: Option<&Path>,
    workspace: &Path,
) -> Vec<PathBuf> {
    let mut wanted: Vec<PathBuf> = profile_dirs.to_vec();
    if config["standard_dirs"] != false {
        for d in standard(home, workspace) {
            if !wanted.contains(&d) {
                wanted.push(d);
            }
        }
    }
    let roots: Vec<PathBuf> = wanted
        .iter()
        .filter_map(|d| d.canonicalize().ok())
        .collect();
    let mut out = Vec::new();
    for dir in wanted {
        let links = linked_skills(&dir, &roots);
        out.push(dir);
        out.extend(links);
    }
    out.truncate(MAX);
    out
}

/// A skill as Settings → Skills lists it (ADR 0035).
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub name: String,
    pub description: String,
    /// The folder holding it (`~/.claude/skills`, the repo's `skills/`).
    pub folder: PathBuf,
    /// From the profile's own folders: always in the index.
    pub builtin: bool,
}

impl Found {
    /// What its index line costs, about (chars / 4).
    pub fn tokens(&self) -> u64 {
        (format!("- {}: {}\n", self.name, self.description).len() as u64).div_ceil(4)
    }
}

/// Every skill in `profile_dirs` (built in) then the home standard folders,
/// later ones replacing earlier ones by name, as the plugin reads them.
pub fn found(profile_dirs: &[PathBuf], home: Option<&Path>) -> Vec<Found> {
    let mut dirs: Vec<(PathBuf, bool)> = profile_dirs.iter().map(|d| (d.clone(), true)).collect();
    if let Some(home) = home {
        dirs.push((home.join(".claude/skills"), false));
        dirs.push((home.join(".agents/skills"), false));
    }
    let mut out: Vec<Found> = Vec::new();
    for (dir, builtin) in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            let Ok(text) = std::fs::read_to_string(path.join("SKILL.md")) else {
                continue;
            };
            let front = text
                .strip_prefix("---\n")
                .and_then(|rest| rest.split_once("\n---").map(|(f, _)| f))
                .unwrap_or_default();
            let field = |k: &str| front_field(front, k);
            let Some(name) = field("name") else { continue };
            out.retain(|f| f.name != name);
            out.push(Found {
                name,
                description: field("description").unwrap_or_default(),
                folder: dir.clone(),
                builtin,
            });
        }
    }
    out
}

/// Skill folders in `dir` that are symlinks to folders outside every root.
fn linked_skills(dir: &Path, roots: &[PathBuf]) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_symlink()))
        .filter_map(|e| e.path().canonicalize().ok())
        .filter(|t| t.join("SKILL.md").is_file())
        .filter(|t| !roots.iter().any(|r| t.starts_with(r)))
        .collect();
    out.sort();
    out
}

/// The slot's config with `locations`: each mount's host path by index, so
/// the plugin can say where a skill lives (to run its scripts).
pub fn config(config: &Value, dirs: &[PathBuf]) -> Value {
    config_with(config, dirs, &[], None, None)
}

/// [`config`] with the allowlist (ADR 0035): `builtin_mounts` is how many of
/// `dirs` come before the first standard folder (the profile's own and
/// their linked skills), and `allow` the profile's names plus Settings'.
pub fn config_with(
    config: &Value,
    dirs: &[PathBuf],
    allow: &[String],
    home: Option<&Path>,
    workspace: Option<&Path>,
) -> Value {
    let mut c = if config.is_object() {
        config.clone()
    } else {
        json!({})
    };
    if let Some(workspace) = workspace {
        let standard = standard(home, workspace);
        let builtin = dirs
            .iter()
            .position(|d| standard.contains(d))
            .unwrap_or(dirs.len());
        c["builtin_mounts"] = json!(builtin);
        let mut names: Vec<String> = c["allow"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        for a in allow {
            if !names.contains(a) {
                names.push(a.clone());
            }
        }
        c["allow"] = json!(names);
    }
    c["locations"] = json!(
        dirs.iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>()
    );
    c
}

/// A top-level field of a skill's front matter, on one line: `key: value`,
/// quoted or not, or a block (`key: |`, `key: >-`, or a plain value that goes
/// on in indented lines), its lines joined with single spaces.
fn front_field(front: &str, key: &str) -> Option<String> {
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn skill(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\n---\n")).unwrap();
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
    fn found_lists_builtin_then_home_skills_with_their_cost() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo, home) = (tmp.path().join("repo-skills"), tmp.path().join("home"));
        skill(&repo.join("pdh-a"), "pdh-a");
        skill(&home.join(".claude/skills/mine"), "mine");
        skill(&home.join(".agents/skills/mine"), "mine");
        let f = found(&[repo], Some(&home));
        let names: Vec<(&str, bool)> = f.iter().map(|s| (s.name.as_str(), s.builtin)).collect();
        assert_eq!(
            names,
            [("pdh-a", true), ("mine", false)],
            "one `mine`, the later folder's"
        );
        assert!(f[1].folder.ends_with(".agents/skills"));
        assert!(f[0].tokens() > 0);
    }

    #[test]
    fn standard_folders_follow_the_profile_and_outside_links_get_their_own_mount() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (home, ws, elsewhere) = (
            tmp.path().join("home"),
            tmp.path().join("ws"),
            tmp.path().join("elsewhere"),
        );
        skill(&home.join(".agents/skills/inside"), "inside");
        skill(&elsewhere.join("outside"), "outside");
        std::fs::create_dir_all(home.join(".claude/skills")).unwrap();
        // One link into a mounted folder (covered), one out of every mount.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                home.join(".agents/skills/inside"),
                home.join(".claude/skills/inside"),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                elsewhere.join("outside"),
                home.join(".claude/skills/outside"),
            )
            .unwrap();
        }
        let pdh = tmp.path().join("pdh-skills");
        let got = dirs(std::slice::from_ref(&pdh), &json!({}), Some(&home), &ws);
        let mut want = vec![pdh.clone(), home.join(".claude/skills")];
        #[cfg(unix)]
        want.push(elsewhere.join("outside").canonicalize().unwrap());
        want.extend([
            home.join(".agents/skills"),
            ws.join(".claude/skills"),
            ws.join(".agents/skills"),
        ]);
        assert_eq!(got, want);
        // Turned off: only the profile's.
        assert_eq!(
            dirs(
                std::slice::from_ref(&pdh),
                &json!({ "standard_dirs": false }),
                Some(&home),
                &ws
            ),
            [pdh]
        );
        assert_eq!(
            config(&json!({ "standard_dirs": true }), &got)["locations"][1],
            home.join(".claude/skills").display().to_string()
        );
    }
}
