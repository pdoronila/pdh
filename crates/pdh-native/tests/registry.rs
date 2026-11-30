//! Tool-call lifecycle through the registry, with native stand-ins for the
//! policy and the tool provider.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use pdh_kernel::{
    BoxError, BoxFuture, Context, Event, Kernel, KernelBuilder, Manifest, Plugin, ServiceError,
    ServiceName, ServiceObj,
};
use pdh_native::{RecordedCall, ToolRegistry, collections, recorded_calls};
use serde_json::{Value, json};
use tempfile::TempDir;

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap()
}

type ApplyFn = Box<dyn Fn(&Context) -> Result<(), BoxError> + Send + Sync>;

/// A plugin built from a closure.
struct FnPlugin(Manifest, ApplyFn);
impl Plugin for FnPlugin {
    fn manifest(&self) -> &Manifest {
        &self.0
    }
    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        (self.1)(ctx)
    }
}

/// A service built from a closure over (ctx, method, args).
struct FnService(
    Context,
    fn(&Context, &str, Value) -> Result<Value, ServiceError>,
);
impl ServiceObj for FnService {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        let out = (self.1)(&self.0, method, args);
        Box::pin(async move { out })
    }
}

/// Policy: t.ok → allow, t.fail → allow, t.deny → deny, t.ask → ask.
fn policy() -> Arc<dyn Plugin> {
    Arc::new(FnPlugin(
        Manifest::new("test.policy", "1").provides(svc("policy@1")),
        Box::new(|ctx| {
            let service = FnService(ctx.clone(), |_, _, args| {
                Ok(match args["call"]["name"].as_str().unwrap() {
                    "t.deny" => json!({ "decision": "deny", "reason": "no" }),
                    "t.ask" => json!({ "decision": "ask", "reason": "sure?" }),
                    _ => json!({ "decision": "allow" }),
                })
            });
            ctx.provide(svc("policy@1"), Arc::new(service))?;
            Ok(())
        }),
    ))
}

/// The schema `t.ok` declares: a nested object, an array, an enum, a union
/// type array, optional keys and an odd key name.
fn t_ok_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string" },
            "mode": { "enum": ["r", "w"] },
            "tags": { "type": "array", "items": { "type": "string" } },
            "limit": { "type": ["integer", "null"] },
            "opts": { "type": "object", "properties": { "deep": { "type": "boolean" } }, "required": ["deep"] },
            "odd-key": { "type": "number" },
        },
        "required": ["path"],
    })
}

/// What `t.ok`'s schema renders as in the catalog.
const T_OK_DECL: &str = r#"t.ok(i:{limit?:number|null,mode?:"r"|"w","odd-key"?:number,opts?:{deep:boolean},path:string,tags?:string[]}):Promise<any>"#;

fn tool_specs() -> Value {
    let mut specs: Vec<Value> = ["t.fail", "t.deny", "t.ask"]
        .map(|n| json!({ "name": n, "description": n, "input_schema": {} }))
        .to_vec();
    specs.push(json!({ "name": "t.ok", "description": "t.ok", "input_schema": t_ok_schema() }));
    specs.push(json!({ "name": "t.direct", "description": "d", "input_schema": {}, "callers": ["direct"] }));
    specs.push(json!({ "name": "t.guarded", "description": "g", "input_schema": {}, "requires_approval": true }));
    specs.push(json!({ "name": "code.run", "description": "Run a script.", "input_schema": {}, "catalog": true }));
    Value::Array(specs)
}

/// Tool provider: emits one output chunk caused by `cause`, then succeeds,
/// except `t.fail`, which reports an error.
fn tools() -> Arc<dyn Plugin> {
    Arc::new(FnPlugin(
        Manifest::new("test.tools", "1").provides(svc("tool@1")),
        Box::new(|ctx| {
            let service = FnService(ctx.clone(), |ctx, method, args| match method {
                "specs" => Ok(tool_specs()),
                "invoke" => {
                    let payload = json!({ "call_id": args["call_id"], "text": "working" });
                    ctx.emit_caused("tool.call.output", payload, args["cause"].as_u64().unwrap())
                        .unwrap();
                    Ok(if args["name"] == "t.fail" {
                        json!({ "result": { "status": "error", "message": "boom" } })
                    } else {
                        json!({ "result": { "status": "ok", "output": { "echo": args["input"] } } })
                    })
                }
                other => Err(ServiceError::UnknownMethod(other.into())),
            });
            ctx.provide(svc("tool@1"), Arc::new(service))?;
            Ok(())
        }),
    ))
}

struct Rig {
    _dir: TempDir,
    path: std::path::PathBuf,
    kernel: Kernel,
    ctx: Arc<Mutex<Option<Context>>>,
}

async fn rig() -> Rig {
    rig_with(Vec::new()).await
}

async fn rig_with(extra: Vec<Arc<dyn Plugin>>) -> Rig {
    mount(extra, &json!({})).await
}

/// A rig whose registry has `config` (`tools`, `callable`).
async fn rig_with_config(config: Value) -> Rig {
    mount(Vec::new(), &config).await
}

async fn mount(extra: Vec<Arc<dyn Plugin>>, config: &Value) -> Rig {
    mount_registry(extra, ToolRegistry::new().with_config(config)).await
}

/// A rig whose registry answers from `recorded` (replay mode).
async fn rig_replaying(recorded: Vec<RecordedCall>) -> Rig {
    mount_registry(Vec::new(), ToolRegistry::replaying(recorded)).await
}

async fn mount_registry(extra: Vec<Arc<dyn Plugin>>, registry: ToolRegistry) -> Rig {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("log.jsonl");
    let mut builder = KernelBuilder::new(&path);
    for c in collections() {
        builder = builder.collection(c);
    }
    let kernel = builder.start().unwrap();
    kernel.mount(policy()).await.unwrap();
    kernel.mount(tools()).await.unwrap();
    for plugin in extra {
        kernel.mount(plugin).await.unwrap();
    }
    kernel.mount(Arc::new(registry)).await.unwrap();
    let slot: Arc<Mutex<Option<Context>>> = Arc::default();
    let s = Arc::clone(&slot);
    let probe = FnPlugin(
        Manifest::new("probe", "1").requires(svc("tool-registry@1")),
        Box::new(move |ctx| {
            *s.lock().unwrap() = Some(ctx.clone());
            Ok(())
        }),
    );
    kernel.mount(Arc::new(probe)).await.unwrap();
    kernel.settle().await.unwrap();
    Rig {
        _dir: dir,
        path,
        kernel,
        ctx: slot,
    }
}

impl Rig {
    async fn dispatch(&self, call_id: &str, name: &str) -> Value {
        let ctx = self.ctx.lock().unwrap().clone().unwrap();
        let registry = ctx.inject(&svc("tool-registry@1")).unwrap().unwrap();
        registry
            .call(
                "dispatch",
                json!({ "call_id": call_id, "name": name, "input": { "x": 1 } }),
            )
            .await
            .unwrap()
    }

    /// Lifecycle events for one call, in log order, with cause links checked.
    fn lifecycle(&self, call_id: &str) -> Vec<String> {
        self.kernel.flush_log().unwrap();
        let events: Vec<Event> = pdh_log::Reader::open(&self.path)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mine: Vec<&Event> = events
            .iter()
            .filter(|e| {
                e.payload["call_id"] == call_id
                    && (e.topic.starts_with("tool.call.") || e.topic == "context.injected")
            })
            .collect();
        // A tree: output chunks hang off `started`, and so does `finished`;
        // every other record is caused by the record before it.
        let mut parent: Option<&Event> = None;
        for event in &mine {
            if let Some(p) = parent {
                assert_eq!(
                    event.cause,
                    Some(p.seq),
                    "{} should be caused by {}",
                    event.topic,
                    p.topic
                );
            }
            if event.topic != "tool.call.output" {
                parent = Some(event);
            }
        }
        mine.iter().map(|e| e.topic.clone()).collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn allowed_call_runs_with_full_lifecycle() {
    let rig = rig().await;
    let out = rig.dispatch("c1", "t.ok").await;
    assert_eq!(
        out,
        json!({ "status": "ok", "output": { "echo": { "x": 1 } } })
    );
    assert_eq!(
        rig.lifecycle("c1"),
        [
            "tool.call.requested",
            "tool.call.policy",
            "tool.call.started",
            "tool.call.output",
            "tool.call.finished",
            "context.injected",
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_errors_finish_with_error_status() {
    let rig = rig().await;
    let out = rig.dispatch("c2", "t.fail").await;
    assert_eq!(out, json!({ "status": "error", "message": "boom" }));
    assert_eq!(rig.lifecycle("c2").len(), 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn denied_call_never_starts() {
    let rig = rig().await;
    let out = rig.dispatch("c3", "t.deny").await;
    assert_eq!(out, json!({ "status": "denied", "message": "no" }));
    assert_eq!(
        rig.lifecycle("c3"),
        [
            "tool.call.requested",
            "tool.call.policy",
            "tool.call.finished",
            "context.injected"
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_tool_is_an_error() {
    let rig = rig().await;
    let out = rig.dispatch("c4", "t.nope").await;
    assert_eq!(out["status"], "error");
    assert_eq!(
        rig.lifecycle("c4"),
        [
            "tool.call.requested",
            "tool.call.finished",
            "context.injected"
        ]
    );
}

/// Answers the next approval request with `approved`.
fn answer_approvals(kernel: &Kernel, approved: bool) {
    let mut asks = kernel.subscribe("tool.call.approval.requested", 8).unwrap();
    let kernel = kernel.clone();
    tokio::spawn(async move {
        let ask = asks.recv().await.unwrap();
        let payload = json!({ "call_id": ask.payload["call_id"], "approved": approved });
        // The resolution is caused by the request it answers.
        kernel.emit("tool.call.approval.resolved", payload).unwrap();
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn ask_then_approve_runs_the_tool() {
    let rig = rig().await;
    answer_approvals(&rig.kernel, true);
    let out = rig.dispatch("c5", "t.ask").await;
    assert_eq!(out["status"], "ok");
    let topics = rig.lifecycle_unchecked("c5");
    assert_eq!(
        topics,
        [
            "tool.call.requested",
            "tool.call.policy",
            "tool.call.approval.requested",
            "tool.call.approval.resolved",
            "tool.call.started",
            "tool.call.output",
            "tool.call.finished",
            "context.injected",
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ask_then_reject_denies() {
    let rig = rig().await;
    answer_approvals(&rig.kernel, false);
    let out = rig.dispatch("c6", "t.ask").await;
    assert_eq!(
        out,
        json!({ "status": "denied", "message": "rejected by user" })
    );
    assert_eq!(
        rig.lifecycle_unchecked("c6"),
        [
            "tool.call.requested",
            "tool.call.policy",
            "tool.call.approval.requested",
            "tool.call.approval.resolved",
            "tool.call.finished",
            "context.injected",
        ]
    );
}

impl Rig {
    async fn ask(&self, call_id: &str, extra: Value) -> Value {
        let ctx = self.ctx.lock().unwrap().clone().unwrap();
        let registry = ctx.inject(&svc("tool-registry@1")).unwrap().unwrap();
        let mut args =
            json!({ "call_id": call_id, "name": "loop.continue", "input": {}, "reason": "more?" });
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        registry.call("ask", args).await.unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ask_that_times_out_answers_timed_out() {
    let rig = rig().await;
    let out = rig.ask("a1", json!({ "timeout_s": 1 })).await;
    assert_eq!(out, json!({ "approved": false, "timed_out": true }));
    rig.kernel.flush_log().unwrap();
    let resolved = pdh_log::Reader::open(&rig.path)
        .unwrap()
        .map(Result::unwrap)
        .find(|e| e.topic == "tool.call.approval.resolved" && e.payload["call_id"] == "a1")
        .unwrap();
    assert_eq!(resolved.payload["timed_out"], true);
    assert_eq!(resolved.payload["approved"], false);
}

#[tokio::test(flavor = "multi_thread")]
async fn answered_ask_is_not_timed_out() {
    let rig = rig().await;
    answer_approvals(&rig.kernel, false);
    let out = rig.ask("a2", json!({ "timeout_s": 30 })).await;
    assert_eq!(out, json!({ "approved": false }));
    answer_approvals(&rig.kernel, true);
    let out = rig.ask("a3", json!({})).await;
    assert_eq!(out, json!({ "approved": true }));
}

/// Auto mode: the registry approves a loop's continue ask without asking
/// (no approval request); other asks still wait for a person.
#[tokio::test(flavor = "multi_thread")]
async fn auto_continue_approves_loop_continue_without_asking() {
    let rig = rig_with_config(json!({ "auto_continue": true })).await;
    let out = rig.ask("a4", json!({ "guarded": true })).await;
    assert_eq!(out, json!({ "approved": true, "auto": true }));
    rig.kernel.flush_log().unwrap();
    assert!(
        !pdh_log::Reader::open(&rig.path)
            .unwrap()
            .map(Result::unwrap)
            .any(|e| e.topic == "tool.call.approval.requested"),
        "nobody is asked"
    );
    let out = rig
        .ask("a5", json!({ "name": "budget.extend", "timeout_s": 1 }))
        .await;
    assert_eq!(out, json!({ "approved": false, "timed_out": true }));
    let plain = rig_with_config(json!({})).await;
    let out = plain.ask("a6", json!({ "timeout_s": 1 })).await;
    assert_eq!(out, json!({ "approved": false, "timed_out": true }));
}

impl Rig {
    /// Like `lifecycle`, but the resolution comes from outside (a UI), so
    /// only the registry's own records are cause-checked.
    fn lifecycle_unchecked(&self, call_id: &str) -> Vec<String> {
        self.kernel.flush_log().unwrap();
        let events: Vec<Event> = pdh_log::Reader::open(&self.path)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mine: Vec<&Event> = events
            .iter()
            .filter(|e| {
                e.payload["call_id"] == call_id
                    && (e.topic.starts_with("tool.call.") || e.topic == "context.injected")
            })
            .collect();
        let resolved = mine
            .iter()
            .find(|e| e.topic == "tool.call.approval.resolved")
            .unwrap();
        let after = mine
            .iter()
            .find(|e| e.topic == "tool.call.started" || e.topic == "tool.call.finished")
            .unwrap();
        assert_eq!(
            after.cause,
            Some(resolved.seq),
            "the registry continues from the user's answer"
        );
        mine.iter().map(|e| e.topic.clone()).collect()
    }
}

/// hook@1 that takes 30 ms before and 20 ms after each call.
fn slow_hooks() -> Arc<dyn Plugin> {
    Arc::new(FnPlugin(
        Manifest::new("test.hooks", "1").provides(svc("hook@1")),
        Box::new(|ctx| {
            let service = FnService(ctx.clone(), |_, method, _| {
                let ms = if method == "before" { 30 } else { 20 };
                std::thread::sleep(std::time::Duration::from_millis(ms));
                Ok(json!({}))
            });
            ctx.provide(svc("hook@1"), Arc::new(service))?;
            Ok(())
        }),
    ))
}

impl Rig {
    fn finished(&self, call_id: &str) -> Value {
        self.kernel.flush_log().unwrap();
        pdh_log::Reader::open(&self.path)
            .unwrap()
            .map(Result::unwrap)
            .find(|e: &Event| e.topic == "tool.call.finished" && e.payload["call_id"] == call_id)
            .unwrap()
            .payload
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn hook_time_is_recorded_apart_from_the_call() {
    let rig = rig_with(vec![slow_hooks()]).await;
    let out = rig.dispatch("h1", "t.ok").await;
    assert!(out.get("hooks_ms").is_none(), "not for the model: {out}");
    let hooks = &rig.finished("h1")["hooks_ms"];
    assert!(hooks["before"].as_u64().unwrap() >= 30, "{hooks}");
    assert!(hooks["after"].as_u64().unwrap() >= 20, "{hooks}");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_hooks_no_hook_time() {
    let rig = rig().await;
    rig.dispatch("h2", "t.ok").await;
    assert!(rig.finished("h2").get("hooks_ms").is_none());
}

// Code mode (ADR 0030 phase 1): nested calls from a `code.run` script.

impl Rig {
    async fn call(&self, method: &str, args: Value) -> Value {
        let ctx = self.ctx.lock().unwrap().clone().unwrap();
        let registry = ctx.inject(&svc("tool-registry@1")).unwrap().unwrap();
        registry.call(method, args).await.unwrap()
    }

    /// A nested dispatch: `parent` set, caused by `cause`.
    async fn nested(&self, call_id: &str, name: &str, cause: u64) -> Value {
        self.call(
            "dispatch",
            json!({ "call_id": call_id, "name": name, "input": { "x": 1 },
                    "parent": "run1", "cause": cause }),
        )
        .await
    }

    /// Stands in for `code.run`'s `tool.call.started`.
    fn script_started(&self) -> u64 {
        let ctx = self.ctx.lock().unwrap().clone().unwrap();
        ctx.emit("test.script.started", json!({})).unwrap()
    }

    fn event(&self, call_id: &str, topic: &str) -> Event {
        self.kernel.flush_log().unwrap();
        pdh_log::Reader::open(&self.path)
            .unwrap()
            .map(Result::unwrap)
            .find(|e: &Event| e.topic == topic && e.payload["call_id"] == call_id)
            .unwrap()
    }
}

/// Answers the next approval request with `approved`, after `delay`.
fn answer_approvals_after(kernel: &Kernel, approved: bool, delay: std::time::Duration) {
    let mut asks = kernel.subscribe("tool.call.approval.requested", 8).unwrap();
    let kernel = kernel.clone();
    tokio::spawn(async move {
        let ask = asks.recv().await.unwrap();
        tokio::time::sleep(delay).await;
        let payload = json!({ "call_id": ask.payload["call_id"], "approved": approved });
        kernel.emit("tool.call.approval.resolved", payload).unwrap();
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn nested_lifecycle_carries_parent_and_cause() {
    let rig = rig().await;
    let cause = rig.script_started();
    let out = rig.nested("run1:1", "t.ok", cause).await;
    assert_eq!(out["status"], "ok", "{out}");
    let requested = rig.event("run1:1", "tool.call.requested");
    assert_eq!(requested.payload["parent"], "run1");
    assert_eq!(requested.cause, Some(cause));
    // No `context.injected`: a nested result goes to the script (phase 6).
    assert_eq!(
        rig.lifecycle("run1:1"),
        [
            "tool.call.requested",
            "tool.call.policy",
            "tool.call.started",
            "tool.call.output",
            "tool.call.finished",
        ]
    );
    // A direct call has no parent.
    rig.dispatch("d1", "t.ok").await;
    assert!(
        rig.event("d1", "tool.call.requested")
            .payload
            .get("parent")
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn nested_approval_carries_parent_and_reports_approval_ms() {
    let rig = rig().await;
    let cause = rig.script_started();
    answer_approvals_after(&rig.kernel, true, std::time::Duration::from_millis(150));
    let out = rig.nested("run1:1", "t.ask", cause).await;
    assert_eq!(out["status"], "ok", "{out}");
    let ask = rig.event("run1:1", "tool.call.approval.requested");
    assert_eq!(ask.payload["parent"], "run1");
    let ms = out["approval_ms"].as_u64().unwrap();
    assert!((150..5000).contains(&ms), "{out}");

    // A nested call that asked nobody waited 0 ms.
    let out = rig.nested("run1:2", "t.ok", cause).await;
    assert_eq!(out["approval_ms"], 0, "{out}");

    // A direct ask's result is unchanged.
    answer_approvals(&rig.kernel, true);
    let out = rig.dispatch("d1", "t.ask").await;
    assert_eq!(out["status"], "ok");
    assert!(out.get("approval_ms").is_none(), "{out}");
    assert!(
        rig.event("d1", "tool.call.approval.requested")
            .payload
            .get("parent")
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn non_callable_nested_calls_are_refused() {
    let rig = rig().await;
    let cause = rig.script_started();
    for (i, name) in ["t.direct", "t.guarded", "code.run"].iter().enumerate() {
        let id = format!("run1:{i}");
        let out = rig.nested(&id, name, cause).await;
        assert_eq!(out["status"], "denied", "{name}: {out}");
        assert!(out["message"].as_str().unwrap().contains(name), "{out}");
        assert_eq!(
            rig.lifecycle(&id),
            ["tool.call.requested", "tool.call.finished"],
            "{name}"
        );
    }

    // Called directly, the same tools behave as before.
    let out = rig.dispatch("d1", "t.direct").await;
    assert_eq!(out["status"], "ok", "{out}");
    answer_approvals(&rig.kernel, true);
    let out = rig.dispatch("d2", "t.guarded").await;
    assert_eq!(out["status"], "ok", "{out}");
    let topics = rig.lifecycle_unchecked("d2");
    assert!(
        topics.contains(&"tool.call.approval.requested".to_owned()),
        "{topics:?}"
    );

    // Excluded by the `callable` config.
    let rig = rig_with_config(json!({ "callable": ["t.ok"] })).await;
    let cause = rig.script_started();
    let out = rig.nested("run1:9", "t.fail", cause).await;
    assert_eq!(out["status"], "denied", "{out}");
    assert_eq!(
        rig.lifecycle("run1:9"),
        ["tool.call.requested", "tool.call.finished"]
    );
    assert_eq!(rig.nested("run1:10", "t.ok", cause).await["status"], "ok");
    let out = rig.dispatch("d3", "t.fail").await;
    assert_eq!(out["message"], "boom", "direct calls ignore `callable`");
}

#[tokio::test(flavor = "multi_thread")]
async fn callable_method_answers() {
    let rig = rig_with_config(json!({ "callable": ["t.*"] })).await;
    let ask = |name: &str| rig.call("callable", json!({ "name": name }));
    assert_eq!(ask("t.ok").await, json!({ "callable": true }));
    for name in ["t.direct", "t.guarded", "code.run", "t.nope"] {
        let out = ask(name).await;
        assert_eq!(out["callable"], false, "{name}: {out}");
        assert!(out["reason"].is_string(), "{name}: {out}");
    }
    let rig = rig_with_config(json!({ "callable": ["t.ok"] })).await;
    let out = rig.call("callable", json!({ "name": "t.fail" })).await;
    assert_eq!(out["callable"], false, "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn catalog_description_lists_callable_tools() {
    async fn catalog(rig: &Rig) -> Vec<String> {
        let specs = rig.call("specs", json!({})).await;
        let run = specs
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "code.run")
            .unwrap()
            .clone();
        let description = run["description"].as_str().unwrap();
        assert!(
            description.starts_with("Run a script.\n\n"),
            "{description}"
        );
        description.lines().skip(2).map(str::to_owned).collect()
    }
    // Every callable tool is also direct: no declarations, one line naming
    // them (ADR 0031 decision 7).
    let rig = rig().await;
    assert_eq!(
        catalog(&rig).await,
        [
            "These direct tools can be called from a script too, with the input their own schema gives: t.ask, t.deny, t.fail, t.ok."
        ]
    );
    // Script-only tools get their declarations.
    let rig = rig_with_config(json!({ "script_only": ["t.ok", "t.ask"] })).await;
    assert_eq!(
        catalog(&rig).await,
        [
            "Tools only a script can call (as `await tools.<name>(input)`):",
            "t.ask(i:any):Promise<any>",
            T_OK_DECL,
            "",
            "These direct tools can be called from a script too, with the input their own schema gives: t.deny, t.fail.",
        ]
    );
    let rig = self::rig().await;
    // Other specs keep their descriptions.
    let specs = rig.call("specs", json!({})).await;
    let ok = specs
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "t.ok")
        .unwrap();
    assert_eq!(ok["description"], "t.ok");

    let rig =
        rig_with_config(json!({ "callable": ["t.ok", "t.fail"], "script_only": ["t.*"] })).await;
    assert_eq!(
        catalog(&rig).await,
        [
            "Tools only a script can call (as `await tools.<name>(input)`):",
            "t.fail(i:any):Promise<any>",
            T_OK_DECL,
        ]
    );
}

/// `!glob` in an agent's tool list excludes (ADR 0031 decision 7).
#[tokio::test(flavor = "multi_thread")]
async fn tool_lists_exclude_with_bang_globs() {
    let rig = rig_with_config(json!({ "tools": ["*", "!t.f*"] })).await;
    let specs = rig.call("specs", json!({})).await;
    let names: Vec<&str> = specs
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(
        names.contains(&"t.ok") && !names.contains(&"t.fail"),
        "{names:?}"
    );
    let out = rig.dispatch("d1", "t.fail").await;
    assert_ne!(
        out["status"], "ok",
        "an excluded tool isn't dispatched: {out}"
    );
}

/// ADR 0031 decision 6: with code mode on, `script_only` tools leave the
/// direct list but stay in the script catalog, and a direct call still
/// works; a listed tool a script can't call stays direct.
#[tokio::test(flavor = "multi_thread")]
async fn script_only_tools_are_offered_only_inside_scripts() {
    let rig =
        rig_with_config(json!({ "callable": ["*"], "script_only": ["t.ok", "t.direct"] })).await;
    let specs = rig.call("specs", json!({})).await;
    let names: Vec<&str> = specs
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(!names.contains(&"t.ok"), "{names:?}");
    assert!(
        names.contains(&"t.direct"),
        "a script can't call it: {names:?}"
    );
    assert!(names.contains(&"t.fail") && names.contains(&"code.run"));
    let run = specs
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "code.run")
        .unwrap();
    assert!(run["description"].as_str().unwrap().contains(T_OK_DECL));
    assert_eq!(
        rig.dispatch("d1", "t.ok").await["status"],
        "ok",
        "still callable"
    );
    let cause = rig.script_started();
    assert_eq!(rig.nested("run1:1", "t.ok", cause).await["status"], "ok");
}

// Code mode (ADR 0030 phase 3): the script on nested approvals, deny-and-stop,
// and the mode's narrower `mode_callable`.

#[tokio::test(flavor = "multi_thread")]
async fn nested_approval_shows_the_parents_script() {
    let rig = rig().await;
    let ctx = rig.ctx.lock().unwrap().clone().unwrap();
    let registry = ctx.inject(&svc("tool-registry@1")).unwrap().unwrap();
    let mut asks = rig
        .kernel
        .subscribe("tool.call.approval.requested", 8)
        .unwrap();
    // The parent stands in for `code.run`: in flight, waiting on its own ask.
    let script = "await tools.t.ask({})";
    let parent = tokio::spawn({
        let registry = Arc::clone(&registry);
        async move {
            let args = json!({ "call_id": "run1", "name": "t.ask", "input": { "script": script } });
            registry.call("dispatch", args).await.unwrap()
        }
    });
    let first = asks.recv().await.unwrap();
    assert_eq!(first.payload["call_id"], "run1");
    assert!(first.payload.get("script").is_none(), "{}", first.payload);
    // Another dispatch with the same call id comes and goes; it must not
    // take the parent's script with it.
    let args = json!({ "call_id": "run1", "name": "t.ok", "input": { "script": "other" } });
    assert_eq!(
        registry.call("dispatch", args).await.unwrap()["status"],
        "ok"
    );
    let cause = rig.script_started();
    let nested = tokio::spawn({
        let registry = Arc::clone(&registry);
        async move {
            let args = json!({ "call_id": "run1:1", "name": "t.ask", "input": {},
                               "parent": "run1", "cause": cause });
            registry.call("dispatch", args).await.unwrap()
        }
    });
    let ask = asks.recv().await.unwrap();
    assert_eq!(ask.payload["call_id"], "run1:1");
    assert_eq!(ask.payload["parent"], "run1");
    assert_eq!(ask.payload["script"], script);
    for id in ["run1:1", "run1"] {
        let payload = json!({ "call_id": id, "approved": true });
        rig.kernel
            .emit("tool.call.approval.resolved", payload)
            .unwrap();
    }
    assert_eq!(nested.await.unwrap()["status"], "ok");
    assert_eq!(parent.await.unwrap()["status"], "ok");

    // Once the parent has finished there is no script to show.
    answer_approvals(&rig.kernel, true);
    rig.nested("run1:2", "t.ask", cause).await;
    let ask = rig.event("run1:2", "tool.call.approval.requested");
    assert!(ask.payload.get("script").is_none(), "{}", ask.payload);
}

/// hook@1 whose `before` holds every call with a `script` input until
/// `open` gets a permit, telling `entered` when one arrives.
struct ScriptGate {
    entered: tokio::sync::mpsc::UnboundedSender<String>,
    open: Arc<tokio::sync::Semaphore>,
}

impl ServiceObj for ScriptGate {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            if let ("before", Some(script)) = (method, args["call"]["input"]["script"].as_str()) {
                self.entered.send(script.to_owned()).unwrap();
                self.open.acquire().await.unwrap().forget();
            }
            Ok(json!({}))
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nested_approval_shows_the_oldest_running_parents_script() {
    let (entered_tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
    let open = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = Arc::new(ScriptGate {
        entered: entered_tx,
        open: Arc::clone(&open),
    });
    let hooks = FnPlugin(
        Manifest::new("test.gate", "1").provides(svc("hook@1")),
        Box::new(move |ctx| {
            ctx.provide(svc("hook@1"), Arc::clone(&gate) as Arc<dyn ServiceObj>)?;
            Ok(())
        }),
    );
    let rig = rig_with(vec![Arc::new(hooks)]).await;
    let ctx = rig.ctx.lock().unwrap().clone().unwrap();
    let registry = ctx.inject(&svc("tool-registry@1")).unwrap().unwrap();
    // The parent, then a duplicate under the same call id; both stay running.
    let mut running = Vec::new();
    for script in ["the parent", "a duplicate"] {
        let registry = Arc::clone(&registry);
        running.push(tokio::spawn(async move {
            let args = json!({ "call_id": "run1", "name": "t.ok", "input": { "script": script } });
            registry.call("dispatch", args).await.unwrap()
        }));
        assert_eq!(entered.recv().await.unwrap(), script);
    }
    let mut asks = rig
        .kernel
        .subscribe("tool.call.approval.requested", 8)
        .unwrap();
    let cause = rig.script_started();
    let nested = tokio::spawn({
        let registry = Arc::clone(&registry);
        async move {
            let args = json!({ "call_id": "run1:1", "name": "t.ask", "input": {},
                               "parent": "run1", "cause": cause });
            registry.call("dispatch", args).await.unwrap()
        }
    });
    let ask = asks.recv().await.unwrap();
    assert_eq!(ask.payload["call_id"], "run1:1");
    assert_eq!(ask.payload["script"], "the parent", "{}", ask.payload);
    let payload = json!({ "call_id": "run1:1", "approved": true });
    rig.kernel
        .emit("tool.call.approval.resolved", payload)
        .unwrap();
    assert_eq!(nested.await.unwrap()["status"], "ok");
    open.add_permits(2);
    for call in running {
        assert_eq!(call.await.unwrap()["status"], "ok");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deny_and_stop_finishes_denied_with_stop() {
    let rig = rig().await;
    let cause = rig.script_started();
    let mut asks = rig
        .kernel
        .subscribe("tool.call.approval.requested", 8)
        .unwrap();
    let kernel = rig.kernel.clone();
    tokio::spawn(async move {
        let ask = asks.recv().await.unwrap();
        let payload = json!({ "call_id": ask.payload["call_id"], "approved": false, "stop": true });
        kernel.emit("tool.call.approval.resolved", payload).unwrap();
    });
    let out = rig.nested("run1:1", "t.ask", cause).await;
    assert_eq!(out["status"], "denied", "{out}");
    assert_eq!(out["stop"], true, "{out}");
    let finished = rig.finished("run1:1");
    assert_eq!(finished["status"], "denied");
    assert_eq!(finished["stop"], true, "{finished}");

    // A plain deny has no `stop`.
    answer_approvals(&rig.kernel, false);
    let out = rig.nested("run1:2", "t.ask", cause).await;
    assert_eq!(out["status"], "denied", "{out}");
    assert!(out.get("stop").is_none(), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn mode_callable_narrows_the_catalog_and_nested_calls() {
    let rig = rig_with_config(json!({ "mode_callable": ["t.ok"], "script_only": ["t.*"] })).await;
    let cause = rig.script_started();
    let out = rig.nested("run1:1", "t.fail", cause).await;
    assert_eq!(out["status"], "denied", "{out}");
    assert_eq!(
        out["message"],
        "t.fail can't be called from a script in this mode"
    );
    assert_eq!(rig.nested("run1:2", "t.ok", cause).await["status"], "ok");
    let specs = rig.call("specs", json!({})).await;
    let run = specs
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "code.run")
        .unwrap();
    let lines: Vec<&str> = run["description"]
        .as_str()
        .unwrap()
        .lines()
        .skip(3)
        .collect();
    // Only t.ok is callable in this mode; the other script-only tools are
    // neither declared nor hidden (a script can't call them).
    assert_eq!(lines, [T_OK_DECL]);
    let out = rig.call("callable", json!({ "name": "t.fail" })).await;
    assert_eq!(out["callable"], false, "{out}");
}

// Code mode (ADR 0030 phase 6): replaying a code-mode session.

impl Rig {
    fn events(&self) -> Vec<Event> {
        self.kernel.flush_log().unwrap();
        pdh_log::Reader::open(&self.path)
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }
}

fn recorded(
    call_id: &str,
    name: &str,
    input: Value,
    output: Value,
    parent: Option<usize>,
) -> RecordedCall {
    RecordedCall {
        call_id: call_id.into(),
        name: name.into(),
        input,
        result: json!({ "status": "ok", "output": output }),
        parent,
        nested: parent.is_some(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nested_recordings_of_a_diverged_code_run_never_answer_a_direct_call() {
    let rig = rig_replaying(vec![
        recorded(
            "run1",
            "code.run",
            json!({ "script": "return (await tools.t.ok({ x: 1 })).echo;" }),
            json!({ "ok": true, "value": { "x": 1 } }),
            None,
        ),
        recorded(
            "run1:1",
            "t.ok",
            json!({ "x": 1 }),
            json!({ "echo": { "x": 1 } }),
            Some(0),
        ),
        recorded(
            "d1",
            "t.ok",
            json!({ "x": 2 }),
            json!({ "echo": { "x": 2 } }),
            None,
        ),
    ])
    .await;
    // A different script: the code.run diverges, its recording stays unused.
    let out = rig
        .call(
            "dispatch",
            json!({ "call_id": "run1", "name": "code.run", "input": { "script": "return 2;" } }),
        )
        .await;
    assert_eq!(out["status"], "error", "{out}");
    assert_eq!(rig.finished("run1")["diverged"], true);

    let out = rig
        .call(
            "dispatch",
            json!({ "call_id": "d1", "name": "t.ok", "input": { "x": 2 } }),
        )
        .await;
    assert_eq!(
        out,
        json!({ "status": "ok", "replayed": true, "output": { "echo": { "x": 2 } } })
    );

    // Same input as the nested recording, but a direct call: it diverges.
    let out = rig.dispatch("d2", "t.ok").await;
    assert_eq!(out["status"], "error", "{out}");
    assert_eq!(rig.finished("d2")["diverged"], true);

    // A nested dispatch can still use the nested recording.
    let out = rig
        .call(
            "dispatch",
            json!({ "call_id": "run2:1", "name": "t.ok", "input": { "x": 1 }, "parent": "run2" }),
        )
        .await;
    assert_eq!(out["status"], "ok", "{out}");
    assert_eq!(out["output"], json!({ "echo": { "x": 1 } }), "{out}");
    assert!(rig.finished("run2:1").get("diverged").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nested_recording_with_no_parent_never_answers_a_direct_call() {
    // A recording can be nested and link to no parent (its parent isn't a
    // code.run, or it couldn't be linked): the helper sets nested = parent.is_some(),
    // so build the recording and set the flag directly.
    let mut orphan = recorded(
        "orphan",
        "t.ok",
        json!({ "x": 3 }),
        json!({ "echo": { "x": 3 } }),
        None,
    );
    orphan.nested = true;
    let rig = rig_replaying(vec![orphan]).await;

    // The same input, direct: it diverges rather than taking the nested result.
    let out = rig
        .call(
            "dispatch",
            json!({ "call_id": "d", "name": "t.ok", "input": { "x": 3 } }),
        )
        .await;
    assert_eq!(out["status"], "error", "{out}");
    assert_eq!(rig.finished("d")["diverged"], true);

    // A nested dispatch still answers it.
    let out = rig
        .call(
            "dispatch",
            json!({ "call_id": "d:1", "name": "t.ok", "input": { "x": 3 }, "parent": "run" }),
        )
        .await;
    assert_eq!(out["status"], "ok", "{out}");
    assert_eq!(out["output"], json!({ "echo": { "x": 3 } }), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn replayed_code_run_uses_up_its_nested_calls() {
    let script = json!({ "script": "return (await tools.t.ok({ x: 1 })).echo;" });
    let rig = rig_replaying(vec![
        recorded(
            "run1",
            "code.run",
            script.clone(),
            json!({ "ok": true, "value": { "x": 1 } }),
            None,
        ),
        recorded(
            "run1:1",
            "t.ok",
            json!({ "x": 1 }),
            json!({ "echo": { "x": 1 } }),
            Some(0),
        ),
        recorded(
            "d1",
            "t.ok",
            json!({ "x": 1 }),
            json!({ "echo": { "x": 1, "extra": 2 } }),
            None,
        ),
    ])
    .await;
    let out = rig
        .call(
            "dispatch",
            json!({ "call_id": "run1", "name": "code.run", "input": script }),
        )
        .await;
    assert_eq!(
        out,
        json!({ "status": "ok", "replayed": true, "output": { "ok": true, "value": { "x": 1 } } })
    );
    let events = rig.events();
    assert!(
        !events
            .iter()
            .any(|e| e.topic == "tool.call.requested" && e.payload["call_id"] == "run1:1"),
        "the script isn't run again"
    );
    assert!(
        events
            .iter()
            .any(|e| e.topic == "context.injected" && e.payload["call_id"] == "run1"),
        "code.run's own result enters the context"
    );

    // The direct call gets its own recording, not the script's nested one.
    let out = rig.dispatch("d1", "t.ok").await;
    assert_eq!(
        out,
        json!({ "status": "ok", "replayed": true, "output": { "echo": { "x": 1, "extra": 2 } } })
    );
    let finished = rig.finished("d1");
    assert_eq!(finished["replayed"], true, "{finished}");
    assert!(finished.get("diverged").is_none(), "{finished}");

    // Every recording is used now: another call diverges.
    let out = rig.dispatch("d2", "t.ok").await;
    assert_eq!(out["status"], "error", "{out}");
    assert_eq!(rig.finished("d2")["diverged"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn recorded_calls_link_nested_calls_to_their_code_run() {
    let rig = rig().await;
    let dispatch = |call_id: &str, name: &str, parent: Option<&str>| {
        let mut args = json!({ "call_id": call_id, "name": name, "input": { "x": 1 } });
        if let Some(parent) = parent {
            args["parent"] = json!(parent);
        }
        rig.call("dispatch", args)
    };
    // Turn 1: a script and its nested call, a direct call, and a call whose
    // parent isn't a `code.run`.
    dispatch("run1", "code.run", None).await;
    dispatch("run1:1", "t.ok", Some("run1")).await;
    dispatch("d1", "t.ok", None).await;
    dispatch("d1:1", "t.ok", Some("d1")).await;
    // Turn 2 reuses the call id `run1`.
    dispatch("run1", "code.run", None).await;
    dispatch("run1:1", "t.ok", Some("run1")).await;
    dispatch("run1:2", "t.ok", Some("run1")).await;

    let calls = recorded_calls(&rig.events());
    let links: Vec<(&str, Option<usize>)> = calls
        .iter()
        .map(|c| (c.call_id.as_str(), c.parent))
        .collect();
    let nested: Vec<bool> = calls.iter().map(|c| c.nested).collect();
    assert_eq!(nested, [false, true, false, true, false, true, true]);
    assert_eq!(
        links,
        [
            ("run1", None),
            ("run1:1", Some(0)),
            ("d1", None),
            ("d1:1", None),
            ("run1", None),
            ("run1:1", Some(4)),
            ("run1:2", Some(4)),
        ]
    );
    assert_eq!(calls[1].name, "t.ok");
    assert_eq!(calls[1].input, json!({ "x": 1 }));
    assert_eq!(calls[1].result["status"], "ok");
}
