//! The main session (ADR 0023): `session.main` creates it once; its model
//! starts a session for the work with `sessions.start`; when that session
//! ends its turn, the answer comes back to the main session as a new turn,
//! which runs on its own. The session list says who started whom.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{mock_profile, workspace};
use pdh_client::pdh_protocol::{self as proto, Event, Notice};
use pdh_client::{Client, Notices};
use pdh_daemon::server::{Daemon, DaemonConfig, ServeOptions};
use serde_json::json;
use tempfile::TempDir;

const TOKEN: &str = "test-token";

async fn until(notices: &mut Notices, stop: impl Fn(&Event) -> bool) -> Vec<Event> {
    let mut out = Vec::new();
    loop {
        let Ok(notice) = tokio::time::timeout(Duration::from_secs(30), notices.recv()).await else {
            let seen: Vec<String> = out
                .iter()
                .map(|e: &Event| {
                    format!("{} {}", e.topic, e.payload)
                        .chars()
                        .take(200)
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

fn script(dir: &Path, responses: serde_json::Value) {
    std::fs::create_dir_all(dir.join(".pdh")).unwrap();
    std::fs::write(
        dir.join(".pdh/mock-fix.json"),
        json!({ "responses": responses }).to_string(),
    )
    .unwrap();
}

/// The mock profile with the orchestrator and every tool allowed.
fn main_profile(home: &Path) -> PathBuf {
    let base = mock_profile(home);
    let patch = home.join("main.patch.toml");
    std::fs::write(
        &patch,
        "[[plugin]]\nslot = \"orchestrator\"\nnative = \"orchestrator\"\n\n\
         [[plugin]]\nslot = \"policy\"\nconfig = { default = \"allow\", rules = [] }\n",
    )
    .unwrap();
    let composed = pdh_daemon::profile::compose(&base, home, &[patch]).unwrap();
    let out = home.join("main-profile.toml");
    std::fs::write(&out, toml::to_string(&composed.profile).unwrap()).unwrap();
    out
}

async fn attach(client: &Client, id: &str) {
    client
        .call(proto::SessionAttach {
            session_id: id.into(),
            topics: Vec::new(),
            from_seq: Some(0),
            compact: false,
            env: Default::default(),
        })
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_main_session_starts_a_session_and_follows_up_when_it_is_done() {
    let home = TempDir::new().unwrap();
    let profile = main_profile(home.path());
    // The project the work goes to: one plain answer.
    let project = workspace("sample-repo");
    script(
        project.path(),
        json!([{ "text": "Done: the add test passes now." }]),
    );
    // The main session: start a session, say so, then react to its answer.
    script(
        &home.path().join("main"),
        json!([
            { "text": "Handing it to a session.", "tool_calls": [{ "name": "sessions.start",
              "input": { "workspace": project.path(), "task": "Fix the failing test",
                         "title": "fix tests", "profile": profile } }] },
            { "text": "Started a session in sample-repo." },
            { "text": "It is done: the add test passes." },
        ]),
    );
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

    // Created once.
    let main = client
        .call(proto::SessionMain {
            profile: Some(profile.clone()),
        })
        .await
        .unwrap();
    assert!(main.created);
    let again = client
        .call(proto::SessionMain { profile: None })
        .await
        .unwrap();
    assert_eq!(again.session_id, main.session_id);
    assert!(!again.created);
    let id = main.session_id;
    attach(&client, &id).await;

    client
        .call(proto::TurnSubmit {
            session_id: id.clone(),
            text: "The tests in sample-repo fail; get them fixed.".into(),
            images: Vec::new(),
            when: None,
        })
        .await
        .unwrap();
    // Turn 1 starts the session; its answer comes back as turn 2, which
    // runs on its own.
    let events = until(&mut notices, |e| {
        e.topic == "session.user"
            && e.payload["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("↩ [Session"))
    })
    .await;
    let delegated = events
        .iter()
        .find(|e| e.topic == "orchestrator.delegated")
        .expect("the delegation is logged");
    assert_eq!(delegated.payload["how"], "started");
    let child = delegated.payload["id"].as_str().unwrap().to_owned();
    let handed_back = events.last().unwrap().payload["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(handed_back.contains("\"fix tests\""), "{handed_back}");
    assert!(
        handed_back.contains("Done: the add test passes now."),
        "{handed_back}"
    );
    // The reaction turn runs to its end.
    let events = until(&mut notices, |e| e.topic == "session.turn.finished").await;
    let answer = events
        .iter()
        .rev()
        .find(|e| e.topic == "session.assistant")
        .unwrap();
    assert_eq!(answer.payload["text"], "It is done: the add test passes.");

    // The list: who is main, who started whom, and how it ended.
    let list = client.call(proto::SessionList {}).await.unwrap();
    let main_info = list.iter().find(|s| s.session_id == id).unwrap();
    assert_eq!(main_info.role.as_deref(), Some("main"));
    let child_info = list.iter().find(|s| s.session_id == child).unwrap();
    assert_eq!(child_info.delegated_by.as_deref(), Some(id.as_str()));
    assert_eq!(child_info.outcome.as_deref(), Some("finished"));
    assert!(child_info.ended.is_some());
    assert_eq!(child_info.doing, None);
    daemon.shutdown().await;
}

/// The loop config of session `id`'s composed profile, and its settings.
fn loop_and_settings(home: &Path, id: &str) -> (serde_json::Value, serde_json::Value) {
    let dir = home.join("sessions").join(id);
    let profile: toml::Table = std::fs::read_to_string(dir.join("profile.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let profile = serde_json::to_value(profile).unwrap();
    let config = profile["plugin"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["slot"] == "loop")
        .unwrap()["config"]
        .clone();
    let settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).unwrap()).unwrap();
    (config, settings)
}

/// A background child (`notify: false, child: true`, as `sessions@1` starts
/// pipeline stages and reviews) is unattended: its loop's continue ask times
/// out after 300 s. A watched child and a plain session wait for the person.
#[tokio::test(flavor = "multi_thread")]
async fn unattended_children_get_a_continue_timeout() {
    let home = TempDir::new().unwrap();
    let profile = main_profile(home.path());
    let project = workspace("sample-repo");
    script(
        project.path(),
        json!([{ "text": "Done." }, { "text": "Done." }]),
    );
    let start = |title: &str, notify: bool| {
        json!({ "name": "sessions.start",
                "input": { "workspace": project.path(), "task": "Look around", "title": title,
                           "profile": profile, "notify": notify, "child": true } })
    };
    script(
        &home.path().join("main"),
        json!([
            { "text": "Starting two.", "tool_calls": [start("background", false), start("watched", true)] },
            { "text": "Started." },
            { "text": "Noted." },
            { "text": "Noted." },
        ]),
    );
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
    let main = client
        .call(proto::SessionMain {
            profile: Some(profile.clone()),
        })
        .await
        .unwrap();
    let id = main.session_id;
    attach(&client, &id).await;
    client
        .call(proto::TurnSubmit {
            session_id: id.clone(),
            text: "Start two sessions.".into(),
            images: Vec::new(),
            when: None,
        })
        .await
        .unwrap();
    let events = until(&mut notices, |e| e.topic == "session.turn.finished").await;
    let started: Vec<String> = events
        .iter()
        .filter(|e| e.topic == "orchestrator.delegated")
        .map(|e| e.payload["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(started.len(), 2, "both sessions start");

    let (config, settings) = loop_and_settings(home.path(), &started[0]);
    assert_eq!(settings["unattended"], true);
    assert_eq!(config["continue_timeout_s"], 300);
    assert_eq!(config["max_steps"], 12);
    let (config, settings) = loop_and_settings(home.path(), &started[1]);
    assert!(settings.get("unattended").is_none(), "{settings}");
    assert!(config.get("continue_timeout_s").is_none(), "{config}");

    let plain = client
        .call(proto::SessionCreate {
            profile: profile.clone(),
            workspace: project.path().to_owned(),
            env: Default::default(),
            title: None,
            patches: Vec::new(),
            safe: false,
            agent: None,
            codemax: None,
            code_mode: None,
        })
        .await
        .unwrap();
    let (config, settings) = loop_and_settings(home.path(), &plain.session_id);
    assert!(settings.get("unattended").is_none(), "{settings}");
    assert!(config.get("continue_timeout_s").is_none(), "{config}");
    daemon.shutdown().await;
}

// ---- a paused child's "Continue?" ------------------------------------------

/// The main profile with a loop that stops after one step and gives up on
/// its continue ask after a second (as an unattended child's would after 300).
fn paused_profile(home: &Path) -> PathBuf {
    let base = mock_profile(home);
    let text = std::fs::read_to_string(&base)
        .unwrap()
        .replace("max_steps = 12", "max_steps = 1, continue_timeout_s = 1");
    let short = home.join("short-loop.toml");
    std::fs::write(&short, text).unwrap();
    let patch = home.join("main.patch.toml");
    std::fs::write(
        &patch,
        concat!(
            "[[plugin]]\nslot = \"orchestrator\"\nnative = \"orchestrator\"\n\n",
            "[[plugin]]\nslot = \"policy\"\nconfig = { default = \"allow\", rules = [] }\n",
        ),
    )
    .unwrap();
    let composed = pdh_daemon::profile::compose(&short, home, &[patch]).unwrap();
    let out = home.join("paused-profile.toml");
    std::fs::write(&out, toml::to_string(&composed.profile).unwrap()).unwrap();
    out
}

/// Notices until `stop` (on the event's session and the event).
async fn until_in(notices: &mut Notices, stop: impl Fn(&str, &Event) -> bool) -> Vec<Event> {
    let mut out = Vec::new();
    loop {
        let Ok(notice) = tokio::time::timeout(Duration::from_secs(60), notices.recv()).await else {
            let seen: Vec<String> = out
                .iter()
                .map(|e: &Event| {
                    format!("{} {}", e.topic, e.payload)
                        .chars()
                        .take(200)
                        .collect()
                })
                .collect();
            panic!("timed out; saw:\n{}", seen.join("\n"));
        };
        if let Notice::Event { session_id, event } = notice.expect("connection closed") {
            let done = stop(&session_id, &event);
            out.push(*event);
            if done {
                return out;
            }
        }
    }
}

async fn serve(home: &Path) -> (Daemon, Client, Notices) {
    let socket = home.join("d.sock");
    let daemon = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.to_owned(),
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
    let (client, notices) = Client::connect(&socket, TOKEN, "test").await.unwrap();
    (daemon, client, notices)
}

/// A background child whose turn paused at its one step: the daemon, the
/// child's id and its open offer's call id. The child's script then answers
/// "Done after continuing.".
async fn a_paused_child(home: &Path, project: &Path) -> (Daemon, Client, Notices, String, String) {
    let profile = paused_profile(home);
    script(
        project,
        json!([
            { "text": "Looking.", "tool_calls": [{ "name": "fs.read", "input": { "path": "README.md" } }] },
            { "text": "Done after continuing." },
        ]),
    );
    script(
        &home.join("main"),
        json!([
            { "text": "Starting one.", "tool_calls": [{ "name": "sessions.start",
              "input": { "workspace": project, "task": "Look around", "title": "background",
                         "profile": profile, "notify": false, "child": true } }] },
            { "text": "Started." },
        ]),
    );
    let (daemon, client, mut notices) = serve(home).await;
    let main = client
        .call(proto::SessionMain {
            profile: Some(main_profile(home)),
        })
        .await
        .unwrap();
    attach(&client, &main.session_id).await;
    client
        .call(proto::TurnSubmit {
            session_id: main.session_id.clone(),
            text: "Start one.".into(),
            images: Vec::new(),
            when: None,
        })
        .await
        .unwrap();
    let events = until(&mut notices, |e| e.topic == "session.turn.finished").await;
    let child = events
        .iter()
        .find(|e| e.topic == "orchestrator.delegated")
        .unwrap()
        .payload["id"]
        .as_str()
        .unwrap()
        .to_owned();
    attach(&client, &child).await;
    let events = until_in(&mut notices, |s, e| {
        s == child && e.topic == "tool.call.approval.requested" && e.payload["later"] == true
    })
    .await;
    let paused = events
        .iter()
        .find(|e| e.topic == "session.turn.incomplete")
        .expect("the turn ended");
    assert_eq!(paused.payload["paused"], true, "{}", paused.payload);
    let offer = &events.last().unwrap().payload;
    assert_eq!(offer["name"], "loop.continue");
    assert_eq!(offer["guarded"], true);
    assert_eq!(offer["input"]["steps"], 1);
    assert_eq!(
        offer["reason"],
        "Paused at 1 steps while you were away. Continue this task for up to 1 more steps?"
    );
    let call_id = offer["call_id"].as_str().unwrap().to_owned();
    assert!(call_id.ends_with("-later"), "{call_id}");
    (daemon, client, notices, child, call_id)
}

/// The child's open approvals, as a client attaching now sees them.
async fn pending_in(home: &Path, id: &str) -> Vec<proto::PendingApproval> {
    let (other, _notices) = Client::connect(&home.join("d.sock"), TOKEN, "look")
        .await
        .unwrap();
    other
        .call(proto::SessionAttach {
            session_id: id.into(),
            topics: vec!["session.turn.*".into()],
            from_seq: None,
            compact: false,
            env: Default::default(),
        })
        .await
        .unwrap()
        .pending_approvals
}

/// A background child that paused at max_steps (its continue ask timed
/// out) leaves a `later` "Continue?" open; yes continues the same session.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_child_waits_for_you_and_yes_continues_it() {
    let home = TempDir::new().unwrap();
    let project = workspace("sample-repo");
    let (daemon, client, mut notices, child, call_id) =
        a_paused_child(home.path(), project.path()).await;
    let pending = pending_in(home.path(), &child).await;
    assert!(
        pending
            .iter()
            .any(|p| p.call_id == call_id && p.guarded && p.name == "loop.continue"),
        "{pending:?}"
    );
    client
        .call(proto::ApprovalRespond {
            session_id: child.clone(),
            call_id: call_id.clone(),
            approved: true,
            stop: false,
        })
        .await
        .unwrap();
    let events = until_in(&mut notices, |s, e| {
        s == child && e.topic.starts_with("session.turn.") && e.topic != "session.turn.started"
    })
    .await;
    let asked = events
        .iter()
        .find(|e| e.topic == "session.user")
        .expect("a continuation turn");
    assert_eq!(
        asked.payload["text"],
        "Continue the task from where you stopped; you have 1 more steps."
    );
    let last = events.last().unwrap();
    assert_eq!(last.topic, "session.turn.finished", "{}", last.payload);
    let answer = events
        .iter()
        .rev()
        .find(|e| e.topic == "session.assistant")
        .unwrap();
    assert_eq!(answer.payload["text"], "Done after continuing.");
    assert!(pending_in(home.path(), &child).await.is_empty());
    daemon.shutdown().await;
}

/// The offer is still open after a daemon restart; no ends it, and nothing
/// continues.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_child_keeps_its_offer_across_a_restart_and_no_ends_it() {
    let home = TempDir::new().unwrap();
    let project = workspace("sample-repo");
    let (daemon, client, notices, child, call_id) =
        a_paused_child(home.path(), project.path()).await;
    drop((client, notices));
    daemon.shutdown().await;

    let (daemon, client, mut notices) = serve(home.path()).await;
    let attached = client
        .call(proto::SessionAttach {
            session_id: child.clone(),
            topics: Vec::new(),
            from_seq: None,
            compact: false,
            env: Default::default(),
        })
        .await
        .unwrap();
    assert!(
        attached
            .pending_approvals
            .iter()
            .any(|p| p.call_id == call_id && p.guarded),
        "{:?}",
        attached.pending_approvals
    );
    client
        .call(proto::ApprovalRespond {
            session_id: child.clone(),
            call_id: call_id.clone(),
            approved: false,
            stop: false,
        })
        .await
        .unwrap();
    until_in(&mut notices, |s, e| {
        s == child
            && e.topic == "tool.call.approval.resolved"
            && e.payload["call_id"] == call_id.as_str()
    })
    .await;
    // No continuation turn.
    let more = tokio::time::timeout(
        Duration::from_secs(2),
        until_in(&mut notices, |s, e| s == child && e.topic == "session.user"),
    )
    .await;
    assert!(more.is_err(), "no turn after a no");
    assert!(pending_in(home.path(), &child).await.is_empty());
    daemon.shutdown().await;
}

// ---- a fresh main session (session.main.new) ---------------------------------

fn rpc_code(error: pdh_client::ClientError) -> i64 {
    match error {
        pdh_client::ClientError::Rpc(e) => e.code,
        other => panic!("{other}"),
    }
}

fn handoff_notes(home: &Path, id: &str) -> Vec<String> {
    common::events(&home.join("sessions").join(id).join("session.jsonl"))
        .into_iter()
        .filter(|e| e.topic == "session.note" && e.payload["source"] == "handoff")
        .map(|e| e.payload["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// Rotating retires the main session (role `main-previous`, archived,
/// linked both ways) and starts a new one with a handoff note.
#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_main_session_takes_over_with_a_handoff() {
    let home = TempDir::new().unwrap();
    let profile = main_profile(home.path());
    let project = workspace("sample-repo");
    script(
        project.path(),
        json!([{ "text": "Done: the add test passes now." }]),
    );
    script(
        &home.path().join("main"),
        json!([
            { "text": "Handing it to a session.", "tool_calls": [{ "name": "sessions.start",
              "input": { "workspace": project.path(), "task": "Fix the failing test",
                         "title": "fix tests", "profile": profile } }] },
            { "text": "Started a session in sample-repo." },
            { "text": "It is done: the add test passes." },
        ]),
    );
    let (daemon, client, mut notices) = serve(home.path()).await;
    let old = client
        .call(proto::SessionMain {
            profile: Some(profile.clone()),
        })
        .await
        .unwrap()
        .session_id;
    attach(&client, &old).await;
    client
        .call(proto::TurnSubmit {
            session_id: old.clone(),
            text: "The tests in sample-repo fail; get them fixed.".into(),
            images: Vec::new(),
            when: None,
        })
        .await
        .unwrap();
    until(&mut notices, |e| {
        e.topic == "session.user"
            && e.payload["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("↩ [Session"))
    })
    .await;
    until(&mut notices, |e| e.topic == "session.turn.finished").await;

    let rotated = client
        .call(proto::SessionMainNew { profile: None })
        .await
        .unwrap();
    let new = rotated.session_id.clone();
    assert_ne!(new, old);
    assert_eq!(rotated.previous.as_deref(), Some(old.as_str()));
    let handoff = &rotated.handoff;
    assert!(
        handoff.starts_with(&format!("Handoff from the previous main session ({old}):")),
        "{handoff}"
    );
    assert!(handoff.contains("\"fix tests\""), "{handoff}");
    assert!(
        handoff.contains("- you: The tests in sample-repo fail; get them fixed."),
        "{handoff}"
    );
    assert!(!handoff.contains('↩'), "{handoff}");
    assert!(
        handoff.contains("its last answer: It is done: the add test passes."),
        "{handoff}"
    );
    assert!(handoff.ends_with("Its full log stays readable in the Archive."));

    // The new one is main now; the old one is retired and archived.
    let main = client
        .call(proto::SessionMain { profile: None })
        .await
        .unwrap();
    assert_eq!(main.session_id, new);
    assert!(!main.created);
    let dirs = home.path().join("sessions");
    let note = |id: &str, name: &str| {
        std::fs::read_to_string(dirs.join(id).join(name))
            .unwrap()
            .trim()
            .to_owned()
    };
    assert_eq!(note(&old, "role"), "main-previous");
    assert_eq!(note(&new, "role"), "main");
    assert_eq!(note(&old, "next_main"), new);
    assert_eq!(note(&new, "previous_main"), old);
    assert!(dirs.join(&old).join("archived").is_file());
    let list = client.call(proto::SessionList {}).await.unwrap();
    assert!(!list.iter().any(|s| s.session_id == old));
    let info = list.iter().find(|s| s.session_id == new).unwrap();
    assert_eq!(info.role.as_deref(), Some("main"));
    assert_eq!(info.title.as_deref(), Some("Main"));
    // The handoff is in the new session's log as a note; no turn ran.
    assert_eq!(handoff_notes(home.path(), &new), vec![handoff.clone()]);
    assert_eq!(info.turns, 0);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_main_session_without_one_creates_it() {
    let home = TempDir::new().unwrap();
    // The user's own sessions start with codemax on; the main session does
    // not (its plan copies and model swaps fill the context).
    std::fs::write(
        home.path().join("settings.toml"),
        "[codemax]\non_by_default = true\n",
    )
    .unwrap();
    let profile = main_profile(home.path());
    let (daemon, client, _notices) = serve(home.path()).await;
    let rotated = client
        .call(proto::SessionMainNew {
            profile: Some(profile),
        })
        .await
        .unwrap();
    assert_eq!(rotated.previous, None);
    assert!(rotated.handoff.is_empty());
    // Codemax is off, whatever Settings' default says.
    let stored: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            home.path()
                .join("sessions")
                .join(&rotated.session_id)
                .join("settings.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        stored.get("codemax").is_none_or(|v| v == &json!(false)),
        "{stored}"
    );
    let main = client
        .call(proto::SessionMain { profile: None })
        .await
        .unwrap();
    assert_eq!(main.session_id, rotated.session_id);
    assert!(!main.created);
    client.call(proto::SessionList {}).await.unwrap();
    assert!(handoff_notes(home.path(), &rotated.session_id).is_empty());
    daemon.shutdown().await;
}

/// A main session waiting on an approval is not replaced.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_main_session_is_not_replaced() {
    let home = TempDir::new().unwrap();
    std::fs::write(home.path().join("settings.toml"), "agent_step_limit = 1\n").unwrap();
    let profile = main_profile(home.path());
    script(
        &home.path().join("main"),
        json!([
            { "text": "Looking.", "tool_calls": [{ "name": "sessions.list", "input": {} }] },
            { "text": "Done." },
        ]),
    );
    let (daemon, client, mut notices) = serve(home.path()).await;
    let old = client
        .call(proto::SessionMain {
            profile: Some(profile),
        })
        .await
        .unwrap()
        .session_id;
    attach(&client, &old).await;
    client
        .call(proto::TurnSubmit {
            session_id: old.clone(),
            text: "What runs?".into(),
            images: Vec::new(),
            when: None,
        })
        .await
        .unwrap();
    until(&mut notices, |e| e.topic == "tool.call.approval.requested").await;
    let refused = client
        .call(proto::SessionMainNew { profile: None })
        .await
        .unwrap_err();
    assert_eq!(rpc_code(refused), proto::code::BUSY);
    let main = client
        .call(proto::SessionMain { profile: None })
        .await
        .unwrap();
    assert_eq!(main.session_id, old);
    let dir = home.path().join("sessions").join(&old);
    assert_eq!(
        std::fs::read_to_string(dir.join("role")).unwrap().trim(),
        "main"
    );
    assert!(!dir.join("archived").exists());
    assert!(!dir.join("next_main").exists());
    let list = client.call(proto::SessionList {}).await.unwrap();
    assert_eq!(list.len(), 1, "no new session");
    daemon.shutdown().await;
}
