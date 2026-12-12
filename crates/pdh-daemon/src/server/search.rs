//! `session.search`: what was said, over every session's index. Indexing a
//! home's old sessions takes minutes the first time, so a search never waits
//! for it: it answers from the indexes that are up to date, one worker
//! builds the others (newest first), and `session.search_pending` says how
//! many are left.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use pdh_index::Index;
use pdh_protocol as proto;

use super::sessions::{Sessions, snippet};

/// Log bytes one search indexes itself: what the open sessions gained since
/// the last one, and a small home.
const INLINE: u64 = 4 * 1024 * 1024;

/// The indexes to build.
#[derive(Default)]
pub struct Backlog {
    queue: VecDeque<PathBuf>,
    working: Option<PathBuf>,
    /// Logs that can't be indexed, by their size then: not tried again
    /// until they change.
    failed: HashMap<PathBuf, u64>,
}

impl Backlog {
    pub fn pending(&self) -> usize {
        self.queue.len() + usize::from(self.working.is_some())
    }

    fn has(&self, log: &Path) -> bool {
        self.working.as_deref() == Some(log) || self.queue.iter().any(|q| q == log)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn size(log: &Path) -> u64 {
    log.metadata().map_or(0, |m| m.len())
}

impl Sessions {
    /// Full-text search over the sessions' indexes, best matches first.
    pub fn search(self: &Arc<Self>, query: &str, limit: usize) -> Vec<proto::SearchHit> {
        self.search_where(query, limit, |_| true)
    }

    /// [`Self::search`] over the sessions `ids` names.
    pub(super) fn search_in(
        self: &Arc<Self>,
        ids: &[String],
        query: &str,
        limit: usize,
    ) -> Vec<proto::SearchHit> {
        self.search_where(query, limit, |id| ids.iter().any(|i| i == id))
    }

    /// Sessions whose words a search doesn't find yet.
    pub fn search_pending(&self) -> usize {
        lock(&self.backlog).pending()
    }

    fn search_where(
        self: &Arc<Self>,
        query: &str,
        limit: usize,
        wanted: impl Fn(&str) -> bool,
    ) -> Vec<proto::SearchHit> {
        let Ok(entries) = std::fs::read_dir(self.sessions_dir()) else {
            return Vec::new();
        };
        // Newest first: what is looked for most likely is, and gets indexed
        // first.
        let mut logs: Vec<(std::time::SystemTime, String, PathBuf)> = entries
            .flatten()
            .filter(|e| !super::global::is_global_dir(&e.path()))
            .filter_map(|e| {
                let log = e.path().join("session.jsonl");
                let at = log.metadata().ok()?.modified().ok()?;
                Some((at, e.file_name().to_string_lossy().into_owned(), log))
            })
            .filter(|(_, id, _)| wanted(id))
            .collect();
        logs.sort_by_key(|l| std::cmp::Reverse(l.0));
        let mut hits = Vec::new();
        let mut later = Vec::new();
        let mut inline = INLINE;
        for (_, id, log) in logs {
            let behind = pdh_index::behind(&log);
            if behind > 0 {
                let backlog = lock(&self.backlog);
                if backlog.has(&log) || backlog.failed.get(&log) == Some(&size(&log)) {
                    continue;
                }
                drop(backlog);
                if behind > inline {
                    later.push(log);
                    continue;
                }
                inline -= behind;
            }
            let opened = if behind > 0 {
                // One at a time: two searches would write the same index.
                let _one = lock(&self.indexing);
                Index::open(&log)
            } else {
                Index::open(&log)
            };
            match opened {
                Ok(index) => search_one(&index, &id, query, limit, &mut hits),
                Err(error) => {
                    tracing::warn!(%id, %error, "indexing for search");
                    lock(&self.backlog).failed.insert(log.clone(), size(&log));
                }
            }
        }
        self.index_later(later);
        // FTS5 rank: lower is better.
        hits.sort_by(|a, b| a.rank.total_cmp(&b.rank));
        hits.truncate(limit);
        // Only what is shown is read from the logs.
        for hit in &mut hits {
            let log = self
                .sessions_dir()
                .join(&hit.session_id)
                .join("session.jsonl");
            let event = Index::open(&log).and_then(|i| i.event(hit.seq));
            if let Ok(Some(e)) = event {
                hit.snippet = snippet(&e.payload, query);
            }
        }
        hits
    }

    /// Queues `logs` and starts the worker unless it runs.
    fn index_later(self: &Arc<Self>, logs: Vec<PathBuf>) {
        let mut backlog = lock(&self.backlog);
        for log in logs {
            if !backlog.has(&log) {
                backlog.queue.push_back(log);
            }
        }
        if backlog.working.is_some() {
            return;
        }
        // Taken here, so a second search doesn't start a second worker.
        let Some(first) = backlog.queue.pop_front() else {
            return;
        };
        backlog.working = Some(first.clone());
        let sessions = backlog.pending();
        drop(backlog);
        tracing::info!(sessions, "indexing sessions for search");
        let me = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("search-index".into())
            .spawn(move || work(&me, first));
        if let Err(error) = spawned {
            tracing::warn!(%error, "indexing for search");
            lock(&self.backlog).working = None;
        }
    }
}

/// Builds one index after the other until none is left or the daemon goes.
fn work(sessions: &Weak<Sessions>, first: PathBuf) {
    let mut next = Some(first);
    while let Some(log) = next {
        // Deleted while it waited: nothing to do.
        let failed = log.is_file() && {
            match Index::open(&log) {
                Ok(_) => false,
                Err(error) => {
                    tracing::warn!(log = %log.display(), %error, "indexing for search");
                    true
                }
            }
        };
        let Some(s) = sessions.upgrade() else {
            return;
        };
        let mut backlog = lock(&s.backlog);
        if failed {
            let size = size(&log);
            backlog.failed.insert(log, size);
        }
        next = backlog.queue.pop_front();
        backlog.working = next.clone();
    }
}

fn search_one(
    index: &Index,
    id: &str,
    query: &str,
    limit: usize,
    hits: &mut Vec<proto::SearchHit>,
) {
    let rows = match index.search_ranked(query, limit) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::debug!(%id, %error, "search");
            return;
        }
    };
    for (row, rank) in rows {
        hits.push(proto::SearchHit {
            session_id: id.to_owned(),
            seq: row.seq,
            topic: row.topic,
            ts: row.ts,
            snippet: String::new(),
            rank,
        });
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// A session whose log has `pad` bytes of other text after `word`.
    fn session(home: &Path, id: &str, word: &str, pad: usize) -> PathBuf {
        let dir = home.join("sessions").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("session.jsonl");
        let mut sink = pdh_log::JsonlSink::create(&log, pdh_log::SessionId::new()).unwrap();
        let source = pdh_log::PluginRef::new("t", "0");
        for text in [word.to_owned(), "lorem ".repeat(pad / 6)] {
            let draft = pdh_log::EventDraft::new(
                "session.user",
                source.clone(),
                pdh_log::ScopeId(0),
                serde_json::json!({ "text": text }),
            );
            sink.append(draft).unwrap();
        }
        drop(sink);
        log
    }

    /// A search doesn't wait for old sessions to be indexed: it finds what
    /// is ready, says how many are left, and finds the rest once the one
    /// worker is done. A broken log doesn't keep it busy.
    #[test]
    fn a_search_answers_before_every_session_is_indexed() {
        let home = tempfile::TempDir::new().unwrap();
        let big = INLINE as usize;
        for id in ["a", "b", "c"] {
            session(home.path(), id, "zebracorn", big);
        }
        session(home.path(), "small", "zebracorn", 10);
        let broken = home.path().join("sessions/broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("session.jsonl"), "not json\n").unwrap();
        let s = Sessions::shared(crate::server::DaemonConfig {
            home: home.path().to_owned(),
            token: "t".into(),
            redaction_key: Some([9; 32]),
            safe: false,
            credentials: None,
        });
        let first = s.search("zebracorn", 10);
        assert!(first.iter().any(|h| h.session_id == "small"), "{first:?}");
        assert!(first.len() < 4, "the big ones are not waited for");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while s.search_pending() > 0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(s.search("zebracorn", 10).len(), 4);
        assert_eq!(s.search_pending(), 0, "the broken log is not tried again");
    }
}
