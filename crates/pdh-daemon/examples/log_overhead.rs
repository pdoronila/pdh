//! Measures log overhead per turn, with and without `model.chunk` batching.
//!
//! ```text
//! just plugins
//! cargo run --release -p pdh-daemon --example log_overhead
//! ```
//!
//! Each mode runs in a child process (the batch window is read from
//! `PDH_CHUNK_BATCH_MS`). Two turns per mode: the scripted sample-repo fix
//! (4 model calls, 3 tools) and a 5,000-word streamed answer.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::{Value, json};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// One measured turn: (events, log bytes, blob bytes, append µs, model.chunk events).
async fn turn(name: &str, fixture: Value, prompt: &str) -> Value {
    let tmp = std::env::temp_dir().join(format!("pdh-overhead-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let ws = tmp.join("ws");
    copy_dir(&repo().join("fixtures/sample-repo"), &ws);
    std::fs::write(ws.join(".pdh/run.json"), fixture.to_string()).unwrap();
    let profile = std::fs::read_to_string(repo().join("profiles/test/mock.toml"))
        .unwrap()
        .replace(
            "../../plugins-dist",
            &repo().join("plugins-dist").display().to_string(),
        )
        .replace(".pdh/mock-fix.json", ".pdh/run.json");
    std::fs::write(tmp.join("profile.toml"), profile).unwrap();
    let log = tmp.join("session.jsonl");
    let session = Session::start(SessionOptions {
        profile: tmp.join("profile.toml"),
        workspace: ws,
        log_path: log.clone(),
        resume: false,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([3; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    let before = session.kernel().log_stats();
    session.run_turn(prompt).await.unwrap();
    let after = session.kernel().log_stats();
    session.shutdown().await.unwrap();
    let chunks = pdh_log::Reader::open(&log)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().topic == "model.chunk")
        .count();
    let events = after.events - before.events;
    let micros = (after.append_time - before.append_time).as_micros() as u64;
    let _ = std::fs::remove_dir_all(&tmp);
    json!({
        "turn": name,
        "events": events,
        "log_bytes": after.bytes - before.bytes,
        "blob_bytes": after.blob_bytes - before.blob_bytes,
        "append_us": micros,
        "us_per_event": micros.checked_div(events).unwrap_or(0),
        "model_chunks": chunks,
    })
}

#[tokio::main]
async fn main() {
    if std::env::args().nth(1).as_deref() == Some("--run") {
        let fix: Value = serde_json::from_str(
            &std::fs::read_to_string(repo().join("fixtures/sample-repo/.pdh/mock-fix.json"))
                .unwrap(),
        )
        .unwrap();
        let words: Vec<String> = (0..5000).map(|i| format!("word{i}")).collect();
        let long = json!({ "responses": [{ "text": words.join(" ") }] });
        let rows = vec![
            turn("sample-repo fix", fix, "Fix the failing test").await,
            turn("5000-word stream", long, "Talk").await,
        ];
        println!("{}", Value::Array(rows));
        return;
    }
    let exe = std::env::current_exe().unwrap();
    println!(
        "{:<18} {:>9} {:>7} {:>10} {:>10} {:>10} {:>9} {:>7}",
        "turn", "batching", "events", "log bytes", "blob bytes", "append ms", "µs/event", "chunks"
    );
    for (label, ms) in [("off", "0"), ("50 ms", "50")] {
        let out = Command::new(&exe)
            .arg("--run")
            .env("PDH_CHUNK_BATCH_MS", ms)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
        for r in rows.as_array().unwrap() {
            println!(
                "{:<18} {:>9} {:>7} {:>10} {:>10} {:>10.2} {:>9} {:>7}",
                r["turn"].as_str().unwrap(),
                label,
                r["events"].as_u64().unwrap(),
                r["log_bytes"].as_u64().unwrap(),
                r["blob_bytes"].as_u64().unwrap(),
                r["append_us"].as_u64().unwrap() as f64 / 1000.0,
                r["us_per_event"].as_u64().unwrap(),
                r["model_chunks"].as_u64().unwrap(),
            );
        }
    }
}
