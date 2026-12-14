//! Context compaction: near the context window, older messages leave the
//! model's view as a summary (or a truncation marker); the log keeps them,
//! a resumed session refolds to the same view, and a long single turn
//! keeps going across the threshold.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{dist, events_hydrated, mock_profile, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

fn profile(dir: &Path, fixture: &str, compactor: &str) -> std::path::PathBuf {
    let base = std::fs::read_to_string(mock_profile(dir)).unwrap();
    let compactor = compactor.replace("../plugins-dist", &dist().display().to_string());
    let text = format!(
        "{}\n{compactor}\n",
        base.replace(".pdh/mock-fix.json", fixture)
            .replace("config = { fixture = ", "config = { summary = \"Summary: the user sent numbered turns; all were answered.\", fixture = ")
    );
    let path = dir.join("compaction.toml");
    std::fs::write(&path, text).unwrap();
    path
}

async fn start(profile: &Path, ws: &Path, log: &Path, resume: bool) -> Session {
    Session::start(SessionOptions {
        profile: profile.to_owned(),
        workspace: ws.to_owned(),
        log_path: log.to_owned(),
        resume,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([1; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap()
}

/// What the model was sent on each agent step (not compaction requests).
fn agent_requests(events: &[pdh_kernel::Event]) -> Vec<String> {
    events
        .iter()
        .filter(|e| e.topic == "model.request" && e.payload["purpose"] != "compaction")
        .map(|e| e.payload["messages"].to_string())
        .collect()
}

fn turn(i: usize) -> String {
    format!("Turn {i}: {}", "please remember this padding ".repeat(12))
}

#[tokio::test(flavor = "multi_thread")]
async fn summaries_replace_old_turns_and_survive_resume() {
    let ws = workspace("sample-repo");
    let responses: Vec<Value> = (1..=7)
        .map(|i| json!({ "text": format!("ok {i}") }))
        .collect();
    std::fs::write(
        ws.path().join(".pdh/turns.json"),
        json!({ "responses": responses }).to_string(),
    )
    .unwrap();
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("s.jsonl");
    let compactor = r#"
[[plugin]]
slot = "compactor"
wasm = "../plugins-dist/compactor"
config = { strategy = "summarize", context_window = 1200, threshold = 0.5, keep_turns = 2 }
"#;
    let profile = profile(dir.path(), ".pdh/turns.json", compactor);

    let session = start(&profile, ws.path(), &log, false).await;
    for i in 1..=6 {
        let out = session.run_turn(&turn(i)).await.unwrap();
        assert_eq!(out["text"], format!("ok {i}"), "the script stays in step");
    }
    session.shutdown().await.unwrap();

    let events = events_hydrated(&log);
    let compactions: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "context.compacted")
        .map(|e| &e.payload)
        .collect();
    assert!(!compactions.is_empty());
    assert!(compactions.iter().all(|c| c["strategy"] == "summarize"));
    let c = compactions.last().unwrap();
    assert!(
        c["tokens_after"].as_u64() < c["tokens_before"].as_u64(),
        "{c}"
    );
    assert!(
        c["summary"]
            .as_str()
            .unwrap()
            .starts_with("Summary: the user sent numbered turns")
    );

    // The model's latest view: summary + recent turns, not the first turn.
    let requests = agent_requests(&events);
    let last = requests.last().unwrap();
    assert!(
        last.contains("[Summary of the earlier conversation"),
        "{last}"
    );
    assert!(last.contains("Turn 6:") && last.contains("Turn 5:"));
    assert!(!last.contains("Turn 1:"), "{last}");
    // ... while the log still has everything.
    assert!(
        events.iter().any(|e| e.topic == "session.user"
            && e.payload["text"].as_str().unwrap().starts_with("Turn 1:"))
    );
    pdh_log::verify(&log).unwrap();

    // A resumed session refolds to the same compacted view.
    let session = start(&profile, ws.path(), &log, true).await;
    let out = session.run_turn(&turn(7)).await.unwrap();
    assert_eq!(out["text"], "ok 7");
    session.shutdown().await.unwrap();
    let events = events_hydrated(&log);
    let resumed = agent_requests(&events).pop().unwrap();
    assert!(
        resumed.contains("[Summary of the earlier conversation") && resumed.contains("Turn 7:")
    );
    assert!(!resumed.contains("Turn 1:"));
}

/// The summary request reuses the cached prefix: the last step's messages
/// unchanged, the same tools, then one instruction.
#[tokio::test(flavor = "multi_thread")]
async fn summary_requests_extend_the_last_steps_prefix() {
    let ws = workspace("sample-repo");
    let responses: Vec<Value> = (1..=6)
        .map(|i| json!({ "text": format!("ok {i}") }))
        .collect();
    std::fs::write(
        ws.path().join(".pdh/turns.json"),
        json!({ "responses": responses }).to_string(),
    )
    .unwrap();
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("s.jsonl");
    // A big window (the request fits) and a low absolute cap (it compacts).
    let compactor = r#"
[[plugin]]
slot = "compactor"
wasm = "../plugins-dist/compactor"
config = { strategy = "summarize", context_window = 1000000, max_context_tokens = 450, keep_turns = 2 }
"#;
    let profile = profile(dir.path(), ".pdh/turns.json", compactor);
    let session = start(&profile, ws.path(), &log, false).await;
    for i in 1..=5 {
        let out = session.run_turn(&turn(i)).await.unwrap();
        assert_eq!(out["text"], format!("ok {i}"), "the script stays in step");
    }
    session.shutdown().await.unwrap();

    let events = events_hydrated(&log);
    let requests: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "model.request")
        .map(|e| &e.payload)
        .collect();
    let at = requests
        .iter()
        .position(|r| r["purpose"] == "compaction")
        .unwrap_or_else(|| {
            let seen: Vec<String> = events
                .iter()
                .filter(|e| e.topic.starts_with("context.") || e.topic.starts_with("model.r"))
                .map(|e| {
                    format!(
                        "{} {}",
                        e.topic,
                        e.payload.to_string().chars().take(300).collect::<String>()
                    )
                })
                .collect();
            panic!("no compaction request: {seen:#?}")
        });
    let (summary, step) = (requests[at], requests[at - 1]);
    let sent = summary["messages"].as_array().unwrap();
    let before = step["messages"].as_array().unwrap();
    assert!(sent.len() > before.len());
    assert_eq!(&sent[..before.len()], &before[..], "the last step's prefix");
    assert_eq!(sent[0]["role"], "system");
    assert_eq!(summary["tools"], step["tools"], "the same tools");
    assert_eq!(summary["model"], step["model"], "the same model");
    assert_eq!(summary["params"], step["params"], "the same params");
    let last = sent.last().unwrap();
    assert_eq!(last["role"], "user");
    assert!(
        last["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("[Compaction request]"),
        "{last}"
    );
    let c = events
        .iter()
        .find(|e| e.topic == "context.compacted")
        .unwrap();
    assert_eq!(c.payload["strategy"], "summarize");
    assert!(
        c.payload["summary"]
            .as_str()
            .unwrap()
            .starts_with("Summary: the user sent numbered turns"),
        "{}",
        c.payload
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_turn_continues_across_the_threshold_with_truncation() {
    let ws = workspace("sample-repo");
    std::fs::write(
        ws.path().join("big.txt"),
        "data line for the long task\n".repeat(80),
    )
    .unwrap();
    let mut responses: Vec<Value> = (0..8)
        .map(|i| json!({ "text": format!("read {i}"), "tool_calls": [{ "name": "fs.read", "input": { "path": "big.txt" } }] }))
        .collect();
    responses.push(json!({ "text": "done after 8 reads" }));
    std::fs::write(
        ws.path().join(".pdh/long.json"),
        json!({ "responses": responses }).to_string(),
    )
    .unwrap();
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("s.jsonl");
    // The truncate strategy swaps in for summarize: same slot and plugin,
    // other config.
    let compactor = r#"
[[plugin]]
slot = "compactor"
wasm = "../plugins-dist/compactor"
config = { strategy = "truncate", context_window = 4000, threshold = 0.5, keep_messages = 4 }
"#;
    let profile = profile(dir.path(), ".pdh/long.json", compactor);
    let session = start(&profile, ws.path(), &log, false).await;
    let out = session.run_turn("Read big.txt eight times").await.unwrap();
    session.shutdown().await.unwrap();
    assert_eq!(
        (out["text"].as_str(), out["steps"].as_u64()),
        (Some("done after 8 reads"), Some(9)),
        "{out}"
    );

    let events = events_hydrated(&log);
    let compactions: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "context.compacted")
        .map(|e| &e.payload)
        .collect();
    assert!(!compactions.is_empty(), "the turn crossed the threshold");
    assert!(compactions.iter().all(|c| c["strategy"] == "truncate"));
    assert!(
        !events
            .iter()
            .any(|e| e.topic == "model.request" && e.payload["purpose"] == "compaction"),
        "truncate never calls the model"
    );
    let last = agent_requests(&events).pop().unwrap();
    assert!(
        last.contains("Dropped ") && last.contains("assistant"),
        "{last}"
    );
    // Every read really happened and is in the log.
    assert_eq!(
        events
            .iter()
            .filter(|e| e.topic == "tool.call.finished" && e.payload["status"] == "ok")
            .count(),
        8
    );
}

/// ADR 0031 decision 3: a 1M-token window doesn't wait for 750k; the
/// compactor fires at `max_context_tokens`.
#[tokio::test(flavor = "multi_thread")]
async fn a_big_window_compacts_at_max_context_tokens() {
    let ws = workspace("sample-repo");
    std::fs::write(
        ws.path().join("big.txt"),
        "data line for the long task\n".repeat(80),
    )
    .unwrap();
    let mut responses: Vec<Value> = (0..6)
        .map(|i| json!({ "text": format!("read {i}"), "tool_calls": [{ "name": "fs.read", "input": { "path": "big.txt" } }] }))
        .collect();
    responses.push(json!({ "text": "done after 6 reads" }));
    std::fs::write(
        ws.path().join(".pdh/long.json"),
        json!({ "responses": responses }).to_string(),
    )
    .unwrap();
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("s.jsonl");
    let compactor = r#"
[[plugin]]
slot = "compactor"
wasm = "../plugins-dist/compactor"
config = { strategy = "truncate", context_window = 1000000, threshold = 0.75, max_context_tokens = 2000, keep_messages = 4 }
"#;
    let profile = profile(dir.path(), ".pdh/long.json", compactor);
    let session = start(&profile, ws.path(), &log, false).await;
    let out = session.run_turn("Read big.txt six times").await.unwrap();
    session.shutdown().await.unwrap();
    assert_eq!(out["text"], "done after 6 reads", "{out}");
    let events = events_hydrated(&log);
    let compactions: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "context.compacted")
        .map(|e| &e.payload)
        .collect();
    assert!(!compactions.is_empty(), "compacted well below 750k");
    assert!(
        compactions.iter().all(|c| c["limit"] == 2000),
        "{compactions:?}"
    );
}

/// ADR 0031 decision 4: past `trim_at`, old big tool results leave the
/// model's view as stubs without a model call; the log keeps them, a
/// resumed session refolds to the same view, and a replay is identical.
#[tokio::test(flavor = "multi_thread")]
async fn old_tool_results_are_trimmed_without_a_model_call() {
    let ws = workspace("sample-repo");
    std::fs::write(
        ws.path().join("big.txt"),
        "data line for the long task\n".repeat(200),
    )
    .unwrap();
    let mut responses = Vec::new();
    for i in 1..=5 {
        responses.push(json!({ "text": format!("reading {i}"), "tool_calls": [{ "name": "fs.read", "input": { "path": "big.txt" } }] }));
        responses.push(json!({ "text": format!("read {i}") }));
    }
    std::fs::write(
        ws.path().join(".pdh/trim.json"),
        json!({ "responses": responses }).to_string(),
    )
    .unwrap();
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("s.jsonl");
    // Compaction stays out of the way (a big window); trimming starts at
    // 2,000 tokens and keeps the last 2 turns' results.
    let compactor = r#"
[[plugin]]
slot = "compactor"
wasm = "../plugins-dist/compactor"
config = { strategy = "truncate", context_window = 1000000, max_context_tokens = 1000000, trim_at = 2000, trim_after_turns = 2, trim_min_bytes = 1024 }
"#;
    let profile = profile(dir.path(), ".pdh/trim.json", compactor);
    let session = start(&profile, ws.path(), &log, false).await;
    for i in 1..=4 {
        let out = session
            .run_turn(&format!("Read big.txt ({i})"))
            .await
            .unwrap();
        assert_eq!(out["text"], format!("read {i}"), "{out}");
    }
    session.shutdown().await.unwrap();

    let events = events_hydrated(&log);
    let trims: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "context.trimmed")
        .map(|e| &e.payload)
        .collect();
    assert!(!trims.is_empty(), "the context passed trim_at");
    assert!(
        !events.iter().any(|e| e.topic == "context.compacted"),
        "trimming, not compaction"
    );
    assert!(
        !events
            .iter()
            .any(|e| e.topic == "model.request" && e.payload["purpose"] == "compaction"),
        "no model call"
    );
    let first = &trims[0]["trimmed"][0];
    assert!(
        first["stub"]
            .as_str()
            .unwrap()
            .starts_with("[trimmed: fs.read({\"path\":\"big.txt\"}) returned"),
        "{first}"
    );
    // The last request has stubs for old reads and the whole recent ones.
    let last = agent_requests(&events).pop().unwrap();
    assert!(last.contains("[trimmed: fs.read"), "{last}");
    assert!(
        last.contains("data line for the long task"),
        "recent reads stay"
    );
    // The log keeps every result whole.
    let whole = events
        .iter()
        .filter(|e| {
            e.topic == "session.tool_result"
                && e.payload["output"]["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("data line"))
        })
        .count();
    assert_eq!(whole, 4);
    pdh_log::verify(&log).unwrap();

    // A resumed session refolds to the same trimmed view.
    let session = start(&profile, ws.path(), &log, true).await;
    let out = session.run_turn("Read big.txt (5)").await.unwrap();
    assert_eq!(out["text"], "read 5");
    session.shutdown().await.unwrap();
    let events = events_hydrated(&log);
    let resumed = agent_requests(&events).pop().unwrap();
    assert!(resumed.contains("[trimmed: fs.read"), "{resumed}");

    // Replay re-feeds the turns and answers tools from the recording.
    let out = TempDir::new().unwrap();
    let report = pdh_daemon::replay::replay(pdh_daemon::replay::ReplayOptions {
        original: log.clone(),
        profile: Some(profile.clone()),
        swaps: Vec::new(),
        live_tools: false,
        workspace: None,
        session_dir: out.path().to_owned(),
        approvals: Approvals::Always(true),
        redaction_key: Some([1; 32]),
    })
    .await
    .unwrap();
    assert!(report.identical, "{}", report.diff);
}
