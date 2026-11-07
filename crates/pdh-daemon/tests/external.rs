//! External agents (agent-cli): Claude Code (headless stream-json), Codex
//! (`exec --json`) and an ACP agent, against fakes. Their tool calls nest
//! under the parent call in the log, their spend is a `model.cost`, and an
//! ACP permission request goes to a human through the registry.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{events_hydrated, mock_profile, repo_root, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

fn plugin_dir(dir: &Path) -> PathBuf {
    let target = repo_root().join("target/plugin-tests-proc");
    let status = Command::new(env!("CARGO"))
        .current_dir(repo_root())
        .args(["build", "-q", "-p", "agent-cli", "--target-dir"])
        .arg(&target)
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .unwrap();
    assert!(status.success());
    let src = repo_root().join("proc-plugins/agent-cli");
    let out = dir.join("agent-cli");
    std::fs::create_dir_all(&out).unwrap();
    let manifest = std::fs::read_to_string(src.join("pdh-plugin.toml"))
        .unwrap()
        .replace(
            r#"command = ["agent-cli"]"#,
            &format!(
                "command = [{:?}]",
                target.join("debug/agent-cli").display().to_string()
            ),
        );
    std::fs::write(out.join("pdh-plugin.toml"), manifest).unwrap();
    std::fs::copy(
        src.join("config.schema.json"),
        out.join("config.schema.json"),
    )
    .unwrap();
    out
}

async fn run(approve: bool, calls: Value) -> Vec<pdh_kernel::Event> {
    let dir = TempDir::new().unwrap();
    let plugin = plugin_dir(dir.path());
    let ws = workspace("sample-repo");
    std::fs::write(
        ws.path().join(".pdh/ext.json"),
        json!({ "responses": [{ "tool_calls": calls }, { "text": "all done" }] }).to_string(),
    )
    .unwrap();
    let f = |name: &str| {
        repo_root()
            .join("fixtures/agents")
            .join(name)
            .display()
            .to_string()
    };
    let base = std::fs::read_to_string(mock_profile(dir.path()))
        .unwrap()
        .replace(".pdh/mock-fix.json", ".pdh/ext.json")
        .replace(
            r#"{ tool = "fs.*", action = "allow" }"#,
            r#"{ tool = "fs.*", action = "allow" }, { tool = "*.task", action = "allow" }"#,
        );
    let profile = format!(
        r#"{base}
[[plugin]]
slot = "external"
process = "{}"
config = {{ agents = [
  {{ name = "claude_code", kind = "claude", command = ["python3", "{}"] }},
  {{ name = "codex", kind = "codex", command = ["python3", "{}"] }},
  {{ name = "acp_agent", kind = "acp", command = ["python3", "{}"] }},
] }}
"#,
        plugin.display(),
        f("fake_claude.py"),
        f("fake_codex.py"),
        f("fake_acp.py")
    );
    let path = dir.path().join("ext.toml");
    std::fs::write(&path, profile).unwrap();
    let log = dir.path().join("s.jsonl");
    let session = Session::start(SessionOptions {
        profile: path,
        workspace: ws.path().to_owned(),
        log_path: log.clone(),
        resume: false,
        approvals: Approvals::Always(approve),
        transcript: None,
        redaction_key: Some([1; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    session.run_turn("delegate").await.unwrap();
    session.shutdown().await.unwrap();
    events_hydrated(&log)
}

fn finished(events: &[pdh_kernel::Event]) -> Vec<&Value> {
    events
        .iter()
        .filter(|e| e.topic == "tool.call.finished")
        .map(|e| &e.payload)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_code_and_codex_calls_nest_under_the_parent() {
    let events = run(
        true,
        json!([
            { "name": "claude_code.task", "input": { "prompt": "fix it" } },
            { "name": "codex.task", "input": { "prompt": "add notes" } }
        ]),
    )
    .await;
    let done = finished(&events);
    let parent = |name: &str| done.iter().find(|p| p["name"] == name).copied().unwrap();
    let claude = parent("claude_code.task");
    assert_eq!(claude["status"], "ok", "{claude}");
    assert_eq!(claude["output"]["text"], "Claude done: fix it");
    assert_eq!(claude["output"]["tool_calls"], 2);
    let id = claude["call_id"].as_str().unwrap();
    // Its tool calls, mapped and linked.
    let nested: Vec<&&Value> = done.iter().filter(|p| p["parent_call"] == id).collect();
    assert_eq!(nested.len(), 2);
    assert_eq!(
        (nested[0]["name"].as_str(), nested[0]["status"].as_str()),
        (Some("claude_code:Read"), Some("ok"))
    );
    assert_eq!(
        (nested[1]["name"].as_str(), nested[1]["status"].as_str()),
        (Some("claude_code:Bash"), Some("error"))
    );
    assert_eq!(nested[0]["call_id"], format!("{id}/toolu_1"));
    // Caused by the parent's started event, so the call tree nests them.
    let started_seq = events
        .iter()
        .find(|e| e.topic == "tool.call.started" && e.payload["call_id"] == id)
        .unwrap()
        .seq;
    let nested_started = events
        .iter()
        .find(|e| e.topic == "tool.call.started" && e.payload["call_id"] == format!("{id}/toolu_1"))
        .unwrap();
    assert_eq!(nested_started.cause, Some(started_seq));
    // Messages streamed as output; spend recorded.
    assert!(events.iter().any(|e| e.topic == "tool.call.output"
        && e.payload["call_id"] == id
        && e.payload["text"] == "Looking at the repo."));
    let costs: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "model.cost")
        .map(|e| &e.payload)
        .collect();
    let claude_cost = costs
        .iter()
        .find(|c| c["provider"] == "claude_code")
        .unwrap();
    assert_eq!(claude_cost["dollars"], 0.0123);

    let codex = parent("codex.task");
    assert_eq!(codex["output"]["text"], "Codex done: add notes");
    let cid = codex["call_id"].as_str().unwrap();
    let names: Vec<&str> = done
        .iter()
        .filter(|p| p["parent_call"] == cid)
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["codex:command", "codex:file_change"]);
    let codex_cost = costs.iter().find(|c| c["provider"] == "codex").unwrap();
    assert_eq!(codex_cost["usage"]["input_tokens"], 2000);
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_permission_requests_go_to_a_human() {
    // Approved.
    let events = run(
        true,
        json!([{ "name": "acp_agent.task", "input": { "prompt": "edit a.txt" } }]),
    )
    .await;
    let done = finished(&events);
    let parent = done.iter().find(|p| p["name"] == "acp_agent.task").unwrap();
    assert_eq!(parent["output"]["text"], "Working. ACP done.");
    let asked = events
        .iter()
        .find(|e| e.topic == "tool.call.approval.requested" && e.payload["external"] == true)
        .unwrap();
    assert!(
        asked.payload["reason"]
            .as_str()
            .unwrap()
            .contains("Edit a.txt")
    );
    let edit = done.iter().find(|p| p["name"] == "acp_agent:edit").unwrap();
    assert_eq!(edit["status"], "ok");

    // Rejected.
    let events = run(
        false,
        json!([{ "name": "acp_agent.task", "input": { "prompt": "edit a.txt" } }]),
    )
    .await;
    let done = finished(&events);
    let edit = done.iter().find(|p| p["name"] == "acp_agent:edit").unwrap();
    assert_eq!(edit["status"], "error");
    let parent = done.iter().find(|p| p["name"] == "acp_agent.task").unwrap();
    assert_eq!(parent["output"]["text"], "Working. ACP stopped.");
}
