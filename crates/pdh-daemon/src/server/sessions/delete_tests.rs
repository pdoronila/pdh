//! `sessions@1 delete` (`DaemonOrchestrator::delete`): only an unused,
//! idle session goes. Each refusal leaves the session's folder in place.
//! Sessions are faked on disk: a `session.jsonl` of the events each check
//! reads.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use pdh_log::{EventDraft, JsonlSink, PluginRef, ScopeId, SessionId};
use serde_json::{Value, json};

use super::{DaemonConfig, DaemonOrchestrator, Sessions};
use crate::orchestrator::Orchestrator;

fn sessions(home: &Path) -> Arc<Sessions> {
    Sessions::shared(DaemonConfig {
        home: home.to_owned(),
        token: "test-token".into(),
        redaction_key: Some([9; 32]),
        safe: false,
        credentials: None,
    })
}

/// A session folder whose log holds `events` after its `session.started`
/// (under `parent` if given); its id.
fn fake(s: &Sessions, parent: Option<&str>, events: &[(&str, Value)]) -> String {
    let id = SessionId::new();
    let dir = s.sessions_dir().join(id.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let mut sink = JsonlSink::create(dir.join("session.jsonl"), id).unwrap();
    let draft = |topic: &str, payload: Value| {
        EventDraft::new(
            topic,
            PluginRef::new("pdh.daemon", "0"),
            ScopeId(0),
            payload,
        )
    };
    let started = json!({
        "profile": dir.join("profile.toml"),
        "workspace": dir,
        "resumed": false,
        "parent": parent.map(|p| json!({ "session": p })),
    });
    sink.append(draft("session.started", started)).unwrap();
    for (topic, payload) in events {
        sink.append(draft(topic, payload.clone())).unwrap();
    }
    sink.flush().unwrap();
    id.to_string()
}

fn dir(s: &Sessions, id: &str) -> PathBuf {
    s.sessions_dir().join(id)
}

async fn refused(s: &Arc<Sessions>, id: &str) -> String {
    let orchestrator = DaemonOrchestrator::new(Arc::downgrade(s));
    let err = orchestrator.delete(id).await.unwrap_err();
    assert!(dir(s, id).join("session.jsonl").is_file(), "{id} kept");
    err
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unused_idle_session_is_deleted() {
    let home = tempfile::tempdir().unwrap();
    let s = sessions(home.path());
    let id = fake(&s, None, &[]);
    let orchestrator = DaemonOrchestrator::new(Arc::downgrade(&s));
    orchestrator.delete(&id).await.unwrap();
    assert!(!dir(&s, &id).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_refuses_the_global_host() {
    let home = tempfile::tempdir().unwrap();
    let s = sessions(home.path());
    let id = fake(&s, None, &[]);
    std::fs::write(dir(&s, &id).join("role"), crate::global::ROLE).unwrap();
    assert_eq!(
        refused(&s, &id).await,
        "the global host (ADR 0038) can't be deleted"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_refuses_a_session_with_turns() {
    let home = tempfile::tempdir().unwrap();
    let s = sessions(home.path());
    let id = fake(
        &s,
        None,
        &[
            ("session.user", json!({ "text": "hi" })),
            ("session.assistant", json!({ "text": "hello" })),
            ("session.turn.finished", json!({})),
        ],
    );
    assert_eq!(
        refused(&s, &id).await,
        format!("session {id} has turns: not deleted")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_refuses_a_session_with_sessions_under_it() {
    let home = tempfile::tempdir().unwrap();
    let s = sessions(home.path());
    let id = fake(&s, None, &[]);
    let child = fake(&s, Some(&id), &[]);
    assert_eq!(
        refused(&s, &id).await,
        format!("session {id} has sessions under it: not deleted")
    );
    assert!(dir(&s, &child).join("session.jsonl").is_file());
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_refuses_a_session_that_ran_a_pipeline() {
    let home = tempfile::tempdir().unwrap();
    let s = sessions(home.path());
    let id = fake(
        &s,
        None,
        &[(
            "pipeline.run.started",
            json!({ "run": "r1", "pipeline": "p" }),
        )],
    );
    assert_eq!(
        refused(&s, &id).await,
        format!("session {id} has run a pipeline: not deleted")
    );
}
