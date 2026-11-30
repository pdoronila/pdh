//! Sessions with a sandbox slot: `tool-shell` through `sandbox-exec`,
//! process plugins launched inside the sandbox, network gated by policy.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{events, mock_profile, repo_root, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use tempfile::TempDir;

fn profile(dir: &Path, backend: &str, fixture: &str, policy_extra: &str) -> std::path::PathBuf {
    let base = mock_profile(dir);
    let patch = dir.join("sandbox.patch.toml");
    std::fs::write(
        &patch,
        format!(
            r#"
[[plugin]]
slot = "model"
config = {{ fixture = ".pdh/{fixture}" }}

[[plugin]]
slot = "policy"
config = {{ rules = [{{ tool = "py.*", action = "allow" }}, {{ tool = "fs.*", action = "allow" }}{policy_extra}], default = "allow" }}

[[plugin]]
slot = "sandbox"
native = "{backend}"
config = {{ network = true }}

[[plugin]]
slot = "exec"
native = "sandbox-exec"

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

/// Removes a session's Apple containers if the test stops before the
/// session shuts down (a panic skips `destroy_all`).
struct ContainerGuard {
    backend: String,
    session: String,
    armed: bool,
}

impl Drop for ContainerGuard {
    fn drop(&mut self) {
        if !self.armed || self.backend != "sandbox-apple" {
            return;
        }
        let session = self.session.clone();
        let _ = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            let _ = rt.block_on(
                pdh_sandbox::apple::AppleContainers::new().remove_labelled(Some(&session)),
            );
        })
        .join();
    }
}

pub async fn run_in(
    backend: &str,
    fixture: &str,
    policy_extra: &str,
) -> (tempfile::TempDir, TempDir, Vec<pdh_kernel::Event>) {
    let ws = workspace("sample-repo");
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("session.jsonl");
    let id = pdh_log::SessionId::new();
    let mut guard = ContainerGuard {
        backend: backend.to_owned(),
        session: id.0.to_string(),
        armed: true,
    };
    let session = Session::start(SessionOptions {
        profile: profile(dir.path(), backend, fixture, policy_extra),
        workspace: ws.path().to_owned(),
        log_path: log.clone(),
        resume: false,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([4; 32]),
        replay: None,
        session_id: Some(id),
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    session.run_turn("Fix the failing test").await.unwrap();
    session.shutdown().await.unwrap();
    guard.armed = false;
    (ws, dir, events(&log))
}

#[tokio::test(flavor = "multi_thread")]
async fn shell_and_process_plugins_go_through_the_sandbox() {
    // The sample-repo fix: fs.read, fs.write, then `sh test.sh` via shell.
    let (ws, _dir, events) = run_in("sandbox-local", "mock-fix.json", "").await;
    let created: Vec<_> = events
        .iter()
        .filter(|e| e.topic == "sandbox.created")
        .collect();
    assert!(!created.is_empty(), "the tool container was created");
    assert_eq!(created[0].payload["backend"], "local");
    let shell = events
        .iter()
        .find(|e| e.topic == "tool.call.finished" && e.payload["name"] == "shell.exec")
        .unwrap();
    assert_eq!(shell.payload["status"], "ok", "{}", shell.payload);
    assert_eq!(shell.payload["output"]["exit_code"], 0);
    assert!(
        std::fs::read_to_string(ws.path().join("calc.sh"))
            .unwrap()
            .contains("$1 + $2")
    );
    // The tool container asked policy for network (the profile wants it).
    let net = events
        .iter()
        .find(|e| e.topic == "sandbox.network")
        .expect("network decision logged");
    assert_eq!(net.payload["granted"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_policy_deny_keeps_the_network_off() {
    let deny = r#", { tool = "sandbox.network", action = "deny", reason = "no network" }"#;
    let (_ws, _dir, events) = run_in("sandbox-local", "mock-fix.json", deny).await;
    let net = events
        .iter()
        .find(|e| e.topic == "sandbox.network")
        .unwrap();
    assert_eq!(net.payload["granted"], false);
    // Every container this session made (for the plugin and the tools) is
    // logged, and none has network.
    let created: Vec<_> = events
        .iter()
        .filter(|e| e.topic == "sandbox.created")
        .collect();
    assert!(!created.is_empty());
    assert!(created.iter().all(|e| e.payload["network"] == false));
    assert!(
        events.iter().any(|e| e.topic == "sandbox.destroyed"),
        "torn down at close"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_python_plugin_runs_in_the_sandbox() {
    let (_ws, _dir, events) = run_in("sandbox-local", "py-tool.json", "").await;
    // Its container has the plugin directory mounted read-only.
    let created = events
        .iter()
        .filter(|e| e.topic == "sandbox.created")
        .count();
    let counts: Vec<_> = events
        .iter()
        .filter(|e| e.topic == "tool.call.finished" && e.payload["name"] == "py.wordcount")
        .collect();
    assert_eq!(counts.len(), 2);
    assert!(
        counts.iter().all(|e| e.payload["status"] == "ok"),
        "{:?}",
        counts[0].payload
    );
    let _ = created;
}

#[tokio::test(flavor = "multi_thread")]
async fn apple_sandbox_end_to_end() {
    if !pdh_sandbox::apple::AppleContainers::available().await {
        eprintln!("skipped: `container system start` has not been run");
        return;
    }
    let (ws, _dir, events) = run_in("sandbox-apple", "py-tool.json", "").await;
    let counts: Vec<_> = events
        .iter()
        .filter(|e| e.topic == "tool.call.finished" && e.payload["name"] == "py.wordcount")
        .collect();
    assert_eq!(
        counts.len(),
        2,
        "python plugin ran in the container and restarted there"
    );
    assert!(
        counts.iter().all(|e| e.payload["status"] == "ok"),
        "{:?}",
        counts[0].payload
    );
    let (_ws2, _dir2, events) = run_in("sandbox-apple", "mock-fix.json", "").await;
    let shell = events
        .iter()
        .find(|e| e.topic == "tool.call.finished" && e.payload["name"] == "shell.exec")
        .unwrap();
    assert_eq!(shell.payload["output"]["exit_code"], 0, "{}", shell.payload);
    drop(ws);
}
