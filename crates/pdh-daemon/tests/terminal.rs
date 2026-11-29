//! The terminal over the protocol: a client opens a tab, types and runs in
//! it, watches `terminal.output`, and rebuilds what it saw from the log
//! after reattaching.
//!
//! The tabs live in the daemon (native plugin `terminal`), which is what
//! lets a ▶ on a suggested command run in the same shell the user is
//! looking at, with no approval: nothing here goes through policy.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{mock_profile, workspace};
use pdh_client::pdh_protocol::{self as proto, Event, Notice};
use pdh_client::{Client, Notices};
use pdh_daemon::server::{Daemon, DaemonConfig, ServeOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

const TOKEN: &str = "test-token";

/// What the tab is told to print; asserted on, so it must not appear in any
/// profile or prompt.
const ECHO: &str = "echo pdh-terminal-says-hello";
const HELLO: &str = "pdh-terminal-says-hello";

struct Harness {
    daemon: Option<Daemon>,
    home: TempDir,
    socket: PathBuf,
    profile: PathBuf,
}

impl Harness {
    async fn start() -> Self {
        let home = TempDir::new().unwrap();
        let socket = home.path().join("d.sock");
        let profile = terminal_profile(home.path());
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
        self.create_with(client, &self.profile, ws).await
    }

    async fn create_with(&self, client: &Client, profile: &Path, ws: &Path) -> String {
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

    /// A session with the terminal plugin, attached, with its client.
    async fn session(&self, ws: &Path) -> (Client, Notices, String) {
        let (client, mut notices) = self.client().await;
        let id = self.create(&client, ws).await;
        attach(&client, &id, Some(0)).await;
        // The attach backfill ends at `head`; drain it so later waits only
        // see new events.
        drain(&mut notices).await;
        (client, notices, id)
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

/// The mock profile plus a terminal slot. The mock profile has none, so a
/// patch adds one; `/bin/sh` with `login = false` keeps what the shell
/// prints predictable.
fn terminal_profile(dir: &Path) -> PathBuf {
    let base = mock_profile(dir);
    let patch = dir.join("terminal.patch.toml");
    std::fs::write(
        &patch,
        "[[plugin]]\nslot = \"terminal\"\nnative = \"terminal\"\n\
         config = { shell = \"/bin/sh\", login = false }\n",
    )
    .unwrap();
    let composed = pdh_daemon::profile::compose(&base, dir, &[patch]).unwrap();
    let out = dir.join("effective-terminal.toml");
    std::fs::write(&out, toml::to_string(&composed.profile).unwrap()).unwrap();
    out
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

/// Reads notices until the session goes quiet, so a later `until` starts
/// from the events it asked for.
async fn drain(notices: &mut Notices) {
    while let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(150), notices.recv()).await {
    }
}

/// Collects events until one matches `stop` (inclusive).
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

/// Collects output until the tab has printed `needle`.
async fn until_output(notices: &mut Notices, tab: &str, needle: &str) -> String {
    let events = until(notices, |e| {
        e.topic == "terminal.output"
            && e.payload["tab"] == json!(tab)
            && e.payload["data"]
                .as_str()
                .is_some_and(|d| d.contains(needle))
    })
    .await;
    output_text(&events)
}

fn output_text(events: &[Event]) -> String {
    events
        .iter()
        .filter(|e| e.topic == "terminal.output")
        .map(|e| e.payload["data"].as_str().unwrap_or(""))
        .collect()
}

/// Everything the log says one tab printed, in order: what a reattached
/// client replays to rebuild the screen.
fn logged_output(log: &Path, tab: &str) -> String {
    common::events_hydrated(log)
        .iter()
        .filter(|e| e.topic == "terminal.output" && e.payload["tab"] == json!(tab))
        .map(|e| e.payload["data"].as_str().unwrap_or(""))
        .collect()
}

async fn open(client: &Client, id: &str, title: Option<&str>, cols: u16, rows: u16) -> String {
    client
        .call(proto::TerminalOpen {
            session_id: id.into(),
            title: title.map(str::to_owned),
            cols: Some(cols),
            rows: Some(rows),
        })
        .await
        .unwrap()["tab"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn run(client: &Client, id: &str, tab: Option<&str>, cmd: &str) -> Value {
    client
        .call(proto::TerminalRun {
            session_id: id.into(),
            tab: tab.map(str::to_owned),
            cmd: cmd.into(),
            idle_ms: Some(600),
            timeout_s: Some(30),
        })
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_opens_types_runs_and_reads_output() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, mut notices, id) = h.session(ws.path()).await;

    let tab = open(&client, &id, None, 80, 24).await;

    // The size the client sent reached the shell.
    let listed = client
        .call(proto::TerminalList {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(listed[0]["tab"], json!(tab));
    assert_eq!(listed[0]["cols"], json!(80));
    assert_eq!(listed[0]["rows"], json!(24));
    assert_eq!(listed[0]["alive"], json!(true));
    assert!(listed[0]["pid"].as_u64().unwrap() > 0);

    // ▶: the caller gets the output back, and no approval is asked for.
    let ran = run(&client, &id, Some(&tab), ECHO).await;
    assert_eq!(ran["tab"], json!(tab));
    assert_eq!(ran["timed_out"], json!(false));
    assert!(
        ran["output"].as_str().unwrap().contains(HELLO),
        "run output was {:?}",
        ran["output"]
    );

    // The same bytes went on the bus, for every client of the session to
    // draw: this is what the GUI's terminal pane consumes.
    let drawn = until_output(&mut notices, &tab, HELLO).await;
    assert!(drawn.contains(HELLO), "events were {drawn:?}");

    // Typing is input, not a run.
    client
        .call(proto::TerminalInput {
            session_id: id.clone(),
            tab: tab.clone(),
            data: format!("{ECHO}\n"),
            source: Some("user".into()),
        })
        .await
        .unwrap();
    assert!(
        until_output(&mut notices, &tab, HELLO)
            .await
            .contains(HELLO)
    );

    // A resize reaches the shell too.
    let resized = client
        .call(proto::TerminalResize {
            session_id: id.clone(),
            tab: tab.clone(),
            cols: 100,
            rows: 40,
        })
        .await
        .unwrap();
    assert_eq!(resized["cols"], json!(100));
    assert_eq!(resized["rows"], json!(40));
    let listed = client
        .call(proto::TerminalList {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(listed[0]["cols"], json!(100));

    // Closing removes the tab.
    let closed = client
        .call(proto::TerminalClose {
            session_id: id.clone(),
            tab: tab.clone(),
        })
        .await
        .unwrap();
    assert_eq!(closed["closed"], json!(true));
    let listed = client
        .call(proto::TerminalList {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(listed, json!([]));

    h.stop().await;
}

/// What `terminal.run` does with no tab: it opens one, so the first ▶ on a
/// suggested command works before the user has any tab at all.
#[tokio::test(flavor = "multi_thread")]
async fn run_without_a_tab_opens_one() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, _, id) = h.session(ws.path()).await;

    let before = client
        .call(proto::TerminalList {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(before, json!([]));

    let ran = run(&client, &id, None, ECHO).await;
    assert!(
        ran["output"].as_str().unwrap().contains(HELLO),
        "run output was {:?}",
        ran["output"]
    );
    let listed = client
        .call(proto::TerminalList {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["tab"], ran["tab"]);
    assert_eq!(listed[0]["alive"], json!(true));

    h.stop().await;
}

/// Acceptance: a client that was away rebuilds the tab from the log, the way
/// the GUI does after it restarts. Nothing about a tab is client-local.
#[tokio::test(flavor = "multi_thread")]
async fn a_reattached_client_rebuilds_the_tab_from_the_log() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (tab, id) = {
        let (client, _, id) = h.session(ws.path()).await;
        let tab = open(&client, &id, Some("build"), 80, 24).await;
        run(&client, &id, Some(&tab), ECHO).await;
        // The client and its connection go away here; the tab does not
        // (it is the daemon's), which is the whole point.
        (tab, id)
    };

    let (client, mut notices) = h.client().await;
    let attached = attach(&client, &id, Some(0)).await;
    let backlog = until(&mut notices, |e| Some(e.seq) == attached.head).await;
    assert!(
        output_text(&backlog).contains(HELLO),
        "backfill was {:?}",
        output_text(&backlog)
    );

    // Still there, still alive: the daemon kept it.
    let listed = client
        .call(proto::TerminalList {
            session_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(listed[0]["tab"], json!(tab));
    assert_eq!(listed[0]["title"], json!("build"));
    assert_eq!(listed[0]["alive"], json!(true));
    assert!(logged_output(&h.log(&id), &tab).contains(HELLO));

    h.stop().await;
}

/// Every method is routed, and a bad argument is an ordinary RPC error
/// rather than a panic.
#[tokio::test(flavor = "multi_thread")]
async fn the_terminal_methods_are_routed_and_bad_calls_are_errors() {
    let h = Harness::start().await;
    let ws = workspace("sample-repo");
    let (client, _, id) = h.session(ws.path()).await;

    for (method, params) in [
        ("terminal.open", json!({ "session_id": id })),
        (
            "terminal.input",
            json!({ "session_id": id, "tab": "nope", "data": "x" }),
        ),
        ("terminal.run", json!({ "session_id": id, "cmd": "true" })),
        (
            "terminal.resize",
            json!({ "session_id": id, "tab": "nope", "cols": 1, "rows": 1 }),
        ),
        ("terminal.close", json!({ "session_id": id, "tab": "nope" })),
        ("terminal.list", json!({ "session_id": id })),
    ] {
        // A routed method may well succeed (`terminal.open` and
        // `terminal.list` do), so only an error is checked: an unrouted
        // method is the one thing that must never come back.
        if let Some(error) = raw_call(&h.socket, method, params).await.error() {
            assert!(
                !error.is_unknown_method(method),
                "{method} was not routed: {error:?}"
            );
        }
    }

    // An unknown tab is an ordinary failure naming it.
    for error in [
        client
            .call(proto::TerminalInput {
                session_id: id.clone(),
                tab: "nope".into(),
                data: "x".into(),
                source: None,
            })
            .await
            .unwrap_err(),
        client
            .call(proto::TerminalRun {
                session_id: id.clone(),
                tab: Some("nope".into()),
                cmd: "true".into(),
                idle_ms: None,
                timeout_s: None,
            })
            .await
            .unwrap_err(),
    ] {
        assert!(error.to_string().contains("nope"), "unexpected: {error}");
    }

    // A session whose profile has no terminal plugin says which service is
    // missing, instead of pretending it has tabs.
    let plain = mock_profile(h.home.path());
    let (client2, _) = h.client().await;
    let other = h.create_with(&client2, &plain, ws.path()).await;
    let error = client2
        .call(proto::TerminalList {
            session_id: other.clone(),
        })
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("terminal@1"),
        "unexpected: {error}"
    );

    // And a session that is not running at all is a normal "no such
    // session", not a panic.
    let error = client
        .call(proto::TerminalList {
            session_id: "00000000-0000-0000-0000-000000000000".into(),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, pdh_client::ClientError::Rpc(ref e) if e.code == proto::code::NO_SUCH_SESSION),
        "unexpected: {error}"
    );

    h.stop().await;
}

/// Sends one raw request and returns the whole reply, bypassing the typed
/// client so a `METHOD_NOT_FOUND` stays visible. Routed calls may succeed,
/// so the caller has to look at [`Reply::error`] itself.
async fn raw_call(socket: &Path, method: &str, params: Value) -> Reply {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocol": 1, "token": TOKEN, "client": { "name": "raw", "version": "0" } }
    });
    let request = json!({ "jsonrpc": "2.0", "id": 2, "method": method, "params": params });
    for req in [init, request] {
        write
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
    }
    let _: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    Reply(reply)
}

/// A JSON-RPC reply, with the error side parsed on demand.
struct Reply(Value);

impl Reply {
    /// The error, if the call failed.
    fn error(&self) -> Option<proto::RpcError> {
        let error = self.0.get("error")?;
        if error.is_null() {
            return None;
        }
        Some(serde_json::from_value(error.clone()).unwrap())
    }
}
