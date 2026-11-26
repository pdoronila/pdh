//! Test daemons end with the test that started them: `pdh daemon` watches
//! `PDH_DAEMON_PARENT_PID` and stops when that process is gone, even though
//! clients start it in its own process group (which nextest's kill of a
//! timed-out test's group does not reach). Without the variable a daemon
//! outlives its client, as the GUI, TUI and CLI need.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::DaemonGuard;
use pdh_client::pdh_protocol::runtime;
use pdh_daemon::parent_watch;
use tempfile::TempDir;

/// The cheapest client auto-start: `pdh run` connects (starting the daemon)
/// before it looks up its profile, then fails on the missing one and exits.
const START: &str = r#""$0" run --profile /nonexistent/pdh-lifetime.toml hi >/dev/null 2>&1"#;

fn wait_for_daemon(home: &Path) -> runtime::RuntimeInfo {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Some(info) = runtime::read(home) {
            return info;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("no daemon started: {}", daemon_log(home));
}

fn daemon_log(home: &Path) -> String {
    std::fs::read_to_string(home.join("daemon.log")).unwrap_or_default()
}

#[test]
fn daemon_stops_when_its_owning_process_is_killed() {
    let home = TempDir::new().unwrap();
    let guard = DaemonGuard::new(home.path());
    // The stand-in test process: owns the daemon its client starts, then
    // sleeps (exec keeps its pid, so $$ stays the watched process).
    let mut stand_in = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "PDH_DAEMON_PARENT_PID=$$; export PDH_DAEMON_PARENT_PID; {START}; exec sleep 600"
        ))
        .arg(env!("CARGO_BIN_EXE_pdh"))
        .env("PDH_HOME", home.path())
        .stdin(Stdio::null())
        // Its own group, so the kill below doesn't reach this test.
        .process_group(0)
        .spawn()
        .unwrap();
    let info = wait_for_daemon(home.path());
    assert!(parent_watch::alive(info.pid));

    // As nextest does with a timed-out test: SIGKILL its process group.
    let group = format!("-{}", stand_in.id());
    let killed = Command::new("kill")
        .args(["-KILL", "--", &group])
        .status()
        .unwrap();
    assert!(killed.success());
    stand_in.wait().unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while parent_watch::alive(info.pid) {
        assert!(
            Instant::now() < deadline,
            "daemon {} still running 10s after its owner died:\n{}",
            info.pid,
            daemon_log(home.path())
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // It stopped the clean way: its runtime files are gone.
    assert!(!info.socket.exists(), "{}", daemon_log(home.path()));
    assert!(runtime::read(home.path()).is_none());
    assert!(daemon_log(home.path()).contains("ended"));
    drop(guard);
}

#[test]
fn daemon_without_an_owner_outlives_its_client() {
    let home = TempDir::new().unwrap();
    let guard = DaemonGuard::new(home.path());
    let client = Command::new("sh")
        .arg("-c")
        .arg(START)
        .arg(env!("CARGO_BIN_EXE_pdh"))
        .env("PDH_HOME", home.path())
        .env_remove(parent_watch::ENV)
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(!client.success(), "the missing profile fails the client");
    let info = wait_for_daemon(home.path());
    // Several watch intervals after the client exited.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(parent_watch::alive(info.pid), "{}", daemon_log(home.path()));
    assert!(guard.stop(), "pdh daemon stop");
    assert!(!parent_watch::alive(info.pid));
}
