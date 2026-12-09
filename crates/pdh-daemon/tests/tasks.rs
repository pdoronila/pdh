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
            compact: false,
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

/// Agents manage todos, not only file them: `task.update` edits, reopens and
/// denies one, `task.done` closes it (logged as triaged), `task.delete`
/// removes one, `task.list {todos}` includes started todos, and tasks that
/// are not todos are refused. (Proposed ids are random, so the todos the
/// script manages are seeded with fixed ids.)
#[tokio::test(flavor = "multi_thread")]
async fn agents_manage_todos_done_edit_delete_and_reopen() {
    use pdh_daemon::tasks::{Kind, Status, Task};
    let home = TempDir::new().unwrap();
    let ws = home.path().join("repo");
    std::fs::create_dir_all(ws.join(".pdh")).unwrap();
    sh(
        &ws,
        "git init -q -b main && echo a>a && git add . && git commit -qm init",
    );
    let call = |name: &str, input: Value| json!({ "text": name, "tool_calls": [{ "name": name, "input": input }] });
    let script = json!({ "responses": [
        call("task.propose", json!({ "title": "Fresh one", "category": "idea", "context": "seen here" })),
        call("task.update", json!({ "id": "todo-m", "title": "Managed todo", "context": "more context", "category": "follow_up" })),
        call("task.done", json!({ "id": "todo-m", "summary": "fixed in abc123" })),
        call("task.update", json!({ "id": "todo-m", "status": "proposed" })),
        call("task.update", json!({ "id": "todo-m", "status": "denied", "reason": "not worth it" })),
        call("task.propose", json!({ "title": "Managed todo", "category": "idea", "context": "again" })),
        call("task.delete", json!({ "id": "todo-x" })),
        call("task.list", json!({ "todos": true })),
        call("task.update", json!({ "id": "t-mine", "title": "nope" })),
        call("task.delete", json!({ "id": "t-mine" })),
        call("task.update", json!({ "id": "todo-s", "status": "denied" })),
        // Transitions an agent may not make, and a blank edit.
        call("task.update", json!({ "id": "todo-m", "status": "denied", "reason": "again" })),
        call("task.done", json!({ "id": "todo-m" })),
        call("task.update", json!({ "id": "todo-p", "status": "proposed" })),
        call("task.update", json!({ "id": "todo-d", "status": "denied", "reason": "meh" })),
        call("task.update", json!({ "id": "todo-p", "title": "  ", "status": "" })),
        call("task.update", json!({ "id": "todo-p", "prompt": "" })),
        call("task.update", json!({ "id": "todo-p", "prompt": 12 })),
        { "text": "managed" },
    ] });
    std::fs::write(ws.join(".pdh/mock-fix.json"), script.to_string()).unwrap();
    let base = mock_profile(home.path());
    let patch = home.path().join("tasks.patch.toml");
    std::fs::write(
        &patch,
        format!(
            "[[plugin]]\nslot = \"tasks\"\nnative = \"tasks\"\nconfig = {{ home = {:?} }}\n\n[[plugin]]\nslot = \"policy\"\nconfig = {{ rules = [{{ tool = \"task.*\", action = \"allow\" }}] }}\n\n[[plugin]]\nslot = \"loop\"\nconfig = {{ max_steps = 30 }}\n",
            home.path().display().to_string()
        ),
    )
    .unwrap();
    let composed = pdh_daemon::profile::compose(&base, home.path(), &[patch]).unwrap();
    let profile = home.path().join("effective-tasks.toml");
    std::fs::write(&profile, toml::to_string(&composed.profile).unwrap()).unwrap();
    let store = pdh_daemon::tasks::Store::new(home.path());
    let repo = std::fs::canonicalize(&ws).unwrap();
    let seed = |id: &str, title: &str, kind: Kind, status: Status, child: Option<&str>| {
        let mut t = Task {
            id: id.into(),
            title: title.into(),
            kind,
            status,
            repo: Some(repo.clone()),
            context: "seen in test.sh".into(),
            child_session: child.map(str::to_owned),
            ..Default::default()
        };
        store.put(&mut t).unwrap();
    };
    seed("todo-m", "Manage me", Kind::Todo, Status::Proposed, None);
    seed("todo-x", "Delete me", Kind::Todo, Status::Proposed, None);
    seed(
        "todo-s",
        "Started one",
        Kind::Todo,
        Status::Accepted,
        Some("01child"),
    );
    seed("t-mine", "My own work", Kind::Agent, Status::Pending, None);
    seed("todo-p", "Still open", Kind::Todo, Status::Proposed, None);
    let mut tp = store.get("todo-p").unwrap();
    tp.prompt = Some("seed-prompt".into());
    store.put(&mut tp).unwrap();
    seed("todo-d", "Finished", Kind::Todo, Status::Done, None);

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
        session.run_turn("manage them").await.unwrap()["text"],
        "managed"
    );
    session.shutdown().await.unwrap();

    let events = common::events_hydrated(&log);
    let results: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "session.tool_result")
        .map(|e| &e.payload)
        .collect();
    assert_eq!(results.len(), 18, "{results:#?}");
    let msg = |r: &Value| {
        r["output"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    // Propose, edit, done, reopen, deny all succeed.
    for r in &results[..5] {
        assert_eq!(r["is_error"], false, "{r}");
    }
    assert_eq!(results[1]["output"]["title"], "Managed todo");
    assert_eq!(results[2]["output"]["status"], "done");
    assert_eq!(results[3]["output"]["status"], "proposed");
    assert_eq!(results[4]["output"]["status"], "denied");
    // Denied: the same title is not proposed again.
    assert_eq!(results[5]["is_error"], true);
    assert!(msg(results[5]).contains("denied before"), "{}", results[5]);
    // Deleted.
    assert_eq!(results[6]["is_error"], false, "{}", results[6]);
    assert!(store.get("todo-x").is_none(), "its file is gone");
    // The started todo is listed, with its session.
    let rows = results[7]["output"]["todos"].as_array().unwrap();
    let started = rows
        .iter()
        .find(|t| t["id"] == "todo-s")
        .unwrap_or_else(|| panic!("{rows:?}"));
    assert_eq!(started["child_session"], "01child");
    assert_eq!(started["status"], "accepted");
    assert!(
        !rows.iter().any(|t| t["id"] == "todo-m"),
        "denied is not open"
    );
    // Not todos.
    for r in &results[8..10] {
        assert_eq!(r["is_error"], true, "{r}");
        assert!(msg(r).contains("not a todo"), "{r}");
    }
    assert_eq!(store.get("t-mine").unwrap().title, "My own work");
    // Denying needs a reason.
    assert_eq!(results[10]["is_error"], true, "{}", results[10]);
    assert!(
        msg(results[10]).contains("needs a reason"),
        "{}",
        results[10]
    );
    assert_eq!(store.get("todo-s").unwrap().status, Status::Accepted);
    // Refused transitions and the blank edit.
    for (r, said) in results[11..16].iter().zip([
        "is already denied",
        "is denied already",
        "is already open",
        "is already done",
        "nothing to change",
    ]) {
        assert_eq!(r["is_error"], true, "{r}");
        assert!(msg(r).contains(said), "{said}: {r}");
    }
    // A present prompt counts as an edit even when empty: it clears it.
    assert_eq!(results[16]["is_error"], false, "{}", results[16]);
    assert_eq!(store.get("todo-p").unwrap().prompt, None);
    assert_eq!(store.get("todo-p").unwrap().title, "Still open");
    // A non-string prompt is not an edit either: nothing to change.
    assert_eq!(results[17]["is_error"], true, "{}", results[17]);
    assert!(
        msg(results[17]).contains("nothing to change"),
        "{}",
        results[17]
    );
    assert_eq!(store.get("todo-d").unwrap().status, Status::Done);

    let m = store.get("todo-m").unwrap();
    assert_eq!(m.title, "Managed todo");
    assert_eq!(m.context, "more context");
    assert_eq!(m.category, Some(pdh_daemon::tasks::Category::FollowUp));
    assert_eq!(m.status, Status::Denied);
    let res = m.resolution.unwrap();
    assert_eq!(
        (res.action.as_str(), res.reason.as_deref()),
        ("deny", Some("not worth it"))
    );
    assert!(!res.by.is_empty(), "records who");
    let triaged: Vec<String> = events
        .iter()
        .filter(|e| e.topic == "task.triaged")
        .map(|e| {
            format!(
                "{} {}",
                e.payload["action"].as_str().unwrap(),
                e.payload["id"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(
        triaged,
        [
            "edit todo-m",
            "done todo-m",
            "reopen todo-m",
            "deny todo-m",
            "delete todo-x",
            "edit todo-p"
        ]
    );
}

/// A todo reopened by `task.update` is proposed again, its session
/// forgotten; the resolution says "reopen".
#[tokio::test(flavor = "multi_thread")]
async fn a_reopened_todo_is_proposed_without_its_session() {
    use pdh_daemon::tasks::{Kind, Status, Task};
    let home = TempDir::new().unwrap();
    let ws = home.path().join("repo");
    std::fs::create_dir_all(ws.join(".pdh")).unwrap();
    sh(
        &ws,
        "git init -q -b main && echo a>a && git add . && git commit -qm init",
    );
    let script = json!({ "responses": [
        { "text": "reopen", "tool_calls": [{ "name": "task.update", "input": { "id": "todo-r", "status": "proposed" } }] },
        { "text": "reopened" },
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
    let store = pdh_daemon::tasks::Store::new(home.path());
    let mut t = Task {
        id: "todo-r".into(),
        title: "Started then dropped".into(),
        kind: Kind::Todo,
        status: Status::Accepted,
        child_session: Some("01child".into()),
        ..Default::default()
    };
    store.put(&mut t).unwrap();
    let session = pdh_daemon::Session::start(pdh_daemon::SessionOptions {
        profile,
        workspace: ws.clone(),
        log_path: home.path().join("s.jsonl"),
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
        session.run_turn("reopen it").await.unwrap()["text"],
        "reopened"
    );
    session.shutdown().await.unwrap();
    let r = store.get("todo-r").unwrap();
    assert_eq!(r.status, Status::Proposed);
    assert_eq!(r.child_session, None);
    assert_eq!(r.resolution.unwrap().action, "reopen");
}

/// A started todo whose session is alive is locked: an agent's reopen,
/// deny or delete is refused, naming the session, unless it passes
/// `force: true`. (The session working on it is, here, the caller itself.)
#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_todo_is_locked_while_its_session_is_alive() {
    use pdh_daemon::tasks::{Kind, Status, Task};
    let home = TempDir::new().unwrap();
    let repo: PathBuf = home.path().join("repo");
    std::fs::create_dir_all(repo.join(".pdh")).unwrap();
    sh(
        &repo,
        "git init -q -b main && echo a>a && git add . && git commit -qm init",
    );
    let call = |name: &str, input: Value| json!({ "text": name, "tool_calls": [{ "name": name, "input": input }] });
    let script = json!({ "responses": [
        call("task.update", json!({ "id": "todo-l", "status": "proposed" })),
        call("task.update", json!({ "id": "todo-l", "status": "denied", "reason": "no" })),
        call("task.delete", json!({ "id": "todo-l" })),
        call("task.update", json!({ "id": "todo-l", "title": "Locked, still editable" })),
        call("task.update", json!({ "id": "todo-l", "status": "proposed", "force": true })),
        { "text": "tried" },
    ] });
    std::fs::write(repo.join(".pdh/mock-fix.json"), script.to_string()).unwrap();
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
    let store = pdh_daemon::tasks::Store::new(home.path());
    store
        .put(&mut Task {
            id: "todo-l".into(),
            title: "Being worked on".into(),
            kind: Kind::Todo,
            status: Status::Accepted,
            repo: Some(std::fs::canonicalize(&repo).unwrap()),
            context: "seen in test.sh".into(),
            child_session: Some(id.clone()),
            ..Default::default()
        })
        .unwrap();

    client
        .call(proto::TurnSubmit {
            session_id: id.clone(),
            text: "leave it alone?".into(),
            images: Vec::new(),
            when: None,
        })
        .await
        .unwrap();
    let seen = std::cell::Cell::new(0);
    let events = until(&mut notices, |e| {
        if e.topic == "session.tool_result" {
            seen.set(seen.get() + 1);
        }
        seen.get() == 5
    })
    .await;
    let results: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "session.tool_result")
        .map(|e| &e.payload)
        .collect();
    let msg = |r: &Value| {
        r["output"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    for r in &results[..3] {
        assert_eq!(r["is_error"], true, "{r}");
        assert!(msg(r).contains(&format!("locked by session {id}")), "{r}");
        assert!(msg(r).contains("force: true"), "{r}");
    }
    // Edits are not locked; `force` overrides.
    assert_eq!(results[3]["is_error"], false, "{}", results[3]);
    assert_eq!(results[4]["is_error"], false, "{}", results[4]);
    let l = store.get("todo-l").unwrap();
    assert_eq!(l.title, "Locked, still editable");
    assert_eq!(l.status, Status::Proposed);
    assert_eq!(l.child_session, None);
    daemon.shutdown().await;
}

/// The first `session.user` text and the mode in session `id`'s files,
/// waiting for its first turn.
async fn first_turn(home: &Path, id: &str) -> (String, String) {
    let dir = home.join("sessions").join(id);
    for _ in 0..300 {
        if let Ok(events) = pdh_log::Reader::open(dir.join("session.jsonl"))
            .and_then(|r| r.collect::<Result<Vec<_>, _>>())
            && let Some(user) = events.iter().find(|e| e.topic == "session.user")
        {
            let settings: Value = std::fs::read_to_string(dir.join("settings.json"))
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
            return (
                user.payload["text"].as_str().unwrap_or_default().to_owned(),
                settings["mode"].as_str().unwrap_or("ask").to_owned(),
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("session {id} never started a turn");
}

/// ADR 0032 phase 2: a todo's Plan, Codemax and Start buttons have the
/// daemon start a session in the todo's repo, on its prompt, in plan mode,
/// with codemax on, or in the default mode; the todo is then researching or
/// accepted, with the session.
#[tokio::test(flavor = "multi_thread")]
async fn a_todo_starts_its_session_in_plan_codemax_or_the_default_mode() {
    let home = TempDir::new().unwrap();
    let repo: PathBuf = home.path().join("repo");
    std::fs::create_dir_all(repo.join(".pdh")).unwrap();
    sh(
        &repo,
        "git init -q -b main && echo a>a && git add . && git commit -qm init",
    );
    std::fs::write(
        repo.join(".pdh/mock-fix.json"),
        json!({ "responses": [{ "text": "on it" }, { "text": "on it" }, { "text": "on it" }] })
            .to_string(),
    )
    .unwrap();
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
    let text = toml::to_string(&composed.profile).unwrap();
    let profile = home.path().join("effective-tasks.toml");
    std::fs::write(&profile, &text).unwrap();
    // New sessions start on `coding`: here, the same mock profile.
    std::fs::create_dir_all(home.path().join("profiles")).unwrap();
    std::fs::write(home.path().join("profiles/coding.toml"), &text).unwrap();

    let store = pdh_daemon::tasks::Store::new(home.path());
    let canonical = std::fs::canonicalize(&repo).unwrap();
    let todo = |id: &str, prompt: Option<&str>| pdh_daemon::tasks::Task {
        id: id.into(),
        title: format!("Todo {id}"),
        kind: pdh_daemon::tasks::Kind::Todo,
        status: pdh_daemon::tasks::Status::Proposed,
        repo: Some(canonical.clone()),
        context: "Seen in test.sh".into(),
        prompt: prompt.map(str::to_owned),
        category: Some(pdh_daemon::tasks::Category::FollowUp),
        occurrences: 1,
        ..Default::default()
    };
    store
        .put(&mut todo("todo-a", Some("Make the cache warm.")))
        .unwrap();
    store.put(&mut todo("todo-b", None)).unwrap();
    store.put(&mut todo("todo-c", None)).unwrap();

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
    let (client, _notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();
    let id = session(&client, &profile, &repo).await;
    let press = |command: &'static str, todo: &'static str| {
        let client = &client;
        let id = id.clone();
        async move {
            client
                .call(proto::UiCommand {
                    session_id: id,
                    plugin: "pdh.tasks".into(),
                    command: command.into(),
                    args: json!({ "id": todo }),
                })
                .await
                .unwrap()
        }
    };

    let out = press("plan", "todo-a").await;
    assert_eq!(out["action"]["kind"], "open-session", "{out}");
    let planned = out["action"]["session"].as_str().unwrap().to_owned();
    let (text, mode) = first_turn(home.path(), &planned).await;
    assert!(
        text.starts_with("Research this before anything is built."),
        "{text}"
    );
    assert!(text.contains("Make the cache warm."), "{text}");
    assert_eq!(mode, "plan");

    let out = press("start", "todo-b").await;
    let started = out["action"]["session"].as_str().unwrap().to_owned();
    assert_ne!(started, planned);
    let (text, mode) = first_turn(home.path(), &started).await;
    assert!(text.starts_with("Todo todo-b\n\nSeen in test.sh"), "{text}");
    assert_ne!(mode, "plan");

    let out = press("codemax", "todo-c").await;
    assert_eq!(out["action"]["kind"], "open-session", "{out}");
    let codemaxed = out["action"]["session"].as_str().unwrap().to_owned();
    assert_ne!(codemaxed, planned);
    assert_ne!(codemaxed, started);
    let (text, _mode) = first_turn(home.path(), &codemaxed).await;
    assert!(text.starts_with("Todo todo-c\n\nSeen in test.sh"), "{text}");
    let settings: Value = serde_json::from_str(
        &std::fs::read_to_string(
            home.path()
                .join("sessions")
                .join(&codemaxed)
                .join("settings.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(settings["codemax"], true, "{settings}");
    let started_settings: Value = serde_json::from_str(
        &std::fs::read_to_string(
            home.path()
                .join("sessions")
                .join(&started)
                .join("settings.json"),
        )
        .unwrap(),
    )
    .unwrap();
    // Off is the default, which settings.json leaves out.
    assert!(
        !started_settings["codemax"].as_bool().unwrap_or(false),
        "{started_settings}"
    );

    let a = store.get("todo-a").unwrap();
    assert_eq!(a.status, pdh_daemon::tasks::Status::Researching);
    assert_eq!(a.child_session.as_deref(), Some(planned.as_str()));
    assert_eq!(a.resolution.unwrap().action, "plan");
    let b = store.get("todo-b").unwrap();
    assert_eq!(b.status, pdh_daemon::tasks::Status::Accepted);
    assert_eq!(b.child_session.as_deref(), Some(started.as_str()));
    let c = store.get("todo-c").unwrap();
    assert_eq!(c.status, pdh_daemon::tasks::Status::Accepted);
    assert_eq!(c.child_session.as_deref(), Some(codemaxed.as_str()));
    assert_eq!(c.resolution.unwrap().action, "codemax");
    // The new sessions run in the todo's repo.
    let sessions = client.call(proto::SessionList {}).await.unwrap();
    let ws_of = |sid: &str| {
        sessions
            .iter()
            .find(|s| s.session_id == sid)
            .and_then(|s| s.workspace.as_ref())
            .map(|w| std::fs::canonicalize(w).unwrap())
    };
    assert_eq!(ws_of(&planned), Some(canonical.clone()));
    daemon.shutdown().await;
}

/// ADR 0032 phase 3: each todo button's result through the daemon. Edit
/// opens a form whose submit saves; Deny opens one whose submit denies with
/// the reason (logged); Delete asks once, then deletes; Done closes it.
#[tokio::test(flavor = "multi_thread")]
async fn todo_buttons_edit_deny_delete_and_done() {
    let home = TempDir::new().unwrap();
    let repo: PathBuf = home.path().join("repo");
    std::fs::create_dir_all(repo.join(".pdh")).unwrap();
    sh(
        &repo,
        "git init -q -b main && echo a>a && git add . && git commit -qm init",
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
    let store = pdh_daemon::tasks::Store::new(home.path());
    let canonical = std::fs::canonicalize(&repo).unwrap();
    for id in ["todo-e", "todo-d", "todo-x", "todo-f"] {
        store
            .put(&mut pdh_daemon::tasks::Task {
                id: id.into(),
                title: format!("Todo {id}"),
                kind: pdh_daemon::tasks::Kind::Todo,
                status: pdh_daemon::tasks::Status::Proposed,
                repo: Some(canonical.clone()),
                context: "ctx".into(),
                occurrences: 1,
                ..Default::default()
            })
            .unwrap();
    }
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
    until(&mut notices, view_with("Suggested · 4")).await;
    let press = |command: String, args: Value| {
        let client = &client;
        let id = id.clone();
        async move {
            client
                .call(proto::UiCommand {
                    session_id: id,
                    plugin: "pdh.tasks".into(),
                    command,
                    args,
                })
                .await
                .unwrap()
        }
    };
    let get = |id: &str| store.get(id).unwrap();

    // Edit: a form with the title and prompt; its submit saves.
    press("edit".into(), json!({ "id": "todo-e" })).await;
    until(&mut notices, view_with("edit:todo-e")).await;
    let out = press(
        "edit:todo-e".into(),
        json!({ "title": "Better title", "prompt": "Do it well." }),
    )
    .await;
    assert_eq!(out["note"], "Saved `todo-e`.");
    let e = get("todo-e");
    assert_eq!(
        (e.title.as_str(), e.prompt.as_deref()),
        ("Better title", Some("Do it well."))
    );
    until(&mut notices, |e| {
        view_with("Better title")(e) && !e.payload["tree"].to_string().contains("edit:todo-e")
    })
    .await;

    // Deny: a form for the reason; denied with it, and logged.
    press("deny".into(), json!({ "id": "todo-d" })).await;
    until(&mut notices, view_with("deny:todo-d")).await;
    press("deny:todo-d".into(), json!({ "reason": "not worth it" })).await;
    let d = get("todo-d");
    assert_eq!(d.status, pdh_daemon::tasks::Status::Denied);
    assert_eq!(
        d.resolution.unwrap().reason.as_deref(),
        Some("not worth it")
    );

    // Delete asks once, then the file goes.
    press("delete".into(), json!({ "id": "todo-x" })).await;
    assert!(get("todo-x").confirm_discard);
    until(&mut notices, view_with("Yes, delete")).await;
    press("delete".into(), json!({ "id": "todo-x" })).await;
    assert!(store.get("todo-x").is_none(), "deleted");

    // Done.
    press("done".into(), json!({ "id": "todo-f" })).await;
    assert_eq!(get("todo-f").status, pdh_daemon::tasks::Status::Done);
    let events = until(&mut notices, view_with("Suggested · 1")).await;
    let _ = events;
    daemon.shutdown().await;

    let log = home.path().join("sessions").join(&id).join("session.jsonl");
    let triaged: Vec<String> = pdh_log::Reader::open(&log)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.topic == "task.triaged")
        .map(|e| {
            format!(
                "{} {}",
                e.payload["action"].as_str().unwrap(),
                e.payload["id"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(
        triaged,
        ["edit todo-e", "deny todo-d", "delete todo-x", "done todo-f"]
    );
}

/// ADR 0038: with no session of yours, the daemon's global host draws the
/// task list (an old worktree imported from any repo), its Merge button
/// works, and it stays out of the session list and refuses turns, archive
/// and delete. `session.global` answers the same host every time, also
/// after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn the_global_host_shows_and_merges_tasks_without_a_session() {
    let home = TempDir::new().unwrap();
    let repo: PathBuf = home.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -q -b main && echo a>a && git add . && git commit -qm init",
    );
    let wt = home.path().join("worktrees/ef56ab78/repo");
    sh(
        &repo,
        &format!(
            "git worktree add -q -b pdh/sub-ef56ab78 {} && cd {} && echo g>g && git add g && git commit -qm 'pdh subagent: add g'",
            wt.display(),
            wt.display()
        ),
    );
    let serve = |socket: PathBuf| {
        Daemon::serve(ServeOptions {
            config: DaemonConfig {
                home: home.path().to_owned(),
                token: TOKEN.to_owned(),
                redaction_key: Some([9; 32]),
                safe: false,
                credentials: None,
            },
            socket: Some(socket),
            websocket: false,
            write_runtime_info: false,
        })
    };
    let socket = home.path().join("d.sock");
    let daemon = serve(socket.clone()).await.unwrap();
    let (client, mut notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();

    let global = client.call(proto::SessionGlobal {}).await.unwrap();
    assert!(global.created);
    let again = client.call(proto::SessionGlobal {}).await.unwrap();
    assert_eq!(again.session_id, global.session_id, "one per home");
    assert!(!again.created);
    let id = global.session_id;
    client
        .call(proto::SessionAttach {
            session_id: id.clone(),
            topics: Vec::new(),
            from_seq: Some(0),
            compact: true,
            env: Default::default(),
        })
        .await
        .unwrap();

    // Imported from $PDH_HOME/worktrees though the host has no repo.
    let events = until(&mut notices, view_with("Ready to merge · 1")).await;
    let view = events.last().unwrap();
    assert_eq!(view.payload["plugin"], "pdh.tasks");
    assert_eq!(view.payload["title"], "Tasks 1");
    assert!(view.payload["tree"].to_string().contains("add g"));

    // Settings → Skills is its `settings`-region view (ADR 0042, decision
    // 9), and saves the allow list.
    let skills = |e: &Event| {
        e.topic == "ui.view.updated"
            && e.payload["plugin"] == "pdh.settings.skills"
            && e.payload["region"] == "settings"
    };
    if !events.iter().any(skills) {
        until(&mut notices, skills).await;
    }
    let out = client
        .call(proto::UiCommand {
            session_id: id.clone(),
            plugin: "pdh.settings.skills".into(),
            command: "set".into(),
            args: json!({ "grilling": true }),
        })
        .await
        .unwrap();
    assert!(out["note"].is_null(), "{out}");
    let settings = std::fs::read_to_string(home.path().join("settings.toml")).unwrap();
    assert!(settings.contains("grilling"), "{settings}");

    // Not a session of yours: not listed, no turns, not archived or deleted.
    assert!(client.call(proto::SessionList {}).await.unwrap().is_empty());
    let refused = client
        .call(proto::TurnSubmit {
            session_id: id.clone(),
            text: "hi".into(),
            images: Vec::new(),
            when: None,
        })
        .await;
    assert!(refused.is_err(), "{refused:?}");
    assert!(
        client
            .call(proto::SessionArchive {
                session_id: id.clone()
            })
            .await
            .is_err()
    );
    assert!(
        client
            .call(proto::SessionDelete {
                session_id: id.clone()
            })
            .await
            .is_err()
    );

    // The Tasks page's Merge, sent to the global host.
    let out = client
        .call(proto::UiCommand {
            session_id: id.clone(),
            plugin: "pdh.tasks".into(),
            command: "merge".into(),
            args: json!({ "id": "sub-ef56ab78" }),
        })
        .await
        .unwrap();
    assert!(
        out["note"]
            .as_str()
            .unwrap()
            .starts_with("Checking and merging `sub-ef56ab78`"),
        "{out}"
    );
    let events = until(&mut notices, view_with("Merged · 1")).await;
    let merged = events
        .iter()
        .find(|e| e.topic == "task.merged")
        .expect("task.merged is logged");
    assert_eq!(merged.payload["into"], "main");
    assert_eq!(std::fs::read_to_string(repo.join("g")).unwrap(), "g\n");
    assert!(!wt.exists(), "the worktree is gone");
    drop(client);
    daemon.shutdown().await;

    // After a restart it is the same host, and it resumes.
    let socket = home.path().join("d2.sock");
    let daemon = serve(socket.clone()).await.unwrap();
    let (client, _notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();
    let after = client.call(proto::SessionGlobal {}).await.unwrap();
    assert_eq!(after.session_id, id);
    assert!(!after.created);
    assert!(client.call(proto::SessionList {}).await.unwrap().is_empty());
    daemon.shutdown().await;
}
