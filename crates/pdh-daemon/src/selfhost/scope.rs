//! What `self.check` tests: the crates a commit changed and every crate that
//! depends on them, or the whole workspace when the change reaches beyond
//! one crate (the root manifest, the lock file, `.config/`, any file
//! outside a workspace member, or any file inside one that is neither
//! Rust source nor its own `Cargo.toml`: other crates may read it with
//! `include_str!`, which no dependency edge records). Changesets
//! (`.changes/`) count for nothing: no build or test reads them, so a commit
//! of only changesets has an empty crates scope and runs no tests.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// A workspace member: its name, its directory relative to the workspace
/// root, and the workspace members it depends on (normal, dev and build).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub name: String,
    pub dir: String,
    pub deps: BTreeSet<String>,
}

/// The workspace's members and their internal dependencies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Graph {
    pub members: Vec<Member>,
}

/// What to test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// Everything, and why.
    Workspace { reason: String },
    /// These crates; for each, `changed` or `depends on <crate>`. Empty
    /// when nothing a test reads changed (only changesets): no commands run.
    Crates {
        crates: Vec<String>,
        why: BTreeMap<String, String>,
    },
}

impl Scope {
    pub fn to_json(&self) -> Value {
        match self {
            Self::Workspace { reason } => json!({ "kind": "workspace", "reason": reason }),
            Self::Crates { crates, why } if crates.is_empty() => {
                json!({ "kind": "crates", "crates": crates, "why": why,
                        "note": "nothing a test reads changed (only changesets): no tests run" })
            }
            Self::Crates { crates, why } => {
                json!({ "kind": "crates", "crates": crates, "why": why })
            }
        }
    }
}

/// The files `commit` changes since it left the repo's HEAD:
/// `git diff --name-only --no-renames <merge-base HEAD commit> <commit>`
/// (a moved file counts on both sides: its old and its new path).
pub fn changed_files(repo: &Path, wt: &Path, commit: &str) -> Result<Vec<String>, String> {
    let base = crate::git::git(repo, &["merge-base", "HEAD", commit])?;
    let diff = crate::git::git(
        wt,
        &["diff", "--name-only", "--no-renames", base.trim(), commit],
    )?;
    Ok(diff
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect())
}

/// The workspace graph of `wt`, from `cargo metadata` (offline when that
/// works).
pub fn workspace_graph(wt: &Path) -> Result<Graph, String> {
    let metadata = |offline: bool| {
        let mut cmd = std::process::Command::new("cargo");
        // `--locked`: never write a Cargo.lock into the worktree; a
        // failure falls back to the workspace scope.
        cmd.args(["metadata", "--format-version", "1", "--locked"]);
        if offline {
            cmd.arg("--offline");
        }
        cmd.current_dir(wt)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .output()
    };
    let out = match metadata(true) {
        Ok(o) if o.status.success() => o,
        _ => metadata(false).map_err(|e| format!("cargo metadata: {e}"))?,
    };
    if !out.status.success() {
        return Err(format!(
            "cargo metadata: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let value: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    graph_from_metadata(&value)
}

/// Reads [`Graph`] from `cargo metadata --format-version 1` output.
pub fn graph_from_metadata(metadata: &Value) -> Result<Graph, String> {
    let root = PathBuf::from(
        metadata["workspace_root"]
            .as_str()
            .ok_or("cargo metadata: no workspace_root")?,
    );
    let ids: BTreeSet<&str> = metadata["workspace_members"]
        .as_array()
        .ok_or("cargo metadata: no workspace_members")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let mut names = BTreeMap::new();
    let mut dirs = BTreeMap::new();
    for p in metadata["packages"].as_array().into_iter().flatten() {
        let (Some(id), Some(name), Some(manifest)) = (
            p["id"].as_str(),
            p["name"].as_str(),
            p["manifest_path"].as_str(),
        ) else {
            continue;
        };
        if !ids.contains(id) {
            continue;
        }
        let dir = Path::new(manifest).parent().unwrap_or(Path::new(""));
        let rel = dir.strip_prefix(&root).unwrap_or(dir);
        names.insert(id, name.to_owned());
        dirs.insert(id, rel.to_string_lossy().into_owned());
    }
    let mut deps: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for node in metadata["resolve"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let Some(id) = node["id"].as_str().filter(|id| ids.contains(id)) else {
            continue;
        };
        let entry = deps.entry(id).or_default();
        for d in node["deps"].as_array().into_iter().flatten() {
            if let Some(name) = d["pkg"].as_str().and_then(|p| names.get(p)) {
                entry.insert(name.clone());
            }
        }
    }
    Ok(Graph {
        members: names
            .iter()
            .map(|(id, name)| Member {
                name: name.clone(),
                dir: dirs[id].clone(),
                deps: deps.remove(id).unwrap_or_default(),
            })
            .collect(),
    })
}

/// The member whose directory holds `file` (the deepest one). A root
/// package (an empty directory) owns nothing: its files reach the whole
/// workspace.
fn owner<'g>(file: &str, graph: &'g Graph) -> Option<&'g Member> {
    graph
        .members
        .iter()
        .filter(|m| {
            !m.dir.is_empty()
                && file
                    .strip_prefix(m.dir.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|m| m.dir.len())
}

/// Why `changed` needs the whole workspace tested regardless of the graph:
/// an empty diff, the root `Cargo.toml`, `Cargo.lock` or `.config/`.
pub fn workspace_wide(changed: &[String]) -> Option<String> {
    if changed.is_empty() {
        return Some("no changed files against the main branch".into());
    }
    changed.iter().find_map(|file| {
        if file == "Cargo.toml" || file == "Cargo.lock" {
            Some(format!("{file} changed"))
        } else if file.starts_with(".config/") {
            Some(format!("{file} changed (cargo/nextest config)"))
        } else {
            None
        }
    })
}

/// A changeset (`.changes/*`): read only by `scripts/version.py` at release.
fn is_changeset(file: &str) -> bool {
    file.starts_with(".changes/")
}

/// What a change to `changed` (paths relative to the workspace root) needs
/// tested.
pub fn scope_for(changed: &[String], graph: &Graph) -> Scope {
    let workspace = |reason: String| Scope::Workspace { reason };
    if let Some(reason) = workspace_wide(changed) {
        return workspace(reason);
    }
    let mut why = BTreeMap::new();
    let mut queue = VecDeque::new();
    for file in changed {
        if is_changeset(file) {
            continue;
        }
        let Some(member) = owner(file, graph) else {
            return workspace(format!("{file} is outside every workspace crate"));
        };
        let own_manifest = file
            .strip_prefix(member.dir.as_str())
            .is_some_and(|rest| rest == "/Cargo.toml");
        if !file.ends_with(".rs") && !own_manifest {
            return workspace(format!(
                "{file} is not Rust source; other crates may read it (include_str!)"
            ));
        }
        if why
            .insert(member.name.clone(), "changed".to_owned())
            .is_none()
        {
            queue.push_back(member.name.clone());
        }
    }
    while let Some(name) = queue.pop_front() {
        for m in &graph.members {
            if m.deps.contains(&name) && !why.contains_key(&m.name) {
                why.insert(m.name.clone(), format!("depends on {name}"));
                queue.push_back(m.name.clone());
            }
        }
    }
    Scope::Crates {
        crates: why.keys().cloned().collect(),
        why,
    }
}

/// The test commands for `scope`: with crates, each `--workspace` becomes
/// `-p a -p b …`; other commands (and those with `--exclude`, which needs
/// `--workspace`), and the workspace scope, stay as they are. An empty crates
/// scope runs nothing: dropping `--workspace` from a command would test the
/// whole workspace instead (cargo's default members).
pub fn apply_scope(commands: &[Vec<String>], scope: &Scope) -> Vec<Vec<String>> {
    let Scope::Crates { crates, .. } = scope else {
        return commands.to_vec();
    };
    if crates.is_empty() {
        return Vec::new();
    }
    commands
        .iter()
        .map(|command| {
            // cargo rejects `--exclude` without `--workspace`.
            let excludes = command.iter().any(|a| a == "--exclude");
            command
                .iter()
                .flat_map(|arg| {
                    if arg == "--workspace" && !excludes {
                        crates
                            .iter()
                            .flat_map(|c| ["-p".to_owned(), c.clone()])
                            .collect()
                    } else {
                        vec![arg.clone()]
                    }
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, dir: &str, deps: &[&str]) -> Member {
        Member {
            name: name.into(),
            dir: dir.into(),
            deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        }
    }

    /// pdh-gui → pdh-client → pdh-protocol; pdh-daemon → pdh-protocol.
    fn graph() -> Graph {
        Graph {
            members: vec![
                member("pdh-protocol", "crates/pdh-protocol", &[]),
                member("pdh-client", "crates/pdh-client", &["pdh-protocol"]),
                member("pdh-gui", "clients/gui", &["pdh-client"]),
                member("pdh-daemon", "crates/pdh-daemon", &["pdh-protocol"]),
            ],
        }
    }

    fn files(f: &[&str]) -> Vec<String> {
        f.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_leaf_crate_runs_alone() {
        let scope = scope_for(&files(&["clients/gui/src/main.rs"]), &graph());
        let Scope::Crates { crates, why } = scope else {
            panic!("{scope:?}")
        };
        assert_eq!(crates, ["pdh-gui"]);
        assert_eq!(why["pdh-gui"], "changed");
    }

    #[test]
    fn a_shared_crate_pulls_in_its_reverse_dependencies() {
        let scope = scope_for(&files(&["crates/pdh-protocol/src/lib.rs"]), &graph());
        let Scope::Crates { crates, why } = scope else {
            panic!("{scope:?}")
        };
        assert_eq!(
            crates,
            ["pdh-client", "pdh-daemon", "pdh-gui", "pdh-protocol"]
        );
        assert_eq!(why["pdh-protocol"], "changed");
        assert_eq!(why["pdh-client"], "depends on pdh-protocol");
        assert_eq!(why["pdh-daemon"], "depends on pdh-protocol");
        assert_eq!(why["pdh-gui"], "depends on pdh-client");
    }

    #[test]
    fn workspace_wide_files_fall_back_with_a_reason() {
        for file in [
            "Cargo.lock",
            "Cargo.toml",
            ".config/nextest.toml",
            "docs/x.md",
        ] {
            let changed = files(&["crates/pdh-daemon/src/lib.rs", file]);
            match scope_for(&changed, &graph()) {
                Scope::Workspace { reason } => assert!(reason.contains(file), "{reason}"),
                other => panic!("{file}: {other:?}"),
            }
        }
        assert!(matches!(scope_for(&[], &graph()), Scope::Workspace { .. }));
        // A crate's own manifest is just a change to that crate.
        assert!(matches!(
            scope_for(&files(&["clients/gui/Cargo.toml"]), &graph()),
            Scope::Crates { .. }
        ));
        // A root package owns no files: they reach the whole workspace.
        let mut rooted = graph();
        rooted.members.push(member("root", "", &[]));
        assert!(matches!(
            scope_for(&files(&["src/main.rs"]), &rooted),
            Scope::Workspace { .. }
        ));
        assert!(matches!(
            scope_for(&files(&["clients/gui/src/main.rs"]), &rooted),
            Scope::Crates { .. }
        ));
        assert_eq!(workspace_wide(&files(&["docs/x.md"])), None);
    }

    #[test]
    fn non_rust_files_in_a_crate_reach_the_whole_workspace() {
        // pdh-templates include_str!s pdh-wit's core.wit without depending on it.
        let mut g = graph();
        g.members.push(member("pdh-wit", "crates/pdh-wit", &[]));
        let file = "crates/pdh-wit/wit/core.wit";
        match scope_for(&files(&[file]), &g) {
            Scope::Workspace { reason } => {
                assert!(reason.contains(file), "{reason}");
                assert!(reason.contains("include_str!"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        // A nested Cargo.toml that is not the member's own is not exempt.
        assert!(matches!(
            scope_for(&files(&["clients/gui/fixtures/Cargo.toml"]), &graph()),
            Scope::Workspace { .. }
        ));
    }

    #[test]
    fn workspace_flags_become_package_flags() {
        let commands = vec![
            files(&["cargo", "nextest", "run", "--workspace"]),
            files(&["cargo", "test", "--doc", "-p", "x"]),
            files(&["cargo", "test", "--workspace", "--exclude", "y"]),
        ];
        let scope = scope_for(&files(&["clients/gui/src/a.rs"]), &graph());
        assert_eq!(
            apply_scope(&commands, &scope),
            vec![
                files(&["cargo", "nextest", "run", "-p", "pdh-gui"]),
                files(&["cargo", "test", "--doc", "-p", "x"]),
                files(&["cargo", "test", "--workspace", "--exclude", "y"]),
            ]
        );
        let all = Scope::Workspace {
            reason: "asked".into(),
        };
        assert_eq!(apply_scope(&commands, &all), commands);
    }

    #[test]
    fn changesets_scope_nothing() {
        // Beside a crate change, a changeset adds nothing.
        let changed = files(&[".changes/x.md", "clients/gui/src/main.rs"]);
        let Scope::Crates { crates, .. } = scope_for(&changed, &graph()) else {
            panic!("not scoped")
        };
        assert_eq!(crates, ["pdh-gui"]);
        // Only changesets: an empty scope, and no command runs (not a
        // `cargo nextest run` without `--workspace`, which tests everything).
        let only = scope_for(&files(&[".changes/x.md", ".changes/README.md"]), &graph());
        assert_eq!(
            only,
            Scope::Crates {
                crates: vec![],
                why: BTreeMap::new()
            }
        );
        let commands = vec![
            files(&["cargo", "nextest", "run", "--workspace"]),
            files(&["cargo", "test", "--workspace", "--exclude", "y"]),
        ];
        assert!(apply_scope(&commands, &only).is_empty());
        // Other files beside changesets still reach the workspace.
        assert!(matches!(
            scope_for(&files(&[".changes/x.md", "docs/x.md"]), &graph()),
            Scope::Workspace { .. }
        ));
        // Only a `.changes/` prefix counts.
        assert!(matches!(
            scope_for(&files(&["crates/pdh-daemon/.changes/x.md"]), &graph()),
            Scope::Workspace { .. }
        ));
    }

    #[test]
    fn metadata_gives_members_and_internal_deps() {
        let metadata = json!({
            "workspace_root": "/w",
            "workspace_members": ["a 0.1", "b 0.1"],
            "packages": [
                { "id": "a 0.1", "name": "a", "manifest_path": "/w/crates/a/Cargo.toml" },
                { "id": "b 0.1", "name": "b", "manifest_path": "/w/clients/b/Cargo.toml" },
                { "id": "serde 1", "name": "serde", "manifest_path": "/reg/serde/Cargo.toml" },
            ],
            "resolve": { "nodes": [
                { "id": "a 0.1", "deps": [{ "pkg": "serde 1" }] },
                { "id": "b 0.1", "deps": [{ "pkg": "a 0.1" }, { "pkg": "serde 1" }] },
            ] },
        });
        assert_eq!(
            graph_from_metadata(&metadata).unwrap(),
            Graph {
                members: vec![
                    member("a", "crates/a", &[]),
                    member("b", "clients/b", &["a"]),
                ]
            }
        );
    }

    #[test]
    fn changed_files_are_relative_to_the_merge_base() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let sh = |d: &Path, script: &str| {
            let ok = std::process::Command::new("sh")
                .args(["-c", script])
                .current_dir(d)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok, "{script}");
        };
        sh(
            &repo,
            "git init -q -b main && mkdir -p crates/a && echo 1 > crates/a/x \
             && seq 1 20 > crates/a/y && git add . \
             && git commit -qm init && git worktree add -q -b work ../wt",
        );
        let wt = dir.path().join("wt");
        sh(
            &wt,
            "mkdir -p docs crates/b && echo d > docs/x.md && echo 2 > crates/a/x \
             && git mv crates/a/y crates/b/y && git add . && git commit -qm w",
        );
        // main moves on too: its changes are not the worktree's.
        sh(&repo, "echo m > other && git add other && git commit -qm m");
        let commit = crate::git::git(&wt, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(
            changed_files(&repo, &wt, commit.trim()).unwrap(),
            // The move counts on both sides.
            ["crates/a/x", "crates/a/y", "crates/b/y", "docs/x.md"]
        );
    }
}
