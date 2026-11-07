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
    let (plugin_bin, fake) = binaries();
    let dir = TempDir::new().unwrap();
    let plugin_dir = dir.path().join("model-claude-sdk");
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
    let slot = format!(
        "[[plugin]]\nslot = \"model\"\nprocess = \"{}\"\nconfig = {{ claude_bin = \"{}\", model = \"test\" }}",
        plugin_dir.display(),
        fake.display()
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

    let first = session.run_turn("What does calc.sh define?").await.unwrap();
    assert_eq!(first["steps"], 2);
    assert_eq!(first["text"], "calc.sh defines add() and mul().");
    // Same claude process: it remembers this is turn 2.
    let second = session.run_turn("Still there?").await.unwrap();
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
