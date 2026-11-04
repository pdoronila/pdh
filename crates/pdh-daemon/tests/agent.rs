//! Acceptance: the agent reads a file, edits it and runs the tests in a
//! sample repo, through every real plugin except the (scripted) model.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::process::Command;

use common::{SharedBuf, events, mock_profile, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::json;
use tempfile::TempDir;

#[tokio::test(flavor = "multi_thread")]
async fn agent_fixes_the_sample_repo() {
    let ws = workspace("sample-repo");
    let session_dir = TempDir::new().unwrap();
    let log_path = session_dir.path().join("session.jsonl");
    let transcript = SharedBuf::default();
    let session = Session::start(SessionOptions {
        profile: mock_profile(session_dir.path()),
        workspace: ws.path().to_owned(),
        log_path: log_path.clone(),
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

    let out = session.run_turn("Fix the failing test").await.unwrap();
    assert_eq!(out["steps"], 4);
    assert!(out["text"].as_str().unwrap().contains("sh test.sh passes"));
    session.shutdown().await.unwrap();

    // The file really changed and the tests really pass now.
    let calc = std::fs::read_to_string(ws.path().join("calc.sh")).unwrap();
    assert!(calc.contains("$(( $1 + $2 ))"), "{calc}");
    let rerun = Command::new("sh")
        .arg("test.sh")
        .current_dir(ws.path())
        .status()
        .unwrap();
    assert!(rerun.success());

    // The log has the whole story, hash-chained.
    pdh_log::verify(&log_path).unwrap();
    let events = events(&log_path);
    let finished: Vec<_> = events
        .iter()
        .filter(|e| e.topic == "tool.call.finished")
        .collect();
    let names: Vec<_> = finished
        .iter()
        .map(|e| e.payload["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["fs.read", "fs.write", "shell.exec"]);
    assert!(finished.iter().all(|e| e.payload["status"] == "ok"));
    assert_eq!(finished[2].payload["output"]["exit_code"], 0);
    // shell.* is behind `ask`: the approval round-trip is logged.
    let asked = events
        .iter()
        .filter(|e| e.topic == "tool.call.approval.requested")
        .count();
    let resolved = events
        .iter()
        .filter(|e| e.topic == "tool.call.approval.resolved")
        .count();
    assert_eq!((asked, resolved), (1, 1));
    // Test output streamed into the log line by line, linked to its call.
    let shell_call = &finished[2].payload["call_id"];
    let output: Vec<_> = events
        .iter()
        .filter(|e| e.topic == "tool.call.output" && &e.payload["call_id"] == shell_call)
        .map(|e| e.payload["text"].as_str().unwrap().trim().to_owned())
        .collect();
    assert!(output.contains(&"PASS".to_owned()), "{output:?}");
    // Model calls and the transcript were logged too.
    assert_eq!(
        events.iter().filter(|e| e.topic == "model.request").count(),
        4
    );
    let user = events.iter().find(|e| e.topic == "session.user").unwrap();
    assert_eq!(user.payload["text"], json!("Fix the failing test"));

    let text = transcript.text();
    for expected in [
        "› Fix the failing test",
        "⚙ fs.read",
        "⚙ shell.exec",
        "│ PASS",
        "✓ ok",
        "sh test.sh passes",
    ] {
        assert!(
            text.contains(expected),
            "transcript lacks {expected:?}:\n{text}"
        );
    }
}

#[test]
fn pdh_run_cli_works_end_to_end() {
    let ws = workspace("sample-repo");
    let session_dir = TempDir::new().unwrap();
    let profile = mock_profile(session_dir.path());
    let out = Command::new(env!("CARGO_BIN_EXE_pdh"))
        .args(["run", "--yes", "--profile"])
        .arg(&profile)
        .arg("--workspace")
        .arg(ws.path())
        .arg("--session")
        .arg(session_dir.path().join("s1"))
        .arg("Fix the failing test")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("⚙ shell.exec"), "{stdout}");
    assert!(stdout.contains("│ PASS"), "{stdout}");
    assert!(stderr.contains("resume with --resume"), "{stderr}");
    pdh_log::verify(session_dir.path().join("s1/session.jsonl")).unwrap();
}

/// `pdh run` without `--session` is a protocol client: it starts a daemon
/// (none is running in this fresh home), runs the turn there and leaves the
/// session behind for `--resume`.
#[test]
fn pdh_run_starts_a_daemon_and_runs_as_a_client() {
    let ws = workspace("sample-repo");
    let home = TempDir::new().unwrap();
    let profile = mock_profile(home.path());
    let pdh = env!("CARGO_BIN_EXE_pdh");
    let out = Command::new(pdh)
        .env("PDH_HOME", home.path())
        .args(["run", "--yes", "--profile"])
        .arg(&profile)
        .arg("--workspace")
        .arg(ws.path())
        .arg("Fix the failing test")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stop = || {
        Command::new(pdh)
            .env("PDH_HOME", home.path())
            .args(["daemon", "stop"])
            .output()
            .unwrap()
    };
    if !out.status.success() {
        stop();
        panic!("stdout:\n{stdout}\nstderr:\n{stderr}");
    }
    assert!(stdout.contains("⚙ shell.exec"), "{stdout}");
    assert!(stdout.contains("│ PASS"), "{stdout}");
    assert!(stderr.contains("resume with --resume"), "{stderr}");
    let info = pdh_client::pdh_protocol::runtime::read(home.path()).expect("daemon.json");
    let id = stderr
        .split("--resume ")
        .nth(1)
        .unwrap()
        .trim_end_matches([')', '\n'])
        .to_owned();
    let log = home.path().join("sessions").join(&id).join("session.jsonl");
    assert!(log.is_file(), "{}", log.display());
    assert!(stop().status.success());
    // The daemon removes its runtime files when it stops.
    for _ in 0..50 {
        if !info.socket.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(!info.socket.exists(), "daemon stopped");
    pdh_log::verify(&log).unwrap();
}
