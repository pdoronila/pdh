//! Workspaces (ADR 0039): named project folders the daemon remembers in
//! `$PDH_HOME/workspaces.json`. `workspace.*` add, list, rename and remove
//! them; the list is seeded from existing sessions; a new top-level session
//! adds its folder; the main session picks one by name.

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

async fn serve(home: &Path) -> (Daemon, Client, Notices) {
    let socket = home.join("d.sock");
    let daemon = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.to_owned(),
            token: TOKEN.into(),
            redaction_key: Some([9; 32]),
            safe: false,
            credentials: Default::default(),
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

async fn create(client: &Client, profile: &Path, ws: &Path) -> String {
    client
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
        .session_id
}

fn paths(list: &[proto::WorkspaceInfo]) -> Vec<PathBuf> {
    list.iter().map(|w| w.path.clone()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn workspaces_are_seeded_added_renamed_and_removed() {
    let home = TempDir::new().unwrap();
    let profile = mock_profile(home.path());
    let (one, two) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (daemon, client, _notices) = serve(home.path()).await;

    // Auto-register: a new top-level session's folder joins the list.
    create(&client, &profile, one.path()).await;
    let list = client.call(proto::WorkspaceList {}).await.unwrap();
    assert_eq!(paths(&list), [one.path().to_owned()]);
    assert_eq!(list[0].sessions, 1);

    // Seeding: without the file, the list comes from the sessions.
    create(&client, &profile, two.path()).await;
    std::fs::remove_file(home.path().join("workspaces.json")).unwrap();
    let list = client.call(proto::WorkspaceList {}).await.unwrap();
    assert_eq!(list.len(), 2, "{list:?}");
    assert!(home.path().join("workspaces.json").exists());

    // Add: a missing folder is refused; the name defaults to the folder's.
    let missing = client
        .call(proto::WorkspaceAdd {
            path: home.path().join("nope"),
            name: None,
        })
        .await;
    assert!(missing.is_err());
    let third = home.path().join("third");
    std::fs::create_dir_all(&third).unwrap();
    let added = client
        .call(proto::WorkspaceAdd {
            path: third.clone(),
            name: None,
        })
        .await
        .unwrap();
    assert_eq!(added.name, "third");
    assert_eq!(added.sessions, 0);

    // Rename; a taken name is refused.
    let renamed = client
        .call(proto::WorkspaceRename {
            path: third.clone(),
            name: "Third".into(),
        })
        .await
        .unwrap();
    assert_eq!(renamed.name, "Third");
    let taken = client
        .call(proto::WorkspaceRename {
            path: one.path().to_owned(),
            name: "Third".into(),
        })
        .await;
    assert!(taken.is_err());

    // Remove takes it off the list only; sessions stay.
    let removed = client
        .call(proto::WorkspaceRemove {
            path: one.path().to_owned(),
        })
        .await
        .unwrap();
    assert!(removed);
    let list = client.call(proto::WorkspaceList {}).await.unwrap();
    assert_eq!(list.len(), 2);
    assert!(!paths(&list).contains(&one.path().to_owned()));
    let sessions = client.call(proto::SessionList {}).await.unwrap();
    assert_eq!(sessions.len(), 2);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_relative_folder_is_made_absolute_for_the_session() {
    let home = TempDir::new().unwrap();
    let profile = mock_profile(home.path());
    let (daemon, client, _notices) = serve(home.path()).await;
    // Tests run in the crate's folder, which has a `tests` folder.
    let id = create(&client, &profile, Path::new("tests/../tests")).await;
    let want = std::path::absolute("tests").unwrap();
    let sessions = client.call(proto::SessionList {}).await.unwrap();
    let s = sessions.iter().find(|s| s.session_id == id).unwrap();
    assert_eq!(s.workspace.as_deref(), Some(want.as_path()));
    let list = client.call(proto::WorkspaceList {}).await.unwrap();
    assert_eq!(paths(&list), [want]);
    assert_eq!(list[0].sessions, 1);
    daemon.shutdown().await;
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

#[tokio::test(flavor = "multi_thread")]
async fn main_lists_workspaces_and_starts_a_session_in_one_by_name() {
    let home = TempDir::new().unwrap();
    let profile = main_profile(home.path());
    let project = workspace("sample-repo");
    script(project.path(), json!([{ "text": "Done." }]));
    script(
        &home.path().join("main"),
        json!([
            { "text": "Which folder?", "tool_calls": [{ "name": "sessions.workspaces", "input": {} }] },
            { "text": "Handing it over.", "tool_calls": [{ "name": "sessions.start",
              "input": { "workspace": "proj", "task": "Fix the failing test",
                         "title": "fix tests", "profile": profile } }] },
            { "text": "Started a session in proj." },
            { "text": "It is done." },
        ]),
    );
    let (daemon, client, mut notices) = serve(home.path()).await;
    client
        .call(proto::WorkspaceAdd {
            path: project.path().to_owned(),
            name: Some("proj".into()),
        })
        .await
        .unwrap();
    let main = client
        .call(proto::SessionMain {
            profile: Some(profile.clone()),
        })
        .await
        .unwrap();
    let id = main.session_id;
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
    client
        .call(proto::TurnSubmit {
            session_id: id.clone(),
            text: "Fix the tests in proj.".into(),
            images: Vec::new(),
            when: None,
        })
        .await
        .unwrap();
    let events = until(&mut notices, |e| e.topic == "orchestrator.delegated").await;
    let listed = events
        .iter()
        .find(|e| e.topic == "tool.call.finished" && e.payload["name"] == "sessions.workspaces")
        .expect("sessions.workspaces ran");
    assert_eq!(listed.payload["status"], "ok", "{}", listed.payload);
    let child = events.last().unwrap().payload["id"]
        .as_str()
        .unwrap()
        .to_owned();
    until(&mut notices, |e| e.topic == "session.turn.finished").await;

    // The name stood for the folder.
    let sessions = client.call(proto::SessionList {}).await.unwrap();
    let started = sessions.iter().find(|s| s.session_id == child).unwrap();
    assert_eq!(started.workspace.as_deref(), Some(project.path()));
    // The main session's scratch folder is no workspace.
    let list = client.call(proto::WorkspaceList {}).await.unwrap();
    assert_eq!(paths(&list), [project.path().to_owned()]);
    assert_eq!(list[0].sessions, 1);
    daemon.shutdown().await;
}
