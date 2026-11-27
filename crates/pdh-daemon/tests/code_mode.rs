//! Code mode in a whole session (ADR 0030, phase 3): `code.run` scripts
//! whose nested calls go through the session's registry, policy and
//! approvals. An `ask` pauses the script and resumes it; a plain deny is
//! caught, deny-and-stop ends the script; cancelling the turn closes every
//! nested call; plan mode limits what a script may call and what the
//! `code.run` catalog lists.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::{dist, events_hydrated, mock_profile, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use pdh_kernel::Event;
use serde_json::{Value, json};
use tempfile::TempDir;

/// The mock profile (fs.* allow, shell.* ask) plus the code-mode plugin and
/// a policy rule allowing `code.run`; in `mode` if given.
fn profile(dir: &Path, mode: Option<&str>) -> PathBuf {
    let path = mock_profile(dir);
    let text = std::fs::read_to_string(&path).unwrap();
    let text = text.replace(
        r#"{ tool = "fs.*", action = "allow" }"#,
        r#"{ tool = "code.run", action = "allow" }, { tool = "fs.*", action = "allow" }"#,
    ) + &format!(
        "\n[[plugin]]\nslot = \"code\"\nwasm = \"{}\"\n",
        dist().join("code-mode").display()
    );
    assert!(text.contains(r#"tool = "code.run""#));
    std::fs::write(&path, text).unwrap();
    if let Some(mode) = mode {
        let mut p = pdh_daemon::profile::Profile::read(&path).unwrap();
        pdh_daemon::mode::apply(&mut p, mode).unwrap();
        std::fs::write(&path, toml::to_string(&p).unwrap()).unwrap();
    }
    path
}

struct Rig {
    session: Arc<Session>,
    log: PathBuf,
    ws: TempDir,
    _dir: TempDir,
}

/// A session whose model calls `code.run` (call id `run1`) with `script`,
/// then answers "done".
async fn rig(script: &str, mode: Option<&str>) -> Rig {
    let ws = workspace("sample-repo");
    std::fs::write(
        ws.path().join(".pdh/mock-fix.json"),
        json!({ "responses": [
            { "text": "scripting", "tool_calls": [
                { "call_id": "run1", "name": "code.run", "input": { "script": script } }
            ] },
            { "text": "done" },
        ] })
        .to_string(),
    )
    .unwrap();
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("s.jsonl");
    let session = Session::start(SessionOptions {
        profile: profile(dir.path(), mode),
        workspace: ws.path().to_owned(),
        log_path: log.clone(),
        resume: false,
        approvals: Approvals::External,
        transcript: None,
        redaction_key: Some([1; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    Rig {
        session: Arc::new(session),
        log,
        ws,
        _dir: dir,
    }
}

impl Rig {
    fn turn(&self) -> tokio::task::JoinHandle<Result<Value, pdh_daemon::DaemonError>> {
        let s = Arc::clone(&self.session);
        tokio::spawn(async move { s.run_turn("go").await })
    }

    /// Waits until `n` approvals are pending; returns them oldest first.
    async fn pending(&self, n: usize) -> Vec<Event> {
        let waited = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let p = self.session.pending_approvals();
                if p.len() >= n {
                    return p;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        waited.unwrap_or_else(|_| panic!("no approval came: {}", self.dump()))
    }

    /// The log so far, one `seq topic payload` line per event (for failures).
    fn dump(&self) -> String {
        self.events()
            .iter()
            .map(|e| {
                let mut p = e.payload.to_string();
                p.truncate(400);
                format!("{} {} {p}", e.seq, e.topic)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn events(&self) -> Vec<Event> {
        self.session.kernel().flush_log().unwrap();
        events_hydrated(&self.log)
    }

    async fn finish(self) -> Vec<Event> {
        let Rig { session, log, .. } = self;
        let session = Arc::try_unwrap(session).ok().expect("session still shared");
        session.shutdown().await.unwrap();
        events_hydrated(&log)
    }
}

async fn done(turn: tokio::task::JoinHandle<Result<Value, pdh_daemon::DaemonError>>) -> Value {
    tokio::time::timeout(Duration::from_secs(60), turn)
        .await
        .expect("the turn hung")
        .unwrap()
        .unwrap()
}

fn find<'a>(events: &'a [Event], topic: &str, call_id: &str) -> Option<&'a Event> {
    events
        .iter()
        .find(|e| e.topic == topic && e.payload["call_id"] == call_id)
}

/// `code.run`'s result: (status, the script's outcome JSON).
fn outcome(events: &[Event]) -> (String, Value) {
    let f = find(events, "tool.call.finished", "run1").expect("code.run finished");
    let status = f.payload["status"].as_str().unwrap().to_owned();
    let out = if status == "ok" {
        f.payload["output"].clone()
    } else {
        serde_json::from_str(f.payload["message"].as_str().unwrap())
            .unwrap_or_else(|_| f.payload["message"].clone())
    };
    (status, out)
}

/// Whether `e`'s cause chain reaches seq `ancestor`.
fn caused_by(events: &[Event], e: &Event, ancestor: u64) -> bool {
    let mut cause = e.cause;
    while let Some(c) = cause {
        if c == ancestor {
            return true;
        }
        cause = events.iter().find(|x| x.seq == c).and_then(|x| x.cause);
    }
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ask_pauses_the_script_and_an_approval_resumes_it() {
    let script = r#"
      const f = await tools.fs.read({ path: "calc.sh" });
      const sh = await tools.shell.exec({ cmd: "echo hi" });
      return { read: f.content.includes("add()"), shell: JSON.stringify(sh).includes("hi") };
    "#;
    let rig = rig(script, None).await;
    let turn = rig.turn();
    let ask = rig.pending(1).await.remove(0);
    assert_eq!(ask.payload["name"], "shell.exec", "{}", ask.payload);
    assert_eq!(ask.payload["parent"], "run1");
    assert!(
        ask.payload["script"].as_str().unwrap().contains("echo hi"),
        "{}",
        ask.payload
    );
    let events = rig.events();
    assert!(
        find(&events, "tool.call.finished", "run1").is_none(),
        "code.run waits for the approval"
    );
    rig.session
        .respond(ask.payload["call_id"].as_str().unwrap(), true)
        .unwrap();
    let out = done(turn).await;
    assert_eq!(out["text"], "done");
    let events = rig.finish().await;
    let (status, outcome) = outcome(&events);
    assert_eq!(status, "ok", "{outcome}");
    assert_eq!(
        outcome["value"],
        json!({ "read": true, "shell": true }),
        "{outcome}"
    );

    // Every nested call hangs under code.run's `tool.call.started`.
    let started = find(&events, "tool.call.started", "run1").unwrap().seq;
    let nested: Vec<&Event> = events
        .iter()
        .filter(|e| e.topic == "tool.call.requested" && e.payload["parent"] == "run1")
        .collect();
    assert_eq!(nested.len(), 2);
    for r in nested {
        assert_eq!(r.cause, Some(started), "{:?}", r.payload);
        let id = r.payload["call_id"].as_str().unwrap();
        let s = find(&events, "tool.call.started", id).expect("nested call started");
        assert!(caused_by(&events, s, started), "{:?}", s.payload);
        assert_eq!(
            find(&events, "tool.call.finished", id).unwrap().payload["status"],
            "ok"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deny_is_caught_and_deny_and_stop_ends_the_script() {
    let script = r#"
      let denied = null;
      try { await tools.shell.exec({ cmd: "echo hi" }); } catch (e) { denied = e.status; }
      const f = await tools.fs.read({ path: "README.md" });
      return { denied, after: f.content.length > 0 };
    "#;
    for stop in [false, true] {
        let rig = rig(script, None).await;
        let turn = rig.turn();
        let ask = rig.pending(1).await.remove(0);
        let id = ask.payload["call_id"].as_str().unwrap();
        if stop {
            rig.session.respond_and_stop(id).unwrap();
        } else {
            rig.session.respond(id, false).unwrap();
        }
        done(turn).await;
        let events = rig.finish().await;
        let (status, out) = outcome(&events);
        if stop {
            assert_eq!(status, "error", "{out}");
            assert_eq!(out["error"]["kind"], "stopped", "{out}");
            assert!(out.get("value").is_none(), "{out}");
        } else {
            assert_eq!(status, "ok", "{out}");
            assert_eq!(
                out["value"],
                json!({ "denied": "denied", "after": true }),
                "{out}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_the_turn_closes_every_nested_call() {
    let script = r#"
      const [a, b] = await Promise.all([
        tools.shell.exec({ cmd: "sleep 10" }),
        tools.shell.exec({ cmd: "echo waiting" }),
      ]);
      return [a, b];
    "#;
    let rig = rig(script, None).await;
    let turn = rig.turn();
    let asks = rig.pending(2).await;
    let sleep = asks
        .iter()
        .find(|e| e.payload["input"]["cmd"] == "sleep 10")
        .unwrap();
    let sleep_id = sleep.payload["call_id"].as_str().unwrap().to_owned();
    rig.session.respond(&sleep_id, true).unwrap();
    // Wait until the approved call is running.
    tokio::time::timeout(Duration::from_secs(30), async {
        while find(&rig.events(), "tool.call.started", &sleep_id).is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("sleep 10 never started");

    // What Sessions::cancel does.
    let started = std::time::Instant::now();
    turn.abort();
    let _ = turn.await;
    rig.session
        .kernel()
        .emit("session.turn.cancelled", json!({ "turn": 1 }))
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));

    let mut ids: Vec<String> = Vec::new();
    let all_cancelled = |events: &[Event], ids: &mut Vec<String>| {
        *ids = events
            .iter()
            .filter(|e| e.topic == "tool.call.requested" && e.payload["parent"] == "run1")
            .map(|e| e.payload["call_id"].as_str().unwrap().to_owned())
            .chain(["run1".to_owned()])
            .collect();
        ids.iter().all(|id| {
            find(events, "tool.call.finished", id)
                .is_some_and(|f| f.payload["status"] == "cancelled")
        })
    };
    let ok = tokio::time::timeout(Duration::from_secs(5), async {
        while !all_cancelled(&rig.events(), &mut ids) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .is_ok();
    let events = rig.finish().await;
    let finished: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "tool.call.finished")
        .map(|e| &e.payload)
        .collect();
    assert!(ok, "not every call was cancelled: {finished:?}");
    assert_eq!(ids.len(), 3, "{ids:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_mode_limits_what_a_script_calls_and_sees() {
    let script = r#"
      const f = await tools.fs.read({ path: "calc.sh" });
      let write = null;
      try { await tools.fs.write({ path: "new.txt", content: "x" }); } catch (e) { write = e; }
      return { read: f.content.length > 0, write };
    "#;
    let rig = rig(script, Some("plan")).await;
    let turn = rig.turn();
    let out = match tokio::time::timeout(Duration::from_secs(60), turn).await {
        Ok(out) => out.unwrap().unwrap(),
        Err(_) => panic!("the turn hung: {}", rig.dump()),
    };
    assert_eq!(out["text"], "done");
    assert!(
        !rig.ws.path().join("new.txt").exists(),
        "plan mode wrote a file"
    );
    let events = rig.finish().await;
    let (status, out) = outcome(&events);
    assert_eq!(status, "ok", "{out}");
    assert_eq!(out["value"]["read"], true, "{out}");
    assert_eq!(out["value"]["write"]["status"], "denied", "{out}");

    let request = events
        .iter()
        .find(|e| e.topic == "model.request")
        .expect("a model.request");
    let run = request.payload["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "code.run")
        .expect("code.run offered in plan mode");
    let description = run["description"].as_str().unwrap();
    assert!(description.contains("fs.read"), "{description}");
    for hidden in ["fs.write", "shell.exec"] {
        assert!(
            !description.contains(hidden),
            "{hidden} listed: {description}"
        );
    }
}
