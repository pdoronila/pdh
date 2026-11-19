//! The Phase 4 write path through a real agent run: chunk batching,
//! redaction of secrets a tool reads, and blob offload of large payloads.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};

use common::{SharedBuf, events, profile_with_model, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

/// A mock model slot replaying `.pdh/<name>.json` from the workspace.
fn mock_slot(name: &str) -> String {
    format!(
        "[[plugin]]\nslot = \"model\"\nwasm = \"{{dist}}/model-mock\"\nconfig = {{ fixture = \".pdh/{name}.json\" }}"
    )
}

async fn run(ws: &Path, script: Value, prompt: &str) -> (TempDir, PathBuf, String) {
    std::fs::write(ws.join(".pdh/obs.json"), script.to_string()).unwrap();
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("session.jsonl");
    let transcript = SharedBuf::default();
    let session = Session::start(SessionOptions {
        profile: profile_with_model(dir.path(), "profile.toml", &mock_slot("obs")),
        workspace: ws.to_owned(),
        log_path: log.clone(),
        resume: false,
        approvals: Approvals::Always(true),
        transcript: Some(Box::new(transcript.clone())),
        redaction_key: Some([1; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    session.run_turn(prompt).await.unwrap();
    session.shutdown().await.unwrap();
    (dir, log, transcript.text())
}

fn all_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(all_files(&path));
        } else {
            out.push(path);
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn long_streams_are_batched() {
    let ws = workspace("sample-repo");
    let words: Vec<String> = (0..2000).map(|i| format!("w{i}")).collect();
    let text = words.join(" ");
    let (_dir, log, _) = run(
        ws.path(),
        json!({ "responses": [{ "text": text }] }),
        "talk",
    )
    .await;
    // Read hydrated: a big batch is itself offloaded to a blob.
    let hydrated: Vec<_> = pdh_log::Reader::open(&log)
        .unwrap()
        .hydrated()
        .map(Result::unwrap)
        .collect();
    let chunks: Vec<_> = hydrated
        .into_iter()
        .filter(|e| e.topic == "model.chunk")
        .collect();
    assert!(
        chunks.len() <= 5,
        "{} model.chunk events for 2000 streamed words",
        chunks.len()
    );
    let joined: String = chunks
        .iter()
        .filter_map(|e| e.payload["text"].as_str())
        .collect();
    assert!(
        joined == text,
        "batched text differs from the streamed text"
    );
    let counted: u64 = chunks
        .iter()
        .map(|e| e.payload["chunks"].as_u64().unwrap())
        .sum();
    assert_eq!(counted, 2000);
    let response = events(&log)
        .into_iter()
        .find(|e| e.topic == "model.response")
        .unwrap();
    assert_eq!(response.payload["provider"], "pdh.model.mock");
}

#[tokio::test(flavor = "multi_thread")]
async fn secrets_read_by_tools_never_reach_disk_or_transcript() {
    let ws = workspace("sample-repo");
    // Assembled at runtime so no credential-shaped literal is in the source.
    let token = format!("{}{}", ["gh", "p_"].concat(), "Zq8".repeat(12));
    let password = format!("hunter{}", 2 * 21);
    let env = format!("APP_NAME=demo\nDB_PASSWORD={password}\nGITHUB_TOKEN={token}\n");
    std::fs::write(ws.path().join(".env"), &env).unwrap();
    let script = json!({ "responses": [
        { "text": "Reading config.", "tool_calls": [{ "name": "fs.read", "input": { "path": ".env" } }] },
        { "text": "Done." },
    ] });
    let (dir, log, transcript) = run(ws.path(), script, "check the config").await;

    pdh_log::verify(&log).unwrap();
    for file in all_files(dir.path()) {
        let bytes = std::fs::read(&file).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(&token) && !text.contains(&password),
            "secret in {}",
            file.display()
        );
    }
    assert!(!transcript.contains(&token));
    // The redacted output keeps its shape and marks what was removed.
    let finished = events(&log)
        .into_iter()
        .find(|e| e.topic == "tool.call.finished")
        .unwrap();
    let content = finished.payload["output"]["content"].as_str().unwrap();
    assert!(content.contains("APP_NAME=demo"), "{content}");
    assert!(content.contains("DB_PASSWORD=[REDACTED:env:"), "{content}");
    assert!(content.contains("GITHUB_TOKEN=[REDACTED:env:"), "{content}");
}

#[tokio::test(flavor = "multi_thread")]
async fn large_reads_go_to_blobs_and_hydrate_back() {
    let ws = workspace("sample-repo");
    let big: String = (0..1500)
        .map(|i| format!("line {i}: some generated content\n"))
        .collect();
    std::fs::write(ws.path().join("big.txt"), &big).unwrap();
    let script = json!({ "responses": [
        { "tool_calls": [{ "name": "fs.read", "input": { "path": "big.txt" } }] },
        { "text": "It is long." },
    ] });
    let (_dir, log, _) = run(ws.path(), script, "read big.txt").await;

    pdh_log::verify(&log).unwrap();
    assert!(
        pdh_log::verify_blobs(&log).unwrap() >= 2,
        "tool result and later model.request offloaded"
    );
    let stored = events(&log);
    let finished = stored
        .iter()
        .find(|e| e.topic == "tool.call.finished")
        .unwrap();
    assert_eq!(
        finished.payload["call_id"], "mock-0-0",
        "small fields stay inline for filtering"
    );
    assert!(finished.payload.to_string().len() < 8 * 1024);
    // Every stored line is small; hydrating restores the full content.
    let line_max = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::len)
        .max()
        .unwrap();
    assert!(line_max < 10 * 1024, "longest log line {line_max} bytes");
    let hydrated: Vec<_> = pdh_log::Reader::open(&log)
        .unwrap()
        .hydrated()
        .map(Result::unwrap)
        .collect();
    let finished = hydrated
        .iter()
        .find(|e| e.topic == "tool.call.finished")
        .unwrap();
    assert_eq!(finished.payload["output"]["content"], big);
    // The model's second request carried the whole file (via session-store).
    let second = hydrated
        .iter()
        .filter(|e| e.topic == "model.request")
        .nth(1)
        .unwrap();
    assert!(
        second
            .payload
            .to_string()
            .contains("line 1499: some generated content")
    );
}

/// The WASM OTel exporter sends each finished turn to the collector as
/// OTLP/HTTP JSON, read from the log; unloading it leaves the log alone.
#[tokio::test(flavor = "multi_thread")]
async fn finished_turns_are_exported_as_otlp_json() {
    let collector = common::FakeServer::start(Vec::new()).await;
    let ws = workspace("sample-repo");
    std::fs::write(
        ws.path().join(".pdh/obs.json"),
        json!({ "responses": [{ "text": "hello" }] }).to_string(),
    )
    .unwrap();
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("session.jsonl");
    let slots = format!(
        "{}\n\n[[plugin]]\nslot = \"otel\"\nwasm = \"{{dist}}/otel-exporter\"\nconfig = {{ endpoint = \"{}\" }}",
        mock_slot("obs"),
        collector.url
    );
    let session = Session::start(SessionOptions {
        profile: profile_with_model(dir.path(), "profile.toml", &slots),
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
    session.run_turn("hi").await.unwrap();
    let mut got = Vec::new();
    for _ in 0..100 {
        got = collector.requests();
        if !got.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    session.shutdown().await.unwrap();
    let request = got.first().expect("an export");
    assert_eq!(request.path, "/v1/traces");
    assert_eq!(request.header("content-type"), Some("application/json"));
    let spans = request.body["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    let names: Vec<&str> = spans.iter().filter_map(|s| s["name"].as_str()).collect();
    assert!(names.contains(&"pdh.session"), "{names:?}");
    assert!(names.contains(&"invoke_agent pdh"), "{names:?}");
    assert!(names.iter().any(|n| n.starts_with("chat")), "{names:?}");
    let session_id = events(&log)[0].session.to_string();
    assert_eq!(spans[0]["traceId"], pdh_otel::trace_id(&session_id));
}
