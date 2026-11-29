//! Archived sessions (ADR 0036) end to end: archive by hand, the archive
//! list and its search, read-only reads, unarchive and continue, expiry,
//! and the compact attach backfill.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{mock_profile, workspace};
use pdh_client::pdh_protocol::{self as proto, Event, Notice};
use pdh_client::{Client, Notices, Transcript};
use pdh_daemon::server::{Daemon, DaemonConfig, ServeOptions};
use tempfile::TempDir;

const TOKEN: &str = "test-token";

struct Harness {
    daemon: Option<Daemon>,
    home: TempDir,
    socket: PathBuf,
    profile: PathBuf,
}

impl Harness {
    async fn start() -> Self {
        let home = TempDir::new().unwrap();
        let profile = mock_profile(home.path());
        let socket = home.path().join("d.sock");
        let daemon = Daemon::serve(ServeOptions {
            config: DaemonConfig {
                home: home.path().to_owned(),
                token: TOKEN.into(),
                redaction_key: Some([7; 32]),
                safe: false,
                credentials: None,
            },
            socket: Some(socket.clone()),
            websocket: false,
            write_runtime_info: false,
        })
        .await
        .unwrap();
        Self {
            daemon: Some(daemon),
            home,
            socket,
            profile,
        }
    }

    async fn client(&self) -> (Client, Notices) {
        Client::connect(&self.socket, TOKEN, "test").await.unwrap()
    }

    async fn create(&self, client: &Client, ws: &Path, title: &str) -> String {
        client
            .call(proto::SessionCreate {
                profile: self.profile.clone(),
                workspace: ws.to_owned(),
                env: Default::default(),
                title: Some(title.into()),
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

    fn sessions(&self) -> &pdh_daemon::server::Sessions {
        &self.daemon.as_ref().unwrap().sessions
    }

    /// A new daemon over the same home.
    async fn restart(&mut self) {
        if let Some(d) = self.daemon.take() {
            d.shutdown().await;
        }
        let _ = std::fs::remove_file(&self.socket);
        self.daemon = Some(
            Daemon::serve(ServeOptions {
                config: DaemonConfig {
                    home: self.home.path().to_owned(),
                    token: TOKEN.into(),
                    redaction_key: Some([7; 32]),
                    safe: false,
                    credentials: None,
                },
                socket: Some(self.socket.clone()),
                websocket: false,
                write_runtime_info: false,
            })
            .await
            .unwrap(),
        );
    }

    async fn stop(mut self) {
        if let Some(d) = self.daemon.take() {
            d.shutdown().await;
        }
    }
}

async fn attach(
    client: &Client,
    id: &str,
    compact: bool,
) -> Result<proto::Attached, pdh_client::ClientError> {
    client
        .call(proto::SessionAttach {
            session_id: id.into(),
            topics: Vec::new(),
            from_seq: Some(0),
            compact,
            env: Default::default(),
        })
        .await
}

/// Runs one turn of the mock agent to its end, approving what it asks.
async fn turn(client: &Client, notices: &mut Notices, id: &str, text: &str) {
    client
        .call(proto::TurnSubmit {
            session_id: id.into(),
            text: text.into(),
            images: Vec::new(),
            when: None,
        })
        .await
        .unwrap();
    loop {
        let events = until(notices, id, |e| {
            e.topic.starts_with("session.turn.") || e.topic == "tool.call.approval.requested"
        })
        .await;
        let last = events.last().unwrap();
        if last.topic != "tool.call.approval.requested" {
            return;
        }
        client
            .call(proto::ApprovalRespond {
                session_id: id.into(),
                call_id: last.payload["call_id"].as_str().unwrap().into(),
                approved: true,
                stop: false,
            })
            .await
            .unwrap();
    }
}

async fn until(notices: &mut Notices, id: &str, stop: impl Fn(&Event) -> bool) -> Vec<Event> {
    let mut out = Vec::new();
    loop {
        let notice = tokio::time::timeout(Duration::from_secs(30), notices.recv())
            .await
            .expect("timed out waiting for events")
            .expect("connection closed");
        if let Notice::Event { session_id, event } = notice
            && session_id == id
        {
            let done = stop(&event);
            out.push(*event);
            if done {
                return out;
            }
        }
    }
}

async fn listed(client: &Client) -> Vec<String> {
    client
        .call(proto::SessionList {})
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.session_id)
        .collect()
}

async fn archived(client: &Client, query: Option<&str>) -> Vec<proto::ArchivedSession> {
    client
        .call(proto::SessionArchivedList {
            query: query.map(str::to_owned),
            limit: None,
        })
        .await
        .unwrap()
}

fn code(e: pdh_client::ClientError) -> i64 {
    match e {
        pdh_client::ClientError::Rpc(e) => e.code,
        other => panic!("not an RPC error: {other}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_archived_session_is_found_read_and_restored() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, mut notices) = h.client().await;
    let id = h.create(&client, ws.path(), "Fix the failing test").await;
    let other = h.create(&client, ws.path(), "Something else").await;
    attach(&client, &id, false).await.unwrap();
    turn(&client, &mut notices, &id, "Fix the failing test").await;

    // Loaded and idle: archiving closes it and takes it off the list.
    let change = client
        .call(proto::SessionArchive {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(change.sessions, vec![id.clone()]);
    assert!(
        h.home
            .path()
            .join("sessions")
            .join(&id)
            .join("archived")
            .is_file()
    );
    assert!(h.sessions().get(&id).await.is_none(), "closed");
    let ids = listed(&client).await;
    assert!(!ids.contains(&id) && ids.contains(&other), "{ids:?}");

    // The archive lists it, found by title, workspace or what it said.
    let all = archived(&client, None).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].info.session_id, id);
    assert_eq!(all[0].info.title.as_deref(), Some("Fix the failing test"));
    assert_eq!(all[0].by, "user");
    assert!(!all[0].archived_at.is_empty());
    assert_eq!(archived(&client, Some("FAILING")).await.len(), 1);
    let folder = ws
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(archived(&client, Some(&folder)).await.len(), 1);
    assert!(archived(&client, Some("nothing like it")).await.is_empty());
    let by_text = archived(&client, Some("fixed")).await;
    assert_eq!(by_text.len(), 1, "full-text: the agent's answer");
    assert!(!by_text[0].hits.is_empty());

    // It does not attach (or resume), but it reads.
    let refused = attach(&client, &id, true).await.unwrap_err();
    assert_eq!(code(refused), proto::code::ARCHIVED);
    assert!(h.sessions().get(&id).await.is_none());
    let page = client
        .call(proto::LogRead {
            session_id: id.clone(),
            from_seq: 0,
            limit: None,
            topics: Vec::new(),
            compact: true,
        })
        .await
        .unwrap();
    let read = Transcript::from_events(&page.events);
    assert_eq!(read.turns.len(), 1);
    assert_eq!(read.turns[0].user, "Fix the failing test");

    // Back again: listed, attached, continued.
    let change = client
        .call(proto::SessionUnarchive {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(change.sessions, vec![id.clone()]);
    assert!(archived(&client, None).await.is_empty());
    assert!(listed(&client).await.contains(&id));
    let attached = attach(&client, &id, true).await.unwrap();
    assert!(attached.resumed);
    let head = attached.head.unwrap();
    until(&mut notices, &id, |e| e.seq >= head).await;
    turn(&client, &mut notices, &id, "And once more").await;
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_session_is_not_archived() {
    let h = Harness::start().await;
    std::fs::write(
        h.home.path().join("settings.toml"),
        "agent_step_limit = 1\n",
    )
    .unwrap();
    let ws = workspace("sample-repo");
    let (client, mut notices) = h.client().await;
    let id = h.create(&client, ws.path(), "Waits").await;
    attach(&client, &id, false).await.unwrap();
    client
        .call(proto::TurnSubmit {
            session_id: id.clone(),
            text: "Fix the failing test".into(),
            images: Vec::new(),
            when: None,
        })
        .await
        .unwrap();
    until(&mut notices, &id, |e| {
        e.topic == "tool.call.approval.requested"
    })
    .await;
    let refused = client
        .call(proto::SessionArchive {
            session_id: id.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(code(refused), proto::code::BUSY);
    // Nor does expiry take it, however old.
    let far = chrono::Utc::now() + chrono::Duration::days(1);
    assert!(h.sessions().archive_idle_since(far).await.is_empty());
    assert!(listed(&client).await.contains(&id));
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn expired_sessions_archive_themselves_and_stop_loading() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, mut notices) = h.client().await;
    let old = h.create(&client, ws.path(), "Old").await;
    let loaded = h.create(&client, ws.path(), "Loaded but idle").await;
    attach(&client, &loaded, false).await.unwrap();
    turn(&client, &mut notices, &loaded, "Fix the failing test").await;

    // Nothing is older than 14 days.
    assert!(h.sessions().archive_expired(14).await.is_empty());
    assert!(
        h.sessions().archive_expired(0).await.is_empty(),
        "0 is never"
    );
    // Everything is older than tomorrow: both go, stopped or loaded.
    let far = chrono::Utc::now() + chrono::Duration::days(1);
    let mut gone = h.sessions().archive_idle_since(far).await;
    gone.sort();
    let mut want = vec![old.clone(), loaded.clone()];
    want.sort();
    assert_eq!(gone, want);
    assert!(listed(&client).await.is_empty());
    assert!(h.sessions().get(&loaded).await.is_none());
    assert!(archived(&client, None).await.iter().all(|a| a.by == "auto"));

    // A new daemon on the same home lists neither and resumes neither.
    drop(client);
    let mut h = h;
    h.restart().await;
    let (client, _notices) = h.client().await;
    assert!(listed(&client).await.is_empty());
    assert_eq!(archived(&client, None).await.len(), 2);
    assert!(h.sessions().loaded().await.is_empty());
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_expiry_is_a_setting() {
    let h = Harness::start().await;
    let (client, _notices) = h.client().await;
    let page = client.call(proto::SettingsGet {}).await.unwrap();
    assert_eq!(page["general"]["archive_after_days"], 14);
    let page = client
        .call(proto::SettingsGeneral {
            general: serde_json::json!({ "archive_after_days": 30 }),
        })
        .await
        .unwrap();
    assert_eq!(page["general"]["archive_after_days"], 30);
    assert_eq!(h.sessions().archive_after_days(), 30);
    let text = std::fs::read_to_string(h.home.path().join("settings.toml")).unwrap();
    assert!(text.contains("archive_after_days = 30"), "{text}");
    let refused = client
        .call(proto::SettingsGeneral {
            general: serde_json::json!({ "archive_after_days": "soon" }),
        })
        .await;
    assert!(refused.is_err());
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_compact_backfill_folds_to_the_same_transcript() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, mut notices) = h.client().await;
    let id = h.create(&client, ws.path(), "Compact").await;
    attach(&client, &id, false).await.unwrap();
    turn(&client, &mut notices, &id, "Fix the failing test").await;
    turn(&client, &mut notices, &id, "And once more").await;
    client
        .call(proto::SessionDetach {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    let full = client
        .call(proto::LogRead {
            session_id: id.clone(),
            from_seq: 0,
            limit: None,
            topics: Vec::new(),
            compact: false,
        })
        .await
        .unwrap()
        .events;
    // A second client, as a GUI after a restart.
    let (other, mut theirs) = h.client().await;
    let attached = attach(&other, &id, true).await.unwrap();
    let head = attached.head.unwrap();
    let backfill = until(&mut theirs, &id, |e| e.seq >= head).await;
    assert!(
        backfill.len() < full.len(),
        "{} vs {}",
        backfill.len(),
        full.len()
    );
    let full: Vec<&Event> = full.iter().filter(|e| e.seq <= head).collect();
    let mut want = Transcript::from_events(full);
    let mut got = Transcript::from_events(&backfill);
    // Views re-rendered after the full read are not the same tree.
    want.views.clear();
    got.views.clear();
    assert_eq!(got.turns, want.turns);
    assert_eq!(got.last_seq, want.last_seq);
    h.stop().await;
}
