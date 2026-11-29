//! Self-upgrade (Phase 10, ADR 0013) with real `pdh daemon` processes: the
//! new daemon takes over the socket and resumes every session from its log;
//! a failed handoff leaves the old daemon serving with its sessions.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use common::{mock_profile, workspace};
use pdh_client::pdh_protocol::{self as proto, Notice};
use pdh_client::{Client, Notices};
use pdh_kernel::Event;
use serde_json::json;
use tempfile::TempDir;

struct Rig {
    home: TempDir,
    ws: TempDir,
    dir: TempDir,
    daemon: Child,
}

impl Rig {
    async fn new() -> Self {
        let home = TempDir::new().unwrap();
        let dir = TempDir::new().unwrap();
        let ws = workspace("sample-repo");
        std::fs::write(
            ws.path().join(".pdh/mock-fix.json"),
            json!({ "responses": [{ "text": "first answer" }, { "text": "second answer" }, { "text": "third answer" }] }).to_string(),
        )
        .unwrap();
        let log = std::fs::File::create(home.path().join("daemon.log")).unwrap();
        // Owned by this test (PDH_DAEMON_PARENT_PID): it, and any successor
        // it hands over to, stop when the test process ends.
        let daemon = common::pdh(home.path())
            .arg("daemon")
            .env_remove("PDH_SAFE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let rig = Self {
            home,
            ws,
            dir,
            daemon,
        };
        for _ in 0..200 {
            if rig.info().is_some_and(|i| i.pid == rig.daemon.id()) {
                return rig;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the daemon did not start: {}", rig.daemon_log());
    }

    fn info(&self) -> Option<proto::runtime::RuntimeInfo> {
        proto::runtime::read(self.home.path())
    }

    fn daemon_log(&self) -> String {
        std::fs::read_to_string(self.home.path().join("daemon.log")).unwrap_or_default()
    }

    async fn connect(&self) -> (Client, Notices) {
        let info = self.info().expect("daemon.json");
        Client::connect(&info.socket, &info.token, "upgrade-test")
            .await
            .unwrap()
    }

    async fn create(&self, client: &Client) -> String {
        client
            .call(proto::SessionCreate {
                profile: mock_profile(self.dir.path()),
                workspace: self.ws.path().to_owned(),
                env: Default::default(),
                title: None,
                patches: Vec::new(),
                safe: false,
                agent: None,
                codemax: None,
                code_mode: None,
            })
            .await
            .unwrap()
            .session_id
    }

    fn log(&self, id: &str) -> PathBuf {
        self.home
            .path()
            .join("sessions")
            .join(id)
            .join("session.jsonl")
    }

    /// A candidate "new build": a copy of this pdh binary.
    fn candidate(&self) -> PathBuf {
        let path = self.dir.path().join("candidate-pdh");
        std::fs::copy(env!("CARGO_BIN_EXE_pdh"), &path).unwrap();
        path
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        if let Some(info) = self.info() {
            let _ = Command::new("kill").arg(info.pid.to_string()).status();
        }
    }
}

fn gate_for(binary: &Path) -> serde_json::Value {
    json!({ "passed": true, "binary_hash": pdh_daemon::eval::file_hash(binary).unwrap(), "regressions": [] })
}

async fn turn(client: &Client, notices: &mut Notices, id: &str, text: &str) -> Vec<Event> {
    client
        .call(proto::TurnSubmit {
            session_id: id.into(),
            text: text.into(),
            images: Vec::new(),
            when: None,
        })
        .await
        .unwrap();
    let mut out = Vec::new();
    loop {
        let notice = tokio::time::timeout(Duration::from_secs(60), notices.recv())
            .await
            .expect("timed out")
            .expect("connection closed");
        if let Notice::Event { event, .. } = notice {
            let done = event.topic == "session.turn.finished";
            out.push(*event);
            if done {
                return out;
            }
        }
    }
}

async fn attach(client: &Client, id: &str) -> proto::Attached {
    client
        .call(proto::SessionAttach {
            session_id: id.into(),
            topics: Vec::new(),
            from_seq: None,
            compact: false,
            env: Default::default(),
        })
        .await
        .unwrap()
}

fn events(log: &Path) -> Vec<Event> {
    common::events(log)
}

fn answer(events: &[Event]) -> String {
    events
        .iter()
        .rev()
        .find(|e| e.topic == "session.assistant")
        .and_then(|e| e.payload["text"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_hands_over_the_socket_and_every_live_session() {
    let mut rig = Rig::new().await;
    let old_pid = rig.daemon.id();
    let (client, mut notices) = rig.connect().await;
    let id = rig.create(&client).await;
    attach(&client, &id).await;
    let first = turn(&client, &mut notices, &id, "hello").await;
    assert_eq!(answer(&first), "first answer");
    let socket = rig.info().unwrap().socket;

    let candidate = rig.candidate();
    let upgraded = client
        .call(proto::DaemonUpgrade {
            binary: candidate.clone(),
            gate: gate_for(&candidate),
            commit: Some("abc123".into()),
        })
        .await
        .unwrap();
    assert_ne!(upgraded.pid, old_pid);
    assert_eq!(upgraded.sessions, std::slice::from_ref(&id));

    // The old daemon exits; its connection closes.
    let mut exited = false;
    for _ in 0..100 {
        if rig.daemon.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(exited, "the old daemon kept running: {}", rig.daemon_log());
    // The successor owns the same socket path and daemon.json; the old
    // daemon's shutdown didn't remove them.
    let info = rig.info().expect("daemon.json after the handoff");
    assert_eq!(info.pid, upgraded.pid);
    assert_eq!(info.socket, socket);
    assert!(socket.exists());

    // Clients reconnect through daemon.json and continue the same session.
    let (client, mut notices) = rig.connect().await;
    let status = client.call(proto::DaemonInfo::default()).await.unwrap();
    assert_eq!(status.pid, upgraded.pid);
    assert_eq!(status.upgraded_from.as_ref().unwrap()["pid"], old_pid);
    assert_eq!(
        status.binary.as_ref().and_then(|b| b.file_name()).unwrap(),
        "candidate-pdh"
    );
    let attached = attach(&client, &id).await;
    assert!(!attached.resumed, "the successor resumed it already");
    assert_eq!(attached.state, proto::SessionState::Idle);
    let second = turn(&client, &mut notices, &id, "still there?").await;
    assert_eq!(answer(&second), "second answer");

    // Stop the successor (flushing its logs) before reading.
    drop(client);
    Command::new("kill")
        .arg(upgraded.pid.to_string())
        .status()
        .unwrap();
    for _ in 0..100 {
        if rig.info().is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        rig.info().is_none(),
        "the successor removes its own files on stop"
    );

    // One log, intact, with the whole history and the handoff in it.
    let log = rig.log(&id);
    pdh_log::verify(&log).unwrap();
    let all = events(&log);
    let topics: Vec<&str> = all.iter().map(|e| e.topic.as_str()).collect();
    let pos = |t: &str| topics.iter().position(|x| *x == t).unwrap();
    assert_eq!(all.iter().filter(|e| e.topic == "session.user").count(), 2);
    assert!(pos("daemon.handoff.started") < pos("daemon.handoff.finished"));
    let resumed = all
        .iter()
        .filter(|e| e.topic == "session.started")
        .nth(1)
        .expect("a resumed session.started");
    assert_eq!(resumed.payload["resumed"], true);
    let finished = &all[pos("daemon.handoff.finished")];
    assert_eq!(finished.payload["from"]["pid"], old_pid);
    assert_eq!(finished.payload["to"]["pid"], upgraded.pid);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_handoff_keeps_the_old_daemon_and_its_sessions() {
    let mut rig = Rig::new().await;
    let pid = rig.daemon.id();
    let (client, mut notices) = rig.connect().await;
    let id = rig.create(&client).await;
    attach(&client, &id).await;
    turn(&client, &mut notices, &id, "hello").await;

    // Wrong build for the gate: refused before anything is touched.
    let candidate = rig.candidate();
    let refused = client
        .call(proto::DaemonUpgrade {
            binary: candidate.clone(),
            gate: json!({ "passed": true, "binary_hash": "not-this-one" }),
            commit: None,
        })
        .await;
    assert!(refused.unwrap_err().to_string().contains("another build"));
    let failed_gate = client
        .call(proto::DaemonUpgrade {
            binary: candidate.clone(),
            gate: json!({ "passed": false, "binary_hash": pdh_daemon::eval::file_hash(&candidate).unwrap() }),
            commit: None,
        })
        .await;
    assert!(
        failed_gate
            .unwrap_err()
            .to_string()
            .contains("did not pass")
    );

    // Another protocol: refused (clients would be locked out).
    let other = rig.dir.path().join("other-protocol");
    std::fs::write(
        &other,
        "#!/bin/sh\nif [ \"$1\" = version ]; then echo '{\"version\":\"9\",\"protocol\":99}'; exit 0; fi\nexit 3\n",
    )
    .unwrap();
    make_executable(&other);
    let mismatch = client
        .call(proto::DaemonUpgrade {
            binary: other.clone(),
            gate: gate_for(&other),
            commit: None,
        })
        .await;
    assert!(mismatch.unwrap_err().to_string().contains("protocol 99"));

    // A build that dies on start: the sessions come back here.
    let broken = rig.dir.path().join("broken");
    std::fs::write(
        &broken,
        format!(
            "#!/bin/sh\nif [ \"$1\" = version ]; then echo '{{\"version\":\"9\",\"protocol\":{}}}'; exit 0; fi\nexit 3\n",
            proto::PROTOCOL_VERSION
        ),
    )
    .unwrap();
    make_executable(&broken);
    let failed = client
        .call(proto::DaemonUpgrade {
            binary: broken.clone(),
            gate: gate_for(&broken),
            commit: None,
        })
        .await;
    assert!(
        failed
            .unwrap_err()
            .to_string()
            .contains("exited before it was ready"),
        "{}",
        rig.daemon_log()
    );
    assert!(
        rig.daemon.try_wait().unwrap().is_none(),
        "the old daemon must keep running"
    );
    let status = client.call(proto::DaemonInfo::default()).await.unwrap();
    assert_eq!(status.pid, pid);
    assert!(!status.upgrading);
    assert_eq!(status.sessions, 1);
    assert_eq!(rig.info().unwrap().pid, pid);

    // The same session keeps working on the old daemon.
    let (client, mut notices) = rig.connect().await;
    attach(&client, &id).await;
    let again = turn(&client, &mut notices, &id, "still there?").await;
    assert_eq!(answer(&again), "second answer");
    // Stop the daemon (flushing its logs) before reading.
    drop(client);
    Command::new("kill").arg(pid.to_string()).status().unwrap();
    for _ in 0..100 {
        if rig.daemon.try_wait().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let all = events(&rig.log(&id));
    let reasons: Vec<&str> = all
        .iter()
        .filter(|e| e.topic == "daemon.upgrade.failed")
        .filter_map(|e| e.payload["reason"].as_str())
        .collect();
    assert!(
        reasons.iter().any(|r| r.contains("another build")),
        "{reasons:?}"
    );
    assert!(reasons.iter().any(|r| r.contains("exited")), "{reasons:?}");
    pdh_log::verify(rig.log(&id)).unwrap();
}

fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
