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
    let responses = json!([
        { "text": "scripting", "tool_calls": [
            { "call_id": "run1", "name": "code.run", "input": { "script": script } }
        ] },
        { "text": "done" },
    ]);
    rig_with(responses, mode).await
}

/// A session whose mock model gives `responses` in order.
async fn rig_with(responses: Value, mode: Option<&str>) -> Rig {
    let ws = workspace("sample-repo");
    std::fs::write(
        ws.path().join(".pdh/mock-fix.json"),
        json!({ "responses": responses }).to_string(),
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
        .await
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
            rig.session.respond_and_stop(id).await.unwrap();
        } else {
            rig.session.respond(id, false).await.unwrap();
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
    rig.session.respond(&sleep_id, true).await.unwrap();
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

// Phase 6: replaying a code-mode session.

#[tokio::test(flavor = "multi_thread")]
async fn replayed_code_mode_session_shows_no_divergence() {
    let original_calc =
        std::fs::read_to_string(workspace("sample-repo").path().join("calc.sh")).unwrap();
    let fixed = original_calc.replace("$(( $1 - $2 ))", "$(( $1 + $2 ))");
    assert_ne!(fixed, original_calc);
    // The script reads calc.sh (nested), the model then fixes it and reads
    // it again directly: same tool and input as the nested read.
    let script = r#"const f = await tools.fs.read({ path: "calc.sh" }); return f.content.length;"#;
    let responses = json!([
        { "text": "scripting", "tool_calls": [
            { "call_id": "run1", "name": "code.run", "input": { "script": script } }
        ] },
        { "text": "fixing", "tool_calls": [
            { "call_id": "c2", "name": "fs.write", "input": { "path": "calc.sh", "content": fixed } }
        ] },
        { "text": "reading", "tool_calls": [
            { "call_id": "c3", "name": "fs.read", "input": { "path": "calc.sh" } }
        ] },
        { "text": "done" },
    ]);
    let rig = rig_with(responses, None).await;
    let out = match tokio::time::timeout(Duration::from_secs(60), rig.turn()).await {
        Ok(out) => out.unwrap().unwrap(),
        Err(_) => panic!("the turn hung: {}", rig.dump()),
    };
    assert_eq!(out["text"], "done");
    let Rig {
        session,
        log,
        ws,
        _dir: dir,
    } = rig;
    Arc::try_unwrap(session)
        .ok()
        .expect("session still shared")
        .shutdown()
        .await
        .unwrap();
    let original = events_hydrated(&log);
    let (status, original_out) = outcome(&original);
    assert_eq!(status, "ok", "{original_out}");
    assert!(
        original
            .iter()
            .any(|e| e.topic == "tool.call.requested" && e.payload["parent"] == "run1"),
        "the original script made a nested call"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("calc.sh")).unwrap(),
        fixed
    );

    let out = TempDir::new().unwrap();
    let report = pdh_daemon::replay::replay(pdh_daemon::replay::ReplayOptions {
        original: log.clone(),
        profile: None,
        swaps: Vec::new(),
        live_tools: false,
        workspace: None,
        session_dir: out.path().join("replay"),
        approvals: Approvals::Always(true),
        redaction_key: Some([1; 32]),
    })
    .await
    .unwrap();
    assert!(report.identical, "{}", report.diff);
    assert!(
        !report.diff.contains("had no recorded result"),
        "{}",
        report.diff
    );
    pdh_log::verify(&report.log).unwrap();

    let replayed = events_hydrated(&report.log);
    assert!(replayed.iter().any(|e| e.topic == "session.replay"));
    let run = find(&replayed, "tool.call.finished", "run1").expect("code.run finished");
    assert_eq!(run.payload["replayed"], true, "{}", run.payload);
    assert_eq!(run.payload["status"], "ok", "{}", run.payload);
    assert_eq!(run.payload["output"], original_out);
    assert!(
        !replayed
            .iter()
            .any(|e| e.topic == "tool.call.requested" && e.payload.get("parent").is_some()),
        "a replayed code.run doesn't run its script"
    );
    // The direct read gets its own recording (the fixed file), not the
    // script's nested read of the file before the fix.
    let read = find(&replayed, "tool.call.finished", "c3").expect("c3 finished");
    assert_eq!(read.payload["replayed"], true, "{}", read.payload);
    assert!(read.payload.get("diverged").is_none(), "{}", read.payload);
    let content = read.payload["output"]["content"]
        .as_str()
        .unwrap_or_default();
    assert!(content.contains("$(( $1 + $2 ))"), "{}", read.payload);
    assert!(!content.contains("$(( $1 - $2 ))"), "{}", read.payload);
    // The replay touched nothing in the workspace.
    assert_eq!(
        std::fs::read_to_string(ws.path().join("calc.sh")).unwrap(),
        fixed
    );
    drop(dir);
}

/// ADR 0031 decision 6: with the code-mode registry config, `fs.read` is
/// offered only inside `code.run` (a script still reads, and a direct call
/// still works), and three single reads in a row get one nudge.
#[tokio::test(flavor = "multi_thread")]
async fn reads_are_script_only_and_single_reads_get_one_nudge() {
    let ws = workspace("sample-repo");
    let read = |id: &str| json!({ "text": "reading", "tool_calls": [{ "call_id": id, "name": "fs.read", "input": { "path": "calc.sh" } }] });
    let responses = json!([
        { "text": "scripting", "tool_calls": [{ "call_id": "run1", "name": "code.run",
          "input": { "script": "const f = await tools.fs.read({ path: \"calc.sh\" }); return f.total_lines;" } }] },
        read("r1"), read("r2"), read("r3"), read("r4"),
        { "text": "done" },
    ]);
    std::fs::write(
        ws.path().join(".pdh/mock-fix.json"),
        json!({ "responses": responses }).to_string(),
    )
    .unwrap();
    let dir = TempDir::new().unwrap();
    let path = profile(dir.path(), None);
    let text = std::fs::read_to_string(&path).unwrap().replace(
        "slot = \"registry\"\nnative = \"tool-registry\"\n",
        "slot = \"registry\"\nnative = \"tool-registry\"\nconfig = { callable = [\"*\"], script_only = [\"fs.read\", \"fs.list\"] }\n",
    );
    assert!(text.contains("script_only"));
    std::fs::write(&path, text).unwrap();
    let log = dir.path().join("s.jsonl");
    let session = Session::start(SessionOptions {
        profile: path,
        workspace: ws.path().to_owned(),
        log_path: log.clone(),
        resume: false,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([1; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    let out = session.run_turn("go").await.unwrap();
    session.shutdown().await.unwrap();
    assert_eq!(out["text"], "done", "{out}");

    let events = events_hydrated(&log);
    let request = events.iter().find(|e| e.topic == "model.request").unwrap();
    let names: Vec<&str> = request.payload["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"code.run"), "{names:?}");
    assert!(
        !names.contains(&"fs.read") && !names.contains(&"fs.list"),
        "{names:?}"
    );
    assert!(names.contains(&"fs.write"), "{names:?}");
    // The script read through the registry; the direct reads worked too.
    let finished = |id: &str| {
        events
            .iter()
            .find(|e| e.topic == "tool.call.finished" && e.payload["call_id"] == id)
            .map(|e| e.payload["status"].clone())
    };
    assert_eq!(finished("run1"), Some(json!("ok")));
    assert!(events.iter().any(|e| e.topic == "tool.call.requested"
        && e.payload["name"] == "fs.read"
        && e.payload["parent"].is_string()));
    for id in ["r1", "r2", "r3", "r4"] {
        assert_eq!(finished(id), Some(json!("ok")), "{id}");
    }
    let nudges: Vec<&Event> = events
        .iter()
        .filter(|e| e.topic == "session.note" && e.payload["source"] == "code-mode")
        .collect();
    assert_eq!(nudges.len(), 1, "once per turn");
    // After the third single read's result, before the fourth read.
    let at = |topic: &str, id: &str| {
        events
            .iter()
            .position(|e| e.topic == topic && e.payload["call_id"] == id)
            .unwrap()
    };
    let nudge = events
        .iter()
        .position(|e| e.topic == "session.note")
        .unwrap();
    assert!(at("session.tool_result", "r3") < nudge && nudge < at("tool.call.requested", "r4"));
}
