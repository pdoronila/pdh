//! The context meter in a whole session (ADR 0035): after a turn on the
//! mock-coding profile, the context plugin's views show what the request
//! carried, and the prompt-area meter fills toward the compactor's limit.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{dist, events_hydrated, repo_root, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

#[tokio::test(flavor = "multi_thread")]
async fn the_context_views_show_what_the_request_carried() {
    let ws = workspace("sample-repo");
    std::fs::write(
        ws.path().join(".pdh/mock-fix.json"),
        json!({ "responses": [
            { "text": "reading", "tool_calls": [{ "name": "fs.read", "input": { "path": "calc.sh" } }] },
            { "text": "done" },
        ] })
        .to_string(),
    )
    .unwrap();
    let dir = TempDir::new().unwrap();
    let text = std::fs::read_to_string(repo_root().join("profiles/test/mock-coding.toml"))
        .unwrap()
        .replace("../../plugins-dist", &dist().display().to_string());
    let profile = dir.path().join("mock-coding.toml");
    std::fs::write(&profile, text).unwrap();
    let log = dir.path().join("s.jsonl");
    let session = Session::start(SessionOptions {
        profile,
        workspace: ws.path().to_owned(),
        log_path: log.clone(),
        resume: false,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([1; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    assert_eq!(
        session.run_turn("Read calc.sh").await.unwrap()["text"],
        "done"
    );
    // Views publish after a short debounce.
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    session.shutdown().await.unwrap();

    let events = events_hydrated(&log);
    let limit = events
        .iter()
        .find(|e| e.topic == "context.limit")
        .expect("the compactor logs its limit");
    let max = limit.payload["limit"].as_u64().unwrap();
    assert!(max > 0);
    let last_input = events
        .iter()
        .rev()
        .find(|e| e.topic == "model.response")
        .unwrap()
        .payload["usage"]["input_tokens"]
        .as_u64()
        .unwrap();
    let view = |name: &str| -> Value {
        events
            .iter()
            .rev()
            .find(|e| {
                e.topic == "ui.view.updated"
                    && e.payload["plugin"] == "pdh.ui.context"
                    && e.payload["view"] == name
            })
            .unwrap_or_else(|| panic!("no {name} view"))
            .payload
            .clone()
    };
    let meter = view("meter");
    assert_eq!(meter["region"], "prompt");
    assert_eq!(meter["tree"]["type"], "gauge");
    assert_eq!(meter["tree"]["value"].as_u64(), Some(last_input));
    assert_eq!(meter["tree"]["max"].as_u64(), Some(max));
    let context = view("context");
    assert_eq!(context["region"], "right");
    let tree = context["tree"].to_string();
    for want in [
        "Conversation",
        "System prompt",
        "Tool definitions",
        "System prompt sections",
        "Compacts at",
    ] {
        assert!(tree.contains(want), "{want}: {tree}");
    }
    // The limit is logged once while it stays the same.
    assert_eq!(
        events.iter().filter(|e| e.topic == "context.limit").count(),
        1
    );
}
