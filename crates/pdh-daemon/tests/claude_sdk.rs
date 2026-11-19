//! model-claude-sdk (process plugin) against a fake `claude`: Claude only
//! proposes tool calls; PDH's registry, policy and log execute them.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::PathBuf;
use std::process::Command;

use common::{events, profile_with_model, repo_root, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use tempfile::TempDir;

/// Builds the process plugin and the fake CLI; returns their paths.
fn binaries() -> (PathBuf, PathBuf) {
    let target = repo_root().join("target/plugin-tests-proc");
    let status = Command::new(env!("CARGO"))
        .current_dir(repo_root())
        .args([
            "build",
            "-q",
            "-p",
            "model-claude-sdk",
            "--bins",
            "--target-dir",
        ])
        .arg(&target)
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .unwrap();
    assert!(status.success());
    (
        target.join("debug/model-claude-sdk"),
        target.join("debug/fake-claude"),
    )
}

/// The plugin's directory under `dir`, pointing at the built binary.
fn plugin_dir(dir: &std::path::Path, plugin_bin: &std::path::Path) -> PathBuf {
    let plugin_dir = dir.join("model-claude-sdk");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let src = repo_root().join("proc-plugins/model-claude-sdk");
    let manifest = std::fs::read_to_string(src.join("pdh-plugin.toml"))
        .unwrap()
        .replace(
            r#"command = ["model-claude-sdk"]"#,
            &format!("command = [{:?}]", plugin_bin.display().to_string()),
        );
    std::fs::write(plugin_dir.join("pdh-plugin.toml"), manifest).unwrap();
    std::fs::copy(
        src.join("config.schema.json"),
        plugin_dir.join("config.schema.json"),
    )
    .unwrap();
    plugin_dir
}

/// Behind the router (as claude-plan is in the coding profile), the model
/// the router picks is the one `claude` runs, not the configured default.
#[tokio::test(flavor = "multi_thread")]
async fn claude_sdk_runs_the_routed_model() {
    let (plugin_bin, fake) = binaries();
    let dir = TempDir::new().unwrap();
    let plugin_dir = plugin_dir(dir.path(), &plugin_bin);
    let slots = format!(
        "[[plugin]]\nslot = \"model\"\nnative = \"router\"\nconfig = {{ models = [\"claude-plan/claude-sonnet-5-5\"] }}\n\n[[plugin]]\nslot = \"claude-plan\"\nprocess = \"{}\"\nas = \"model-provider@1\"\nconfig = {{ claude_bin = \"{}\", model = \"claude-opus-5-5\" }}",
        plugin_dir.display(),
        fake.display()
    );
    let profile = profile_with_model(dir.path(), "profile.toml", &slots);
    let ws = workspace("sample-repo");
    let log = dir.path().join("session.jsonl");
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
    session.run_turn("What does calc.sh define?").await.unwrap();
    session.shutdown().await.unwrap();
    let events = events(&log);
    let request = events.iter().find(|e| e.topic == "model.request").unwrap();
    assert_eq!(request.payload["model"], "claude-sonnet-5-5");
    assert_eq!(request.payload["provider"], "claude-plan");
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_sdk_only_proposes_and_pdh_executes() {
    propose_then_continue(&[]).await;
}

/// Regression: under load the plugin can read Claude's MCP `tools/call`
/// before the `tool_use` block that proposes it. The turn must still hand
/// the call to PDH instead of waiting for a second request that never comes.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_requested_before_its_proposal_is_read_still_runs() {
    propose_then_continue(&["--fake-late-tool-use"]).await;
}

/// Turn 1 proposes `fs.read` and PDH runs it; turn 2 reuses the process.
async fn propose_then_continue(extra_args: &[&str]) {
    let (plugin_bin, fake) = binaries();
    let dir = TempDir::new().unwrap();
    let plugin_dir = plugin_dir(dir.path(), &plugin_bin);
    let slot = format!(
        "[[plugin]]\nslot = \"model\"\nprocess = \"{}\"\nconfig = {{ claude_bin = \"{}\", model = \"test\", extra_args = {:?} }}",
        plugin_dir.display(),
        fake.display(),
        extra_args
    );
    let profile = profile_with_model(dir.path(), "profile.toml", &slot);
    let ws = workspace("sample-repo");
    let log = dir.path().join("session.jsonl");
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

    let turn =
        |prompt| tokio::time::timeout(std::time::Duration::from_secs(30), session.run_turn(prompt));
    let first = turn("What does calc.sh define?")
        .await
        .expect("turn 1 hung")
        .unwrap();
    assert_eq!(first["steps"], 2);
    assert_eq!(first["text"], "calc.sh defines add() and mul().");
    // Same claude process: it remembers this is turn 2.
    let second = turn("Still there?").await.expect("turn 2 hung").unwrap();
    assert_eq!(second["text"], "Still here.");
    session.shutdown().await.unwrap();

    pdh_log::verify(&log).unwrap();
    let events = events(&log);
    // The tool ran through PDH's registry with the full lifecycle…
    let lifecycle: Vec<&str> = events
        .iter()
        .filter(|e| e.payload["call_id"] == "toolu_1" && e.topic.starts_with("tool.call."))
        .map(|e| e.topic.as_str())
        .collect();
    assert_eq!(
        lifecycle,
        [
            "tool.call.requested",
            "tool.call.policy",
            "tool.call.started",
            "tool.call.finished"
        ]
    );
    let finished = events
        .iter()
        .find(|e| e.topic == "tool.call.finished")
        .unwrap();
    assert_eq!(finished.payload["name"], "fs.read");
    assert_eq!(finished.payload["status"], "ok");
    // …logged by the PDH plugins, with model events from the process plugin.
    assert_eq!(finished.source.id, "pdh.tool-registry");
    let request = events.iter().find(|e| e.topic == "model.request").unwrap();
    assert_eq!(request.source.id, "pdh.model.claude-sdk");
}

/// When the plan's limit refuses a turn, the router treats it as a rate
/// limit: it falls back to the next provider and keeps claude-plan cooling
/// until the reset time Claude reported.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_rate_limit_falls_back_to_the_next_provider() {
    let (plugin_bin, fake) = binaries();
    let dir = TempDir::new().unwrap();
    let plugin_dir = plugin_dir(dir.path(), &plugin_bin);
    let ws = workspace("sample-repo");
    std::fs::write(
        ws.path().join(".pdh/fallback.json"),
        r#"{ "responses": [{ "text": "answered by the fallback" }, { "text": "still the fallback" }] }"#,
    )
    .unwrap();
    let slots = format!(
        "[[plugin]]\nslot = \"model\"\nnative = \"router\"\nconfig = {{ models = [\"claude-plan/claude-opus-5-5\", \"fallback\"], cooldown_s = 1 }}\n\n[[plugin]]\nslot = \"claude-plan\"\nprocess = \"{}\"\nas = \"model-provider@1\"\nconfig = {{ claude_bin = \"{}\", extra_args = [\"--fake-rate-limit\"] }}\n\n[[plugin]]\nslot = \"fallback\"\nwasm = \"{{dist}}/model-mock\"\nas = \"model-provider@1\"\nconfig = {{ fixture = \".pdh/fallback.json\", model = \"mock-fallback\" }}",
        plugin_dir.display(),
        fake.display()
    );
    let profile = profile_with_model(dir.path(), "profile.toml", &slots);
    let log = dir.path().join("session.jsonl");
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
    let first = session.run_turn("hello").await.unwrap();
    assert_eq!(first["text"], "answered by the fallback");
    // cooldown_s is 1, but Claude said the limit resets in an hour, so the
    // next turn goes straight to the fallback.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let second = session.run_turn("again").await.unwrap();
    assert_eq!(second["text"], "still the fallback");
    session.shutdown().await.unwrap();

    let events = events(&log);
    let routed: Vec<(String, String)> = events
        .iter()
        .filter(|e| e.topic == "model.routed")
        .map(|e| {
            (
                e.payload["provider"].as_str().unwrap().to_owned(),
                e.payload["reason"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        routed,
        [
            ("claude-plan".into(), "preferred".into()),
            ("fallback".into(), "fallback:rate_limit".into()),
            ("fallback".into(), "preferred".into()),
        ]
    );
    let failed = &events
        .iter()
        .find(|e| e.topic == "model.routed" && e.payload["reason"] == "fallback:rate_limit")
        .unwrap()
        .payload["failed"][0];
    assert_eq!(failed["class"], "rate_limit");
    assert!(
        failed["error"].as_str().unwrap().contains("retry-after:"),
        "{failed}"
    );
}
