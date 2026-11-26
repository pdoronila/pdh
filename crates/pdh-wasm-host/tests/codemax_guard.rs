//! The codemax guard (docs/adr/0029) as a loaded component: `check` folds
//! the log with `read-log` and hands a stuck turn to the plan model; a
//! remounted guard refolds the log and acts on nothing twice; `end` clears
//! the override and records the turn in its folder.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pdh_kernel::{BoxError, Context, Event, Kernel, KernelBuilder, Manifest, Plugin, ServiceName};
use pdh_wasm_host::{HostConfig, LoadOptions, LogRead, LogSource, SessionLog, WasmHost};
use serde_json::{Value, json};
use tempfile::TempDir;

fn plugin_dir() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let target = root.join("target/plugin-tests-guard");
    // The C toolchain rquickjs-sys builds with (plugins/.cargo/config.toml).
    let sdk = Command::new("sh")
        .arg(root.join("scripts/wasi-sdk.sh"))
        .status()
        .unwrap();
    assert!(sdk.success(), "scripts/wasi-sdk.sh failed");
    let status = Command::new(env!("CARGO"))
        .current_dir(root.join("plugins"))
        .args([
            "build",
            "--release",
            "-q",
            "-p",
            "codemax-guard",
            "--target-dir",
        ])
        .arg(&target)
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .unwrap();
    assert!(status.success());
    let dir = target.join("guard-plugin");
    std::fs::create_dir_all(&dir).unwrap();
    for file in ["pdh-plugin.toml", "config.schema.json"] {
        std::fs::copy(
            root.join("plugins/codemax-guard").join(file),
            dir.join(file),
        )
        .unwrap();
    }
    std::fs::copy(
        target.join("wasm32-wasip2/release/codemax_guard.wasm"),
        dir.join("codemax_guard.wasm"),
    )
    .unwrap();
    dir
}

/// The session's log as the bus delivered it.
#[derive(Default)]
struct Recorded(Mutex<Vec<Arc<Event>>>);

impl LogSource for Recorded {
    fn read(&self, after: Option<u64>, keep: &dyn Fn(&str) -> bool) -> Result<LogRead, String> {
        let all = self.0.lock().unwrap();
        let events = all
            .iter()
            .filter(|e| after.is_none_or(|a| e.seq > a) && keep(&e.topic))
            .cloned()
            .collect();
        Ok(LogRead {
            events,
            last: all.last().map(|e| e.seq),
        })
    }
}

impl Recorded {
    fn topic(&self, topic: &str) -> Vec<Value> {
        let all = self.0.lock().unwrap();
        all.iter()
            .filter(|e| e.topic == topic)
            .map(|e| e.payload.clone())
            .collect()
    }
}

struct Caller(Manifest, Arc<Mutex<Option<Context>>>);

impl Plugin for Caller {
    fn manifest(&self) -> &Manifest {
        &self.0
    }
    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        *self.1.lock().unwrap() = Some(ctx.clone());
        Ok(())
    }
}

struct World {
    kernel: Kernel,
    log: Arc<Recorded>,
    dir: PathBuf,
    ws: TempDir,
    data: TempDir,
    slot: Arc<Mutex<Option<Context>>>,
    _session: TempDir,
}

impl World {
    async fn new() -> World {
        let session = TempDir::new().unwrap();
        let kernel = KernelBuilder::new(session.path().join("log.jsonl"))
            .start()
            .unwrap();
        let log = Arc::new(Recorded::default());
        let mut sub = kernel.subscribe("*", 4096).unwrap();
        let sink = Arc::clone(&log);
        tokio::spawn(async move {
            while let Some(e) = sub.recv().await {
                sink.0.lock().unwrap().push(e);
            }
        });
        let slot = Arc::new(Mutex::new(None));
        let guard = ServiceName::new("codemax-guard@1").unwrap();
        let caller = Caller(
            Manifest::new("caller", "1").optionally(guard),
            Arc::clone(&slot),
        );
        kernel.mount(Arc::new(caller)).await.unwrap();
        let world = World {
            kernel,
            log,
            dir: plugin_dir(),
            ws: TempDir::new().unwrap(),
            data: TempDir::new().unwrap(),
            slot,
            _session: session,
        };
        world.mount().await;
        world
    }

    async fn mount(&self) -> pdh_kernel::PluginId {
        let options = LoadOptions {
            config: json!({ "implement": "local/inkling", "plan": "claude-plan/claude-opus-5-5", "error_streak": 0 }),
            data: Some(self.data.path().to_owned()),
            log: Some(SessionLog(Arc::clone(&self.log) as Arc<dyn LogSource>)),
            session: Some("s1".into()),
            ..LoadOptions::default()
        };
        let loaded = WasmHost::new(HostConfig::new(self.ws.path()))
            .unwrap()
            .load(&self.dir, options)
            .unwrap();
        let id = loaded.manifest().id.clone();
        self.kernel.mount(loaded.into_plugin()).await.unwrap();
        id
    }

    /// Emits and waits until the recorder has it.
    async fn emit(&self, topic: &str, payload: Value) -> u64 {
        let seq = self.kernel.emit(topic, payload).unwrap();
        self.until(|w| w.log.0.lock().unwrap().iter().any(|e| e.seq == seq))
            .await;
        seq
    }

    async fn until(&self, done: impl Fn(&World) -> bool) {
        for _ in 0..500 {
            if done(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out");
    }

    async fn call(&self, method: &str) -> Value {
        let name = ServiceName::new("codemax-guard@1").unwrap();
        let ctx = self.slot.lock().unwrap().clone().unwrap();
        let guard = ctx.inject(&name).unwrap().unwrap();
        guard
            .call(method, json!({ "max_steps": 20 }))
            .await
            .unwrap()
    }

    async fn failing_edit(&self, n: u32) {
        let input = json!({ "path": "src/lib.rs", "old": "fn a()", "new": "fn b()" });
        let id = format!("c{n}");
        self.emit(
            "tool.call.requested",
            json!({ "call_id": id, "name": "edit.replace", "input": input }),
        )
        .await;
        let done = json!({ "call_id": id, "name": "edit.replace", "status": "error", "message": "`old` not found" });
        self.emit("tool.call.finished", done).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_turn_is_handed_back_once_even_after_a_remount_and_recorded_at_its_end() {
    let w = World::new().await;
    w.emit("session.user", json!({ "text": "fix it" })).await;
    w.emit(
        "model.routed",
        json!({ "provider": "local", "model": "inkling" }),
    )
    .await;
    w.emit("session.assistant", json!({ "text": "" })).await;
    for n in 0..3 {
        w.failing_edit(n).await;
    }
    let out = w.call("check").await;
    assert_eq!(out["model"], "claude-plan/claude-opus-5-5", "{out}");
    w.until(|w| !w.log.topic("codemax.handoff").is_empty())
        .await;
    let escalated = w.log.topic("codemax.escalated");
    assert_eq!(escalated.len(), 1);
    assert_eq!(escalated[0]["signal"], "repeat");
    assert_eq!(escalated[0]["evidence"]["times"], 3);
    let selected = w.log.topic("model.selected");
    assert_eq!(selected[0]["by"], "codemax");
    assert_eq!(selected[0]["provider"], "claude-plan");
    let handoff = w.log.topic("codemax.handoff");
    assert!(handoff[0]["brief"].as_str().unwrap().contains("fix it"));

    // A new guard (a reload, a resumed session) refolds the log and acts
    // on nothing twice.
    w.kernel
        .unmount(&pdh_kernel::PluginId::new("pdh.codemax-guard"))
        .await
        .unwrap();
    w.mount().await;
    let again = w.call("check").await;
    assert_eq!(again["handed"], true, "{again}");
    let status = w.call("status").await;
    assert_eq!(
        (status["turn"].as_u64(), status["fired"].as_u64()),
        (Some(1), Some(1)),
        "{status}"
    );
    assert_eq!(
        w.log.topic("codemax.escalated").len(),
        1,
        "not logged twice"
    );
    assert_eq!(w.log.topic("model.selected").len(), 1);

    // The end of the turn clears the override and records the turn.
    w.emit("session.turn.finished", json!({ "steps": 2 })).await;
    w.call("end").await;
    w.until(|w| !w.log.topic("codemax.turn").is_empty()).await;
    let selected = w.log.topic("model.selected");
    assert_eq!(selected.len(), 2);
    assert_eq!(selected[1]["cleared"], true);
    let turn = w.log.topic("codemax.turn");
    assert_eq!(turn.len(), 1);
    assert_eq!(turn[0]["finished_by"], "planner");
    let ledger = std::fs::read_to_string(w.data.path().join("handbacks.jsonl")).unwrap();
    assert_eq!(ledger.lines().count(), 1);
    assert!(ledger.contains("\"session\":\"s1\""), "{ledger}");
    w.call("end").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(w.log.topic("codemax.turn").len(), 1, "recorded once");
    let stats = w.call("stats").await;
    assert_eq!(stats["models"][0]["planner_finished"], 1, "{stats}");
    w.kernel.shutdown().await.unwrap();
}
