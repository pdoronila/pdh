//! Containers a crashed daemon left behind (docs/adr/0006-sandbox.md).
//!
//! A session destroys its containers when it closes; after a panic, a crash
//! or `kill -9` they stay. At start the daemon removes the ones labelled
//! with its own home ([`pdh_sandbox::home_tag`]) whose session is logged
//! under that home, neither running here nor held open by another process,
//! and records each removal in that session's log as
//! `sandbox.leftover.removed`. Only sessions logged under a home are
//! labelled with it ([`owner_tag`]); a container whose log is missing,
//! unreadable or whose session id is invalid is kept.

use std::path::Path;
use std::time::Duration;

use pdh_log::{EventDraft, JsonlSink, LogError, PluginRef, ScopeId, SessionId};
use pdh_sandbox::Backend;
use serde_json::json;

/// The `pdh.home` owner tag for a session logged at `log`: the tag of
/// `<home>` when `log` is `<home>/sessions/<session>/session.jsonl`, else
/// `None` (eval, replay and test sessions logged elsewhere carry no owner,
/// so no daemon's sweep ever removes their containers).
pub fn owner_tag(log: &Path, session: &str) -> Option<String> {
    if log.file_name()? != "session.jsonl" {
        return None;
    }
    let dir = log.parent()?;
    if dir.file_name()? != session {
        return None;
    }
    let sessions = dir.parent()?;
    if sessions.file_name()? != "sessions" {
        return None;
    }
    Some(pdh_sandbox::home_tag(sessions.parent()?))
}

/// One container the sweep tried to remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    pub sandbox_id: String,
    pub session: String,
    /// Why the backend could not remove it (the sweep went on).
    pub error: Option<String>,
}

/// Removes `backend`'s leftover containers of `home`: those labelled with
/// its tag whose session id is valid, `live` does not report, and whose
/// log exists under `home` and no other writer holds. Anything uncertain
/// keeps the container. Best effort: failures are reported, never returned.
pub async fn remove_leftovers(
    backend: &dyn Backend,
    backend_name: &str,
    home: &Path,
    live: impl Fn(&str) -> bool,
) -> Vec<Removed> {
    let containers = match backend.labelled().await {
        Ok(c) => c,
        Err(error) => {
            tracing::warn!(%error, backend = backend_name, "listing sandboxes for leftovers");
            return Vec::new();
        }
    };
    let tag = pdh_sandbox::home_tag(home);
    let mut removed = Vec::new();
    for c in containers {
        if c.home.as_deref() != Some(tag.as_str()) || live(&c.session) {
            continue;
        }
        // The label becomes a path below: only a real session id may.
        let Ok(id) = c.session.parse::<uuid::Uuid>() else {
            tracing::warn!(id = %c.id, session = %c.session, "sandbox with an invalid session label; keeping it");
            continue;
        };
        let log = home
            .join("sessions")
            .join(SessionId(id).to_string())
            .join("session.jsonl");
        if !log.is_file() {
            // Not a session of this home's (or its log is gone): it may be
            // alive elsewhere, so it stays.
            tracing::info!(id = %c.id, session = %c.session, "sandbox without a log under this home; keeping it");
            continue;
        }
        // Holding the log's writer lock while removing keeps the session
        // from being resumed (here or elsewhere) halfway through.
        let mut sink = match JsonlSink::open_waiting(&log, Duration::ZERO) {
            Ok(s) => s,
            Err(LogError::Busy { .. }) => continue,
            Err(error) => {
                // Without the lock nothing proves the session is dead.
                tracing::warn!(id = %c.id, session = %c.session, %error, "unreadable log; keeping its sandbox");
                continue;
            }
        };
        let error = backend.destroy(&c.id).await.err().map(|e| e.to_string());
        match &error {
            Some(error) => {
                tracing::warn!(id = %c.id, session = %c.session, %error, "could not remove a leftover sandbox");
            }
            None => {
                let draft = EventDraft::new(
                    "sandbox.leftover.removed",
                    PluginRef::new("pdh.daemon", env!("CARGO_PKG_VERSION")),
                    ScopeId(0),
                    json!({ "sandbox_id": c.id, "backend": backend_name, "reason": "daemon start" }),
                );
                if let Err(error) = sink.append(draft).and_then(|_| sink.flush()) {
                    tracing::warn!(session = %c.session, %error, "recording a removed leftover sandbox");
                }
            }
        }
        drop(sink);
        removed.push(Removed {
            sandbox_id: c.id,
            session: c.session,
            error,
        });
    }
    let failed = removed.iter().filter(|r| r.error.is_some()).count();
    tracing::info!(
        backend = backend_name,
        removed = removed.len() - failed,
        failed,
        "leftover sandbox sweep"
    );
    removed
}
