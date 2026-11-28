//! The task list over the protocol (ADR 0022): a session with the `tasks`
//! slot imports a subagent worktree left from before, shows it in its
//! `global` view, merges it from the view's button (what the GUI's Merge
//! does), and a second session sees the same list.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::mock_profile;
use pdh_client::pdh_protocol::{self as proto, Event, Notice};
use pdh_client::{Client, Notices};
use pdh_daemon::server::{Daemon, DaemonConfig, ServeOptions};
use serde_json::{Value, json};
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
        let Ok(notice) = tokio::time::timeout(Duration::from_secs(30), notices.recv()).await else {
            let seen: Vec<String> = out
                .iter()
                .map(|e: &Event| {
                    format!("{} {}", e.topic, e.payload)
                        .chars()
                        .take(300)
                        .collect()
                })
                .collect();
            panic!("timed out; saw:\n{}", seen.join("\n"));
        };
        let notice = notice.expect("connection closed");
        if let Notice::Event { event, .. } = notice {
            let done = stop(&event);
            out.push(*event);
            if done {
                return out;
            }
        }
    }
}

fn view_with(text: &'static str) -> impl Fn(&Event) -> bool {
    move |e| {
        e.topic == "ui.view.updated"
            && e.payload["region"] == "global"
            && e.payload["tree"].to_string().contains(text)
    }
}

async fn session(client: &Client, profile: &Path, ws: &Path) -> String {
    let id = client
        .call(proto::SessionCreate {
            profile: profile.to_owned(),
            workspace: ws.to_owned(),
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
            env: Default::default(),
        })
        .await
        .unwrap();
    id
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_worktree_is_imported_merged_from_its_button_and_seen_everywhere() {
    let home = TempDir::new().unwrap();
    // A repo, and a subagent worktree under $PDH_HOME/worktrees with work
    // on its branch that nothing tracks yet.
    let repo: PathBuf = home.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -q -b main && echo a>a && git add . && git commit -qm init",
    );
    let wt = home.path().join("worktrees/ab12cd34/repo");
    sh(
        &repo,
        &format!(
            "git worktree add -q -b pdh/sub-ab12cd34 {} && cd {} && echo b>b && git add b && git commit -qm 'pdh subagent: add b'",
            wt.display(),
            wt.display()
        ),
    );
    let base = mock_profile(home.path());
    let patch = home.path().join("tasks.patch.toml");
    // Native plugins use $PDH_HOME unless the slot says otherwise.
    std::fs::write(
        &patch,
        format!(
            "[[plugin]]\nslot = \"tasks\"\nnative = \"tasks\"\nconfig = {{ home = {:?} }}\n",
            home.path().display().to_string()
        ),
    )
    .unwrap();
    let composed = pdh_daemon::profile::compose(&base, home.path(), &[patch]).unwrap();
    let profile = home.path().join("effective-tasks.toml");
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
    let id = session(&client, &profile, &repo).await;

    // Imported on mount, with a Merge button and a count in the title.
    let events = until(&mut notices, view_with("Ready to merge · 1")).await;
    let view = events.last().unwrap();
    assert_eq!(view.payload["title"], "Tasks 1");
    assert!(view.payload["tree"].to_string().contains("add b"));
    let task = home.path().join("tasks/sub-ab12cd34.json");
    assert!(task.is_file());

    // The GUI's Merge: ui.command to the plugin.
    let out = client
        .call(proto::UiCommand {
            session_id: id.clone(),
            plugin: "pdh.tasks".into(),
            command: "merge".into(),
            args: json!({ "id": "sub-ab12cd34" }),
        })
        .await
        .unwrap();
    // It answers at once that it started (the gates run in the background).
    assert!(
        out["note"]
            .as_str()
            .unwrap()
            .starts_with("Checking and merging `sub-ab12cd34`"),
        "{out}"
    );
    let events = until(&mut notices, view_with("Merged · 1")).await;
    let merged = events
        .iter()
        .find(|e| e.topic == "task.merged")
        .expect("task.merged is logged");
    assert_eq!(merged.payload["into"], "main");
    assert_eq!(merged.payload["fast_forward"], true);
    assert_eq!(std::fs::read_to_string(repo.join("b")).unwrap(), "b\n");
    assert!(!wt.exists(), "the worktree is gone");
    assert!(
        !home.path().join("worktrees/ab12cd34").exists(),
        "and its folder"
    );
    let branches = std::process::Command::new("git")
        .args(["branch", "--list", "pdh/sub-*"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(branches.stdout.is_empty(), "and its branch");

    // A click that can't start says why, rather than nothing.
    for command in ["merge", "check"] {
        let out = client
            .call(proto::UiCommand {
                session_id: id.clone(),
                plugin: "pdh.tasks".into(),
                command: command.into(),
                args: json!({ "id": "sub-ab12cd34" }),
            })
            .await
            .unwrap();
        assert_eq!(
            out["note"], "`sub-ab12cd34` is already merged.",
            "{command}: {out}"
        );
    }

    // A second session reads the same list.
    let other = session(&client, &profile, &repo).await;
    let events = until(&mut notices, |e| {
        view_with("Merged · 1")(e) && e.payload.get("plugin").is_some()
    })
    .await;
    assert!(!events.is_empty());
    assert_ne!(other, id);
    daemon.shutdown().await;
}

/// A branch merged by other means (`self.merge`, git by hand) is marked
/// merged on the next look, and its worktree and branch go.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_merged_elsewhere_is_marked_merged_and_cleaned_up() {
    let home = TempDir::new().unwrap();
    let repo: PathBuf = home.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -q -b main && echo a>a && git add . && git commit -qm init",
    );
    let wt = home.path().join("worktrees/cd34ef56/repo");
    sh(
        &repo,
        &format!(
            "git worktree add -q -b pdh/sub-cd34ef56 {} && cd {} && echo c>c && git add c && git commit -qm 'pdh subagent: add c'",
            wt.display(),
            wt.display()
        ),
    );
    let base = mock_profile(home.path());
    let patch = home.path().join("tasks.patch.toml");
    std::fs::write(
        &patch,
        format!(
            "[[plugin]]\nslot = \"tasks\"\nnative = \"tasks\"\nconfig = {{ home = {:?} }}\n",
            home.path().display().to_string()
        ),
    )
    .unwrap();
    let composed = pdh_daemon::profile::compose(&base, home.path(), &[patch]).unwrap();
    let profile = home.path().join("effective-tasks.toml");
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
    let _id = session(&client, &profile, &repo).await;
    until(&mut notices, view_with("Ready to merge · 1")).await;
    // Merged outside the task list, then any change to the list.
    sh(&repo, "git merge -q --ff-only pdh/sub-cd34ef56");
    std::fs::write(home.path().join("tasks/poke"), "").unwrap();
    let events = until(&mut notices, view_with("Merged · 1")).await;
    assert!(
        events
            .iter()
            .any(|e| e.topic == "task.merged" && e.payload["by"] == "other")
    );
    assert!(!wt.exists(), "the worktree is gone");
    let branches = std::process::Command::new("git")
        .args(["branch", "--list", "pdh/sub-*"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(branches.stdout.is_empty(), "and its branch");
    daemon.shutdown().await;
}

/// ADR 0032 phase 1: `task.propose` files todos for the session's repo, at
/// most 3 a turn; a repeat merges into the open todo; a denied title is
/// answered "denied before"; `task.list {todos}` lists the open ones.
#[tokio::test(flavor = "multi_thread")]
async fn agents_propose_todos_with_limits_merging_and_denied_before() {
    let home = TempDir::new().unwrap();
    let ws = home.path().join("repo");
    std::fs::create_dir_all(ws.join(".pdh")).unwrap();
    sh(
        &ws,
        "git init -q -b main && echo a>a && git add . && git commit -qm init",
    );
    let propose = |title: &str| {
        json!({ "name": "task.propose", "input": { "title": title, "category": "regression",
                 "context": format!("{title}: seen in test.sh"), "prompt": "Fix it." } })
    };
    let script = json!({ "responses": [
        { "text": "filing", "tool_calls": [propose("one"), propose("two"), propose("three"), propose("four")] },
        { "text": "filed" },
        { "text": "again", "tool_calls": [propose("One!"), propose("denied idea"),
            { "name": "task.list", "input": { "todos": true } }] },
        { "text": "done" },
    ] });
    std::fs::write(ws.join(".pdh/mock-fix.json"), script.to_string()).unwrap();
    let base = mock_profile(home.path());
    let patch = home.path().join("tasks.patch.toml");
    std::fs::write(
        &patch,
        format!(
            "[[plugin]]\nslot = \"tasks\"\nnative = \"tasks\"\nconfig = {{ home = {:?} }}\n\n[[plugin]]\nslot = \"policy\"\nconfig = {{ rules = [{{ tool = \"task.*\", action = \"allow\" }}] }}\n",
            home.path().display().to_string()
        ),
    )
    .unwrap();
    let composed = pdh_daemon::profile::compose(&base, home.path(), &[patch]).unwrap();
    let profile = home.path().join("effective-tasks.toml");
    std::fs::write(&profile, toml::to_string(&composed.profile).unwrap()).unwrap();
    // A denied todo with the title proposed in turn 2.
    let store = pdh_daemon::tasks::Store::new(home.path());
    let repo = std::fs::canonicalize(&ws).unwrap();
    let mut denied = pdh_daemon::tasks::Task {
        id: "todo-denied".into(),
        title: "Denied idea".into(),
        kind: pdh_daemon::tasks::Kind::Todo,
        status: pdh_daemon::tasks::Status::Denied,
        repo: Some(repo.clone()),
        resolution: Some(pdh_daemon::tasks::Resolution {
            action: "deny".into(),
            reason: Some("not worth it".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    store.put(&mut denied).unwrap();

    let log = home.path().join("s.jsonl");
    let session = pdh_daemon::Session::start(pdh_daemon::SessionOptions {
        profile,
        workspace: ws.clone(),
        log_path: log.clone(),
        resume: false,
        approvals: pdh_daemon::Approvals::Always(true),
        transcript: None,
        redaction_key: Some([1; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    assert_eq!(
        session.run_turn("file them").await.unwrap()["text"],
        "filed"
    );
    assert_eq!(session.run_turn("and again").await.unwrap()["text"], "done");
    session.shutdown().await.unwrap();

    let events = common::events_hydrated(&log);
    let results: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "session.tool_result")
        .map(|e| &e.payload)
        .collect();
    assert_eq!(results.len(), 7);
    for r in &results[..3] {
        assert_eq!(r["is_error"], false, "{r}");
        assert_eq!(r["output"]["status"], "proposed", "{r}");
    }
    assert_eq!(results[3]["is_error"], true);
    assert!(
        results[3]["output"]["message"]
            .as_str()
            .unwrap()
            .contains("3 todos proposed this turn")
    );
    // Turn 2: a new turn, a new allowance; "One!" merges into "one".
    assert_eq!(results[4]["output"]["merged"], true, "{}", results[4]);
    assert_eq!(results[4]["output"]["occurrences"], 2);
    let denied_msg = results[5]["output"]["message"].as_str().unwrap();
    assert!(
        denied_msg.contains("denied before: not worth it"),
        "{denied_msg}"
    );
    let listed: Vec<&str> = results[6]["output"]["todos"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["title"].as_str())
        .collect();
    assert_eq!(listed.len(), 3, "{listed:?}");
    assert!(listed.contains(&"one") && !listed.contains(&"Denied idea"));

    let proposed = events.iter().filter(|e| e.topic == "task.proposed").count();
    assert_eq!(proposed, 4, "three new and one merge");
    let todos: Vec<pdh_daemon::tasks::Task> = store
        .all()
        .into_iter()
        .filter(|t| {
            t.kind == pdh_daemon::tasks::Kind::Todo
                && t.status == pdh_daemon::tasks::Status::Proposed
        })
        .collect();
    assert_eq!(todos.len(), 3);
    let one = todos.iter().find(|t| t.title == "one").unwrap();
    assert_eq!(one.repo.as_deref(), Some(repo.as_path()));
    assert_eq!((one.occurrences, one.source_turn), (2, Some(1)));
    assert_eq!(one.prompt.as_deref(), Some("Fix it."));
}
