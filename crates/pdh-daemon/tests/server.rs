//! The daemon protocol end to end: an in-process daemon on a temp socket,
//! real clients, the mock profile.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{dist, mock_profile, workspace};
use pdh_client::pdh_protocol::{self as proto, Event, Notice};
use pdh_client::{Client, Notices, Transcript};
use pdh_daemon::server::{Daemon, DaemonConfig, ServeOptions};
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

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
            websocket: true,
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

    async fn create(&self, client: &Client, ws: &Path) -> String {
        client
            .call(proto::SessionCreate {
                profile: self.profile.clone(),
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

    fn log(&self, id: &str) -> PathBuf {
        self.home
            .path()
            .join("sessions")
            .join(id)
            .join("session.jsonl")
    }

    async fn stop(mut self) {
        if let Some(d) = self.daemon.take() {
            d.shutdown().await;
        }
    }
}

async fn attach(client: &Client, id: &str, from: Option<u64>) -> proto::Attached {
    client
        .call(proto::SessionAttach {
            session_id: id.into(),
            topics: Vec::new(),
            from_seq: from,
            compact: false,
            env: Default::default(),
        })
        .await
        .unwrap()
}

async fn submit(client: &Client, id: &str, text: &str) -> u64 {
    client
        .call(proto::TurnSubmit {
            session_id: id.into(),
            text: text.into(),
            images: Vec::new(),
            when: None,
        })
        .await
        .unwrap()
        .turn
}

/// Collects events until one matches `stop` (inclusive), answering nothing.
async fn until(notices: &mut Notices, stop: impl Fn(&Event) -> bool) -> Vec<Event> {
    let mut out = Vec::new();
    loop {
        let notice = tokio::time::timeout(Duration::from_secs(30), notices.recv())
            .await
            .expect("timed out waiting for events")
            .expect("connection closed");
        if let Notice::Event { event, .. } = notice {
            let done = stop(&event);
            out.push(*event);
            if done {
                return out;
            }
        }
    }
}

async fn close(client: &Client, id: &str) {
    client
        .call(proto::SessionClose {
            session_id: id.into(),
        })
        .await
        .unwrap();
}

/// A transcript without seqs and timestamps: what the user reads.
fn shape(t: &Transcript) -> Vec<String> {
    let mut out = Vec::new();
    for turn in &t.turns {
        out.push(format!("user {} {:?}", turn.user, turn.status));
        for item in &turn.items {
            out.push(match item {
                pdh_client::Item::Text { text, .. } => format!("text {text}"),
                pdh_client::Item::Tool(c) => format!(
                    "tool {} {:?} {:?} {}",
                    c.name,
                    c.status,
                    c.approval.as_ref().and_then(|a| a.approved),
                    c.output
                ),
                pdh_client::Item::Note(n) => format!("note {n}"),
                pdh_client::Item::Steer(n) => format!("steer {n}"),
                pdh_client::Item::Codemax(n) => format!("codemax {n}"),
            });
        }
    }
    out
}

fn topic(t: &'static str) -> impl Fn(&Event) -> bool {
    move |e| e.topic == t
}

#[tokio::test(flavor = "multi_thread")]
async fn step_limit_approval_continues_the_same_turn_and_decline_ends_it() {
    let h = Harness::start().await;
    std::fs::write(
        h.home.path().join("settings.toml"),
        "agent_step_limit = 1\n",
    )
    .unwrap();
    let ws = workspace("sample-repo");
    let (client, mut notices) = h.client().await;
    let id = h.create(&client, ws.path()).await;
    attach(&client, &id, Some(0)).await;
    assert_eq!(submit(&client, &id, "Fix the failing test").await, 1);

    let mut events = Vec::new();
    let mut previous = String::new();
    for (step, approved) in [(1, true), (2, false)] {
        events.extend(until(&mut notices, topic("tool.call.approval.requested")).await);
        let ask = &events.last().unwrap().payload;
        assert_eq!(ask["name"], "loop.continue");
        assert_eq!(ask["guarded"], true);
        assert_eq!(ask["input"]["steps"], step);
        assert_eq!(ask["input"]["additional_steps"], 1);
        let call_id = ask["call_id"].as_str().unwrap().to_owned();
        assert_ne!(call_id, previous);
        client
            .call(proto::ApprovalRespond {
                session_id: id.clone(),
                call_id: call_id.clone(),
                approved,
                stop: false,
            })
            .await
            .unwrap();
        previous = call_id;
    }
    events.extend(until(&mut notices, topic("session.turn.incomplete")).await);
    assert_eq!(events.last().unwrap().payload["steps"], 2);
    assert_eq!(
        events.iter().filter(|e| e.topic == "session.user").count(),
        1
    );
    assert!(!events.iter().any(|e| e.topic == "session.turn.finished"));
    h.stop().await;
}

/// Auto mode (ADR 0018): past the step limit the loop goes on without
/// asking and says so in a note.
#[tokio::test(flavor = "multi_thread")]
async fn step_limit_in_auto_mode_continues_without_asking() {
    let h = Harness::start().await;
    std::fs::write(
        h.home.path().join("settings.toml"),
        "agent_step_limit = 1\ndefault_mode = \"auto\"\n",
    )
    .unwrap();
    let ws = workspace("sample-repo");
    let (client, mut notices) = h.client().await;
    let id = h.create(&client, ws.path()).await;
    attach(&client, &id, Some(0)).await;
    assert_eq!(submit(&client, &id, "Fix the failing test").await, 1);
    let events = until(&mut notices, |e| {
        e.topic == "session.turn.finished" || e.topic == "session.turn.incomplete"
    })
    .await;
    assert_eq!(events.last().unwrap().topic, "session.turn.finished");
    assert!(
        !events
            .iter()
            .any(|e| e.topic == "tool.call.approval.requested"
                && e.payload["name"] == "loop.continue"),
        "auto mode does not ask to continue"
    );
    let note = events
        .iter()
        .find(|e| e.topic == "session.note" && e.payload["auto_continue"] == true)
        .expect("a note says the loop went on");
    assert_eq!(note.payload["source"], "loop");
    assert_eq!(
        note.payload["text"],
        "Auto mode: continuing past 1 steps (up to 2)"
    );
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_streams_every_event_in_order() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, mut notices) = h.client().await;
    let id = h.create(&client, ws.path()).await;
    let attached = attach(&client, &id, Some(0)).await;
    assert_eq!(attached.state, proto::SessionState::Idle);
    assert_eq!(submit(&client, &id, "Fix the failing test").await, 1);

    let mut events = until(&mut notices, topic("tool.call.approval.requested")).await;
    let ask = events.last().unwrap().payload.clone();
    assert_eq!(ask["name"], "shell.exec");
    client
        .call(proto::ApprovalRespond {
            session_id: id.clone(),
            call_id: ask["call_id"].as_str().unwrap().into(),
            approved: true,
            stop: false,
        })
        .await
        .unwrap();
    events.extend(until(&mut notices, topic("session.turn.finished")).await);

    // Gap-free from seq 0, and exactly what the log holds.
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    let list = client.call(proto::SessionList {}).await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].title.as_deref(), Some("Fix the failing test"));
    close(&client, &id).await;
    assert_eq!(seqs, (0..seqs.len() as u64).collect::<Vec<_>>());
    let log = common::events(&h.log(&id));
    assert!(log.len() >= events.len());
    assert_eq!(log[events.len() - 1].seq, events.last().unwrap().seq);
    assert!(events.iter().any(|e| e.topic == "session.started"));
    // The session id in the log is the daemon's id.
    assert_eq!(log[0].session.0.to_string(), id);
    let calc = std::fs::read_to_string(ws.path().join("calc.sh")).unwrap();
    assert!(calc.contains("$1 + $2"));
    pdh_log::verify(h.log(&id)).unwrap();
    let list = client.call(proto::SessionList {}).await.unwrap();
    assert_eq!(list[0].turns, 1);
    assert_eq!(list[0].state, proto::SessionState::Stopped);
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_token_and_the_handshake_are_enforced() {
    let h = Harness::start().await;
    assert!(Client::connect(&h.socket, "wrong", "test").await.is_err());

    // Anything before initialize is refused and the connection closed.
    let stream = tokio::net::UnixStream::connect(&h.socket).await.unwrap();
    let (read, mut write) = stream.into_split();
    let req = json!({"jsonrpc":"2.0","id":1,"method":"session.list","params":{}});
    write
        .write_all(format!("{req}\n").as_bytes())
        .await
        .unwrap();
    let mut lines = BufReader::new(read).lines();
    let reply: serde_json::Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(reply["error"]["code"], proto::code::UNAUTHORIZED);
    assert!(lines.next_line().await.unwrap().is_none(), "closed");

    // A protocol version mismatch names both versions.
    let stream = tokio::net::UnixStream::connect(&h.socket).await.unwrap();
    let (read, mut write) = stream.into_split();
    let req = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol":99,"token":TOKEN,"client":{"name":"x","version":"0"}}});
    write
        .write_all(format!("{req}\n").as_bytes())
        .await
        .unwrap();
    let mut lines = BufReader::new(read).lines();
    let reply: serde_json::Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(reply["error"]["code"], proto::code::VERSION_MISMATCH);
    assert_eq!(reply["error"]["data"]["daemon"], 1);
    h.stop().await;
}

/// An unknown method is METHOD_NOT_FOUND (so clients can fall back);
/// known methods with bad params stay INVALID_PARAMS.
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_method_is_method_not_found() {
    let h = Harness::start().await;
    let stream = tokio::net::UnixStream::connect(&h.socket).await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol":1,"token":TOKEN,"client":{"name":"x","version":"0"}}});
    let unknown = json!({"jsonrpc":"2.0","id":2,"method":"session.nope","params":{}});
    let bad = json!({"jsonrpc":"2.0","id":3,"method":"turn.submit","params":{"session_id":1}});
    for req in [init, unknown, bad] {
        write
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
    }
    let mut codes = std::collections::BTreeMap::new();
    for _ in 0..3 {
        let reply: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        codes.insert(
            reply["id"].as_u64().unwrap(),
            reply["error"]["code"].clone(),
        );
    }
    assert_eq!(codes[&2], proto::code::METHOD_NOT_FOUND);
    assert_eq!(codes[&3], proto::code::INVALID_PARAMS);
    h.stop().await;
}

/// Deny-and-stop can't approve: `approved: true` with `stop: true` is
/// rejected before any session is looked up.
#[tokio::test(flavor = "multi_thread")]
async fn approve_and_stop_is_invalid_params() {
    let h = Harness::start().await;
    let stream = tokio::net::UnixStream::connect(&h.socket).await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol":1,"token":TOKEN,"client":{"name":"x","version":"0"}}});
    let approve_and_stop = json!({"jsonrpc":"2.0","id":2,"method":"approval.respond",
        "params":{"session_id":"s","call_id":"c","approved":true,"stop":true}});
    for req in [init, approve_and_stop] {
        write
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
    }
    let reply = loop {
        let reply: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        if reply["id"] == 2 {
            break reply;
        }
    };
    assert_eq!(
        reply["error"]["code"],
        proto::code::INVALID_PARAMS,
        "{reply}"
    );
    assert!(
        reply["error"]["message"].as_str().unwrap().contains("stop"),
        "{reply}"
    );
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_websocket_speaks_the_same_protocol() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let h = Harness::start().await;
    let addr = h.daemon.as_ref().unwrap().ws_addr.unwrap();
    assert!(addr.ip().is_loopback());
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .unwrap();
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol":1,"token":TOKEN,"client":{"name":"browser","version":"0"}}});
    ws.send(Message::text(init.to_string())).await.unwrap();
    let reply = ws.next().await.unwrap().unwrap();
    let reply: serde_json::Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
    assert_eq!(reply["result"]["protocol"], 1);
    let list = json!({"jsonrpc":"2.0","id":2,"method":"session.list","params":{}});
    ws.send(Message::text(list.to_string())).await.unwrap();
    let reply = ws.next().await.unwrap().unwrap();
    let reply: serde_json::Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
    assert_eq!(reply["id"], 2);
    assert_eq!(reply["result"], json!([]));
    h.stop().await;
}

/// Acceptance: a client killed mid-turn (while an approval is pending) and
/// a new one reattaching sees the whole history, can answer the approval,
/// and ends with the same transcript as the log.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_client_reattaches_mid_turn_with_full_history() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let id = {
        let (client, mut notices) = h.client().await;
        let id = h.create(&client, ws.path()).await;
        attach(&client, &id, Some(0)).await;
        submit(&client, &id, "Fix the failing test").await;
        until(&mut notices, topic("tool.call.approval.requested")).await;
        id
        // Client and connection dropped here, approval unanswered.
    };
    tokio::time::sleep(Duration::from_millis(200)).await;

    let (client, mut notices) = h.client().await;
    let list = client.call(proto::SessionList {}).await.unwrap();
    assert_eq!(list[0].state, proto::SessionState::Waiting);
    let attached = attach(&client, &id, Some(0)).await;
    assert_eq!(attached.state, proto::SessionState::Waiting);
    assert_eq!(attached.pending_approvals.len(), 1);
    let pending = &attached.pending_approvals[0];
    assert_eq!(pending.name, "shell.exec");

    let mut transcript = Transcript::new();
    let backlog = until(&mut notices, |e| Some(e.seq) == attached.head).await;
    for e in &backlog {
        transcript.apply(e);
    }
    assert_eq!(transcript.pending.len(), 1, "the backlog shows the ask");
    assert_eq!(transcript.turns[0].user, "Fix the failing test");

    client
        .call(proto::ApprovalRespond {
            session_id: id.clone(),
            call_id: pending.call_id.clone(),
            approved: true,
            stop: false,
        })
        .await
        .unwrap();
    for e in until(&mut notices, topic("session.turn.finished")).await {
        transcript.apply(&e);
    }
    assert!(!transcript.running());
    close(&client, &id).await;
    let whole = Transcript::from_events(&common::events_hydrated(&h.log(&id)));
    // The log may have a few events after turn.finished (none expected now).
    assert_eq!(transcript.turns, whole.turns);
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_closes_open_calls_and_the_session_continues() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, mut notices) = h.client().await;
    let id = h.create(&client, ws.path()).await;
    attach(&client, &id, Some(0)).await;
    submit(&client, &id, "Fix the failing test").await;
    until(&mut notices, topic("tool.call.approval.requested")).await;

    // A second submit while busy is refused.
    let busy = client
        .call(proto::TurnSubmit {
            session_id: id.clone(),
            text: "again".into(),
            images: Vec::new(),
            when: None,
        })
        .await;
    assert!(matches!(busy, Err(pdh_client::ClientError::Rpc(e)) if e.code == proto::code::BUSY));

    let cancelled = client
        .call(proto::TurnCancel {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert!(cancelled.cancelled);
    let events = until(&mut notices, topic("session.turn.cancelled")).await;
    let finished = events
        .iter()
        .find(|e| e.topic == "tool.call.finished")
        .expect("the open call is closed");
    assert_eq!(finished.payload["status"], "cancelled");
    assert_eq!(finished.payload["name"], "shell.exec");

    // The next turn runs: the loop instance was replaced, and the session
    // store answered the orphaned call so the history is valid.
    submit(&client, &id, "Carry on").await;
    let events = until(&mut notices, |e| {
        e.topic == "session.turn.finished" || e.topic == "session.turn.failed"
    })
    .await;
    let last = events.last().unwrap();
    assert_eq!(last.topic, "session.turn.finished", "{:?}", last.payload);
    let request = events.iter().find(|e| e.topic == "model.request").unwrap();
    let messages = request.payload["messages"].as_array().unwrap();
    let orphan_answered = messages.iter().any(|m| {
        m["content"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|c| c["type"] == "tool_result" && c["output"] == "cancelled by the user")
    });
    assert!(orphan_answered, "{messages:?}");
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fork_keeps_the_chosen_turns_and_continues() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, mut notices) = h.client().await;
    let id = h.create(&client, ws.path()).await;
    attach(&client, &id, Some(0)).await;
    submit(&client, &id, "Fix the failing test").await;
    let ask = until(&mut notices, topic("tool.call.approval.requested")).await;
    let call_id = ask.last().unwrap().payload["call_id"]
        .as_str()
        .unwrap()
        .to_owned();
    client
        .call(proto::ApprovalRespond {
            session_id: id.clone(),
            call_id,
            approved: true,
            stop: false,
        })
        .await
        .unwrap();
    until(&mut notices, topic("session.turn.finished")).await;

    let fork = client
        .call(proto::SessionFork {
            session_id: id.clone(),
            turn: 1,
            env: Default::default(),
        })
        .await
        .unwrap();
    assert_ne!(fork.session_id, id);
    pdh_log::verify(&fork.log).unwrap();
    let forked = common::events_hydrated(&fork.log);
    assert_eq!(forked[0].topic, "session.forked");
    assert_eq!(forked[0].payload["of"], id.as_str());
    close(&client, &id).await;
    let original = Transcript::from_events(&common::events_hydrated(&h.log(&id)));
    let copy = Transcript::from_events(&forked);
    // Same conversation; seqs are renumbered in the fork.
    assert_eq!(shape(&copy), shape(&original));
    assert!(!copy.running());
    assert_eq!(copy.forked_from.as_deref(), Some(id.as_str()));

    let list = client.call(proto::SessionList {}).await.unwrap();
    let info = list
        .iter()
        .find(|s| s.session_id == fork.session_id)
        .unwrap();
    assert_eq!(info.forked_from.as_deref(), Some(id.as_str()));
    assert_eq!(info.turns, 1);
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn search_finds_text_across_sessions() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, mut notices) = h.client().await;
    let a = h.create(&client, ws.path()).await;
    let b = h.create(&client, ws.path()).await;
    for (id, prompt) in [
        (&a, "Explain zebracorn please"),
        (&b, "Tell me about narwhals"),
    ] {
        attach(&client, id, None).await;
        // The mock's first response asks for fs.read (allowed), then would
        // ask for approval on later steps: cancel once the user line is in.
        submit(&client, id, prompt).await;
        until(&mut notices, topic("tool.call.finished")).await;
        client
            .call(proto::TurnCancel {
                session_id: id.clone(),
            })
            .await
            .unwrap();
    }
    let hits = client
        .call(proto::SessionSearch {
            query: "zebracorn".into(),
            limit: 10,
        })
        .await
        .unwrap();
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|h| h.session_id == a), "{hits:?}");
    assert!(
        hits[0].snippet.to_lowercase().contains("zebracorn"),
        "{hits:?}"
    );
    let hits = client
        .call(proto::SessionSearch {
            query: "narwhals".into(),
            limit: 10,
        })
        .await
        .unwrap();
    assert!(hits.iter().any(|h| h.session_id == b));
    h.stop().await;
}

/// Acceptance: reloading a tool plugin from a client shows the reload
/// events live, in order.
#[tokio::test(flavor = "multi_thread")]
async fn reloading_a_plugin_streams_the_reload_events() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, mut notices) = h.client().await;
    let id = h.create(&client, ws.path()).await;
    attach(&client, &id, None).await;

    let plugins = client
        .call(proto::PluginList {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    let fs = plugins
        .iter()
        .find(|p| p.slot.as_deref() == Some("fs"))
        .unwrap();
    assert_eq!(fs.state, "active");
    assert!(fs.artifact_hash.is_some());
    assert!(fs.provides.contains(&"tool@1".to_string()));

    let loaded = client
        .call(proto::PluginLoad {
            session_id: id.clone(),
            slot: "fs".into(),
            source: None,
            config: None,
            env: None,
        })
        .await
        .unwrap();
    assert_eq!(loaded.state, "active");
    let events = until(&mut notices, topic("plugin.reloaded")).await;
    let order: Vec<&str> = events
        .iter()
        .map(|e| e.topic.as_str())
        .filter(|t| {
            matches!(
                *t,
                "plugin.unmounted"
                    | "plugin.mounted"
                    | "service.provider.changed"
                    | "plugin.reloaded"
            )
        })
        .collect();
    let pos = |t: &str| order.iter().position(|x| *x == t).unwrap();
    assert!(pos("plugin.unmounted") < pos("plugin.mounted"), "{order:?}");
    assert!(pos("plugin.mounted") < pos("plugin.reloaded"), "{order:?}");
    assert!(order.contains(&"service.provider.changed"), "{order:?}");

    // Config edits go through the same path and persist in the session's
    // profile copy.
    client
        .call(proto::PluginConfigSet {
            session_id: id.clone(),
            slot: "loop".into(),
            config: json!({ "max_steps": 3 }),
        })
        .await
        .unwrap();
    let profile = std::fs::read_to_string(
        h.home
            .path()
            .join("sessions")
            .join(&id)
            .join("profile.toml"),
    )
    .unwrap();
    assert!(profile.contains("max_steps = 3"), "{profile}");
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_session_resumes_on_attach_and_log_read_pages() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, _notices) = h.client().await;
    let id = h.create(&client, ws.path()).await;
    let closed = client
        .call(proto::SessionClose {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(closed, json!(true));
    let list = client.call(proto::SessionList {}).await.unwrap();
    assert_eq!(list[0].state, proto::SessionState::Stopped);

    let page = client
        .call(proto::LogRead {
            session_id: id.clone(),
            from_seq: 0,
            limit: Some(3),
            topics: Vec::new(),
            compact: false,
        })
        .await
        .unwrap();
    assert_eq!(page.events.len(), 3);
    assert_eq!(page.next, Some(3));
    let started = client
        .call(proto::LogRead {
            session_id: id.clone(),
            from_seq: 0,
            limit: None,
            topics: vec!["session.*".into()],
            compact: false,
        })
        .await
        .unwrap();
    assert!(
        started
            .events
            .iter()
            .all(|e| e.topic.starts_with("session."))
    );

    let attached = attach(&client, &id, None).await;
    assert!(attached.resumed);
    assert_eq!(attached.state, proto::SessionState::Idle);
    assert!(attached.head.is_some());

    // Attaching without from_seq reports the log's last seq as head.
    let page = client
        .call(proto::LogRead {
            session_id: id.clone(),
            from_seq: 0,
            limit: None,
            topics: Vec::new(),
            compact: false,
        })
        .await
        .unwrap();
    let last = page.events.last().map(|e| e.seq);
    assert!(last >= attached.head);
    let again = attach(&client, &id, None).await;
    assert!(!again.resumed);
    assert_eq!(again.head, last);
    pdh_log::verify(h.log(&id)).unwrap();
    h.stop().await;
}

/// An image in `turn.submit` is stored in the blob store (not inline in the
/// log), and reaches the provider as an image block. The API key comes from
/// `session.create`'s env, not the daemon's environment.
#[tokio::test(flavor = "multi_thread")]
async fn images_go_to_the_blob_store_and_the_model() {
    use common::{FakeServer, profile_with_model, sse};
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let server = FakeServer::start(vec![sse::anthropic(&[
        json!({ "type": "text", "text": "A red square." }),
    ])])
    .await;
    let slot = format!(
        "[[plugin]]\nslot = \"model\"\nwasm = \"{{dist}}/model-anthropic\"\nenv = [\"PDH_TEST_IMAGE_KEY\"]\nconfig = {{ base_url = \"{}\", model = \"claude-test\", auth = \"api_key\", api_key_env = \"PDH_TEST_IMAGE_KEY\" }}",
        server.url
    );
    let profile = profile_with_model(h.home.path(), "vision.toml", &slot);
    let (client, mut notices) = h.client().await;
    // Assembled at runtime: no credential-shaped literal in the source.
    let key = ["sk-test", "image", "only"].join("-");
    let id = client
        .call(proto::SessionCreate {
            profile,
            workspace: ws.path().to_owned(),
            env: [("PDH_TEST_IMAGE_KEY".to_string(), key.clone())].into(),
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
    attach(&client, &id, None).await;
    let data: String = (0..24_000)
        .map(|i| (b'A' + (i * 7 % 26) as u8) as char)
        .collect();
    client
        .call(proto::TurnSubmit {
            session_id: id.clone(),
            text: "What is this?".into(),
            images: vec![proto::Image {
                media_type: "image/png".into(),
                data: data.clone(),
            }],
            when: None,
        })
        .await
        .unwrap();
    let events = until(&mut notices, |e| {
        e.topic == "session.turn.finished" || e.topic == "session.turn.failed"
    })
    .await;
    assert_eq!(
        events.last().unwrap().topic,
        "session.turn.finished",
        "{:?}",
        events.last().unwrap().payload
    );

    let requests = server.requests();
    assert_eq!(requests[0].header("x-api-key"), Some(key.as_str()));
    let content = &requests[0].body["messages"][0]["content"];
    assert_eq!(content[0]["type"], "image", "{content}");
    assert_eq!(content[0]["source"]["data"], data.as_str());
    assert_eq!(content[1]["text"], "What is this?");

    close(&client, &id).await;
    // On disk the image is a blob ref; hydrated, it is the image.
    let raw = std::fs::read_to_string(h.log(&id)).unwrap();
    assert!(
        !raw.contains(&data),
        "image bytes are not inline in the log"
    );
    assert!(!raw.contains(&key), "the key never reaches the log");
    let user = common::events_hydrated(&h.log(&id))
        .into_iter()
        .find(|e| e.topic == "session.user")
        .unwrap();
    assert_eq!(user.payload["images"][0]["data"], data.as_str());
    assert!(pdh_log::verify_blobs(h.log(&id)).unwrap() >= 1);
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn subagent_sessions_are_listed_under_their_parent() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    // The parent runs one agent.run task with a child profile whose script
    // just answers.
    let base = std::fs::read_to_string(&h.profile).unwrap();
    let child = base.replace(".pdh/mock-fix.json", ".pdh/child.json");
    std::fs::write(ws.path().join(".pdh/child.toml"), child).unwrap();
    std::fs::write(
        ws.path().join(".pdh/child.json"),
        json!({ "responses": [{ "text": "child done" }] }).to_string(),
    )
    .unwrap();
    std::fs::write(
        ws.path().join(".pdh/parent.json"),
        json!({ "responses": [
            { "tool_calls": [{ "name": "agent.run", "input": { "tasks": [{ "task": "say done", "profile": ".pdh/child.toml" }] } }] },
            { "text": "parent done" }
        ] })
        .to_string(),
    )
    .unwrap();
    let parent_profile = h.home.path().join("parent.toml");
    std::fs::write(
        &parent_profile,
        format!(
            "{}\n[[plugin]]\nslot = \"subagent\"\nnative = \"subagent\"\nconfig = {{ home = \"{}\" }}\n",
            base.replace(".pdh/mock-fix.json", ".pdh/parent.json")
                .replace(r#"{ tool = "fs.*", action = "allow" }"#, r#"{ tool = "fs.*", action = "allow" }, { tool = "agent.*", action = "allow" }"#),
            h.home.path().display()
        ),
    )
    .unwrap();
    let (client, mut notices) = h.client().await;
    let id = client
        .call(proto::SessionCreate {
            profile: parent_profile,
            workspace: ws.path().to_owned(),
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
    attach(&client, &id, None).await;
    submit(&client, &id, "delegate").await;
    let events = until(&mut notices, topic("session.turn.finished")).await;
    let finished = events
        .iter()
        .find(|e| e.topic == "subagent.finished")
        .unwrap();
    assert_eq!(finished.payload["status"], "ok", "{:?}", finished.payload);
    assert_eq!(finished.payload["summary"], "child done");

    let list = client.call(proto::SessionList {}).await.unwrap();
    let child_id = finished.payload["child"].as_str().unwrap();
    let child = list.iter().find(|s| s.session_id == child_id).unwrap();
    assert_eq!(child.parent.as_deref(), Some(id.as_str()));
    assert_eq!(
        child.state,
        proto::SessionState::Stopped,
        "closed after its task"
    );
    assert_eq!(
        list.iter().find(|s| s.session_id == id).unwrap().parent,
        None
    );
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn profiles_are_listed_and_sessions_renamed() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    // A workspace profile, and one in $PDH_HOME that shadows it by name.
    std::fs::create_dir_all(ws.path().join(".pdh/profiles")).unwrap();
    std::fs::write(
        ws.path().join(".pdh/profiles/review.toml"),
        "# Reviews diffs.\n# Read-only tools.\n\n[[plugin]]\n",
    )
    .unwrap();
    std::fs::create_dir_all(h.home.path().join("profiles")).unwrap();
    std::fs::write(
        h.home.path().join("profiles/minimal.toml"),
        "# My own minimal.\n",
    )
    .unwrap();
    let (client, _notices) = h.client().await;
    let profiles = client
        .call(proto::ProfileList {
            workspace: Some(ws.path().to_owned()),
        })
        .await
        .unwrap();
    let review = profiles.iter().find(|p| p.name == "review").unwrap();
    assert_eq!(review.description, "Reviews diffs. Read-only tools.");
    assert!(review.path.is_absolute());
    let minimal: Vec<_> = profiles.iter().filter(|p| p.name == "minimal").collect();
    assert_eq!(minimal.len(), 1, "one entry per name: {profiles:?}");
    assert_eq!(minimal[0].description, "My own minimal.");

    let id = h.create(&client, ws.path()).await;
    let rename = |title: &str| proto::SessionRename {
        session_id: id.clone(),
        title: title.into(),
    };
    assert!(client.call(rename("  Calc cleanup ")).await.unwrap());
    let title = |list: Vec<proto::SessionInfo>| {
        list.into_iter()
            .find(|s| s.session_id == id)
            .and_then(|s| s.title)
    };
    let list = client.call(proto::SessionList {}).await.unwrap();
    assert_eq!(title(list).as_deref(), Some("Calc cleanup"));
    // Clearing falls back to the first prompt (none yet).
    assert!(client.call(rename("")).await.unwrap());
    let list = client.call(proto::SessionList {}).await.unwrap();
    assert_eq!(title(list), None);
    // Unknown and path-like ids are refused, not written.
    for bad in ["nope", "../../etc", ".."] {
        let ok = client
            .call(proto::SessionRename {
                session_id: bad.into(),
                title: "x".into(),
            })
            .await
            .unwrap();
        assert!(!ok, "{bad}");
    }
    h.stop().await;
}

/// `session.delete` stops a session and removes it and its subagents from
/// disk; unknown ids are false, non-ids never touch anything.
#[tokio::test(flavor = "multi_thread")]
async fn delete_removes_a_session_and_its_subagents() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, _notices) = h.client().await;
    let id = h.create(&client, ws.path()).await;
    let keep = h.create(&client, ws.path()).await;
    let listed = |list: &[proto::SessionInfo], id: &str| list.iter().any(|s| s.session_id == id);
    // Listing flushes the logs; then fake a subagent of `id` (and one of it).
    let list = client.call(proto::SessionList {}).await.unwrap();
    assert!(listed(&list, &id));
    let first = std::fs::read_to_string(h.log(&id)).unwrap();
    let first = first
        .lines()
        .find(|l| l.contains("\"session.started\""))
        .unwrap();
    let mut children = Vec::new();
    let mut parent = id.clone();
    for _ in 0..2 {
        let child = uuid::Uuid::now_v7().to_string();
        let mut event: serde_json::Value = serde_json::from_str(first).unwrap();
        event["payload"]["parent"] = json!({ "session": parent });
        let dir = h.home.path().join("sessions").join(&child);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("session.jsonl"), format!("{event}\n")).unwrap();
        parent = child.clone();
        children.push(child);
    }
    let list = client.call(proto::SessionList {}).await.unwrap();
    assert!(children.iter().all(|c| listed(&list, c)), "{list:?}");
    let sentinel = h.home.path().join("sentinel");
    std::fs::write(&sentinel, "keep").unwrap();

    let delete = |id: &str| proto::SessionDelete {
        session_id: id.into(),
    };
    assert!(client.call(delete(&id)).await.unwrap());
    let list = client.call(proto::SessionList {}).await.unwrap();
    assert!(!listed(&list, &id), "{list:?}");
    assert!(children.iter().all(|c| !listed(&list, c)), "{list:?}");
    assert!(listed(&list, &keep));
    assert!(!h.home.path().join("sessions").join(&id).exists());
    // Gone already, or never there.
    assert!(!client.call(delete(&id)).await.unwrap());
    let unknown = uuid::Uuid::now_v7().to_string();
    assert!(!client.call(delete(&unknown)).await.unwrap());
    // Not session ids: refused, nothing outside the sessions dir touched.
    for bad in ["nope", "..", "../sentinel", "../../etc", ""] {
        assert!(!client.call(delete(bad)).await.unwrap_or(false), "{bad:?}");
    }
    assert!(sentinel.is_file());
    assert!(h.home.path().join("sessions").is_dir());
    assert!(h.log(&keep).is_file());
    h.stop().await;
}

/// Composer commands come from `command@1` plugins: the built-in set lists,
/// runs with the client's context (aliases too), and completes `@file`
/// names from the workspace (docs/adr/0014).
#[tokio::test(flavor = "multi_thread")]
async fn commands_list_run_and_complete_through_a_wasm_plugin() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let patch = h.home.path().join("commands.toml");
    std::fs::write(
        &patch,
        format!(
            "[[plugin]]\nslot = \"commands\"\nwasm = \"{}\"\n",
            dist().join("commands-core").display()
        ),
    )
    .unwrap();
    let (client, _notices) = h.client().await;
    let id = client
        .call(proto::SessionCreate {
            profile: h.profile.clone(),
            workspace: ws.path().to_owned(),
            env: Default::default(),
            title: None,
            patches: vec![patch],
            safe: false,
            agent: None,
            codemax: None,
            code_mode: None,
        })
        .await
        .unwrap()
        .session_id;

    let list = client
        .call(proto::CommandList {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    let names: Vec<&str> = list.iter().map(|c| c.name.as_str()).collect();
    for want in ["new", "fork", "retry", "rewind", "model", "help"] {
        assert!(names.contains(&want), "{want} in {names:?}");
    }
    assert!(list.iter().all(|c| c.plugin == "pdh.command.core"));

    let run = |name: &str, args: &str| proto::CommandRun {
        session_id: id.clone(),
        name: name.into(),
        args: args.into(),
        context: json!({ "turns": [{ "number": 1, "user": "Fix the failing test" }] }),
    };
    assert_eq!(
        client.call(run("retry", "")).await.unwrap(),
        json!({ "action": { "kind": "fork", "turn": 0, "submit": "Fix the failing test" } })
    );
    // Aliases and a leading slash resolve to the command.
    assert_eq!(
        client.call(run("/rename", "Calc fix")).await.unwrap(),
        json!({ "action": { "kind": "rename", "title": "Calc fix" } })
    );
    let help = client.call(run("help", "")).await.unwrap();
    assert!(help["note"].as_str().unwrap().contains("/retry"), "{help}");
    let unknown = client.call(run("nope", "")).await;
    assert!(unknown.is_err());
    let usage = client.call(run("title", "")).await;
    assert!(
        usage.is_err_and(|e| e.to_string().contains("usage: /title")),
        "a command's own error reaches the client"
    );

    let files = client
        .call(proto::CommandComplete {
            session_id: id.clone(),
            prefix: "@".into(),
            query: "calc".into(),
        })
        .await
        .unwrap();
    assert_eq!(files[0].detail, "calc.sh", "{files:?}");
    assert_eq!(files[0].insert, "@calc.sh ");
    let none = client
        .call(proto::CommandComplete {
            session_id: id,
            prefix: "#".into(),
            query: String::new(),
        })
        .await
        .unwrap();
    assert!(none.is_empty());
    h.stop().await;
}

/// Starting a session (mounting its plugins) does not block the daemon:
/// `session.list` answers while another session is still starting. The
/// start is held open by a plugin whose artifact is a FIFO no one writes.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_session_list_answers_while_a_session_is_starting() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let blocker = h.home.path().join("blocker");
    std::fs::create_dir_all(&blocker).unwrap();
    std::fs::write(
        blocker.join("pdh-plugin.toml"),
        "[plugin]\nid = \"t.blocker\"\nversion = \"1.0.0\"\nkind = \"wasm\"\nartifact = \"plugin.wasm\"\nworld = \"tool-plugin\"\n\n[services]\nprovide = [\"tool@1\"]\n",
    )
    .unwrap();
    let fifo = blocker.join("plugin.wasm");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(made.success());
    let profile = h.home.path().join("blocking.toml");
    std::fs::write(
        &profile,
        format!(
            "{}\n[[plugin]]\nslot = \"blocker\"\nwasm = \"{}\"\n",
            std::fs::read_to_string(&h.profile).unwrap(),
            blocker.display()
        ),
    )
    .unwrap();

    let (creator, _n1) = h.client().await;
    let workspace = ws.path().to_owned();
    let create = tokio::spawn(async move {
        creator
            .call(proto::SessionCreate {
                profile,
                workspace,
                env: Default::default(),
                title: None,
                patches: Vec::new(),
                safe: false,
                agent: None,
                codemax: None,
                code_mode: None,
            })
            .await
    });
    // Wait until the start is stuck reading the FIFO (its session dir and
    // log exist), then ask for the list from another client.
    let sessions = h.home.path().join("sessions");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let started = std::fs::read_dir(&sessions)
            .map(|d| {
                d.flatten()
                    .any(|e| e.path().join("session.jsonl").is_file())
            })
            .unwrap_or(false);
        if started {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the start never began"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!create.is_finished(), "the start is blocked on the FIFO");
    let (client, _n2) = h.client().await;
    let list =
        tokio::time::timeout(Duration::from_secs(5), client.call(proto::SessionList {})).await;

    // Unblock it with a bad artifact (before asserting, so a regression
    // fails instead of hanging): the start fails.
    let writer = tokio::task::spawn_blocking(move || std::fs::write(&fifo, b"not wasm"));
    let created = tokio::time::timeout(Duration::from_secs(30), create)
        .await
        .unwrap()
        .unwrap();
    writer.await.unwrap().unwrap();
    let list = list
        .expect("session.list must not wait for a starting session")
        .unwrap();
    assert!(list.len() <= 1, "{list:?}");
    assert!(created.is_err(), "a bad artifact fails the start");
    h.stop().await;
}

/// Mid-session settings: plan mode denies changes and allows reading, auto
/// runs what would ask, a patch adds a slot and removing it drops the slot,
/// refresh picks up a slot added to the source profile, and the settings
/// survive the session stopping and resuming.
#[tokio::test(flavor = "multi_thread")]
async fn settings_change_mode_patches_and_refresh_mid_session() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    std::fs::write(
        ws.path().join(".pdh/mock-fix.json"),
        json!({ "responses": [
            { "tool_calls": [{ "name": "fs.read", "input": { "path": "calc.sh" } }] },
            { "tool_calls": [{ "name": "fs.write", "input": { "path": "new.txt", "content": "x" } }] },
            { "text": "planned" },
            { "tool_calls": [{ "name": "shell.exec", "input": { "cmd": "true" } }] },
            { "text": "done" }
        ] })
        .to_string(),
    )
    .unwrap();
    let (client, mut notices) = h.client().await;
    let id = h.create(&client, ws.path()).await;
    attach(&client, &id, None).await;
    let settings = client
        .call(proto::SessionSettings {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(settings["mode"], "ask");
    let configure = |c: proto::SessionConfigure| {
        let client = &client;
        async move { client.call(c).await.unwrap() }
    };
    let plan = configure(proto::SessionConfigure {
        session_id: id.clone(),
        mode: Some("plan".into()),
        ..Default::default()
    })
    .await;
    assert_eq!(plan["mode"], "plan");

    // Plan mode: the read runs, the write is denied.
    submit(&client, &id, "Plan it").await;
    let events = until(&mut notices, |e| e.topic == "session.turn.finished").await;
    let finished = |name: &str| {
        events
            .iter()
            .find(|e| e.topic == "tool.call.finished" && e.payload["name"] == name)
            .map(|e| e.payload.clone())
            .unwrap()
    };
    assert_eq!(finished("fs.read")["status"], "ok");
    let write = finished("fs.write");
    assert_eq!(write["status"], "denied", "{write}");
    assert!(write.to_string().contains("plan mode"), "{write}");
    assert!(!ws.path().join("new.txt").exists());

    // Auto: the shell call that would ask runs without anyone answering.
    configure(proto::SessionConfigure {
        session_id: id.clone(),
        mode: Some("auto".into()),
        ..Default::default()
    })
    .await;
    submit(&client, &id, "Run it").await;
    let events = until(&mut notices, |e| e.topic == "session.turn.finished").await;
    let shell = events
        .iter()
        .find(|e| e.topic == "tool.call.finished" && e.payload["name"] == "shell.exec")
        .unwrap();
    assert_eq!(shell.payload["status"], "ok", "{}", shell.payload);
    assert!(
        !events
            .iter()
            .any(|e| e.topic == "tool.call.approval.requested")
    );

    // A patch adds a slot; dropping it removes the slot again.
    let slots = |plugins: Vec<proto::PluginInfo>| -> Vec<String> {
        plugins.into_iter().filter_map(|p| p.slot).collect()
    };
    let list = || proto::PluginList {
        session_id: id.clone(),
    };
    let patch = h.home.path().join("cost.toml");
    std::fs::write(
        &patch,
        format!(
            "[[plugin]]\nslot = \"cost\"\nwasm = \"{}/cost-panel\"\n",
            dist().display()
        ),
    )
    .unwrap();
    let with = configure(proto::SessionConfigure {
        session_id: id.clone(),
        patches: Some(vec![patch.clone()]),
        ..Default::default()
    })
    .await;
    assert_eq!(with["patches"][0], patch.display().to_string());
    assert_eq!(with["mode"], "auto", "other settings stay");
    assert!(slots(client.call(list()).await.unwrap()).contains(&"cost".to_owned()));
    configure(proto::SessionConfigure {
        session_id: id.clone(),
        patches: Some(Vec::new()),
        ..Default::default()
    })
    .await;
    assert!(!slots(client.call(list()).await.unwrap()).contains(&"cost".to_owned()));

    // Refresh: a slot added to the source profile reaches the session.
    let source = std::fs::read_to_string(&h.profile).unwrap();
    std::fs::write(
        &h.profile,
        format!(
            "{source}\n[[plugin]]\nslot = \"cost2\"\nwasm = \"{}/cost-panel\"\n",
            dist().display()
        ),
    )
    .unwrap();
    configure(proto::SessionConfigure {
        session_id: id.clone(),
        refresh: true,
        ..Default::default()
    })
    .await;
    assert!(slots(client.call(list()).await.unwrap()).contains(&"cost2".to_owned()));

    // Every change is logged, and the settings outlive the session.
    // The log file can trail the bus by a moment (its writer flushes in
    // the background), so wait for the last change to reach it.
    let want = ["ask", "plan", "auto", "auto", "auto", "auto"];
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let modes = loop {
        let modes: Vec<String> = common::events(&h.log(&id))
            .iter()
            .filter(|e| e.topic == "session.settings.changed")
            .map(|e| e.payload["mode"].as_str().unwrap().to_owned())
            .collect();
        if modes.len() >= want.len() || std::time::Instant::now() > deadline {
            break modes;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(modes, want);
    close(&client, &id).await;
    attach(&client, &id, None).await;
    let back = client
        .call(proto::SessionSettings {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(back["mode"], "auto");
    h.stop().await;
}

/// `session.mode_submit` from plan mode: the mode changes first (logged
/// before the turn's `session.user`), the plan prompt is gone, and a call
/// plan mode would deny and ask mode would ask about runs at once.
#[tokio::test(flavor = "multi_thread")]
async fn mode_submit_switches_mode_then_runs_the_turn() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    std::fs::write(
        ws.path().join(".pdh/mock-fix.json"),
        json!({ "responses": [
            { "tool_calls": [{ "name": "shell.exec", "input": { "cmd": "true" } }] },
            { "text": "done" }
        ] })
        .to_string(),
    )
    .unwrap();
    let patch = h.home.path().join("plan.toml");
    std::fs::write(
        &patch,
        format!(
            "[[plugin]]\nslot = \"plan\"\nwasm = \"{}/plan\"\ndata = \"{}\"\n",
            dist().display(),
            h.home.path().join("plans").display()
        ),
    )
    .unwrap();
    let (client, mut notices) = h.client().await;
    let id = client
        .call(proto::SessionCreate {
            profile: h.profile.clone(),
            workspace: ws.path().to_owned(),
            env: Default::default(),
            title: None,
            patches: vec![patch],
            safe: false,
            agent: None,
            codemax: None,
            code_mode: None,
        })
        .await
        .unwrap()
        .session_id;
    attach(&client, &id, None).await;
    client
        .call(proto::SessionConfigure {
            session_id: id.clone(),
            mode: Some("plan".into()),
            ..Default::default()
        })
        .await
        .unwrap();

    let done = client
        .call(proto::SessionModeSubmit {
            session_id: id.clone(),
            mode: "auto".into(),
            text: "The plan is approved: go".into(),
        })
        .await
        .unwrap();
    assert_eq!(done.settings["mode"], "auto");
    assert_eq!(done.turn, 1);
    let events = until(&mut notices, topic("session.turn.finished")).await;
    let shell = events
        .iter()
        .find(|e| e.topic == "tool.call.finished" && e.payload["name"] == "shell.exec")
        .unwrap();
    assert_eq!(shell.payload["status"], "ok", "{}", shell.payload);
    assert!(
        !events
            .iter()
            .any(|e| e.topic == "tool.call.approval.requested")
    );
    let request = events.iter().find(|e| e.topic == "model.request").unwrap();
    assert!(!request.payload.to_string().contains("PLAN MODE"));

    let log = common::events(&h.log(&id));
    let changed = log
        .iter()
        .rfind(|e| e.topic == "session.settings.changed")
        .unwrap();
    assert_eq!(changed.payload["mode"], "auto");
    let user = log.iter().find(|e| e.topic == "session.user").unwrap();
    assert!(user.payload.to_string().contains("The plan is approved"));
    assert!(changed.seq < user.seq, "the mode changes before the turn");
    let back = client
        .call(proto::SessionSettings {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(back["mode"], "auto");
    h.stop().await;
}

/// A mode that can't be set submits nothing.
#[tokio::test(flavor = "multi_thread")]
async fn mode_submit_with_a_bad_mode_submits_nothing() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, _notices) = h.client().await;
    let id = h.create(&client, ws.path()).await;
    attach(&client, &id, None).await;
    let error = client
        .call(proto::SessionModeSubmit {
            session_id: id.clone(),
            mode: "bogus".into(),
            text: "go".into(),
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("bogus"), "{error}");
    // Give a wrongly started turn time to log its input.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let log = common::events(&h.log(&id));
    assert!(!log.iter().any(|e| e.topic == "session.user"));
    let settings = client
        .call(proto::SessionSettings {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(settings["mode"], "ask");
    h.stop().await;
}

/// While a turn runs (here: waiting on an approval), settings changes and
/// mode-then-submit are refused as BUSY.
#[tokio::test(flavor = "multi_thread")]
async fn settings_changes_are_busy_while_a_turn_runs() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, mut notices) = h.client().await;
    let id = h.create(&client, ws.path()).await;
    attach(&client, &id, None).await;
    submit(&client, &id, "Fix the failing test").await;
    let events = until(&mut notices, topic("tool.call.approval.requested")).await;
    let ask = events.last().unwrap().payload.clone();

    let busy = |e: &pdh_client::ClientError| matches!(e, pdh_client::ClientError::Rpc(r) if r.code == proto::code::BUSY);
    let configure = client
        .call(proto::SessionConfigure {
            session_id: id.clone(),
            mode: Some("auto".into()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(busy(&configure), "{configure:?}");
    let mode_submit = client
        .call(proto::SessionModeSubmit {
            session_id: id.clone(),
            mode: "auto".into(),
            text: "go".into(),
        })
        .await
        .unwrap_err();
    assert!(busy(&mode_submit), "{mode_submit:?}");
    assert!(mode_submit.to_string().contains("stop it"), "{mode_submit}");

    client
        .call(proto::ApprovalRespond {
            session_id: id.clone(),
            call_id: ask["call_id"].as_str().unwrap().into(),
            approved: false,
            stop: false,
        })
        .await
        .unwrap();
    client
        .call(proto::TurnCancel {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    let log = common::events(&h.log(&id));
    let users = log.iter().filter(|e| e.topic == "session.user").count();
    assert_eq!(users, 1, "only the first turn's text");
    h.stop().await;
}

/// Plan mode end to end: the agent reads, its edit is denied, it submits a
/// plan that lands in a file and a "Plan" view; approving through the
/// view's button asks the client to switch mode and send the plan (as
/// edited), and after that the edit runs.
#[tokio::test(flavor = "multi_thread")]
async fn plan_mode_plans_then_an_approved_plan_runs() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    std::fs::write(
        ws.path().join(".pdh/mock-fix.json"),
        json!({ "responses": [
            { "tool_calls": [{ "name": "fs.read", "input": { "path": "calc.sh" } }] },
            { "tool_calls": [{ "name": "fs.write", "input": { "path": "new.txt", "content": "x" } }] },
            { "tool_calls": [{ "name": "plan.submit", "input": { "title": "Make new.txt", "markdown": "## Steps\n1. write new.txt" } }] },
            { "text": "Plan submitted." },
            { "tool_calls": [{ "name": "fs.write", "input": { "path": "new.txt", "content": "x" } }] },
            { "text": "done" }
        ] })
        .to_string(),
    )
    .unwrap();
    let data = h.home.path().join("plans");
    let patch = h.home.path().join("plan.toml");
    std::fs::write(
        &patch,
        format!(
            "[[plugin]]\nslot = \"plan\"\nwasm = \"{}/plan\"\ndata = \"{}\"\n",
            dist().display(),
            data.display()
        ),
    )
    .unwrap();
    let (client, mut notices) = h.client().await;
    let id = client
        .call(proto::SessionCreate {
            profile: h.profile.clone(),
            workspace: ws.path().to_owned(),
            env: Default::default(),
            title: None,
            patches: vec![patch],
            safe: false,
            agent: None,
            codemax: None,
            code_mode: None,
        })
        .await
        .unwrap()
        .session_id;
    attach(&client, &id, None).await;
    client
        .call(proto::SessionConfigure {
            session_id: id.clone(),
            mode: Some("plan".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    submit(&client, &id, "Make new.txt").await;
    let events = until(&mut notices, |e| e.topic == "session.turn.finished").await;
    let status = |events: &[Event], name: &str| {
        events
            .iter()
            .filter(|e| e.topic == "tool.call.finished" && e.payload["name"] == name)
            .map(|e| e.payload["status"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(status(&events, "fs.read"), ["ok"]);
    assert_eq!(status(&events, "fs.write"), ["denied"]);
    assert_eq!(status(&events, "plan.submit"), ["ok"]);
    assert!(!ws.path().join("new.txt").exists());
    let proposed = events.iter().find(|e| e.topic == "plan.proposed").unwrap();
    let file = std::path::PathBuf::from(proposed.payload["path"].as_str().unwrap());
    assert!(file.starts_with(&data), "{}", file.display());
    assert!(
        std::fs::read_to_string(&file)
            .unwrap()
            .starts_with("# Make new.txt")
    );
    // The prompt said plan mode; the view is in the main region.
    let request = events.iter().find(|e| e.topic == "model.request").unwrap();
    assert!(request.payload.to_string().contains("PLAN MODE"));
    let view = events
        .iter()
        .rev()
        .find(|e| e.topic == "ui.view.updated" && e.payload["plugin"] == "pdh.plan")
        .unwrap();
    assert_eq!(view.payload["region"], "main");
    assert!(view.payload["tree"].to_string().contains("Approve & run"));

    // An edit in the person's editor, then Approve: the button asks for
    // mode ask and the edited plan.
    std::fs::write(&file, "# Make new.txt\n\n1. write new.txt (edited)\n").unwrap();
    let result = client
        .call(proto::UiCommand {
            session_id: id.clone(),
            plugin: "pdh.plan".into(),
            command: "approve".into(),
            args: json!({ "n": 1, "mode": "ask" }),
        })
        .await
        .unwrap();
    assert_eq!(result[0]["action"]["kind"], "mode");
    assert_eq!(result[0]["action"]["mode"], "ask");
    let text = result[1]["submit"].as_str().unwrap();
    assert!(text.contains("(edited)"), "{text}");
    // What a client does with it: the mode, then the plan.
    client
        .call(proto::SessionConfigure {
            session_id: id.clone(),
            mode: Some("ask".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    submit(&client, &id, text).await;
    let events = until(&mut notices, |e| e.topic == "session.turn.finished").await;
    assert_eq!(status(&events, "fs.write"), ["ok"]);
    assert!(ws.path().join("new.txt").exists());
    let request = events.iter().find(|e| e.topic == "model.request").unwrap();
    assert!(!request.payload.to_string().contains("PLAN MODE"));
    h.stop().await;
}

/// Sends `text` while a turn runs (ADR 0021).
async fn send_while(client: &Client, id: &str, text: &str, when: proto::When) -> proto::Submitted {
    client
        .call(proto::TurnSubmit {
            session_id: id.into(),
            text: text.into(),
            images: Vec::new(),
            when: Some(when),
        })
        .await
        .unwrap()
}

/// A short script: one tool call that asks (so the turn waits), then plain
/// answers for the turns after it.
fn steer_script(ws: &Path) {
    std::fs::write(
        ws.join(".pdh/mock-fix.json"),
        json!({ "responses": [
            { "text": "Running it.", "tool_calls": [{ "name": "shell.exec", "input": { "cmd": "true" } }] },
            { "text": "Done, and checked mul too." },
            { "text": "Summary: all good." },
            { "text": "Carried on." },
        ] })
        .to_string(),
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn steered_and_queued_messages_reach_the_agent() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    steer_script(ws.path());
    let (client, mut notices) = h.client().await;
    let id = h.create(&client, ws.path()).await;
    attach(&client, &id, Some(0)).await;
    submit(&client, &id, "Run the tests").await;
    let ask = until(&mut notices, topic("tool.call.approval.requested")).await;
    let call_id = ask.last().unwrap().payload["call_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // While the turn waits: one steer, two queued, one taken back.
    let steered = send_while(&client, &id, "also check mul", proto::When::Steer).await;
    assert!(steered.steered);
    assert_eq!(steered.turn, 1);
    let q1 = send_while(&client, &id, "then summarize", proto::When::Queue).await;
    assert_eq!(q1.queued.as_deref(), Some("q1"));
    let q2 = send_while(&client, &id, "never mind", proto::When::Queue).await;
    let removed = client
        .call(proto::TurnUnqueue {
            session_id: id.clone(),
            id: q2.queued.clone().unwrap(),
            send: false,
        })
        .await
        .unwrap();
    assert!(removed.found);

    client
        .call(proto::ApprovalRespond {
            session_id: id.clone(),
            call_id,
            approved: true,
            stop: false,
        })
        .await
        .unwrap();
    // The steer is in the next request, after the tool's result; then the
    // queued message runs as turn 2 on its own.
    let events = until(&mut notices, |e| {
        e.topic == "session.user" && e.payload["text"] == "then summarize"
    })
    .await;
    let request = events.iter().rfind(|e| e.topic == "model.request").unwrap();
    let messages = request.payload["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    assert_eq!(last["role"], "user", "{messages:?}");
    assert!(last.to_string().contains("also check mul"), "{last}");
    assert_eq!(
        messages[messages.len() - 2]["role"],
        "tool",
        "the steer follows the tool's result"
    );
    let unqueued: Vec<(String, String)> = events
        .iter()
        .filter(|e| e.topic == "session.unqueued")
        .map(|e| {
            (
                e.payload["id"].as_str().unwrap().to_owned(),
                e.payload["reason"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        unqueued,
        [
            ("q2".into(), "removed".into()),
            ("q1".into(), "sent".into())
        ]
    );
    let finished = until(&mut notices, |e| {
        e.topic == "session.turn.finished" || e.topic == "session.turn.failed"
    })
    .await;
    assert_eq!(finished.last().unwrap().topic, "session.turn.finished");

    // Without a running turn, steer and queue just submit.
    let direct = send_while(&client, &id, "carry on", proto::When::Queue).await;
    assert_eq!(
        (direct.turn, direct.queued, direct.steered),
        (3, None, false)
    );
    until(&mut notices, topic("session.turn.finished")).await;

    // The client fold: the steer sits inside turn 1, the queue is empty.
    close(&client, &id).await;
    let t = Transcript::from_events(&common::events_hydrated(&h.log(&id)));
    assert_eq!(t.turns.len(), 3, "a steer starts no turn");
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_keeps_the_queue_and_a_queued_message_can_be_sent() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    steer_script(ws.path());
    let (client, mut notices) = h.client().await;
    let id = h.create(&client, ws.path()).await;
    attach(&client, &id, Some(0)).await;
    submit(&client, &id, "Run the tests").await;
    until(&mut notices, topic("tool.call.approval.requested")).await;
    let q = send_while(&client, &id, "afterwards", proto::When::Queue).await;
    client
        .call(proto::TurnCancel {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    until(&mut notices, topic("session.turn.cancelled")).await;
    // Nothing starts on its own after a cancel.
    let quiet = tokio::time::timeout(Duration::from_millis(500), async {
        until(&mut notices, topic("session.user")).await
    })
    .await;
    assert!(quiet.is_err(), "a queued message started after a cancel");
    // Send it now: no turn runs, so it is a new turn.
    let sent = client
        .call(proto::TurnUnqueue {
            session_id: id.clone(),
            id: q.queued.unwrap(),
            send: true,
        })
        .await
        .unwrap();
    assert!(sent.found);
    let events = until(&mut notices, topic("session.user")).await;
    let unqueued = events
        .iter()
        .find(|e| e.topic == "session.unqueued")
        .expect("logged before the turn");
    assert_eq!(unqueued.payload["reason"], "sent");
    assert_eq!(events.last().unwrap().payload["text"], "afterwards");
    h.stop().await;
}

/// `spend.summary` (ADR 0034) sums `model.cost` across every session's log,
/// today first, and reads what a log gains on the next call.
#[tokio::test(flavor = "multi_thread")]
async fn spend_summary_sums_model_cost_across_sessions() {
    let h = Harness::start().await;
    let (client, _notices) = h.client().await;
    let empty = client.call(proto::SpendSummaryParams {}).await.unwrap();
    assert_eq!(empty.today.dollars, 0.0);
    assert_eq!(
        (empty.days.len(), empty.weeks.len(), empty.months.len()),
        (5, 4, 4)
    );
    let now = chrono::Utc::now();
    let line = |seq: u64, model: &str, dollars: f64| {
        format!(
            "{}\n",
            json!({ "seq": seq, "ts": now, "topic": "model.cost",
                    "payload": { "provider": "anthropic", "model": model, "dollars": dollars,
                                 "usage": { "input_tokens": 40, "output_tokens": 2 } } })
        )
    };
    for (id, model, dollars) in [
        (
            "01a00000-0000-7000-8000-000000000001",
            "claude-sonnet-5",
            0.25,
        ),
        (
            "01a00000-0000-7000-8000-000000000002",
            "claude-opus-5-5",
            0.5,
        ),
    ] {
        let dir = h.home.path().join("sessions").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("session.jsonl"), line(1, model, dollars)).unwrap();
    }
    let s = client.call(proto::SpendSummaryParams {}).await.unwrap();
    assert_eq!(s.today.dollars, 0.75);
    assert_eq!(s.today.tokens, 84);
    assert_eq!(s.today.calls, 2);
    assert_eq!(
        s.today
            .models
            .iter()
            .map(|m| (
                m.model.as_str(),
                m.provider.as_str(),
                m.dollars,
                m.tokens,
                m.calls
            ))
            .collect::<Vec<_>>(),
        [
            ("claude-opus-5-5", "anthropic", 0.5, 42, 1),
            ("claude-sonnet-5", "anthropic", 0.25, 42, 1)
        ]
    );
    assert_eq!(s.days.last().unwrap(), &s.today);
    assert!((s.avg_day - 0.75).abs() < 1e-9, "one day of history: {s:?}");
    // A log that grows is read on the next call.
    let log = h
        .home
        .path()
        .join("sessions/01a00000-0000-7000-8000-000000000001/session.jsonl");
    let mut text = std::fs::read_to_string(&log).unwrap();
    text.push_str(&line(2, "claude-sonnet-5", 1.0));
    std::fs::write(&log, text).unwrap();
    let s = client.call(proto::SpendSummaryParams {}).await.unwrap();
    assert_eq!(s.today.dollars, 1.75);
    assert_eq!(s.today.models[0].model, "claude-sonnet-5");
    h.stop().await;
}
