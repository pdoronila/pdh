//! `pdh replay`: recorded tool results by default, model swaps, live tools,
//! and Phase 3 logs.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};

use common::{FakeServer, events, mock_profile, profile_with_model, repo_root, sse, workspace};
use pdh_daemon::replay::{ReplayOptions, replay};
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::json;
use tempfile::TempDir;

const BROKEN: &str = "$(( $1 - $2 ))";
const FIXED: &str = "$(( $1 + $2 ))";

/// Runs the mock sample-repo task; returns (session dir guard, log, profile).
async fn original(ws: &Path) -> (TempDir, PathBuf, PathBuf) {
    let dir = TempDir::new().unwrap();
    let profile = mock_profile(dir.path());
    let log = dir.path().join("session.jsonl");
    let session = Session::start(SessionOptions {
        profile: profile.clone(),
        workspace: ws.to_owned(),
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
    session.run_turn("Fix the failing test").await.unwrap();
    session.shutdown().await.unwrap();
    (dir, log, profile)
}

fn options(original: &Path, out: &Path) -> ReplayOptions {
    ReplayOptions {
        original: original.to_owned(),
        profile: None,
        swaps: Vec::new(),
        live_tools: false,
        workspace: None,
        session_dir: out.to_owned(),
        approvals: Approvals::Always(true),
        redaction_key: Some([1; 32]),
    }
}

fn break_calc(ws: &Path) {
    let calc = ws.join("calc.sh");
    let text = std::fs::read_to_string(&calc)
        .unwrap()
        .replace(FIXED, BROKEN);
    std::fs::write(calc, text).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn same_model_replay_is_identical_and_runs_no_tools() {
    let ws = workspace("sample-repo");
    let (_dir, log, _) = original(ws.path()).await;
    break_calc(ws.path());
    let out = TempDir::new().unwrap();

    let report = replay(options(&log, out.path())).await.unwrap();
    assert!(report.identical, "{}", report.diff);
    assert!(report.diff.contains("= shell.exec"), "{}", report.diff);
    assert!(report.diff.contains("identical"), "{}", report.diff);

    // Tools were answered from the recording, not run.
    let calc = std::fs::read_to_string(ws.path().join("calc.sh")).unwrap();
    assert!(calc.contains(BROKEN), "replay must not touch the workspace");
    let replayed = events(&report.log);
    let finished: Vec<_> = replayed
        .iter()
        .filter(|e| e.topic == "tool.call.finished")
        .collect();
    assert_eq!(finished.len(), 3);
    assert!(
        finished
            .iter()
            .all(|e| e.payload["replayed"] == true && e.payload["status"] == "ok")
    );
    assert!(replayed.iter().any(|e| e.topic == "session.replay"));
    pdh_log::verify(&report.log).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn swapped_model_shows_a_readable_diff() {
    let ws = workspace("sample-repo");
    let (_dir, log, _) = original(ws.path()).await;
    let server = FakeServer::start(vec![
        sse::openai_tool_call("call_a", "fs__read", json!({ "path": "calc.sh" })),
        sse::openai_tool_call("call_b", "fs__read", json!({ "path": "README.md" })),
        sse::openai_text("add() is wrong; I would change - to +.", None),
    ])
    .await;
    let out = TempDir::new().unwrap();
    let slot = format!(
        "[[plugin]]\nslot = \"model\"\nwasm = \"{{dist}}/model-openai-compat\"\nenv = [\"PDH_TEST_API_KEY\"]\nconfig = {{ base_url = \"{}/v1\", model = \"other\", api_key_env = \"PDH_TEST_API_KEY\" }}",
        server.url
    );
    let other = profile_with_model(out.path(), "other.toml", &slot);
    let mut opts = options(&log, &out.path().join("replay"));
    opts.swaps = vec![("model@1".into(), other)];

    let report = replay(opts).await.unwrap();
    let diff = &report.diff;
    assert!(!report.identical);
    assert!(diff.contains("swapped model@1="), "{diff}");
    assert!(diff.contains(r#"= fs.read {"path":"calc.sh"}"#), "{diff}");
    assert!(diff.contains("- fs.write"), "{diff}");
    assert!(diff.contains("- shell.exec"), "{diff}");
    assert!(diff.contains(r#"+ fs.read {"path":"README.md"}"#), "{diff}");
    assert!(
        diff.contains("(1 call(s) had no recorded result)"),
        "{diff}"
    );
    assert!(
        diff.contains("+ add() is wrong; I would change - to +."),
        "{diff}"
    );
    assert!(diff.contains("- Fixed add() in calc.sh"), "{diff}");
}

#[tokio::test(flavor = "multi_thread")]
async fn live_tools_run_in_the_given_workspace() {
    let ws = workspace("sample-repo");
    let (_dir, log, _) = original(ws.path()).await;
    let fresh = workspace("sample-repo");
    let out = TempDir::new().unwrap();

    let mut opts = options(&log, out.path());
    opts.live_tools = true;
    assert!(
        replay(options_live_without_ws(&log, out.path()))
            .await
            .is_err(),
        "--live-tools needs --workspace"
    );
    opts.workspace = Some(fresh.path().to_owned());
    let report = replay(opts).await.unwrap();
    assert!(report.identical, "{}", report.diff);
    let calc = std::fs::read_to_string(fresh.path().join("calc.sh")).unwrap();
    assert!(
        calc.contains(FIXED),
        "live tools edited the fresh workspace"
    );
    assert!(
        events(&report.log)
            .iter()
            .filter(|e| e.topic == "tool.call.finished")
            .all(|e| e.payload["replayed"].is_null())
    );
}

fn options_live_without_ws(log: &Path, out: &Path) -> ReplayOptions {
    let mut opts = options(log, &out.join("refused"));
    opts.live_tools = true;
    opts
}

#[tokio::test(flavor = "multi_thread")]
async fn phase3_logs_replay_with_an_explicit_profile() {
    let fixture = repo_root().join("fixtures/sessions/phase3-mock/session.jsonl");
    let ws = workspace("sample-repo");
    let out = TempDir::new().unwrap();

    let mut opts = options(&fixture, &out.path().join("replay"));
    assert!(
        replay(options(&fixture, &out.path().join("refused")))
            .await
            .is_err(),
        "needs --profile"
    );
    opts.profile = Some(mock_profile(out.path()));
    opts.workspace = Some(ws.path().to_owned());
    let report = replay(opts).await.unwrap();
    assert!(report.identical, "{}", report.diff);
}
