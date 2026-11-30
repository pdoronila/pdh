//! The daemon-start sweep of leftover sandboxes (docs/adr/0006-sandbox.md):
//! only this home's containers, never a running session's or one whose log
//! another writer holds, best effort.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use pdh_daemon::server::leftovers::{Removed, remove_leftovers};
use pdh_kernel::BoxFuture;
use pdh_log::{EventDraft, JsonlSink, PluginRef, Reader, ScopeId, SessionId};
use pdh_sandbox::{Backend, Labelled, SandboxError, Spec};
use serde_json::json;
use tempfile::TempDir;

struct Fake {
    listed: Vec<Labelled>,
    destroyed: Mutex<Vec<String>>,
    stuck: &'static str,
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
    let (dead_log, sink) = session_log(home.path(), "dead");
    drop(sink);
    // flock is per open file description, so a second open in this same
    // process conflicts just as another process's would.
    let (_, _held) = session_log(home.path(), "held");
    let fake = Fake {
        listed: vec![
            labelled("c-dead", "dead", Some(&tag)),
            labelled("c-stuck", "nolog", Some(&tag)),
            labelled("c-held", "held", Some(&tag)),
            labelled("c-live", "live", Some(&tag)),
            labelled("c-other", "dead", Some("0000000000000000")),
            labelled("c-unowned", "dead", None),
            labelled("c-nolog", "gone", Some(&tag)),
        ],
        destroyed: Mutex::new(Vec::new()),
        stuck: "c-stuck",
    };

    let removed = remove_leftovers(&fake, "sandbox-fake", home.path(), |s| s == "live").await;

    assert_eq!(
        *fake.destroyed.lock().unwrap(),
        ["c-dead", "c-stuck", "c-nolog"]
    );
    assert_eq!(
        removed,
        [
            Removed {
                sandbox_id: "c-dead".into(),
                session: "dead".into(),
                error: None,
            },
            Removed {
                sandbox_id: "c-stuck".into(),
                session: "nolog".into(),
                error: Some("XPC timeout".into()),
            },
            Removed {
                sandbox_id: "c-nolog".into(),
                session: "gone".into(),
                error: None,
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
}
