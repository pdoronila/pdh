//! `$PDH_HOME/workspaces.json` (ADR 0039): the named project folders PDH
//! remembers. Sessions live inside one. Paths are absolute and unique, names
//! are unique (a clash gets a `-2` suffix). The file is written whole,
//! atomically. When it is read and does not exist, it is filled from the
//! folders of the existing top-level sessions.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use pdh_protocol::SessionInfo;
use serde::{Deserialize, Serialize};

use crate::DaemonError;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub name: String,
    pub path: PathBuf,
    /// RFC 3339.
    pub added: String,
}

/// One writer at a time (read, change, write).
static LOCK: Mutex<()> = Mutex::new(());

pub fn file(home: &Path) -> PathBuf {
    home.join("workspaces.json")
}

fn err(e: impl std::fmt::Display) -> DaemonError {
    DaemonError::Profile(format!("workspaces.json: {e}"))
}

/// The stored list; `None` when the file does not exist yet.
pub fn load(home: &Path) -> Result<Option<Vec<Workspace>>, DaemonError> {
    match std::fs::read_to_string(file(home)) {
        Ok(text) => serde_json::from_str(&text).map(Some).map_err(err),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(err(e)),
    }
}

/// Writes the list: a temp file, then a rename.
pub fn save(home: &Path, list: &[Workspace]) -> Result<(), DaemonError> {
    std::fs::create_dir_all(home).map_err(err)?;
    let text = serde_json::to_string_pretty(list).map_err(err)?;
    let tmp = home.join(".workspaces.json.tmp");
    std::fs::write(&tmp, text).map_err(err)?;
    std::fs::rename(&tmp, file(home)).map_err(err)
}

/// A path without trailing slashes, `.` parts or resolvable `..` parts.
pub fn normal(path: &Path) -> PathBuf {
    pdh_protocol::clean_path(path)
}

/// The workspaces the top-level sessions in `sessions` imply (no parent,
/// role not main/global, an existing folder), oldest activity first.
pub fn seed(sessions: &[SessionInfo]) -> Vec<Workspace> {
    let mut top: Vec<&SessionInfo> = sessions
        .iter()
        .filter(|s| s.parent.is_none())
        .filter(|s| !matches!(s.role.as_deref(), Some("main" | "main-previous" | "global")))
        .collect();
    top.sort_by(|a, b| a.updated.cmp(&b.updated));
    let mut list = Vec::new();
    for s in top {
        let Some(path) = s.workspace.as_deref().map(normal) else {
            continue;
        };
        if path.is_absolute() && path.is_dir() {
            let _ = add_to(&mut list, &path, None);
        }
    }
    list
}

/// Runs `change` on the list (seeded from `sessions` when the file is
/// missing) and saves what it leaves.
pub fn edit<T>(
    home: &Path,
    sessions: &[SessionInfo],
    change: impl FnOnce(&mut Vec<Workspace>) -> Result<T, DaemonError>,
) -> Result<T, DaemonError> {
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let (mut list, existed) = match load(home)? {
        Some(list) => (list, true),
        None => (seed(sessions), false),
    };
    let before = list.clone();
    let out = change(&mut list)?;
    if !existed || list != before {
        save(home, &list)?;
    }
    Ok(out)
}

fn unique_name(list: &[Workspace], base: &str) -> String {
    let taken = |n: &str| list.iter().any(|w| w.name == n);
    if !taken(base) {
        return base.to_owned();
    }
    (2..)
        .map(|i| format!("{base}-{i}"))
        .find(|n| !taken(n))
        .unwrap_or_else(|| base.to_owned())
}

fn dir_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn add_to(
    list: &mut Vec<Workspace>,
    path: &Path,
    name: Option<&str>,
) -> Result<Workspace, DaemonError> {
    if let Some(w) = list.iter().find(|w| w.path == path) {
        return Ok(w.clone());
    }
    let base = name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map_or_else(|| dir_name(path), str::to_owned);
    let w = Workspace {
        name: unique_name(list, &base),
        path: path.to_owned(),
        added: chrono::Utc::now().to_rfc3339(),
    };
    list.push(w.clone());
    Ok(w)
}

/// Adds `path` (absolute, an existing folder). Already listed: the entry as
/// it is.
pub fn add(
    list: &mut Vec<Workspace>,
    path: &Path,
    name: Option<&str>,
) -> Result<Workspace, DaemonError> {
    if !path.is_absolute() {
        return Err(err(format!("{} is not an absolute path", path.display())));
    }
    if !path.is_dir() {
        return Err(err(format!("{} is not a folder", path.display())));
    }
    add_to(list, &normal(path), name)
}

/// Adds `path` when it is a folder not on the list; whether it changed.
pub fn ensure(list: &mut Vec<Workspace>, path: &Path) -> bool {
    let path = normal(path);
    if !path.is_absolute() || !path.is_dir() || list.iter().any(|w| w.path == path) {
        return false;
    }
    add_to(list, &path, None).is_ok()
}

pub fn rename(list: &mut [Workspace], path: &Path, name: &str) -> Result<Workspace, DaemonError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(err("a workspace needs a name"));
    }
    let path = normal(path);
    let at = list
        .iter()
        .position(|w| w.path == path)
        .ok_or_else(|| err(format!("{} is not a workspace", path.display())))?;
    if list.iter().any(|w| w.name == name && w.path != path) {
        return Err(err(format!("a workspace is already named {name}")));
    }
    list[at].name = name.to_owned();
    Ok(list[at].clone())
}

/// Takes `path` off the list; whether it was there.
pub fn remove(list: &mut Vec<Workspace>, path: &Path) -> bool {
    let path = normal(path);
    let n = list.len();
    list.retain(|w| w.path != path);
    list.len() != n
}

/// `name_or_path` as a folder: a workspace's name, else the path itself.
pub fn resolve(list: &[Workspace], name_or_path: &str) -> PathBuf {
    match list.iter().find(|w| w.name == name_or_path) {
        Some(w) if !Path::new(name_or_path).is_absolute() => w.path.clone(),
        _ => PathBuf::from(name_or_path),
    }
}

/// `list` with each workspace's session counts, as clients see it.
pub fn info(list: &[Workspace], sessions: &[SessionInfo]) -> Vec<pdh_protocol::WorkspaceInfo> {
    list.iter()
        .map(|w| {
            let here: Vec<&SessionInfo> = sessions
                .iter()
                .filter(|s| s.parent.is_none())
                .filter(|s| !matches!(s.role.as_deref(), Some("main" | "main-previous" | "global")))
                .filter(|s| s.workspace.as_deref().map(normal).as_deref() == Some(w.path.as_path()))
                .collect();
            pdh_protocol::WorkspaceInfo {
                name: w.name.clone(),
                path: w.path.clone(),
                added: w.added.clone(),
                sessions: here.len() as u64,
                active: here
                    .iter()
                    .filter(|s| {
                        matches!(
                            s.state,
                            pdh_protocol::SessionState::Running
                                | pdh_protocol::SessionState::Waiting
                        )
                    })
                    .count() as u64,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, ws: &Path, parent: Option<&str>, role: Option<&str>) -> SessionInfo {
        SessionInfo {
            session_id: id.into(),
            title: None,
            profile: None,
            workspace: Some(ws.to_owned()),
            state: pdh_protocol::SessionState::Stopped,
            head: None,
            updated: Some(format!("2026-01-0{id}T00:00:00Z")),
            turns: 0,
            forked_from: None,
            parent: parent.map(str::to_owned),
            doing: None,
            ended: None,
            outcome: None,
            role: role.map(str::to_owned),
            delegated_by: None,
        }
    }

    #[test]
    fn workspace_names_and_paths_are_unique() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("x/app"), tmp.path().join("y/app"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let mut list = Vec::new();
        assert_eq!(add(&mut list, &a, None).unwrap().name, "app");
        assert_eq!(add(&mut list, &b, None).unwrap().name, "app-2");
        // The same folder again: the entry as it is.
        assert_eq!(add(&mut list, &a, Some("other")).unwrap().name, "app");
        assert_eq!(list.len(), 2);
        assert!(add(&mut list, &tmp.path().join("nope"), None).is_err());
        assert!(add(&mut list, Path::new("rel"), None).is_err());
    }

    #[test]
    fn workspace_paths_are_cleaned() {
        assert_eq!(normal(Path::new("/a/b/")), Path::new("/a/b"));
        assert_eq!(normal(Path::new("/a/./b//c")), Path::new("/a/b/c"));
        assert_eq!(normal(Path::new("/a/x/../b")), Path::new("/a/b"));
        assert_eq!(normal(Path::new("/../a")), Path::new("/a"));
        assert_eq!(normal(Path::new("./rel/./p/")), Path::new("rel/p"));
        assert_eq!(normal(Path::new("../up")), Path::new("../up"));
    }

    #[test]
    fn workspace_ensure_cleans_and_skips_relative_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("app");
        std::fs::create_dir_all(&dir).unwrap();
        let mut list = Vec::new();
        let messy = tmp.path().join("./app/");
        assert!(ensure(&mut list, &messy));
        assert_eq!(list[0].path, dir);
        // The same folder, spelled differently, is not added twice.
        assert!(!ensure(&mut list, &tmp.path().join("x/../app")));
        // A relative path is skipped (the caller makes it absolute first).
        assert!(!ensure(&mut list, Path::new("app")));
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn workspace_rename_and_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let mut list = Vec::new();
        add(&mut list, &a, None).unwrap();
        add(&mut list, &b, None).unwrap();
        assert_eq!(rename(&mut list, &a, "Alpha").unwrap().name, "Alpha");
        assert!(rename(&mut list, &b, "Alpha").is_err());
        assert!(rename(&mut list, &b, " ").is_err());
        assert!(rename(&mut list, &tmp.path().join("zz"), "Z").is_err());
        assert!(remove(&mut list, &a));
        assert!(!remove(&mut list, &a));
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn workspace_seed_takes_top_level_sessions_only() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs: Vec<PathBuf> = ["one", "two", "three", "four"]
            .iter()
            .map(|n| {
                let d = tmp.path().join(n);
                std::fs::create_dir_all(&d).unwrap();
                d
            })
            .collect();
        let sessions = vec![
            session("1", &dirs[0], None, None),
            session("2", &dirs[0], None, None),
            session("3", &dirs[1], Some("1"), None),
            session("4", &dirs[2], None, Some("main")),
            session("5", &dirs[3], None, Some("global")),
            session("6", &tmp.path().join("gone"), None, None),
        ];
        let list = seed(&sessions);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].path, dirs[0]);
        let counted = info(&list, &sessions);
        assert_eq!(counted[0].sessions, 2);
    }

    #[test]
    fn workspace_file_is_seeded_once_then_kept() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        assert!(load(home.path()).unwrap().is_none());
        let sessions = vec![session("1", ws.path(), None, None)];
        edit(home.path(), &sessions, |_| Ok(())).unwrap();
        assert_eq!(load(home.path()).unwrap().unwrap().len(), 1);
        // Removed stays removed: the file exists, so no re-seeding.
        edit(home.path(), &sessions, |l| Ok(remove(l, ws.path()))).unwrap();
        edit(home.path(), &sessions, |_| Ok(())).unwrap();
        assert!(load(home.path()).unwrap().unwrap().is_empty());
    }

    #[test]
    fn workspace_resolve_takes_a_name_or_a_path() {
        let list = vec![Workspace {
            name: "app".into(),
            path: PathBuf::from("/p/app"),
            added: String::new(),
        }];
        assert_eq!(resolve(&list, "app"), PathBuf::from("/p/app"));
        assert_eq!(resolve(&list, "/q/other"), PathBuf::from("/q/other"));
    }

    #[test]
    fn workspace_ensure_adds_existing_folders_once() {
        let tmp = tempfile::tempdir().unwrap();
        let mut list = Vec::new();
        assert!(ensure(&mut list, tmp.path()));
        assert!(!ensure(&mut list, tmp.path()));
        assert!(!ensure(&mut list, &tmp.path().join("missing")));
    }
}
