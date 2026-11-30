//! Containers a crashed daemon left behind (docs/adr/0006-sandbox.md).
//!
//! A session destroys its containers when it closes; after a panic, a crash
//! or `kill -9` they stay. At start the daemon removes the ones labelled
//! with its own home ([`pdh_sandbox::home_tag`]) whose session is neither
//! running here nor held open by another process, and records each removal
//! in that session's log as `sandbox.leftover.removed`.

use std::path::Path;
use std::time::Duration;

use pdh_log::{EventDraft, JsonlSink, LogError, PluginRef, ScopeId};
use pdh_sandbox::Backend;
use serde_json::json;

/// One container the sweep tried to remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    pub sandbox_id: String,
    pub session: String,
    /// Why the backend could not remove it (the sweep went on).
    pub error: Option<String>,
}

/// Removes `backend`'s leftover containers of `home`: those labelled with
/// its tag whose session `live` does not report and whose log no other
/// writer holds. Best effort: failures are reported, never returned.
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
        let log = home.join("sessions").join(&c.session).join("session.jsonl");
        // Holding the log's writer lock while removing keeps the session
        // from being resumed (here or elsewhere) halfway through.
        let mut sink = None;
        if log.is_file() {
            match JsonlSink::open_waiting(&log, Duration::ZERO) {
                Ok(s) => sink = Some(s),
                Err(LogError::Busy { .. }) => continue,
                Err(error) => {
                    tracing::warn!(session = %c.session, %error, "unreadable log; removing its sandbox without a record");
                }
            }
        }
        let error = backend.destroy(&c.id).await.err().map(|e| e.to_string());
        match (&error, sink.as_mut()) {
            (Some(error), _) => {
                tracing::warn!(id = %c.id, session = %c.session, %error, "could not remove a leftover sandbox");
            }
            (None, Some(sink)) => {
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
            (None, None) => {
                tracing::info!(id = %c.id, session = %c.session, "removed a leftover sandbox (no log)");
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
