//! `pdh run --in-process` without --session: the session's log carries the
//! id its `sessions/<id>` folder names (the leftover sweep relies on it).

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::process::Command;

use common::{events, mock_profile, workspace};
use tempfile::TempDir;

#[test]
fn an_in_process_session_logs_the_id_of_its_folder() {
    let home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    let profile = mock_profile(dir.path());
    let ws = workspace("sample-repo");
    let out = Command::new(env!("CARGO_BIN_EXE_pdh"))
        .args(["run", "--in-process", "--yes", "--profile"])
        .arg(&profile)
        .arg("--workspace")
        .arg(ws.path())
        .arg("Fix the failing test")
        .env("PDH_HOME", home.path())
        .env("PDH_DAEMON_PARENT_PID", std::process::id().to_string())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let dirs: Vec<_> = std::fs::read_dir(home.path().join("sessions"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    let name = dirs[0].file_name().unwrap().to_string_lossy().into_owned();
    let log = events(&dirs[0].join("session.jsonl"));
    assert!(log.iter().any(|e| e.topic == "session.started"));
    for e in &log {
        assert_eq!(e.session.to_string(), name, "{} at seq {}", e.topic, e.seq);
    }
}
