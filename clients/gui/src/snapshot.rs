//! Transcript snapshots: the compact log of the few sessions viewed last,
//! in `$PDH_HOME/gui-cache/<id>.jsonl`, so a cold start draws the chat it
//! reopens before the daemon answers, and attaches from where it ended.
//!
//! A file is a header line `{"version":1,"session_id":..,"next_seq":..}`
//! then one event per line.

use std::path::{Path, PathBuf};

use pdh_client::pdh_protocol::Event;
use serde::{Deserialize, Serialize};

/// Sessions (most recently viewed) whose snapshot is kept.
pub const KEEP: usize = 3;

/// Sessions besides the current one whose events stay in memory (most
/// recently viewed or read first); older ones drop theirs.
pub const STORES: usize = 6;

/// A session's events above this (serialized) are not kept.
pub const CAP: usize = 8 * 1024 * 1024;

const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Header {
    version: u32,
    session_id: String,
    next_seq: u64,
}

/// One session's events as received (a peek or a snapshot, then live
/// ones), and about how many bytes they take serialized.
#[derive(Debug, Clone, Default)]
pub struct Store {
    pub events: Vec<Event>,
    pub bytes: usize,
}

impl Store {
    /// Adds `events`; false once the store is above [`CAP`] (drop it).
    pub fn extend<'a>(&mut self, events: impl IntoIterator<Item = &'a Event>) -> bool {
        for e in events {
            if self.events.last().is_some_and(|l| e.seq <= l.seq) {
                continue;
            }
            self.bytes += serde_json::to_string(e).map_or(0, |s| s.len() + 1);
            if self.bytes > CAP {
                return false;
            }
            self.events.push(e.clone());
        }
        true
    }
}

/// A snapshot to write: the session, where its attach goes on, its events.
pub type Snapshot = (String, u64, Vec<Event>);

pub fn dir(home: &Path) -> PathBuf {
    home.join("gui-cache")
}

fn path(home: &Path, id: &str) -> Option<PathBuf> {
    // An id is a file name, never a path.
    if id.is_empty() || id.contains(['/', '\\']) || id.starts_with('.') {
        return None;
    }
    Some(dir(home).join(format!("{id}.jsonl")))
}

/// Writes one snapshot through a temporary file.
fn write(home: &Path, (id, next_seq, events): &Snapshot) -> std::io::Result<()> {
    let Some(path) = path(home, id) else {
        return Ok(());
    };
    let header = Header {
        version: VERSION,
        session_id: id.clone(),
        next_seq: *next_seq,
    };
    let mut text = serde_json::to_string(&header).map_err(std::io::Error::other)?;
    text.push('\n');
    for e in events {
        text.push_str(&serde_json::to_string(e).map_err(std::io::Error::other)?);
        text.push('\n');
    }
    // Unique per write, so concurrent writes never share (or sweep) one.
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("jsonl.{}-{n}.tmp", std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)
}

/// Writes `snapshots` and removes every other snapshot in the directory
/// (a `.tmp` file is another write in progress and is left alone).
pub fn write_all(home: &Path, snapshots: &[Snapshot]) {
    let dir = dir(home);
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let mut kept = Vec::new();
    for s in snapshots {
        if write(home, s).is_ok() {
            kept.push(format!("{}.jsonl", s.0));
        }
    }
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".tmp") && !kept.contains(&name) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// `id`'s snapshot: where to attach from and its events; `None` when
/// missing, unreadable, of another version or of another session.
pub fn load(home: &Path, id: &str) -> Option<(u64, Vec<Event>)> {
    let text = std::fs::read_to_string(path(home, id)?).ok()?;
    let mut lines = text.lines();
    let header: Header = serde_json::from_str(lines.next()?).ok()?;
    if header.version != VERSION || header.session_id != id {
        return None;
    }
    let events = lines
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<Vec<Event>, _>>()
        .ok()?;
    Some((header.next_seq, events))
}

/// Removes `id`'s snapshot.
pub fn remove(home: &Path, id: &str) {
    if let Some(p) = path(home, id) {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use serde_json::json;

    fn home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pdh-gui-snap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn event(seq: u64, text: &str) -> Event {
        let line = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/sessions/phase3-mock/session.jsonl"),
        )
        .unwrap();
        let mut e: Event = serde_json::from_str(line.lines().next().unwrap()).unwrap();
        e.seq = seq;
        e.topic = "session.user".into();
        e.payload = json!({ "text": text });
        e
    }

    #[test]
    fn a_snapshot_roundtrips_and_others_are_removed() {
        let h = home("roundtrip");
        std::fs::create_dir_all(dir(&h)).unwrap();
        std::fs::write(dir(&h).join("old.jsonl"), "x").unwrap();
        let events = vec![event(0, "a"), event(1, "b")];
        write_all(&h, &[("s".into(), 2, events.clone())]);
        assert_eq!(load(&h, "s"), Some((2, events)));
        assert!(!dir(&h).join("old.jsonl").exists(), "others removed");
        std::fs::write(dir(&h).join("t.jsonl.1-0.tmp"), "x").unwrap();
        write_all(&h, &[("s".into(), 2, load(&h, "s").unwrap().1)]);
        assert!(
            dir(&h).join("t.jsonl.1-0.tmp").exists(),
            "another write's temporary file is kept"
        );
        assert_eq!(load(&h, "missing"), None);
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn a_header_of_another_session_is_ignored() {
        let h = home("mismatch");
        write_all(&h, &[("s".into(), 1, vec![event(0, "a")])]);
        std::fs::rename(dir(&h).join("s.jsonl"), dir(&h).join("t.jsonl")).unwrap();
        assert_eq!(load(&h, "t"), None);
        assert_eq!(path(&h, "../x"), None, "never a path");
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn a_store_above_the_cap_is_dropped() {
        let mut store = Store::default();
        assert!(store.extend(&[event(0, "a"), event(1, "b")]));
        assert!(store.extend(&[event(1, "b")]), "seen ones are skipped");
        assert_eq!(store.events.len(), 2);
        let big = event(2, &"x".repeat(CAP));
        assert!(!store.extend(&[big]));
    }
}
