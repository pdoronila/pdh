//! `code.run` (ADR 0030, phase 2) as a loaded component, beside a native
//! mock `tool-registry@1`: chained and `Promise.all` calls, the parallel
//! cap, the deadline (and approval time not counting against it),
//! `max_calls`, a throw with partial results, a caught rejection, and a
//! context with no clock, entropy, network or modules.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use pdh_kernel::{
    BoxError, BoxFuture, Context, Kernel, KernelBuilder, Manifest, Plugin, ServiceError,
    ServiceName, ServiceObj,
};
use pdh_wasm_host::{HostConfig, LoadOptions, WasmHost};
use serde_json::{Value, json};
use tempfile::TempDir;

fn plugin_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let target = root.join("target/plugin-tests-code-mode");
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
                "code-mode",
                "--target-dir",
            ])
            .arg(&target)
            .env_remove("CARGO_TARGET_DIR")
            .status()
            .unwrap();
        assert!(status.success(), "building code-mode failed");
        let dir = target.join("code-mode-plugin");
        std::fs::create_dir_all(&dir).unwrap();
        // nextest runs each test in its own process, all sharing `dir`: a
        // plain copy truncates a file another process may be loading, so
        // copy to a per-process name and rename it into place.
        let place = |from: PathBuf, name: &str| {
            let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
            std::fs::copy(from, &tmp).unwrap();
            std::fs::rename(&tmp, dir.join(name)).unwrap();
        };
        for file in ["pdh-plugin.toml", "config.schema.json"] {
            place(root.join("plugins/code-mode").join(file), file);
        }
        place(
            target.join("wasm32-wasip2/release/code_mode.wasm"),
            "code_mode.wasm",
        );
        dir
    })
}

/// A mock registry. `dispatch` answers by the call's input: `delay_ms`
/// sleeps first, `fail` finishes `error` with that message, `deny`
/// finishes `denied`, `stop` finishes `denied` with `stop: true` (deny and
/// stop), `approval_ms` sleeps that long and reports it as approval time,
/// `specs` asks `tool@1` for its specs (as the real registry does) and
/// answers them; anything else is `ok` with `{name, input, n}`.
#[derive(Default)]
struct Registry {
    ctx: OnceLock<Context>,
    args: Mutex<Vec<Value>>,
    in_flight: AtomicUsize,
    peak: AtomicUsize,
}

impl ServiceObj for Registry {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            if method != "dispatch" {
                return Err(ServiceError::UnknownMethod(method.to_owned()));
            }
            let n = {
                let mut all = self.args.lock().unwrap();
                all.push(args.clone());
                all.len()
            };
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            let input = &args["input"];
            let wait = input["delay_ms"].as_u64().or(input["approval_ms"].as_u64());
            if let Some(ms) = wait {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            let approval_ms = input["approval_ms"].as_u64().unwrap_or(0);
            if input["specs"] == true {
                let tool = self
                    .ctx
                    .get()
                    .unwrap()
                    .inject(&ServiceName::new("tool@1").unwrap());
                let specs = tokio::time::timeout(
                    Duration::from_secs(10),
                    tool.unwrap().unwrap().call("specs", json!({})),
                )
                .await
                .expect("specs waited on the busy instance")?;
                return Ok(json!({ "status": "ok", "output": specs, "approval_ms": 0 }));
            }
            Ok(if let Some(message) = input["fail"].as_str() {
                json!({ "status": "error", "message": message, "approval_ms": 0 })
            } else if input["stop"] == true {
                json!({ "status": "denied", "message": "stopped by the user", "stop": true, "approval_ms": 0 })
            } else if input["deny"] == true {
                json!({ "status": "denied", "message": "denied by the user", "approval_ms": 0 })
            } else {
                json!({
                    "status": "ok",
                    "output": { "name": args["name"], "input": input, "n": n },
                    "approval_ms": approval_ms,
                })
            })
        })
    }
}

struct Mock(Manifest, Arc<Registry>);

impl Plugin for Mock {
    fn manifest(&self) -> &Manifest {
        &self.0
    }
    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let _ = self.1.ctx.set(ctx.clone());
        ctx.provide(
            ServiceName::new("tool-registry@1").unwrap(),
            Arc::clone(&self.1) as Arc<dyn ServiceObj>,
        )?;
        Ok(())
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
    registry: Arc<Registry>,
    slot: Arc<Mutex<Option<Context>>>,
    _dirs: [TempDir; 2],
}

impl World {
    async fn new(config: Value) -> World {
        let session = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        let kernel = KernelBuilder::new(session.path().join("log.jsonl"))
            .start()
            .unwrap();
        let registry = Arc::new(Registry::default());
        let name = ServiceName::new("tool-registry@1").unwrap();
        let mock = Mock(
            Manifest::new("mock.registry", "1")
                .provides(name)
                .optionally(ServiceName::new("tool@1").unwrap()),
            Arc::clone(&registry),
        );
        kernel.mount(Arc::new(mock)).await.unwrap();
        let options = LoadOptions {
            config,
            ..LoadOptions::default()
        };
        let loaded = WasmHost::new(HostConfig::new(ws.path()))
            .unwrap()
            .load(plugin_dir(), options)
            .unwrap();
        kernel.mount(loaded.into_plugin()).await.unwrap();
        let slot = Arc::new(Mutex::new(None));
        let tool = ServiceName::new("tool@1").unwrap();
        let caller = Caller(
            Manifest::new("caller", "1").optionally(tool),
            Arc::clone(&slot),
        );
        kernel.mount(Arc::new(caller)).await.unwrap();
        World {
            kernel,
            registry,
            slot,
            _dirs: [session, ws],
        }
    }

    /// Invokes `code.run` as call `run1`, caused by a fresh event; returns
    /// the raw `invoke` answer and the cause.
    async fn invoke(&self, input: Value) -> (Result<Value, ServiceError>, u64) {
        let cause = self.kernel.emit("tool.call.started", json!({})).unwrap();
        let ctx = self.slot.lock().unwrap().clone().unwrap();
        let tool = ctx
            .inject(&ServiceName::new("tool@1").unwrap())
            .unwrap()
            .unwrap();
        let out = tokio::time::timeout(
            Duration::from_secs(60),
            tool.call(
                "invoke",
                json!({ "call_id": "run1", "name": "code.run", "input": input, "cause": cause }),
            ),
        )
        .await
        .expect("code.run hung");
        (out, cause)
    }

    /// Runs `script` as call `run1`, caused by a fresh event; returns the
    /// result JSON and whether the tool reported it as ok.
    async fn run(&self, input: Value) -> (Value, bool, u64) {
        let (out, cause) = self.invoke(input).await;
        let out = out.unwrap();
        let result = &out["result"];
        match result["status"].as_str() {
            Some("ok") => (result["output"].clone(), true, cause),
            Some("error") => (
                serde_json::from_str(result["message"].as_str().unwrap()).unwrap(),
                false,
                cause,
            ),
            other => panic!("status {other:?}: {out}"),
        }
    }

    fn dispatched(&self) -> Vec<Value> {
        self.registry.args.lock().unwrap().clone()
    }
}

async fn world() -> World {
    World::new(json!({})).await
}

#[tokio::test(flavor = "multi_thread")]
async fn chained_and_parallel_calls_nest_under_the_script() {
    let w = world().await;
    let script = r#"
      const [a, b] = await Promise.all([
        tools.fs.read({ path: "a.txt", delay_ms: 30 }),
        tools["web-search"]({ query: "q" }),
      ]);
      const c = await tools.fs.read({ path: a.input.path + ".next" });
      console.log("read", a.name, { n: c.n });
      return { names: [a.name, b.name, c.name], next: c.input.path };
    "#;
    let (out, ok, cause) = w.run(json!({ "script": script })).await;
    assert!(ok, "{out}");
    assert_eq!(
        out["value"],
        json!({ "names": ["fs.read", "web-search", "fs.read"], "next": "a.txt.next" })
    );
    assert_eq!(out["logs"], json!([r#"read fs.read {"n":3}"#]));
    assert_eq!(out["truncated"], false);
    assert_eq!(
        out["calls"],
        json!([
            { "call_id": "run1:1", "name": "fs.read", "status": "ok" },
            { "call_id": "run1:2", "name": "web-search", "status": "ok" },
            { "call_id": "run1:3", "name": "fs.read", "status": "ok" },
        ])
    );
    let args = w.dispatched();
    assert_eq!(args.len(), 3);
    let mut ids: Vec<&str> = args
        .iter()
        .map(|a| a["call_id"].as_str().unwrap())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, ["run1:1", "run1:2", "run1:3"]);
    for a in &args {
        assert_eq!(a["parent"], "run1", "{a}");
        assert_eq!(a["cause"], cause, "the host forwards the call's cause: {a}");
    }
    assert_eq!(args[2]["input"], json!({ "path": "a.txt.next" }));
    w.kernel.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn no_more_than_parallel_calls_are_in_flight() {
    let w = World::new(json!({ "parallel": 3 })).await;
    let script = r#"
      const all = await Promise.all(
        Array.from({ length: 12 }, (_, i) => tools.t.slow({ i, delay_ms: 40 })));
      return all.map(r => r.input.i);
    "#;
    let (out, ok, _) = w.run(json!({ "script": script })).await;
    assert!(ok, "{out}");
    assert_eq!(out["value"], json!((0..12).collect::<Vec<_>>()));
    assert_eq!(w.dispatched().len(), 12);
    assert_eq!(w.registry.peak.load(Ordering::SeqCst), 3);
    w.kernel.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_script_stops_at_its_deadline() {
    let w = world().await;
    let started = std::time::Instant::now();
    let (out, ok, _) = w
        .run(json!({ "script": "console.log('spin'); while (true) {}", "timeout_s": 1 }))
        .await;
    assert!(!ok, "{out}");
    assert_eq!(out["error"]["kind"], "timeout", "{out}");
    assert_eq!(out["logs"], json!(["spin"]));
    assert!(started.elapsed() < Duration::from_secs(10));

    // Time a call spends waiting for approval doesn't count: 1.5 s of
    // approval inside a 1 s deadline, then a short loop, still finishes.
    let script = r#"
      const r = await tools.edit.replace({ approval_ms: 1500 });
      let n = 0; for (let i = 0; i < 1e5; i++) n += i;
      return r.n;
    "#;
    let (out, ok, _) = w.run(json!({ "script": script, "timeout_s": 1 })).await;
    assert!(ok, "{out}");
    w.kernel.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn going_over_max_calls_stops_the_script_even_if_it_catches() {
    let w = World::new(json!({ "max_calls": 2 })).await;
    let script = r#"
      let done = 0;
      for (;;) { try { await tools.t.x({}); done++; } catch (e) { console.log(JSON.stringify(e)); } }
    "#;
    let (out, ok, _) = w.run(json!({ "script": script })).await;
    assert!(!ok, "{out}");
    assert_eq!(out["error"]["kind"], "max_calls", "{out}");
    assert_eq!(w.dispatched().len(), 2);
    assert_eq!(out["calls"].as_array().unwrap().len(), 2);
    w.kernel.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_uncaught_throw_keeps_the_partial_results() {
    let w = world().await;
    let script = "const a = await tools.fs.read({ path: 'a' });\nconsole.log('got', a.n);\nthrow new Error('boom');";
    let (out, ok, _) = w.run(json!({ "script": script })).await;
    assert!(!ok, "{out}");
    assert_eq!(out["ok"], false);
    assert_eq!(out["error"]["kind"], "runtime");
    assert_eq!(out["error"]["message"], "Error: boom");
    assert_eq!(out["error"]["line"], 3, "{out}");
    assert_eq!(out["logs"], json!(["got 1"]));
    assert_eq!(
        out["calls"],
        json!([{ "call_id": "run1:1", "name": "fs.read", "status": "ok" }])
    );

    // An uncaught failed call rejects with {status, message}.
    let (out, ok, _) = w
        .run(json!({ "script": "await tools.t.x({ fail: 'nope' })" }))
        .await;
    assert!(!ok);
    assert_eq!(out["error"]["kind"], "runtime");
    let message = out["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(r#""status":"error""#) && message.contains("nope"),
        "{message}"
    );
    assert_eq!(out["calls"][0]["status"], "error");

    // A script that doesn't compile.
    let (out, ok, _) = w.run(json!({ "script": "const = 1" })).await;
    assert!(!ok);
    assert_eq!(out["error"]["kind"], "syntax", "{out}");
    assert_eq!(out["error"]["line"], 1, "{out}");

    // Runaway recursion is an error, not a crash. QuickJS-ng has no stack
    // limit under WASI, so it traps on wasmtime's stack cap: the invoke
    // fails, the host drops the instance, and the next script still runs.
    let (out, _) = w
        .invoke(json!({ "script": "function f() { return f() + 1 } return f()" }))
        .await;
    let err = out.expect_err("runaway recursion should fail the invoke");
    assert!(err.to_string().contains("call stack exhausted"), "{err}");
    let (out, ok, _) = w.run(json!({ "script": "return 1 + 1" })).await;
    assert!(ok, "{out}");
    assert_eq!(out["value"], 2, "{out}");
    w.kernel.shutdown().await.unwrap();
}

/// A nested call that lists specs while the script holds the instance gets
/// an answer, even before any `specs` call filled the cache.
#[tokio::test(flavor = "multi_thread")]
async fn specs_during_an_invoke_answer_without_waiting() {
    let w = world().await;
    let script = "return await tools.t.list({ specs: true })";
    let (out, ok, _) = w.run(json!({ "script": script })).await;
    assert!(ok, "{out}");
    assert_eq!(out["value"], json!([]), "nothing cached yet: {out}");

    // Once `specs` has answered, the busy path gives that list.
    let ctx = w.slot.lock().unwrap().clone().unwrap();
    let tool = ctx
        .inject(&ServiceName::new("tool@1").unwrap())
        .unwrap()
        .unwrap();
    let specs = tool.call("specs", json!({})).await.unwrap();
    assert_eq!(specs[0]["name"], "code.run", "{specs}");
    let (out, ok, _) = w.run(json!({ "script": script })).await;
    assert!(ok, "{out}");
    assert_eq!(out["value"], specs);
    w.kernel.shutdown().await.unwrap();
}

/// Only an `invoke` answers `specs` early: two first `specs` calls racing
/// on a fresh instance (nothing cached) both wait and get the real list.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_first_specs_calls_both_get_the_list() {
    let w = world().await;
    let ctx = w.slot.lock().unwrap().clone().unwrap();
    let tool = ctx
        .inject(&ServiceName::new("tool@1").unwrap())
        .unwrap()
        .unwrap();
    let (a, b) = tokio::join!(tool.call("specs", json!({})), tool.call("specs", json!({})));
    for specs in [a.unwrap(), b.unwrap()] {
        assert_eq!(specs[0]["name"], "code.run", "{specs}");
    }
    w.kernel.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caught_rejection_lets_the_script_go_on() {
    let w = world().await;
    let script = r#"
      let denied;
      try { await tools.fs.write({ deny: true }); } catch (e) { denied = e; }
      const b = await tools.fs.read({ path: "b" });
      return { denied, after: b.name };
    "#;
    let (out, ok, _) = w.run(json!({ "script": script })).await;
    assert!(ok, "{out}");
    assert_eq!(
        out["value"],
        json!({
            "denied": { "status": "denied", "message": "denied by the user" },
            "after": "fs.read",
        })
    );
    assert_eq!(out["calls"][0]["status"], "denied");
    assert_eq!(out["calls"][1]["status"], "ok");
    assert_eq!(w.dispatched().len(), 2);
    w.kernel.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn deny_and_stop_ends_the_script() {
    let w = world().await;
    let script = r#"
      await tools.fs.read({ path: "a" });
      try {
        await Promise.all([tools.fs.write({ stop: true }), tools.t.slow({ delay_ms: 5000 })]);
      } catch (e) {
        return "caught";
      }
      return "went on";
    "#;
    let started = std::time::Instant::now();
    let (out, ok, _) = w.run(json!({ "script": script })).await;
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert!(!ok, "{out}");
    assert_eq!(out["ok"], false);
    assert!(out.get("value").is_none(), "not caught: {out}");
    assert_eq!(out["error"]["kind"], "stopped", "{out}");
    assert!(
        out["error"]["message"]
            .as_str()
            .unwrap()
            .contains("stopped by the user")
    );
    let calls = out["calls"].as_array().unwrap();
    assert_eq!(
        calls[..2],
        [
            json!({ "call_id": "run1:1", "name": "fs.read", "status": "ok" }),
            json!({ "call_id": "run1:2", "name": "fs.write", "status": "denied" }),
        ]
    );
    assert_eq!(calls[2]["name"], "t.slow");
    assert_eq!(calls[2]["status"], "cancelled", "{out}");
    w.kernel.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_sees_no_clock_entropy_network_or_modules() {
    let w = world().await;
    let script = r#"
      let imported;
      try { await import("fs"); imported = "loaded"; } catch (e) { imported = String(e); }
      return {
        Date: typeof Date, performance: typeof performance, random: typeof Math.random,
        fetch: typeof fetch, require: typeof require, setTimeout: typeof setTimeout,
        process: typeof process, hidden: typeof __pdh_call, tools: typeof tools,
        imported,
      };
    "#;
    let (out, ok, _) = w.run(json!({ "script": script })).await;
    assert!(ok, "{out}");
    let v = &out["value"];
    for name in [
        "Date",
        "performance",
        "random",
        "fetch",
        "require",
        "setTimeout",
        "process",
        "hidden",
    ] {
        assert_eq!(v[name], "undefined", "{name}: {v}");
    }
    assert_eq!(v["tools"], "function");
    assert_ne!(v["imported"], "loaded", "{v}");
    assert!(w.dispatched().is_empty());
    w.kernel.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_big_value_is_cut_to_max_output_bytes() {
    let w = World::new(json!({ "max_output_bytes": 1024 })).await;
    let (out, ok, _) = w
        .run(json!({ "script": "console.log('x'.repeat(100)); return 'y'.repeat(5000)" }))
        .await;
    assert!(ok, "{out}");
    assert_eq!(out["truncated"], true);
    let value = out["value"].as_str().unwrap();
    assert!(value.len() <= 1024 && value.contains("…[cut:"), "{value}");
    w.kernel.shutdown().await.unwrap();
}
