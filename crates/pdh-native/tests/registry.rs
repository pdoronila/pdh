//! Tool-call lifecycle through the registry, with native stand-ins for the
//! policy and the tool provider.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use pdh_kernel::{
    BoxError, BoxFuture, Context, Event, Kernel, KernelBuilder, Manifest, Plugin, ServiceError,
    ServiceName, ServiceObj,
};
use pdh_native::{ToolRegistry, collections};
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

/// Tool provider: emits one output chunk caused by `cause`, then succeeds,
/// except `t.fail`, which reports an error.
fn tools() -> Arc<dyn Plugin> {
    Arc::new(FnPlugin(
        Manifest::new("test.tools", "1").provides(svc("tool@1")),
        Box::new(|ctx| {
            let service = FnService(ctx.clone(), |ctx, method, args| match method {
                "specs" => Ok(json!(
                    ["t.ok", "t.fail", "t.deny", "t.ask"]
                        .map(|n| json!({ "name": n, "description": n, "input_schema": {} }))
                )),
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
    kernel.mount(Arc::new(ToolRegistry::new())).await.unwrap();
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
