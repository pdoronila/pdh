//! The daemon-start sweep of leftover sandboxes (docs/adr/0006-sandbox.md):
//! only this home's containers, never a running session's or one whose log
//! another writer holds, best effort.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pdh_daemon::server::leftovers::{Removed, owner_tag, remove_leftovers};
use pdh_kernel::BoxFuture;
use pdh_log::{EventDraft, JsonlSink, PluginRef, Reader, ScopeId, SessionId};
use pdh_sandbox::{Backend, Labelled, SandboxError, Spec};
use serde_json::json;
use tempfile::TempDir;

/// A probe the test runs inside `destroy`: it tries to take the log's
/// writer lock and records whether it succeeded (i.e. the lock is free and
/// released before the destroy).
struct Probe {
    log: PathBuf,
    succeeded: Arc<Mutex<Option<bool>>>,
}

struct Fake {
    listed: Vec<Labelled>,
    destroyed: Mutex<Vec<String>>,
    stuck: &'static str,
    probe: Option<Probe>,
}

impl Backend for Fake {
    fn name(&self) -> &'static str {
        "fake"
    }
    fn create<'a>(&'a self, _spec: &'a Spec) -> BoxFuture<'a, Result<String, SandboxError>> {
        Box::pin(async { Err(SandboxError::Backend("not in this test".into())) })
    }
    fn command(
        &self,
        _id: &str,
        _argv: &[String],
        _cwd: &str,
        _env: &BTreeMap<String, String>,
        _stdin: bool,
    ) -> tokio::process::Command {
        tokio::process::Command::new("false")
    }
    fn destroy<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), SandboxError>> {
        Box::pin(async move {
            self.destroyed.lock().unwrap().push(id.to_owned());
            if let Some(probe) = &self.probe {
                let succeeded = JsonlSink::open_waiting(&probe.log, Duration::ZERO).is_ok();
                *probe.succeeded.lock().unwrap() = Some(succeeded);
                // The probe's lock is dropped: the sweep must not hold it.
            }
            if id == self.stuck {
                Err(SandboxError::Backend("XPC timeout".into()))
            } else {
                Ok(())
            }
        })
    }
    fn labelled(&self) -> BoxFuture<'_, Result<Vec<Labelled>, SandboxError>> {
        Box::pin(async { Ok(self.listed.clone()) })
    }
}

/// A session log with one event, closed (dropped) unless kept.
fn session_log(home: &Path, session: &str) -> (std::path::PathBuf, JsonlSink) {
    let dir = home.join("sessions").join(session);
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("session.jsonl");
    let mut sink = JsonlSink::create(&log, SessionId::new()).unwrap();
    sink.append(EventDraft::new(
        "session.started",
        PluginRef::new("test", "0"),
        ScopeId(0),
        json!({}),
    ))
    .unwrap();
    sink.flush().unwrap();
    (log, sink)
}

fn labelled(id: &str, session: &str, home: Option<&str>) -> Labelled {
    Labelled {
        id: id.into(),
        session: session.into(),
        home: home.map(str::to_owned),
    }
}

#[tokio::test]
async fn leftover_sweep_takes_only_this_homes_dead_sessions_containers() {
    let home = TempDir::new().unwrap();
    let tag = pdh_sandbox::home_tag(home.path());
    let [dead, stuck, held, live, gone] = std::array::from_fn(|_| SessionId::new().to_string());
    let (dead_log, sink) = session_log(home.path(), &dead);
    drop(sink);
    let (_, sink) = session_log(home.path(), &stuck);
    drop(sink);
    // flock is per open file description, so a second open in this same
    // process conflicts just as another process's would.
    let (_, _held) = session_log(home.path(), &held);
    let fake = Fake {
        listed: vec![
            labelled("c-dead", &dead, Some(&tag)),
            labelled("c-stuck", &stuck, Some(&tag)),
            labelled("c-held", &held, Some(&tag)),
            labelled("c-live", &live, Some(&tag)),
            labelled("c-other", &dead, Some("0000000000000000")),
            labelled("c-unowned", &dead, None),
            // No log under this home: an eval, replay or test session may
            // still be using it.
            labelled("c-nolog", &gone, Some(&tag)),
            // Not a session id: never turned into a path.
            labelled("c-escape", "../..", Some(&tag)),
            labelled("c-name", "dead", Some(&tag)),
        ],
        destroyed: Mutex::new(Vec::new()),
        stuck: "c-stuck",
        probe: None,
    };

    let removed = remove_leftovers(&fake, "sandbox-fake", home.path(), |s| s == live).await;

    assert_eq!(*fake.destroyed.lock().unwrap(), ["c-dead", "c-stuck"]);
    assert_eq!(
        removed,
        [
            Removed {
                sandbox_id: "c-dead".into(),
                session: dead.clone(),
                error: None,
            },
            Removed {
                sandbox_id: "c-stuck".into(),
                session: stuck.clone(),
                error: Some("XPC timeout".into()),
            },
        ]
    );
    let events: Vec<_> = Reader::open(&dead_log)
        .unwrap()
        .map(Result::unwrap)
        .filter(|e| e.topic == "sandbox.leftover.removed")
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].payload,
        json!({ "sandbox_id": "c-dead", "backend": "sandbox-fake", "reason": "daemon start" })
    );
    // The log still verifies and can be resumed after the sweep.
    pdh_log::verify(&dead_log).unwrap();
    drop(JsonlSink::open_waiting(&dead_log, std::time::Duration::ZERO).unwrap());
    // The sweep created nothing for the sessions it kept.
    assert!(!home.path().join("sessions").join(&gone).exists());
    let mut top: Vec<_> = std::fs::read_dir(home.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    top.sort();
    assert_eq!(top, ["sessions"]);
    assert!(!home.path().join("session.jsonl").exists());
    assert!(!home.path().parent().unwrap().join("session.jsonl").exists());
}

#[test]
fn leftover_owner_only_for_sessions_logged_under_a_home() {
    let home = TempDir::new().unwrap();
    let id = SessionId::new().to_string();
    let log = home.path().join("sessions").join(&id).join("session.jsonl");
    assert_eq!(
        owner_tag(&log, &id),
        Some(pdh_sandbox::home_tag(home.path()))
    );
    // Eval, replay and test logs live elsewhere: no owner, never swept.
    for other in [
        home.path().join("evals").join(&id).join("session.jsonl"),
        home.path().join("session.jsonl"),
        home.path().join("sessions").join(&id).join("other.jsonl"),
        home.path()
            .join("sessions")
            .join("another")
            .join("session.jsonl"),
        Path::new("session.jsonl").to_owned(),
    ] {
        assert_eq!(owner_tag(&other, &id), None, "{}", other.display());
    }
}

#[tokio::test]
async fn the_log_lock_is_not_held_while_a_container_is_destroyed() {
    let home = TempDir::new().unwrap();
    let tag = pdh_sandbox::home_tag(home.path());
    let id = SessionId::new().to_string();
    let (log, sink) = session_log(home.path(), &id);
    drop(sink);
    let succeeded = Arc::new(Mutex::new(None::<bool>));
    let fake = Fake {
        listed: vec![labelled("c-dead", &id, Some(&tag))],
        destroyed: Mutex::new(Vec::new()),
        stuck: "c-stuck",
        probe: Some(Probe {
            log: log.clone(),
            succeeded: Arc::clone(&succeeded),
        }),
    };

    let removed = remove_leftovers(&fake, "sandbox-fake", home.path(), |_| false).await;

    // The lock was free while the container was being destroyed (and the
    // event is still appended afterwards).
    assert_eq!(*succeeded.lock().unwrap(), Some(true));
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].error, None);
    let events: Vec<_> = Reader::open(&log)
        .unwrap()
        .map(Result::unwrap)
        .filter(|e| e.topic == "sandbox.leftover.removed")
        .collect();
    assert_eq!(events.len(), 1);
}
