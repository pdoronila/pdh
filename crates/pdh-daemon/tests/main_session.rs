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
