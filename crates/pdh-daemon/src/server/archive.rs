//! Archived sessions (ADR 0036): `sessions/<id>/archived` marks one. It
//! stays on disk (its log, blobs and search index), but `session.list`
//! skips it, attaching refuses it, and nothing reads its log at startup.
//! Sessions without activity for `archive_after_days` (Settings → General,
//! 14 by default, 0 never) archive themselves; a running or waiting one,
//! a subagent (it goes with its parent) and the main session never do.

use std::path::Path;

use pdh_protocol as proto;
use serde::{Deserialize, Serialize};

use super::sessions::Sessions;
use crate::DaemonError;

/// The marker file's name in a session's folder.
pub const MARKER: &str = "archived";

/// Days without activity before a session archives itself, by default.
pub const DEFAULT_AFTER_DAYS: u32 = 14;

/// When the daemon first looks for expired sessions.
pub const FIRST_SWEEP: std::time::Duration = std::time::Duration::from_secs(60);

/// How often the daemon looks for expired sessions.
pub const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

/// What the marker holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Marker {
    pub at: String,
    pub by: String,
}

/// The marker of a session folder, if it is archived. A marker that does
/// not parse still archives it.
pub fn marker(dir: &Path) -> Option<Marker> {
    let text = std::fs::read_to_string(dir.join(MARKER)).ok()?;
    Some(serde_json::from_str(&text).unwrap_or(Marker {
        at: String::new(),
        by: "user".into(),
    }))
}

pub fn is_archived(dir: &Path) -> bool {
    dir.join(MARKER).is_file()
}

impl Sessions {
    /// Settings' `archive_after_days`, else [`DEFAULT_AFTER_DAYS`].
    pub fn archive_after_days(&self) -> u32 {
        crate::user_settings::UserSettings::load_or_default(&self.config.home)
            .and_then(|s| s.archive_after_days)
            .unwrap_or(DEFAULT_AFTER_DAYS)
    }

    /// Archives expired sessions now and every [`SWEEP_EVERY`] until `stop`.
    /// The first sweep waits a minute: startup (a takeover resuming its
    /// sessions, clients listing them) goes first.
    pub async fn sweep(self: std::sync::Arc<Self>, stop: tokio_util::sync::CancellationToken) {
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(FIRST_SWEEP) => {}
        }
        loop {
            let archived = self.archive_expired(self.archive_after_days()).await;
            if !archived.is_empty() {
                tracing::info!(sessions = archived.len(), "archived expired sessions");
            }
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(SWEEP_EVERY) => {}
            }
        }
    }

    /// `session.archive`: marks `id` and its subagent sessions archived,
    /// closing those loaded. Refuses a session (or subagent) with a turn
    /// running or an approval waiting, and the main session.
    pub async fn archive(
        &self,
        id: &str,
        by: &str,
    ) -> Result<proto::ArchiveChange, proto::RpcError> {
        let dir = self.dir(id)?;
        if !dir.join("session.jsonl").is_file() {
            return Err(proto::RpcError::new(
                proto::code::NO_SUCH_SESSION,
                format!("no session {id}"),
            ));
        }
        if self.find_main().as_deref() == Some(id) {
            return Err(proto::RpcError::new(
                proto::code::FAILED,
                "the main session is not archived",
            ));
        }
        self.refuse_global(id, "archived")?;
        let mut ids = vec![id.to_owned()];
        ids.extend(self.descendants(id));
        for one in &ids {
            if let Some(running) = self.get(one).await
                && (running.turn_running() || !running.pending().is_empty())
            {
                return Err(proto::RpcError::new(
                    proto::code::BUSY,
                    format!("session {one} is busy; archive it once its turn ends"),
                ));
            }
        }
        let marker = Marker {
            at: chrono::Utc::now().to_rfc3339(),
            by: by.to_owned(),
        };
        let text = serde_json::to_string(&marker).unwrap_or_default();
        let mut changed = Vec::new();
        for one in ids {
            let dir = self.dir(&one)?;
            if is_archived(&dir) {
                continue;
            }
            self.close(&one).await.map_err(failed)?;
            std::fs::write(dir.join(MARKER), &text)
                .map_err(|e| failed(DaemonError::Profile(format!("{}: {e}", dir.display()))))?;
            changed.push(one);
        }
        tracing::info!(%id, %by, sessions = changed.len(), "archived");
        Ok(proto::ArchiveChange { sessions: changed })
    }

    /// `session.unarchive`: `id` and its subagent sessions are listed again.
    pub fn unarchive(&self, id: &str) -> Result<proto::ArchiveChange, proto::RpcError> {
        let dir = self.dir(id)?;
        if !dir.join("session.jsonl").is_file() {
            return Err(proto::RpcError::new(
                proto::code::NO_SUCH_SESSION,
                format!("no session {id}"),
            ));
        }
        let mut ids = vec![id.to_owned()];
        ids.extend(self.descendants(id));
        let mut changed = Vec::new();
        for one in ids {
            let marker = self.dir(&one)?.join(MARKER);
            match std::fs::remove_file(&marker) {
                Ok(()) => changed.push(one),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(failed(DaemonError::Profile(format!(
                        "{}: {e}",
                        marker.display()
                    ))));
                }
            }
        }
        tracing::info!(%id, sessions = changed.len(), "unarchived");
        Ok(proto::ArchiveChange { sessions: changed })
    }

    /// `session.archived`: archived sessions, most recently active first.
    pub fn archived(
        self: &std::sync::Arc<Self>,
        req: &proto::SessionArchivedList,
    ) -> Vec<proto::ArchivedSession> {
        let limit = req.limit.unwrap_or(200);
        let query = req
            .query
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty());
        let Ok(entries) = std::fs::read_dir(self.sessions_dir()) else {
            return Vec::new();
        };
        let mut out: Vec<proto::ArchivedSession> = entries
            .flatten()
            .filter_map(|entry| {
                let dir = entry.path();
                let marker = marker(&dir)?;
                let info = self.info_of(&dir, &entry.file_name().to_string_lossy())?;
                Some(proto::ArchivedSession {
                    info,
                    archived_at: marker.at,
                    by: marker.by,
                    hits: Vec::new(),
                })
            })
            .collect();
        if let Some(query) = query {
            let needle = query.to_lowercase();
            let named = |a: &proto::ArchivedSession| {
                let i = &a.info;
                i.session_id.to_lowercase().contains(&needle)
                    || i.title
                        .as_deref()
                        .is_some_and(|t| t.to_lowercase().contains(&needle))
                    || i.workspace
                        .as_deref()
                        .is_some_and(|w| w.to_string_lossy().to_lowercase().contains(&needle))
            };
            let ids: Vec<String> = out.iter().map(|a| a.info.session_id.clone()).collect();
            let mut hits = self.search_in(&ids, query, limit);
            out.retain_mut(|a| {
                let mine: Vec<proto::SearchHit> = hits
                    .extract_if(.., |h| h.session_id == a.info.session_id)
                    .take(5)
                    .collect();
                a.hits = mine;
                named(a) || !a.hits.is_empty()
            });
        }
        out.sort_by(|a, b| b.info.updated.cmp(&a.info.updated));
        out.truncate(limit);
        out
    }

    /// Archives every top-level session idle for more than `days` days
    /// (none for 0). Returns the ids archived.
    pub async fn archive_expired(&self, days: u32) -> Vec<String> {
        if days == 0 {
            return Vec::new();
        }
        self.archive_idle_since(chrono::Utc::now() - chrono::Duration::days(i64::from(days)))
            .await
    }

    /// Archives every top-level session whose last event is before
    /// `cutoff`, unless a turn runs or waits in it, or it is the main
    /// session. Returns the ids archived (subagent sessions included).
    pub async fn archive_idle_since(&self, cutoff: chrono::DateTime<chrono::Utc>) -> Vec<String> {
        let main = self.find_main();
        let mut archived = Vec::new();
        for info in self.list().await {
            let expired = self
                .last_active(&info.session_id)
                .and_then(|u| chrono::DateTime::parse_from_rfc3339(&u).ok())
                .is_some_and(|u| u < cutoff);
            let resting = info.state != proto::SessionState::Running
                && info.state != proto::SessionState::Waiting
                && info.doing.is_none();
            if !expired
                || !resting
                || info.parent.is_some()
                || main.as_deref() == Some(info.session_id.as_str())
            {
                continue;
            }
            match self.archive(&info.session_id, "auto").await {
                Ok(change) => archived.extend(change.sessions),
                Err(error) => {
                    tracing::debug!(id = %info.session_id, %error.message, "not archived");
                }
            }
        }
        archived
    }
}

fn failed(error: DaemonError) -> proto::RpcError {
    proto::RpcError::new(proto::code::FAILED, error.to_string())
}
