//! Supervised process plugins: the Python example tool, crashes, restarts.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{events, mock_profile, repo_root, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use tempfile::TempDir;

/// The mock profile plus the Python tool, a script, and a policy allowing it.
fn profile(dir: &Path, fixture: &str) -> std::path::PathBuf {
    let base = mock_profile(dir);
    let patch = dir.join("py.patch.toml");
    std::fs::write(
        &patch,
        format!(
            r#"
[[plugin]]
slot = "model"
config = {{ fixture = ".pdh/{fixture}" }}

[[plugin]]
slot = "policy"
config = {{ rules = [{{ tool = "py.*", action = "allow" }}, {{ tool = "fs.*", action = "allow" }}] }}

[[plugin]]
slot = "pytool"
process = "{}"
"#,
            repo_root().join("plugins-proc/example-tool-py").display()
        ),
    )
    .unwrap();
    let composed = pdh_daemon::profile::compose(&base, dir, &[patch]).unwrap();
    let out = dir.join("effective.toml");
    std::fs::write(&out, toml::to_string(&composed.profile).unwrap()).unwrap();
    out
}

async fn run(
    fixture: &str,
) -> (
    TempDir,
    Vec<pdh_kernel::Event>,
    Result<serde_json::Value, String>,
) {
    let ws = workspace("sample-repo");
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("session.jsonl");
    let session = Session::start(SessionOptions {
        profile: profile(dir.path(), fixture),
        workspace: ws.path().to_owned(),
        log_path: log.clone(),
        resume: false,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([2; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    let outcome = session
        .run_turn("Use the Python tool")
        .await
        .map_err(|e| e.to_string());
    session.shutdown().await.unwrap();
    (dir, events(&log), outcome)
}

fn finished<'a>(events: &'a [pdh_kernel::Event], tool: &str) -> Vec<&'a pdh_kernel::Event> {
    events
        .iter()
        .filter(|e| e.topic == "tool.call.finished" && e.payload["name"] == tool)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_python_tool_runs_and_survives_its_own_crash() {
    let (_dir, events, outcome) = run("py-tool.json").await;
    outcome.unwrap();

    let counts = finished(&events, "py.wordcount");
    assert_eq!(counts.len(), 2, "before and after the crash");
    assert!(counts.iter().all(|e| e.payload["status"] == "ok"));
    assert!(counts[0].payload["output"]["words"].as_u64().unwrap() > 0);
    // Streamed output came through host.emit, linked to the call.
    assert!(events.iter().any(|e| {
        e.topic == "tool.call.output"
            && e.payload["text"]
                .as_str()
                .unwrap_or("")
                .starts_with("lines:")
    }));

    // Acceptance: the in-flight call ended with status error, the exit and
    // the restart are logged, in that order.
    let crash = finished(&events, "py.crash");
    assert_eq!(crash.len(), 1);
    assert_eq!(crash[0].payload["status"], "error");
    let message = crash[0].payload["message"].as_str().unwrap();
    assert!(
        message.contains("process plugin crashed (exit 3)"),
        "{message}"
    );
    let exited = events
        .iter()
        .find(|e| e.topic == "plugin.process.exited")
        .unwrap();
    assert_eq!(exited.payload["code"], 3);
    assert_eq!(exited.payload["in_flight"], 1);
    let restarted = events
        .iter()
        .find(|e| e.topic == "plugin.process.restarted")
        .unwrap();
    assert!(exited.seq < restarted.seq);
    assert!(restarted.seq < counts[1].seq);
    // No remount: the plugin was mounted once.
    let mounts = events
        .iter()
        .filter(|e| e.topic == "plugin.mounted" && e.payload["plugin"] == "pdh.example.tool-py")
        .count();
    assert_eq!(mounts, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn too_many_crashes_end_in_plugin_failed() {
    let (_dir, events, outcome) = run("py-crash-loop.json").await;
    outcome.unwrap();
    let exits = events
        .iter()
        .filter(|e| e.topic == "plugin.process.exited")
        .count();
    assert_eq!(exits, 6);
    let failed = events
        .iter()
        .find(|e| e.topic == "plugin.failed" && e.payload["plugin"] == "pdh.example.tool-py")
        .expect("plugin.failed");
    assert!(
        failed.payload["error"]
            .as_str()
            .unwrap()
            .contains("giving up")
    );
    // A failed plugin lists no tools, so the model's next call to it is an
    // unknown tool rather than a hang.
    let after = finished(&events, "py.wordcount");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].payload["status"], "error");
    let message = after[0].payload["message"].as_str().unwrap();
    assert!(message.contains("unknown tool py.wordcount"), "{message}");
}

/// The Claude Code subagent tool, against a fake `claude` that prints
/// stream-json (no real API call).
#[tokio::test(flavor = "multi_thread")]
async fn the_subagent_tool_streams_claude_and_returns_its_result() {
    let ws = workspace("sample-repo");
    let dir = TempDir::new().unwrap();
    let fake = dir.path().join("fake-claude");
    std::fs::write(
        &fake,
        r#"#!/bin/sh
# Prints what `claude -p --output-format stream-json --verbose` would.
case "$*" in *"--output-format stream-json"*) ;; *) echo "bad args: $*" >&2; exit 2;; esac
echo '{"type":"system","subtype":"init","model":"fake-model"}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"calc.sh"}}]}}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"calc.sh defines add and mul."}]}}'
echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"It defines add() and mul(); cwd=$(pwd)\",\"num_turns\":2,\"total_cost_usd\":0.01,\"session_id\":\"s1\"}"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let base = mock_profile(dir.path());
    let patch = dir.path().join("sub.patch.toml");
    std::fs::write(
        &patch,
        format!(
            r#"
[[plugin]]
slot = "model"
config = {{ fixture = ".pdh/subagent.json" }}

[[plugin]]
slot = "policy"
config = {{ rules = [{{ tool = "claude.*", action = "ask", reason = "starts a Claude Code subagent" }}] }}

[[plugin]]
slot = "subagent"
process = "{}"
config = {{ claude_bin = "{}", permission_mode = "plan" }}
"#,
            repo_root().join("plugins-proc/subagent-claude").display(),
            fake.display()
        ),
    )
    .unwrap();
    let composed = pdh_daemon::profile::compose(&base, dir.path(), &[patch]).unwrap();
    let profile = dir.path().join("effective.toml");
    std::fs::write(&profile, toml::to_string(&composed.profile).unwrap()).unwrap();
    let log = dir.path().join("session.jsonl");
    let session = Session::start(SessionOptions {
        profile,
        workspace: ws.path().to_owned(),
        log_path: log.clone(),
        resume: false,
        // The subagent tool is `ask`; the test approves.
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([2; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    session.run_turn("Delegate it").await.unwrap();
    session.shutdown().await.unwrap();
    let events = events(&log);
    let done = finished(&events, "claude.task");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].payload["status"], "ok", "{}", done[0].payload);
    assert!(
        events.iter().any(
            |e| e.topic == "tool.call.approval.requested" && e.payload["name"] == "claude.task"
        )
    );
    let text = done[0].payload["output"]["text"].as_str().unwrap();
    assert!(text.contains("add() and mul()"), "{text}");
    assert!(
        text.contains(&ws.path().canonicalize().unwrap().display().to_string())
            || text.contains(&ws.path().display().to_string()),
        "ran in the workspace: {text}"
    );
    let streamed: Vec<_> = events
        .iter()
        .filter(|e| e.topic == "tool.call.output")
        .filter_map(|e| e.payload["text"].as_str())
        .collect();
    assert!(
        streamed.iter().any(|t| t.contains("[Read]")),
        "{streamed:?}"
    );
    assert!(
        streamed.iter().any(|t| t.contains("fake-model")),
        "{streamed:?}"
    );
}
