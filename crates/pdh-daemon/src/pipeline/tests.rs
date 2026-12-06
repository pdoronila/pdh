//! The fold, and the engine driving runs against fake `sessions@1`,
//! `tasks@1` and `tool-registry@1` in a real kernel: no daemon, no model.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use pdh_kernel::{
    BoxError, BoxFuture, Context, Kernel, KernelBuilder, Manifest, Plugin, ServiceError, ServiceObj,
};
use serde_json::{Value, json};

use super::def::Def;
use super::{PipelinePlugin, Runs, svc};

// ---- the fold --------------------------------------------------------------

fn def(v: Value) -> Def {
    Def::from_value(&v).unwrap()
}

fn two_agents() -> Def {
    def(json!({ "stage": [
        { "id": "write", "kind": "agent", "prompt": "write {{input}}" },
        { "id": "judge", "kind": "agent", "prompt": "judge", "output": "json",
          "on_fail": { "goto": "write", "max": 2, "say": "again" } },
    ] }))
}

#[test]
fn the_fold_follows_a_run_through_loops_retry_and_its_end() {
    let mut runs = Runs::default();
    let mut apply = |topic: &str, p: Value| runs.apply(topic, &p, "t");
    let d = serde_json::to_value(two_agents()).unwrap();
    // Events for a run nobody started, or a start with a bad definition,
    // change nothing.
    apply(
        "pipeline.stage.started",
        json!({ "run": "ghost", "stage": "write" }),
    );
    apply(
        "pipeline.run.started",
        json!({ "run": "bad", "def": { "stage": 3 } }),
    );
    apply(
        "pipeline.run.started",
        json!({ "run": "r1", "name": "two", "def": d, "input": "x", "repo": "/r", "base": "main", "depth": 0 }),
    );
    apply(
        "pipeline.stage.started",
        json!({ "run": "r1", "stage": "write", "session": "s1" }),
    );
    apply(
        "pipeline.stage.finished",
        json!({ "run": "r1", "stage": "write", "status": "ok", "result": { "text": "w" } }),
    );
    apply(
        "pipeline.stage.started",
        json!({ "run": "r1", "stage": "judge", "session": "s2" }),
    );
    apply(
        "pipeline.stage.finished",
        json!({ "run": "r1", "stage": "judge", "status": "failed", "reason": "no json" }),
    );
    apply(
        "pipeline.stage.retry",
        json!({ "run": "r1", "stage": "judge", "attempt": 1 }),
    );
    apply(
        "pipeline.stage.reset",
        json!({ "run": "r1", "stages": ["judge"] }),
    );
    drop(apply);
    assert!(!runs.0.contains_key("ghost") && !runs.0.contains_key("bad"));
    let r = &runs.0["r1"];
    assert_eq!(
        (r.status.as_str(), r.depth, r.base.as_str()),
        ("running", 0, "main")
    );
    assert_eq!(r.attempts[&("judge".to_owned(), None)], 1);
    assert!(r.stage("judge", None).is_none(), "a reset stage is gone");
    let w = r.stage("write", None).unwrap();
    assert_eq!(
        (w.status.as_str(), w.session.as_deref()),
        ("ok", Some("s1"))
    );
    assert_eq!(r.context(None)["stages"]["write"]["text"], "w");

    // It fails; a retry resumes one stage, resets another, clears attempts.
    let mut apply = |topic: &str, p: Value| runs.apply(topic, &p, "t");
    apply(
        "pipeline.stage.started",
        json!({ "run": "r1", "stage": "judge", "session": "s3" }),
    );
    apply(
        "pipeline.stage.finished",
        json!({ "run": "r1", "stage": "judge", "status": "failed", "reason": "no json" }),
    );
    apply(
        "pipeline.stage.finished",
        json!({ "run": "r1", "stage": "write", "status": "failed", "reason": "broke" }),
    );
    apply(
        "pipeline.stage.retry",
        json!({ "run": "r1", "stage": "judge" }),
    );
    apply(
        "pipeline.run.finished",
        json!({ "run": "r1", "status": "failed", "reason": "judge: no json" }),
    );
    drop(apply);
    let r = &runs.0["r1"];
    assert_eq!(
        (r.status.as_str(), r.reason.as_deref()),
        ("failed", Some("judge: no json"))
    );
    runs.apply(
        "pipeline.run.retried",
        &json!({ "run": "r1", "resume": [{ "stage": "judge", "item": null }],
                 "reset": [{ "stage": "write", "item": null }] }),
        "t",
    );
    let r = &runs.0["r1"];
    assert_eq!((r.status.as_str(), r.reason.as_deref()), ("running", None));
    assert!(r.attempts.is_empty());
    assert!(r.stage("write", None).is_none());
    let j = r.stage("judge", None).unwrap();
    assert_eq!(
        (j.status.as_str(), j.session.as_deref()),
        ("retry", Some("s3"))
    );

    runs.apply(
        "pipeline.run.cancelled",
        &json!({ "run": "r1", "reason": "cancelled" }),
        "t",
    );
    assert_eq!(runs.0["r1"].status, "cancelled");

    // Fan-out items are stages of their own.
    runs.apply(
        "pipeline.stage.started",
        &json!({ "run": "r1", "stage": "write", "item": 1, "session": "a" }),
        "t",
    );
    runs.apply(
        "pipeline.stage.started",
        &json!({ "run": "r1", "stage": "write", "item": 0, "session": "b" }),
        "t",
    );
    let r = &runs.0["r1"];
    assert_eq!(
        r.stage("write", Some(1)).unwrap().session.as_deref(),
        Some("a")
    );
    assert_eq!(
        r.stage("write", Some(0)).unwrap().session.as_deref(),
        Some("b")
    );
}

// ---- fakes -----------------------------------------------------------------

/// What a fake session's turn ends with.
#[derive(Clone)]
enum Turn {
    Answer(String),
    Fail(String),
    /// Paused at max_steps, its "Continue?" open; then answered yes (the
    /// continuation's answer) or no (`None`: incomplete).
    Paused(Option<String>),
    /// Paused, then (by the second wait on it) answered yes, its
    /// continuation running on and on.
    Continues,
    /// Paused for `pause` from its first wait, then answered yes; the
    /// continuation answers `text` after `work` more.
    PausedFor {
        pause: Duration,
        work: Duration,
        text: String,
    },
}

#[derive(Default)]
struct FakeSession {
    stage: String,
    turns: Vec<Turn>,
    /// The task, then every message sent to it.
    said: Vec<String>,
    /// The waits on it so far.
    waits: usize,
    /// When it was first waited on.
    since: Option<std::time::Instant>,
}

/// What a script is told about a turn: the stage, its turn count over all
/// of that stage's sessions (1-based), and the turn's number in its session.
type Script = dyn Fn(&str, usize, usize) -> Turn + Send + Sync;

/// `sessions@1` answering from a script.
struct Sessions {
    script: Box<Script>,
    all: Mutex<Vec<(String, FakeSession)>>,
}

impl Sessions {
    fn new(script: impl Fn(&str, usize, usize) -> Turn + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            script: Box::new(script),
            all: Mutex::new(Vec::new()),
        })
    }

    /// A session that already exists (as after a restart).
    fn add(&self, id: &str, stage: &str, turns: Vec<Turn>) {
        self.all.lock().unwrap().push((
            id.to_owned(),
            FakeSession {
                stage: stage.to_owned(),
                turns,
                said: Vec::new(),
                waits: 0,
                since: None,
            },
        ));
    }

    /// A turn you took in that session yourself.
    fn push(&self, id: &str, turn: Turn) {
        let mut all = self.all.lock().unwrap();
        all.iter_mut()
            .find(|(i, _)| i == id)
            .unwrap()
            .1
            .turns
            .push(turn);
    }

    /// `(session, stage, what it was told)`, in start order.
    fn log(&self) -> Vec<(String, String, Vec<String>)> {
        self.all
            .lock()
            .unwrap()
            .iter()
            .map(|(id, s)| (id.clone(), s.stage.clone(), s.said.clone()))
            .collect()
    }

    fn turn_json(t: Option<&Turn>) -> Value {
        match t {
            Some(Turn::Answer(text)) => json!({ "status": "finished", "text": text }),
            Some(Turn::Fail(e)) => json!({ "status": "failed", "error": e }),
            Some(Turn::Paused(_) | Turn::Continues | Turn::PausedFor { .. }) => {
                json!({ "status": "paused", "pause": 7, "steps": 12,
                "reason": "Paused at 12 steps while you were away. Continue this task for up to 12 more steps?" })
            }
            None => json!({ "status": "idle" }),
        }
    }

    fn handle(&self, method: &str, a: &Value) -> Value {
        let mut all = self.all.lock().unwrap();
        let id = a["id"].as_str().unwrap_or_default().to_owned();
        if method == "start" {
            assert_eq!(a["child"], true, "stage sessions are children");
            assert_eq!(a["notify"], false);
            let stage = a["title"]
                .as_str()
                .unwrap()
                .rsplit(": ")
                .next()
                .unwrap()
                .to_owned();
            let id = format!("s{}", all.len() + 1);
            let first = (self.script)(&stage, stage_turns(&all, &stage) + 1, 1);
            all.push((
                id.clone(),
                FakeSession {
                    stage,
                    turns: vec![first],
                    said: vec![a["task"].as_str().unwrap_or_default().to_owned()],
                    waits: 0,
                    since: None,
                },
            ));
            return json!({ "id": id });
        }
        let stage = all
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, s)| s.stage.clone())
            .expect("a known session");
        let nth = stage_turns(&all, &stage) + 1;
        let s = &mut all
            .iter_mut()
            .find(|(i, _)| *i == id)
            .expect("a known session")
            .1;
        s.waits += 1;
        if method == "wait" && matches!(s.turns.last(), Some(Turn::Continues)) && s.waits > 1 {
            // The continuation is under way: no end within any wait (a
            // short nap, as a real wait would take its time).
            std::thread::sleep(Duration::from_millis(20));
            return json!({ "status": "timeout" });
        }
        if method == "wait"
            && let Some(Turn::PausedFor { pause, work, text }) = s.turns.last().cloned()
        {
            let t = s
                .since
                .get_or_insert_with(std::time::Instant::now)
                .elapsed();
            if t >= pause + work {
                return json!({ "status": "finished", "text": text });
            }
            if t < pause && !a["paused"].is_u64() {
                return Self::turn_json(s.turns.last());
            }
            // Its question still open (a wait past the pause), or its
            // continuation under way.
            std::thread::sleep(Duration::from_millis(20));
            return json!({ "status": "timeout" });
        }
        match method {
            "send" => {
                s.said
                    .push(a["text"].as_str().unwrap_or_default().to_owned());
                let n = s.turns.len() + 1;
                s.turns.push((self.script)(&stage, nth, n));
                json!({ "turn": n })
            }
            "wait" if a["paused"].is_u64() => match s.turns.last() {
                Some(Turn::Paused(Some(t))) => json!({ "status": "finished", "text": t }),
                Some(Turn::Paused(None)) => {
                    json!({ "status": "incomplete", "error": "Stopped after 12 steps" })
                }
                t => Self::turn_json(t),
            },
            "wait" => match a["turn"].as_u64() {
                Some(n) => Self::turn_json(s.turns.get(n as usize - 1)),
                None => Self::turn_json(s.turns.last()),
            },
            "read" => {
                let (ended, answered) = match s.turns.last() {
                    Some(Turn::Answer(t)) => ("finished", json!(t)),
                    Some(Turn::Paused(Some(t))) => ("finished", json!(t)),
                    Some(
                        Turn::Fail(_)
                        | Turn::Paused(None)
                        | Turn::Continues
                        | Turn::PausedFor { .. },
                    ) => ("failed", Value::Null),
                    None => ("none", Value::Null),
                };
                json!([{ "ended": ended, "answered": answered }])
            }
            other => panic!("sessions@1.{other}"),
        }
    }
}

fn stage_turns(all: &[(String, FakeSession)], stage: &str) -> usize {
    all.iter()
        .filter(|(_, s)| s.stage == stage)
        .map(|(_, s)| s.turns.len())
        .sum()
}

/// `tool-registry@1.ask`: approves or not, and remembers what it was asked.
struct Registry {
    approve: bool,
    asked: Mutex<Vec<Value>>,
}

type Handler = dyn Fn(&str, &Value) -> Value + Send + Sync;

/// One fake service object, by closure.
struct Fake(Box<Handler>);

impl ServiceObj for Fake {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        let out = (self.0)(method, &args);
        Box::pin(async move { Ok(out) })
    }
}

/// A plugin that provides the fakes, and keeps its context so a test can
/// reach the pipeline's tools.
struct Rig {
    manifest: Manifest,
    sessions: Arc<Sessions>,
    registry: Arc<Registry>,
    /// `tasks@1`'s answers.
    tasks: Arc<Handler>,
    ctx: OnceLock<Context>,
}

impl Plugin for Rig {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let s = Arc::clone(&self.sessions);
        ctx.provide(
            svc("sessions@1"),
            Arc::new(Fake(Box::new(move |m, a| s.handle(m, a)))),
        )?;
        let r = Arc::clone(&self.registry);
        ctx.provide(
            svc("tool-registry@1"),
            Arc::new(Fake(Box::new(move |m, a| {
                assert_eq!(m, "ask");
                assert_eq!(a["guarded"], true, "a gate is a guarded approval");
                r.asked.lock().unwrap().push(a.clone());
                json!({ "approved": r.approve })
            }))),
        )?;
        let t = Arc::clone(&self.tasks);
        ctx.provide(
            svc("tasks@1"),
            Arc::new(Fake(Box::new(move |m, a| t(m, a)))),
        )?;
        let _ = self.ctx.set(ctx.clone());
        Ok(())
    }
}

struct World {
    _dir: tempfile::TempDir,
    repo: PathBuf,
    home: PathBuf,
    log: PathBuf,
    kernel: Kernel,
    rig: Arc<Rig>,
}

fn git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let ok = std::process::Command::new("sh")
        .args(["-c", "git init -q -b main && git -c user.name=t -c user.email=t@t commit -q --allow-empty -m init"])
        .current_dir(dir)
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "git init");
}

impl World {
    /// A kernel with the fakes and the pipeline plugin, on a fresh log or
    /// (`resume`) the one at `dir`.
    async fn new(
        dir: tempfile::TempDir,
        resume: bool,
        sessions: Arc<Sessions>,
        approve: bool,
    ) -> Self {
        Self::with_tasks(dir, resume, sessions, approve, Arc::new(|_, _| Value::Null)).await
    }

    /// [`World::new`] with `tasks@1` answering by `tasks`.
    async fn with_tasks(
        dir: tempfile::TempDir,
        resume: bool,
        sessions: Arc<Sessions>,
        approve: bool,
        tasks: Arc<Handler>,
    ) -> Self {
        let repo = dir.path().join("repo");
        let home = dir.path().join("home");
        let log = dir.path().join("session.jsonl");
        if !resume {
            git_repo(&repo);
        }
        let mut builder = KernelBuilder::new(&log).resume(resume);
        for c in pdh_native::collections() {
            builder = builder.collection(c);
        }
        let kernel = builder.start().unwrap();
        let rig = Arc::new(Rig {
            manifest: Manifest::new("test.rig", "0")
                .provides(svc("sessions@1"))
                .provides(svc("tool-registry@1"))
                .provides(svc("tasks@1"))
                .optionally(svc("tool@1")),
            sessions,
            registry: Arc::new(Registry {
                approve,
                asked: Mutex::new(Vec::new()),
            }),
            tasks,
            ctx: OnceLock::new(),
        });
        kernel
            .mount(Arc::clone(&rig) as Arc<dyn Plugin>)
            .await
            .unwrap();
        let plugin = PipelinePlugin::new(
            "host".into(),
            repo.clone(),
            home.clone(),
            log.clone(),
            &json!({}),
        );
        kernel.mount(Arc::new(plugin)).await.unwrap();
        kernel.settle().await.unwrap();
        Self {
            _dir: dir,
            repo,
            home,
            log,
            kernel,
            rig,
        }
    }

    async fn tool(&self, name: &str, input: Value) -> Value {
        let ctx = self.rig.ctx.get().unwrap();
        for t in ctx.inject_all(&svc("tool@1")).unwrap() {
            let specs = t.call("specs", Value::Null).await.unwrap();
            if specs.as_array().unwrap().iter().any(|s| s["name"] == name) {
                let out = t
                    .call("invoke", json!({ "name": name, "input": input }))
                    .await
                    .unwrap();
                return out["result"].clone();
            }
        }
        panic!("no tool {name}");
    }

    async fn run(&self, d: Value, input: &str) -> String {
        let out = self
            .tool(
                "pipeline.run",
                json!({ "definition": d, "input": input, "repo": self.repo }),
            )
            .await;
        assert_eq!(out["status"], "ok", "{out}");
        out["output"]["run"].as_str().unwrap().to_owned()
    }

    /// The run's status once it stops running.
    async fn ended(&self, run: &str) -> Value {
        for _ in 0..600 {
            let s = self.tool("pipeline.status", json!({ "run": run })).await["output"].clone();
            if s["status"] != "running" {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{run} still running");
    }

    fn topics(&self) -> Vec<String> {
        self.kernel.flush_log().unwrap();
        crate::server::sessions::read_events(&self.log, 0)
            .unwrap()
            .into_iter()
            .map(|e| e.topic)
            .filter(|t| t.starts_with("pipeline.") && t != "pipeline.view")
            .collect()
    }
}

/// A script by `(stage, its nth turn over all its sessions) → answer`; a
/// turn it has no line for fails.
fn answers(
    map: &'static [(&'static str, usize, &'static str)],
) -> impl Fn(&str, usize, usize) -> Turn + Send + Sync {
    move |stage, n, _| {
        map.iter()
            .find(|(s, i, _)| *s == stage && *i == n)
            .map_or_else(
                || Turn::Fail(format!("no script for {stage} #{n}")),
                |(_, _, t)| Turn::Answer((*t).to_owned()),
            )
    }
}

// ---- the driver ------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn stages_run_in_order_with_templates_conditions_and_a_gate() {
    let sessions = Sessions::new(answers(&[
        (
            "plan",
            1,
            "the plan\n```json\n{\"size\": \"small\", \"step\": \"rename\"}\n```",
        ),
        ("do", 1, "renamed"),
    ]));
    let w = World::new(
        tempfile::tempdir().unwrap(),
        false,
        Arc::clone(&sessions),
        true,
    )
    .await;
    let run = w
        .run(
            json!({ "stage": [
                { "id": "plan", "kind": "agent", "prompt": "plan {{input}}", "output": "json" },
                { "id": "big", "kind": "agent", "prompt": "never", "when": "stages.plan.json.size == 'large'" },
                { "id": "ok", "kind": "gate" },
                { "id": "do", "kind": "agent", "prompt": "do {{stages.plan.json.step}}" },
            ] }),
            "the issue",
        )
        .await;
    let s = w.ended(&run).await;
    assert_eq!(s["status"], "ok", "{s}");

    let log = sessions.log();
    let told: Vec<(&str, &str)> = log
        .iter()
        .map(|(_, st, said)| (st.as_str(), said[0].as_str()))
        .collect();
    assert_eq!(
        told,
        [("plan", "plan the issue"), ("do", "do rename")],
        "`big` was skipped"
    );
    let asked = w.rig.registry.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["call_id"], format!("pipeline:{run}:ok:0"));
    assert!(
        asked[0]["reason"].as_str().unwrap().contains("Done: plan"),
        "{}",
        asked[0]["reason"]
    );

    assert_eq!(
        w.topics(),
        [
            "pipeline.run.started",
            "pipeline.stage.started",  // plan
            "pipeline.stage.finished", // plan
            "pipeline.stage.finished", // big: skipped
            "pipeline.gate.waiting",
            "pipeline.gate.resolved",
            "pipeline.stage.finished", // ok
            "pipeline.stage.started",  // do
            "pipeline.stage.finished",
            "pipeline.run.finished",
        ]
    );
    // Other sessions' views see the run. The summary is rewritten just after
    // `pipeline.run.finished` is logged, so give it a moment.
    let path = w.home.join("pipeline-runs").join(format!("{run}.json"));
    let mut shared = Value::Null;
    for _ in 0..100 {
        shared = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        if shared["status"] != "running" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        (shared["status"].as_str(), shared["session"].as_str()),
        (Some("ok"), Some("host"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_gate_fails_the_run() {
    let sessions = Sessions::new(answers(&[]));
    let w = World::new(tempfile::tempdir().unwrap(), false, sessions, false).await;
    let run = w
        .run(json!({ "stage": [{ "id": "ok", "kind": "gate" }] }), "x")
        .await;
    let s = w.ended(&run).await;
    assert_eq!(s["status"], "failed");
    assert!(
        s["reason"].as_str().unwrap().contains("not approved"),
        "{s}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_stage_loops_back_to_an_earlier_session_then_gives_up() {
    // `judge` wants JSON. Its first answer has none, so `write` is told why
    // (in its own session), and `judge` runs again in a new session.
    let sessions = Sessions::new(answers(&[
        ("write", 1, "draft"),
        ("judge", 1, "looks fine"),
        ("write", 2, "draft two"),
        ("judge", 2, "```json\n{\"ok\": true}\n```"),
        // The second run: no JSON either time, and one loop allowed.
        ("write", 3, "d3"),
        ("judge", 3, "no json"),
        ("write", 4, "d4"),
        ("judge", 4, "still none"),
    ]));
    let w = World::new(
        tempfile::tempdir().unwrap(),
        false,
        Arc::clone(&sessions),
        true,
    )
    .await;
    let d = json!({ "stage": [
        { "id": "write", "kind": "agent", "prompt": "write {{input}}" },
        { "id": "judge", "kind": "agent", "prompt": "judge {{stages.write.text}}", "output": "json",
          "on_fail": { "goto": "write", "max": 1, "say": "fix: {{stages.judge.text}}" } },
    ] });
    let run = w.run(d.clone(), "it").await;
    let s = w.ended(&run).await;
    assert_eq!(s["status"], "ok", "{s}");
    let shape = |from: usize| -> Vec<(String, Vec<String>)> {
        sessions
            .log()
            .into_iter()
            .skip(from)
            .map(|(_, st, said)| (st, said))
            .collect()
    };
    let told = |st: &str, said: &[&str]| {
        (
            st.to_owned(),
            said.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>(),
        )
    };
    assert_eq!(
        shape(0),
        [
            told("write", &["write it", "fix: looks fine"]),
            told("judge", &["judge draft"]),
            told("judge", &["judge draft two"]),
        ]
    );
    let topics = w.topics();
    assert!(
        topics.contains(&"pipeline.stage.retry".to_owned())
            && topics.contains(&"pipeline.stage.reset".to_owned())
    );

    let run = w.run(d, "that").await;
    let s = w.ended(&run).await;
    assert_eq!(s["status"], "failed");
    assert!(
        s["reason"]
            .as_str()
            .unwrap()
            .starts_with("judge: the answer has no fenced JSON"),
        "{s}"
    );
    assert_eq!(
        shape(3),
        [
            told("write", &["write that", "fix: no json"]),
            told("judge", &["judge d3"]),
            told("judge", &["judge d4"]),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn retry_uses_the_answer_you_got_since_or_asks_the_session_to_carry_on() {
    // `write`'s turn breaks (a model error): the run fails.
    let sessions = Sessions::new(|stage, _, turn| match (stage, turn) {
        ("write", 1) => Turn::Fail("overloaded".into()),
        ("write", _) => Turn::Answer("carried on".into()),
        (_, _) => Turn::Answer("judged".into()),
    });
    let w = World::new(
        tempfile::tempdir().unwrap(),
        false,
        Arc::clone(&sessions),
        true,
    )
    .await;
    let d = json!({ "stage": [
        { "id": "write", "kind": "agent", "prompt": "write" },
        { "id": "judge", "kind": "agent", "prompt": "judge {{stages.write.text}}" },
    ] });
    let run = w.run(d.clone(), "x").await;
    let s = w.ended(&run).await;
    assert_eq!(s["status"], "failed");
    assert!(s["reason"].as_str().unwrap().contains("overloaded"), "{s}");

    // Retry with nothing new in the session: it is asked to carry on, in
    // the same session, and the run goes on with that answer.
    let out = w.tool("pipeline.retry", json!({ "run": run })).await;
    assert_eq!(out["status"], "ok", "{out}");
    assert_eq!(w.ended(&run).await["status"], "ok");
    let log = sessions.log();
    assert_eq!(log.len(), 2, "no new session for `write`");
    assert_eq!(log[0].1, "write");
    assert!(log[0].2[1].contains("Carry on"), "{:?}", log[0].2);
    assert_eq!(log[1].2[0], "judge carried on");

    // A finished run can't be retried.
    let out = w.tool("pipeline.retry", json!({ "run": run })).await;
    assert_eq!(out["status"], "error");

    // Second run: the turn breaks, then you carry on in that session
    // yourself; retry takes that answer and sends nothing.
    let run = w.run(d, "y").await;
    assert_eq!(w.ended(&run).await["status"], "failed");
    let write = sessions.log()[2].0.clone();
    sessions.push(&write, Turn::Answer("fixed by hand".into()));
    w.tool("pipeline.retry", json!({ "run": run })).await;
    assert_eq!(w.ended(&run).await["status"], "ok");
    let log = sessions.log();
    assert_eq!(log[2].2.len(), 1, "nothing sent to {write}: {:?}", log[2].2);
    assert_eq!(log[3].2[0], "judge fixed by hand");
    let retried = w
        .topics()
        .iter()
        .filter(|t| *t == "pipeline.run.retried")
        .count();
    assert_eq!(retried, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_restart_a_run_resumes_where_its_log_ends() {
    // The first daemon logged `write` done and `judge` under way in s9.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    git_repo(&repo);
    let log = dir.path().join("session.jsonl");
    let d = def(json!({ "stage": [
        { "id": "write", "kind": "agent", "prompt": "write" },
        { "id": "judge", "kind": "agent", "prompt": "judge" },
        { "id": "done", "kind": "agent", "prompt": "done {{stages.judge.text}}" },
    ] }));
    {
        let k = KernelBuilder::new(&log).start().unwrap();
        for (topic, p) in [
            (
                "pipeline.run.started",
                json!({ "run": "r-old", "name": "inline", "def": serde_json::to_value(&d).unwrap(),
                        "input": "x", "repo": repo, "base": "main", "depth": 0 }),
            ),
            (
                "pipeline.stage.started",
                json!({ "run": "r-old", "stage": "write", "session": "s8" }),
            ),
            (
                "pipeline.stage.finished",
                json!({ "run": "r-old", "stage": "write", "status": "ok", "result": { "text": "w", "session": "s8" } }),
            ),
            (
                "pipeline.stage.started",
                json!({ "run": "r-old", "stage": "judge", "session": "s9" }),
            ),
        ] {
            k.emit(topic, p).unwrap();
        }
        k.flush_log().unwrap();
        k.shutdown().await.unwrap();
    }
    let sessions = Sessions::new(answers(&[("done", 1, "all done")]));
    sessions.add(
        "s9",
        "judge",
        vec![Turn::Answer("judged while you were away".into())],
    );
    let w = World::new(dir, true, Arc::clone(&sessions), true).await;
    let s = w.ended("r-old").await;
    assert_eq!(s["status"], "ok", "{s}");
    let log = sessions.log();
    // `write` did not run again, `judge` was waited on (not restarted),
    // and `done` got its answer.
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].2, Vec::<String>::new(), "nothing sent to s9");
    assert_eq!(
        (log[1].1.as_str(), log[1].2[0].as_str()),
        ("done", "done judged while you were away")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_stage_waits_for_you_then_finishes_ok() {
    let sessions = Sessions::new(|stage, _, _| match stage {
        "write" => Turn::Paused(Some("written after you said yes".into())),
        _ => Turn::Answer("judged".into()),
    });
    let w = World::new(
        tempfile::tempdir().unwrap(),
        false,
        Arc::clone(&sessions),
        true,
    )
    .await;
    // A one-second stage deadline does not apply while it waits for you.
    let d = json!({ "stage": [
        { "id": "write", "kind": "agent", "prompt": "write", "timeout_s": 1 },
        { "id": "judge", "kind": "agent", "prompt": "judge {{stages.write.text}}" },
    ] });
    let run = w.run(d, "x").await;
    let s = w.ended(&run).await;
    assert_eq!(s["status"], "ok", "{s}");
    assert_eq!(
        w.topics(),
        [
            "pipeline.run.started",
            "pipeline.stage.started",
            "pipeline.stage.waiting",
            "pipeline.stage.finished",
            "pipeline.stage.started",
            "pipeline.stage.finished",
            "pipeline.run.finished",
        ]
    );
    let waiting = crate::server::sessions::read_events(&w.log, 0)
        .unwrap()
        .into_iter()
        .find(|e| e.topic == "pipeline.stage.waiting")
        .unwrap();
    assert_eq!(
        (
            waiting.payload["run"].as_str(),
            waiting.payload["stage"].as_str(),
            waiting.payload["session"].as_str(),
            waiting.payload["steps"].as_u64(),
        ),
        (Some(run.as_str()), Some("write"), Some("s1"), Some(12))
    );
    assert!(
        waiting.payload["reason"]
            .as_str()
            .unwrap()
            .starts_with("Paused at 12 steps")
    );
    assert_eq!(sessions.log()[1].2[0], "judge written after you said yes");

    // Folded: while it waits, the stage is `waiting` (⏸) at 12 steps.
    let mut runs = Runs::default();
    runs.apply(
        "pipeline.run.started",
        &json!({ "run": "r1", "name": "inline", "input": "x",
                 "def": serde_json::to_value(two_agents()).unwrap() }),
        "t",
    );
    runs.apply(
        "pipeline.stage.started",
        &json!({ "run": "r1", "stage": "write", "session": "s1" }),
        "t",
    );
    let mut p = waiting.payload.clone();
    p["run"] = json!("r1");
    runs.apply("pipeline.stage.waiting", &p, "t");
    let st = runs.0["r1"].stage("write", None).unwrap();
    assert_eq!((st.status.as_str(), st.paused), ("waiting", Some(12)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_stage_you_refuse_fails_incomplete() {
    let sessions = Sessions::new(|_, _, _| Turn::Paused(None));
    let w = World::new(
        tempfile::tempdir().unwrap(),
        false,
        Arc::clone(&sessions),
        true,
    )
    .await;
    let run = w
        .run(
            json!({ "stage": [{ "id": "write", "kind": "agent", "prompt": "write" }] }),
            "x",
        )
        .await;
    let s = w.ended(&run).await;
    assert_eq!(s["status"], "failed", "{s}");
    assert!(
        s["reason"].as_str().unwrap().contains("failed to finish"),
        "{s}"
    );
    assert!(w.topics().contains(&"pipeline.stage.waiting".to_owned()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stage_back_from_a_pause_is_on_its_clock_again() {
    // Paused, then a yes: the continuation runs on past the stage's 1 s.
    let sessions = Sessions::new(|_, _, _| Turn::Continues);
    let w = World::new(
        tempfile::tempdir().unwrap(),
        false,
        Arc::clone(&sessions),
        true,
    )
    .await;
    let run = w
        .run(
            json!({ "stage": [{ "id": "write", "kind": "agent", "prompt": "write", "timeout_s": 1 }] }),
            "x",
        )
        .await;
    let s = w.ended(&run).await;
    assert_eq!(s["status"], "failed", "{s}");
    assert!(
        s["reason"]
            .as_str()
            .unwrap()
            .contains("no answer within 1 s"),
        "{s}"
    );
    assert_eq!(
        w.topics(),
        [
            "pipeline.run.started",
            "pipeline.stage.started",
            "pipeline.stage.waiting",
            "pipeline.stage.resumed",
            "pipeline.stage.finished",
            "pipeline.run.finished",
        ]
    );

    // Folded: resumed, the stage runs again and holds no clock (the run's
    // deadline stops only while a stage is `paused`).
    let mut runs = Runs::default();
    runs.apply(
        "pipeline.run.started",
        &json!({ "run": "r1", "name": "inline", "input": "x",
                 "def": serde_json::to_value(two_agents()).unwrap() }),
        "t",
    );
    for (topic, p) in [
        ("pipeline.stage.started", json!({ "session": "s1" })),
        (
            "pipeline.stage.waiting",
            json!({ "session": "s1", "steps": 12, "pause": 7 }),
        ),
        (
            "pipeline.stage.resumed",
            json!({ "session": "s1", "pause": 7 }),
        ),
    ] {
        let mut p = p;
        p["run"] = json!("r1");
        p["stage"] = json!("write");
        runs.apply(topic, &p, "t");
    }
    let st = runs.0["r1"].stage("write", None).unwrap();
    assert_eq!((st.status.as_str(), st.paused), ("running", None));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_longer_than_the_run_is_off_its_clock() {
    // A 3 s run (3 "minutes" in tests) paused 4 s; after the yes its
    // continuation takes 2 s more: 6 s in all, 2 s on the run's clock.
    let sessions = Sessions::new(|_, _, _| Turn::PausedFor {
        pause: Duration::from_secs(4),
        work: Duration::from_secs(2),
        text: "written after you said yes".into(),
    });
    let w = World::new(
        tempfile::tempdir().unwrap(),
        false,
        Arc::clone(&sessions),
        true,
    )
    .await;
    let d = json!({ "pipeline": { "limits": { "minutes": 3 } },
                    "stage": [{ "id": "write", "kind": "agent", "prompt": "write" }] });
    let run = w.run(d, "x").await;
    let s = w.ended(&run).await;
    assert_eq!(s["status"], "ok", "{s}");
    assert_eq!(
        w.topics(),
        [
            "pipeline.run.started",
            "pipeline.stage.started",
            "pipeline.stage.waiting",
            "pipeline.stage.resumed",
            "pipeline.stage.finished",
            "pipeline.run.finished",
        ]
    );
}

#[test]
fn a_runs_paused_time_folds_from_the_events_times() {
    let mut runs = Runs::default();
    runs.apply(
        "pipeline.run.started",
        &json!({ "run": "r1", "name": "inline", "input": "x",
                 "def": serde_json::to_value(two_agents()).unwrap() }),
        "2026-01-01T00:00:00Z",
    );
    let at = |topic: &str, stage: &str, ts: &str, runs: &mut Runs| {
        runs.apply(
            topic,
            &json!({ "run": "r1", "stage": stage, "session": "s1", "steps": 12, "pause": 7 }),
            ts,
        );
    };
    at(
        "pipeline.stage.started",
        "write",
        "2026-01-01T00:00:00Z",
        &mut runs,
    );
    at(
        "pipeline.stage.waiting",
        "write",
        "2026-01-01T00:01:00Z",
        &mut runs,
    );
    let now = |ts: &str| {
        chrono::DateTime::parse_from_rfc3339(ts)
            .unwrap()
            .with_timezone(&chrono::Utc)
    };
    // Still paused: counted up to now.
    assert_eq!(
        runs.0["r1"].paused_for(now("2026-01-01T00:11:00Z")),
        Duration::from_secs(600)
    );
    at(
        "pipeline.stage.resumed",
        "write",
        "2026-01-01T00:21:00Z",
        &mut runs,
    );
    at(
        "pipeline.stage.waiting",
        "write",
        "2026-01-01T00:30:00Z",
        &mut runs,
    );
    at(
        "pipeline.stage.finished",
        "write",
        "2026-01-01T00:35:00Z",
        &mut runs,
    );
    let r = &runs.0["r1"];
    assert_eq!(r.paused_since, None);
    assert_eq!(
        r.paused_for(now("2026-01-01T05:00:00Z")),
        Duration::from_secs(1500)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_review_waits_for_you_then_checks_again() {
    // A run whose `code` stage made task t1; its `review` stage is next.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    git_repo(&repo);
    let log = dir.path().join("session.jsonl");
    let d = def(json!({ "stage": [
        { "id": "code", "kind": "implement", "prompt": "code" },
        { "id": "review", "kind": "review",
          "on_fail": { "goto": "code", "max": 2, "say": "fix it" } },
    ] }));
    {
        let k = KernelBuilder::new(&log).start().unwrap();
        for (topic, p) in [
            (
                "pipeline.run.started",
                json!({ "run": "r-rev", "name": "inline", "def": serde_json::to_value(&d).unwrap(),
                        "input": "x", "repo": repo, "base": "main", "depth": 0 }),
            ),
            (
                "pipeline.stage.started",
                json!({ "run": "r-rev", "stage": "code", "session": "s1", "task": "t1" }),
            ),
            (
                "pipeline.stage.finished",
                json!({ "run": "r-rev", "stage": "code", "status": "ok",
                        "result": { "text": "coded", "session": "s1", "task": "t1" } }),
            ),
        ] {
            k.emit(topic, p).unwrap();
        }
        k.flush_log().unwrap();
        k.shutdown().await.unwrap();
    }
    // The reviewer paused at max_steps; you say yes and it gives a verdict.
    let sessions = Sessions::new(|_, _, _| Turn::Fail("nothing else runs".into()));
    sessions.add("s1", "code", vec![Turn::Answer("coded".into())]);
    sessions.add(
        "rv",
        "review",
        vec![Turn::Paused(Some(
            "```json\n{\"verdict\": \"approve\"}\n```".into(),
        ))],
    );
    let checks = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = Arc::clone(&checks);
    let tasks: Arc<Handler> = Arc::new(move |m, a| {
        assert_eq!(m, "check");
        let mut seen = seen.lock().unwrap();
        seen.push(a.clone());
        if seen.len() == 1 {
            json!({ "passed": false, "why": "the review is paused",
                    "review": { "verdict": "paused", "paused": true, "session": "rv", "pause": 7 } })
        } else {
            json!({ "passed": true,
                    "review": { "verdict": "approve", "session": "rv", "findings": [] } })
        }
    });
    let w = World::with_tasks(dir, true, Arc::clone(&sessions), true, tasks).await;
    let s = w.ended("r-rev").await;
    assert_eq!(s["status"], "ok", "{s}");
    // Checked twice (before and after you continued it), no fix loop.
    let checks = checks.lock().unwrap().clone();
    assert_eq!(checks.len(), 2, "{checks:?}");
    assert!(
        checks
            .iter()
            .all(|c| c["id"] == "t1" && c["only"] == "review")
    );
    assert!(sessions.log().iter().all(|(_, _, said)| said.is_empty()));
    let topics = w.topics();
    assert_eq!(
        topics[topics.len() - 5..],
        [
            "pipeline.stage.started",
            "pipeline.stage.waiting",
            "pipeline.stage.resumed",
            "pipeline.stage.finished",
            "pipeline.run.finished",
        ]
    );
    let waiting = crate::server::sessions::read_events(&w.log, 0)
        .unwrap()
        .into_iter()
        .find(|e| e.topic == "pipeline.stage.waiting")
        .unwrap();
    assert_eq!(
        (
            waiting.payload["stage"].as_str(),
            waiting.payload["session"].as_str()
        ),
        (Some("review"), Some("rv"))
    );
}

// ---- the global host's Run form --------------------------------------------

/// `sessions@1` for the global host's Run form: starts `p1`, and its
/// `command` fails (`fail`) or answers without a `run`.
struct HostSessions {
    fail: bool,
    calls: Mutex<Vec<(String, Value)>>,
}

impl ServiceObj for HostSessions {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        self.calls
            .lock()
            .unwrap()
            .push((method.to_owned(), args.clone()));
        let out = match method {
            "start" => Ok(json!({ "id": "p1" })),
            "command" if self.fail => Err(ServiceError::Failed("no such plugin".into())),
            "command" => Ok(json!({ "note": "no pipeline here" })),
            "delete" => Ok(json!({ "deleted": args["id"] })),
            other => panic!("sessions@1.{other}"),
        };
        Box::pin(async move { out })
    }
}

struct HostRig {
    manifest: Manifest,
    sessions: Arc<HostSessions>,
    ctx: OnceLock<Context>,
}

impl Plugin for HostRig {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        ctx.provide(
            svc("sessions@1"),
            Arc::clone(&self.sessions) as Arc<dyn ServiceObj>,
        )?;
        let _ = self.ctx.set(ctx.clone());
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_form_run_that_does_not_start_deletes_its_new_session() {
    for fail in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        git_repo(&repo);
        let log = dir.path().join("session.jsonl");
        let mut builder = KernelBuilder::new(&log);
        for c in pdh_native::collections() {
            builder = builder.collection(c);
        }
        let kernel = builder.start().unwrap();
        let sessions = Arc::new(HostSessions {
            fail,
            calls: Mutex::new(Vec::new()),
        });
        let rig = Arc::new(HostRig {
            manifest: Manifest::new("test.host", "0")
                .provides(svc("sessions@1"))
                .optionally(svc("ui@1")),
            sessions: Arc::clone(&sessions),
            ctx: OnceLock::new(),
        });
        kernel
            .mount(Arc::clone(&rig) as Arc<dyn Plugin>)
            .await
            .unwrap();
        let plugin = PipelinePlugin::new(
            "global".into(),
            dir.path().join("global"),
            dir.path().join("home"),
            log.clone(),
            &json!({ "global": true }),
        );
        kernel.mount(Arc::new(plugin)).await.unwrap();
        kernel.settle().await.unwrap();

        let ui = rig.ctx.get().unwrap().inject_all(&svc("ui@1")).unwrap();
        let out = ui[0]
            .call(
                "command",
                json!({ "plugin": super::ID, "name": "run", "args": {
                    "definition": { "stage": [{ "id": "a", "kind": "agent", "prompt": "x" }] },
                    "input": "the issue", "repo": repo } }),
            )
            .await
            .unwrap();
        let note = out["result"]["note"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(out["result"]["run"].is_null(), "{out}");
        if fail {
            assert!(note.contains("no such plugin"), "{note}");
        } else {
            assert!(
                note.contains("did not start it: no pipeline here"),
                "{note}"
            );
        }
        let methods: Vec<(String, Value)> = sessions.calls.lock().unwrap().clone();
        let names: Vec<&str> = methods.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(names, ["start", "command", "delete"]);
        assert_eq!(methods[2].1["id"], "p1");
    }
}
