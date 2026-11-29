//! The software factory's merge gate (ADR 0026): with the `factory` patch,
//! a repo's `.pdh/project.toml` checks run in the task's worktree, then a
//! reviewer session started through `sessions@1`; a failing check or a
//! blocking review stops the merge, an approval lets it through. The
//! project file is read from the main checkout, never the branch.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{mock_profile, repo_root};
use pdh_client::pdh_protocol::{self as proto, Event, Notice};
use pdh_client::{Client, Notices};
use pdh_daemon::server::{Daemon, DaemonConfig, ServeOptions};
use serde_json::json;
use tempfile::TempDir;

const TOKEN: &str = "test-token";

fn sh(dir: &Path, script: &str) {
    let ok = std::process::Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "{script}");
}

async fn until(notices: &mut Notices, stop: impl Fn(&Event) -> bool) -> Vec<Event> {
    let mut out = Vec::new();
    loop {
        let Ok(notice) = tokio::time::timeout(Duration::from_secs(60), notices.recv()).await else {
            let seen: Vec<String> = out
                .iter()
                .map(|e: &Event| {
                    format!("{} {}", e.topic, e.payload)
                        .chars()
                        .take(3000)
                        .collect()
                })
                .collect();
            panic!("timed out; saw:\n{}", seen.join("\n"));
        };
        if let Notice::Event { event, .. } = notice.expect("connection closed") {
            let done = stop(&event);
            out.push(*event);
            if done {
                return out;
            }
        }
    }
}

fn topic(t: &'static str) -> impl Fn(&Event) -> bool {
    move |e| e.topic == t
}

/// A mock reviewer profile answering with `verdict`'s JSON block.
fn reviewer(dir: &Path, name: &str) -> PathBuf {
    let d = dir.join(name);
    std::fs::create_dir_all(&d).unwrap();
    let base = mock_profile(&d);
    let text = std::fs::read_to_string(&base)
        .unwrap()
        .replace(".pdh/mock-fix.json", &format!(".pdh/{name}.json"));
    std::fs::write(&base, text).unwrap();
    base
}

fn reply(verdict: &str, finding: &str) -> String {
    let block =
        json!({ "verdict": verdict, "findings": [{ "file": "b", "line": 1, "text": finding }] });
    json!({ "responses": [{ "text": format!("Read it.\n```json\n{block}\n```") }] }).to_string()
}

fn project(repo: &Path, test: &str, review: Option<&Path>) {
    let agent = repo_root().join("agents/factory/reviewer.toml");
    let mut text = format!("[checks]\ntest = [[\"sh\", \"-c\", {test:?}]]\ntimeout_s = 30\n");
    if let Some(profile) = review {
        text.push_str(&format!(
            "\n[review]\nagent = {:?}\nprofile = {:?}\n",
            agent.display().to_string(),
            profile.display().to_string()
        ));
    }
    std::fs::create_dir_all(repo.join(".pdh")).unwrap();
    std::fs::write(repo.join(".pdh/project.toml"), text).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn checks_and_a_review_gate_the_merge() {
    let home = TempDir::new().unwrap();
    let repo = home.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -q -b main && echo a>a && git add . && git commit -qm init",
    );
    // The project file is the main checkout's, untracked: a failing test.
    project(&repo, "echo failing; exit 1", None);
    // A subagent's branch: its work and the reviewers' scripts.
    let wt = home.path().join("worktrees/ab12cd34/repo");
    let (block, approve) = (reply("block", "b is wrong"), reply("approve", "fine"));
    sh(
        &repo,
        &format!(
            "git worktree add -q -b pdh/sub-ab12cd34 {wt} && cd {wt} && echo b>b && mkdir -p .pdh \
             && printf '%s' '{block}' > .pdh/block.json && printf '%s' '{approve}' > .pdh/approve.json \
             && git add . && git commit -qm 'pdh subagent: add b'",
            wt = wt.display()
        ),
    );
    let patch = home.path().join("factory.patch.toml");
    std::fs::write(
        &patch,
        format!(
            "[[plugin]]\nslot = \"tasks\"\nnative = \"tasks\"\nconfig = {{ home = {:?}, factory = true }}\n\n[[plugin]]\nslot = \"sessions\"\nnative = \"sessions\"\n",
            home.path().display().to_string()
        ),
    )
    .unwrap();
    let base = mock_profile(home.path());
    let composed = pdh_daemon::profile::compose(&base, home.path(), &[patch]).unwrap();
    let profile = home.path().join("effective.toml");
    std::fs::write(&profile, toml::to_string(&composed.profile).unwrap()).unwrap();

    let socket = home.path().join("d.sock");
    let daemon = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.path().to_owned(),
            token: TOKEN.to_owned(),
            redaction_key: Some([9; 32]),
            safe: false,
            credentials: None,
        },
        socket: Some(socket.clone()),
        websocket: false,
        write_runtime_info: false,
    })
    .await
    .unwrap();
    let (client, mut notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();
    let id = client
        .call(proto::SessionCreate {
            profile: profile.clone(),
            workspace: repo.clone(),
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
        .session_id;
    client
        .call(proto::SessionAttach {
            session_id: id.clone(),
            topics: Vec::new(),
            from_seq: Some(0),
            compact: false,
            env: Default::default(),
        })
        .await
        .unwrap();
    until(&mut notices, |e| {
        e.topic == "ui.view.updated" && e.payload["tree"].to_string().contains("Check & merge")
    })
    .await;
    let merge = || proto::UiCommand {
        session_id: id.clone(),
        plugin: "pdh.tasks".into(),
        command: "merge".into(),
        args: json!({ "id": "sub-ab12cd34" }),
    };
    let task = || -> serde_json::Value {
        serde_json::from_str(
            &std::fs::read_to_string(home.path().join("tasks/sub-ab12cd34.json")).unwrap(),
        )
        .unwrap()
    };

    // 1. The main checkout's failing test blocks it, whatever the task's
    // own copy of the file says.
    std::fs::write(
        wt.join(".pdh/project.toml"),
        "[checks]\ntest = [[\"true\"]]\n",
    )
    .unwrap();
    client.call(merge()).await.unwrap();
    let events = until(&mut notices, topic("task.checks")).await;
    let checks = events.last().unwrap();
    assert_eq!(checks.payload["passed"], false);
    assert_eq!(checks.payload["results"][0]["name"], "test");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let t = task();
    assert_eq!(t["status"], "done");
    assert!(
        t["note"].as_str().unwrap().starts_with("test failed"),
        "{t}"
    );
    assert!(!repo.join("b").exists(), "not merged");
    std::fs::remove_file(wt.join(".pdh/project.toml")).unwrap();

    // 2. Passing checks, a reviewer that blocks: still not merged.
    project(&repo, "true", Some(&reviewer(home.path(), "block")));
    client.call(merge()).await.unwrap();
    let events = until(&mut notices, topic("task.review")).await;
    let review = events.last().unwrap();
    assert_eq!(review.payload["verdict"], "block");
    let reviewer_session = review.payload["session"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let t = task();
    assert_eq!(t["status"], "done");
    assert_eq!(t["note"], "the review blocked it: b:1: b is wrong");
    assert_eq!(t["review"]["session"], reviewer_session.as_str());
    assert!(!repo.join("b").exists(), "not merged");
    // The reviewer's session was delegated by the task's session.
    let by = std::fs::read_to_string(
        home.path()
            .join("sessions")
            .join(&reviewer_session)
            .join("delegated_by"),
    )
    .unwrap();
    assert_eq!(by, id);

    // 3. An approving reviewer, through Check: then Merge reuses it (no
    // second review) and merges.
    project(&repo, "true", Some(&reviewer(home.path(), "approve")));
    let check = proto::UiCommand {
        session_id: id.clone(),
        plugin: "pdh.tasks".into(),
        command: "check".into(),
        args: json!({ "id": "sub-ab12cd34" }),
    };
    client.call(check).await.unwrap();
    let events = until(&mut notices, |e| {
        e.topic == "ui.view.updated" && e.payload["tree"].to_string().contains("Check again")
    })
    .await;
    assert!(
        events
            .iter()
            .any(|e| e.topic == "task.review" && e.payload["verdict"] == "approve")
    );
    let card = events.last().unwrap().payload["tree"].to_string();
    assert!(
        card.contains("\"badges\"") && card.contains("✓ review: approve"),
        "{card}"
    );
    assert!(
        task()["passed"]["commit"].is_string(),
        "the pass is recorded"
    );
    client.call(merge()).await.unwrap();
    let events = until(&mut notices, topic("task.merged")).await;
    assert!(
        !events
            .iter()
            .any(|e| e.topic == "task.review" || e.topic == "task.checks"),
        "the passing check was reused"
    );
    assert_eq!(std::fs::read_to_string(repo.join("b")).unwrap(), "b\n");
    daemon.shutdown().await;
}
