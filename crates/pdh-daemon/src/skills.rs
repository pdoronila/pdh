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
    let mut c = if config.is_object() {
        config.clone()
    } else {
        json!({})
    };
    c["locations"] = json!(
        dirs.iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>()
    );
    c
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
