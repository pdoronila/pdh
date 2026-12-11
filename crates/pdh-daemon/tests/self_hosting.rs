//! Phase 10 acceptance, with a real `pdh daemon` process and a scripted
//! model: in one session, PDH
//! 1. tries a deliberately worse change in a worktree: the eval gate blocks
//!    it and `self.upgrade` refuses it;
//! 2. adds a small "kernel feature" in a worktree, passes `self.check` and
//!    the eval gate, asks a human (guarded), and upgrades itself;
//! 3. is still the same live session on the new daemon, with its history.
//!
//! The "repo" is a miniature PDH checkout: the real eval suite, a build
//! script that produces a `pdh` binary and a plugins-dist (the worse branch
//! leaves tool-fs out), and a test script.

#![allow(clippy::unwrap_used, clippy::expect_used)]
// Self-hosting is compiled out of a no-selfhost build (ADR 0043).
#![cfg(not(feature = "no-selfhost"))]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use common::{dist, repo_root};
use pdh_client::pdh_protocol::{self as proto, Notice};
use pdh_client::{Client, Notices};
use pdh_kernel::Event;
use serde_json::{Value, json};
use tempfile::TempDir;

const GOOD_BUILD: &str = r#"#!/bin/sh
# Builds "pdh" and its plugins (in tests: copies them).
set -e
mkdir -p "$CARGO_TARGET_DIR/debug" plugins-dist
cp "$PDH_TEST_BIN" "$CARGO_TARGET_DIR/debug/pdh"
for p in "$PDH_TEST_DIST"/*; do ln -sfn "$p" "plugins-dist/$(basename "$p")"; done
"#;

const BAD_BUILD: &str = r#"#!/bin/sh
# A "refactor" of the build that loses the file tools.
set -e
mkdir -p "$CARGO_TARGET_DIR/debug" plugins-dist
cp "$PDH_TEST_BIN" "$CARGO_TARGET_DIR/debug/pdh"
for p in "$PDH_TEST_DIST"/*; do
  [ "$(basename "$p")" = tool-fs ] && continue
  ln -sfn "$p" "plugins-dist/$(basename "$p")"
done
"#;

const KERNEL: &str = "pub fn shutdown() {}\n";
const KERNEL_WITH_FEATURE: &str = "pub fn shutdown() {}\n\n/// The last seq written to the log.\npub fn head_seq() -> u64 { 0 }\n";

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let target = to.join(path.file_name().unwrap());
        if path.is_dir() {
            copy(&path, &target);
        } else {
            std::fs::copy(&path, &target).unwrap();
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=test", "-c", "user.email=test@pdh.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A mock profile (test plugins) whose model reads `fixture`.
fn mock_profile_text(fixture: &str) -> String {
    std::fs::read_to_string(repo_root().join("profiles/test/mock.toml"))
        .unwrap()
        .replace("../../plugins-dist", &dist().display().to_string())
        .replace(".pdh/mock-fix.json", fixture)
}

/// Replaces the `[[plugin]]` block for `slot` in `text`.
fn replace_slot(text: &str, slot: &str, block: &str) -> String {
    let start = text
        .find(&format!("[[plugin]]\nslot = \"{slot}\""))
        .unwrap();
    let end = start + text[start..].find("\n\n").unwrap_or(text.len() - start);
    format!("{}{block}{}", &text[..start], &text[end..])
}

fn call(name: &str, input: Value) -> Value {
    json!({ "tool_calls": [{ "name": name, "input": input }] })
}

struct Rig {
    home: TempDir,
    repo: TempDir,
    dir: TempDir,
    daemon: Child,
}

impl Rig {
    async fn new() -> Self {
        let home = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let dir = TempDir::new().unwrap();
        let r = repo.path();
        // The miniature PDH checkout.
        copy(&repo_root().join("evals"), &r.join("evals"));
        copy(
            &repo_root().join("fixtures/sample-repo"),
            &r.join("fixtures/sample-repo"),
        );
        // The profiles the eval tasks run on (`mock_profile`).
        std::fs::create_dir_all(r.join("profiles/test")).unwrap();
        for p in ["mock.toml", "mock-coding.toml"] {
            std::fs::copy(
                repo_root().join("profiles/test").join(p),
                r.join("profiles/test").join(p),
            )
            .unwrap();
        }
        // The patch the suite's `[task.code_mode]` tasks mount.
        std::fs::create_dir_all(r.join("profiles/patches")).unwrap();
        std::fs::copy(
            repo_root().join("profiles/patches/code-mode.toml"),
            r.join("profiles/patches/code-mode.toml"),
        )
        .unwrap();
        std::fs::write(r.join("build.sh"), GOOD_BUILD).unwrap();
        std::fs::write(
            r.join("test.sh"),
            "#!/bin/sh\necho checking kernel.txt\ngrep -q 'fn head_seq' kernel.txt\n",
        )
        .unwrap();
        std::fs::write(r.join("kernel.txt"), KERNEL).unwrap();
        std::fs::write(r.join(".gitignore"), "plugins-dist/\n").unwrap();
        std::fs::create_dir_all(r.join(".pdh")).unwrap();
        // Children's scripts and profiles (committed: worktrees check them out).
        std::fs::write(
            r.join(".pdh/child-bad.json"),
            json!({ "responses": [
                call("fs.write", json!({ "path": "build.sh", "content": BAD_BUILD })),
                call("fs.write", json!({ "path": "kernel.txt", "content": KERNEL_WITH_FEATURE })),
                { "text": "Simplified the build and added head_seq." }
            ] })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            r.join(".pdh/child-good.json"),
            json!({ "responses": [
                call("fs.write", json!({ "path": "kernel.txt", "content": KERNEL_WITH_FEATURE })),
                { "text": "Added Kernel::head_seq." }
            ] })
            .to_string(),
        )
        .unwrap();
        git(r, &["init", "-q", "-b", "main"]);
        git(r, &["add", "-A"]);
        git(r, &["commit", "-qm", "mini pdh"]);

        let log = std::fs::File::create(home.path().join("daemon.log")).unwrap();
        // Owned by this test (PDH_DAEMON_PARENT_PID): it, and any successor
        // it hands over to, stop when the test process ends.
        let daemon = common::pdh(home.path())
            .arg("daemon")
            .env("PDH_TEST_BIN", env!("CARGO_BIN_EXE_pdh"))
            .env("PDH_TEST_DIST", dist())
            .env_remove("PDH_SAFE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let rig = Self {
            home,
            repo,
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
        Client::connect(&info.socket, &info.token, "self-hosting-test")
            .await
            .unwrap()
    }

    fn child_profile(&self, name: &str) -> PathBuf {
        let path = self.dir.path().join(format!("child-{name}.toml"));
        std::fs::write(&path, mock_profile_text(&format!(".pdh/child-{name}.json"))).unwrap();
        path
    }

    /// The self-hosting session's profile: the router (self-improvement,
    /// hard limits) over a scripted provider, subagents, the ledger and
    /// pdh.selfhost configured for the mini repo.
    fn profile(&self) -> PathBuf {
        let d = dist().display().to_string();
        let r = self.repo.path().display().to_string();
        let target = self.dir.path().join("target").display().to_string();
        let text = mock_profile_text(".pdh/self.json");
        let text = replace_slot(
            &text,
            "model",
            r#"[[plugin]]
slot = "model"
native = "router"
config = { models = ["mock"], agent = "selfhost", self_improvement = true, session_budget = { tokens = 50000000 }, daily_budget = { tokens = 500000000 } }"#,
        );
        let text = replace_slot(
            &text,
            "policy",
            &format!(
                r#"[[plugin]]
slot = "policy"
wasm = "{d}/policy-basic"
config = {{ rules = [{{ tool = "fs.*", action = "allow" }}, {{ tool = "agent.run", action = "allow" }}, {{ tool = "self.*", action = "allow" }}], default = "deny" }}"#
            ),
        );
        let text = format!(
            r#"{text}
[[plugin]]
slot = "mock"
wasm = "{d}/model-mock"
as = "model-provider@1"
config = {{ fixture = ".pdh/self.json" }}

[[plugin]]
slot = "budgets"
native = "budget-ledger"

[[plugin]]
slot = "agents"
native = "subagent"

[[plugin]]
slot = "selfhost"
native = "selfhost"
config = {{ repo = "{r}", evals = "{r}/evals", build = [["sh", "build.sh"]], test = [["sh", "test.sh"]], target_dir = "{target}", binary = "debug/pdh", candidate_dist = "plugins-dist" }}
"#
        );
        let path = self.dir.path().join("selfhost.toml");
        std::fs::write(&path, text).unwrap();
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

/// Submits a turn and runs it to `session.turn.finished`, approving every
/// request like the human at the TUI; returns the guarded requests seen.
async fn turn(client: &Client, notices: &mut Notices, id: &str, text: &str) -> Vec<Value> {
    client
        .call(proto::TurnSubmit {
            session_id: id.into(),
            text: text.into(),
            images: Vec::new(),
            when: None,
        })
        .await
        .unwrap();
    let mut asked = Vec::new();
    loop {
        let notice = tokio::time::timeout(Duration::from_secs(300), notices.recv())
            .await
            .expect("timed out")
            .expect("connection closed");
        let Notice::Event { event, .. } = notice else {
            continue;
        };
        match event.topic.as_str() {
            "tool.call.approval.requested" => {
                asked.push(event.payload.clone());
                client
                    .call(proto::ApprovalRespond {
                        session_id: id.into(),
                        call_id: event.payload["call_id"].as_str().unwrap().into(),
                        approved: true,
                        stop: false,
                    })
                    .await
                    .unwrap();
            }
            "session.turn.finished" => return asked,
            "session.turn.failed" => panic!("turn failed: {}", event.payload),
            _ => {}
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

fn finished<'a>(events: &'a [Event], tool: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|e| e.topic == "tool.call.finished" && e.payload["name"] == tool)
        .map(|e| &e.payload)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn pdh_blocks_a_worse_change_then_ships_a_kernel_feature_and_survives_its_own_upgrade() {
    let mut rig = Rig::new().await;
    let old_pid = rig.daemon.id();
    let bad = rig.child_profile("bad");
    let good = rig.child_profile("good");
    let task = |task: &str, profile: &Path| {
        call(
            "agent.run",
            json!({ "tasks": [{ "task": task, "worktree": true, "profile": profile }] }),
        )
    };
    std::fs::write(
        rig.repo.path().join(".pdh/self.json"),
        json!({ "responses": [
            // Turn 1: a worse change.
            task("Simplify build.sh and add Kernel::head_seq", &bad),
            call("self.eval", json!({})),
            call("self.upgrade", json!({})),
            { "text": "The eval gate blocked that change; nothing was upgraded." },
            // Turn 2: the kernel feature, done properly.
            task("Add Kernel::head_seq to kernel.txt and commit", &good),
            call("self.check", json!({})),
            call("self.eval", json!({})),
            call("self.upgrade", json!({})),
            { "text": "Tests and the eval gate pass; upgrading when this turn ends." },
            // Turn 3, on the new daemon.
            { "text": "Running on the new build, with our history." }
        ] })
        .to_string(),
    )
    .unwrap();

    let (client, mut notices) = rig.connect().await;
    let id = client
        .call(proto::SessionCreate {
            profile: rig.profile(),
            workspace: rig.repo.path().to_owned(),
            env: Default::default(),
            title: Some("self-hosting".into()),
            patches: Vec::new(),
            safe: false,
            agent: None,
            codemax: None,
            code_mode: None,
        })
        .await
        .unwrap()
        .session_id;
    attach(&client, &id).await;

    let asked1 = turn(&client, &mut notices, &id, "Try simplifying the build").await;
    let asked2 = turn(
        &client,
        &mut notices,
        &id,
        "Add a small kernel feature: Kernel::head_seq",
    )
    .await;
    // Both upgrades asked a human (guarded), whatever the policy said.
    for asked in [&asked1, &asked2] {
        let upgrade = asked
            .iter()
            .find(|a| a["name"] == "self.upgrade")
            .expect("self.upgrade asked for approval");
        assert_eq!(upgrade["guarded"], true);
    }

    // The handoff: the old daemon exits once the session is idle. Allow as
    // long as the daemon itself does (version check plus successor ready).
    let mut exited = false;
    for _ in 0..1800 {
        if rig.daemon.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(exited, "no handoff: {}", rig.daemon_log());
    let new = rig.info().expect("the successor's daemon.json");
    assert_ne!(new.pid, old_pid);

    // The same session, live on the new daemon.
    let (client, mut notices) = rig.connect().await;
    let status = client.call(proto::DaemonInfo::default()).await.unwrap();
    assert_eq!(status.upgraded_from.as_ref().unwrap()["pid"], old_pid);
    // It runs the build self.eval judged, kept under $PDH_HOME/builds.
    let binary = status.binary.clone().unwrap().canonicalize().unwrap();
    let builds = rig.home.path().canonicalize().unwrap().join("builds");
    assert!(binary.starts_with(&builds), "{}", binary.display());
    let attached = attach(&client, &id).await;
    assert!(!attached.resumed);
    turn(&client, &mut notices, &id, "Are you still there?").await;

    // Flush: stop the successor, then read the one log.
    drop(client);
    Command::new("kill")
        .arg(new.pid.to_string())
        .status()
        .unwrap();
    for _ in 0..100 {
        if rig.info().is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let log = rig
        .home
        .path()
        .join("sessions")
        .join(&id)
        .join("session.jsonl");
    pdh_log::verify(&log).unwrap();
    let events = common::events_hydrated(&log);
    let gates: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "eval.gate")
        .map(|e| &e.payload)
        .collect();
    assert_eq!(gates.len(), 2, "{gates:?}");

    // 1. The worse change: blocked by the gate, refused by self.upgrade.
    assert_eq!(gates[0]["passed"], false, "{}", gates[0]);
    assert!(
        gates[0]["regressions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["rule"] == "now fails"),
        "{}",
        gates[0]
    );
    let upgrades = finished(&events, "self.upgrade");
    assert_eq!(upgrades[0]["status"], "error", "{}", upgrades[0]);
    assert!(
        upgrades[0]
            .to_string()
            .contains("needs a passing self.eval")
    );
    assert!(events.iter().any(|e| e.topic == "selfhost.refused"));

    // 2. The feature: tests green, gate passed, upgrade scheduled.
    let check = finished(&events, "self.check");
    assert_eq!(check[0]["output"]["passed"], true, "{}", check[0]);
    // Its output streamed live, caused by its tool.call.started.
    let outputs = |call_id: &Value| -> Vec<&Event> {
        events
            .iter()
            .filter(|e| e.topic == "tool.call.output" && &e.payload["call_id"] == call_id)
            .collect()
    };
    let started = |call_id: &Value| -> u64 {
        events
            .iter()
            .find(|e| e.topic == "tool.call.started" && &e.payload["call_id"] == call_id)
            .unwrap()
            .seq
    };
    let check_id = &check[0]["call_id"];
    assert!(check_id.is_string(), "{}", check[0]);
    let streamed = outputs(check_id);
    assert!(
        streamed.iter().any(|e| e.payload["text"]
            .as_str()
            .unwrap()
            .contains("checking kernel.txt")),
        "{streamed:?}"
    );
    let check_started = started(check_id);
    for e in &streamed {
        assert_eq!(e.cause, Some(check_started), "{e:?}");
    }
    let evals = finished(&events, "self.eval");
    let eval_id = &evals[1]["call_id"];
    assert!(eval_id.is_string(), "{}", evals[1]);
    assert!(!outputs(eval_id).is_empty(), "self.eval streamed nothing");
    assert_eq!(gates[1]["passed"], true, "{}", gates[1]);
    assert_eq!(upgrades[1]["status"], "ok", "{}", upgrades[1]);
    assert_eq!(upgrades[1]["output"]["scheduled"], true);
    assert_eq!(gates[1]["commit"], upgrades[1]["output"]["commit"]);
    let topics: Vec<&str> = events.iter().map(|e| e.topic.as_str()).collect();
    let pos = |t: &str| topics.iter().position(|x| *x == t).unwrap();
    assert!(pos("selfhost.upgrade.scheduled") < pos("daemon.handoff.started"));
    assert!(pos("daemon.handoff.started") < pos("daemon.handoff.finished"));

    // 3. Still the same session with its whole history.
    assert_eq!(
        events.iter().filter(|e| e.topic == "session.user").count(),
        3
    );
    let last = events
        .iter()
        .rev()
        .find(|e| e.topic == "session.assistant")
        .unwrap();
    assert_eq!(
        last.payload["text"],
        "Running on the new build, with our history."
    );
    assert!(
        events
            .iter()
            .any(|e| e.topic == "session.started" && e.payload["resumed"] == true)
    );

    // Nothing was merged: the main checkout is as it was.
    assert_eq!(
        std::fs::read_to_string(rig.repo.path().join("kernel.txt")).unwrap(),
        KERNEL
    );
}
