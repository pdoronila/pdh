//! Runs one script in a fresh QuickJS runtime (ADR 0030, decisions 1 and 5).
//!
//! The context has no `Date`, `Performance`, `Math.random`, timers,
//! `fetch` or module loader; a script sees only `tools` and `console`.
//! `tools.<name>(input)` returns a promise and queues a dispatch; the driver
//! (`run`) runs JS until it is idle, starts queued dispatches up to
//! `parallel`, awaits the next one to finish, settles its promise, and goes
//! round again until the script's own promise settles.
//!
//! Stopping: QuickJS calls the interrupt handler periodically while JS runs;
//! it stops the script once `max_calls` was exceeded or the deadline (on the
//! monotonic clock) passed. A nested call's `approval_ms` moves the deadline
//! back, so time spent waiting for a human doesn't count. While the script
//! awaits a dispatch no JS runs, so the deadline is checked again when it
//! returns.
//!
//! A dispatch result with `stop: true` (the human chose "deny and stop")
//! ends the script with a `stopped` error instead of rejecting its promise;
//! the other in-flight dispatches are dropped, and the registry logs each
//! one cancelled.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::{Duration, Instant};

use rquickjs::context::EvalOptions;
use rquickjs::context::intrinsic::{
    Eval, Json, MapSet, Promise as PromiseIntrinsic, Proxy, RegExp, RegExpCompiler, TypedArrays,
    WeakRef,
};
use rquickjs::promise::PromiseState;
use rquickjs::{Context, Ctx, Function, Persistent, Promise, Runtime, Value};
use serde_json::{Value as Json_, json};

use crate::config::Config;
use crate::names;
use crate::outcome::{Call, Kind, Outcome, ScriptError};

/// What the plugin uses to reach `tool-registry@1.dispatch`: the call's
/// args in, the registry's JSON result (or the host's error) out.
pub type Dispatch = Rc<dyn Fn(Json_) -> Pin<Box<dyn Future<Output = Result<String, String>>>>>;

/// The QuickJS heap cap, under the manifest's `memory_mb = 256` so the
/// plugin's own allocations (results, logs) still fit.
const HEAP_BYTES: usize = 192 * 1024 * 1024;
/// QuickJS's stack check, for native builds (the host-target tests). Under
/// `__wasi__` QuickJS-ng ignores it (`update_stack_limit` forces no limit),
/// so in the plugin runaway recursion hits wasmtime's native stack cap: the
/// call traps, the host fails the invoke and discards the instance, and the
/// next call gets a fresh one (ADR 0030 open questions).
const STACK_BYTES: usize = 32 * 1024;

const PRELUDE: &str = r#"(() => {
  const call = globalThis.__pdh_call, log = globalThis.__pdh_log;
  delete globalThis.__pdh_call;
  delete globalThis.__pdh_log;
  delete Math.random;
  const show = (v) => {
    if (typeof v === "string") return v;
    try { const s = JSON.stringify(v); return s === undefined ? String(v) : s; }
    catch (_) { return String(v); }
  };
  const write = (...args) => log(args.map(show).join(" "));
  Object.defineProperty(globalThis, "console", {
    value: Object.freeze({ log: write, info: write, warn: write, error: write, debug: write }),
  });
  const tool = (path) => new Proxy(function () {}, {
    get: (_, key) => typeof key === "string" && key !== "then"
      ? tool(path === "" ? key : path + "." + key)
      : undefined,
    apply: (_, __, args) => call(path, JSON.stringify(args[0] === undefined ? {} : args[0])),
  });
  Object.defineProperty(globalThis, "tools", { value: tool("") });
})();"#;

/// A queued dispatch.
struct Request {
    id: usize,
    call_id: String,
    name: String,
    input: Json_,
}

type Settlers = (Persistent<Function<'static>>, Persistent<Function<'static>>);

/// State the JS-facing functions and the driver share. Never borrowed
/// across a call into JS.
struct Shared {
    parent: String,
    max_calls: usize,
    made: usize,
    queue: VecDeque<Request>,
    pending: HashMap<usize, Settlers>,
    calls: Vec<Call>,
    logs: Vec<String>,
}

/// What the interrupt handler reads.
struct Limits {
    stop: Cell<Option<Kind>>,
    deadline: Cell<Instant>,
}

impl Limits {
    fn check(&self) -> Option<Kind> {
        if self.stop.get().is_none() && Instant::now() > self.deadline.get() {
            self.stop.set(Some(Kind::Timeout));
        }
        self.stop.get()
    }
}

struct Engine {
    shared: Rc<RefCell<Shared>>,
    limits: Rc<Limits>,
    top: Option<Persistent<Promise<'static>>>,
    config: Config,
    timeout: Duration,
    context: Context,
    runtime: Runtime,
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Every handle into the heap goes before the runtime does.
        let top = self.top.take();
        let pending = std::mem::take(&mut self.shared.borrow_mut().pending);
        self.context.with(|_| {
            drop(top);
            drop(pending);
        });
        self.runtime.run_gc();
    }
}

fn js_err(e: rquickjs::Error) -> ScriptError {
    ScriptError::new(Kind::Runtime, format!("engine: {e}"))
}

/// Runs `script` as the body of an async function (so it may `await` and
/// `return` its value) and returns its outcome.
pub async fn run(
    script: &str,
    parent: &str,
    config: &Config,
    timeout: Duration,
    dispatch: Dispatch,
) -> Outcome {
    let mut engine = match Engine::new(parent, config, timeout) {
        Ok(engine) => engine,
        Err(e) => {
            return Outcome {
                result: Err(e),
                logs: vec![],
                calls: vec![],
            };
        }
    };
    let result = engine.drive(script, dispatch).await;
    let mut shared = engine.shared.borrow_mut();
    for call in &mut shared.calls {
        if call.status == "pending" {
            call.status = "cancelled".into();
        }
    }
    Outcome {
        result,
        logs: std::mem::take(&mut shared.logs),
        calls: std::mem::take(&mut shared.calls),
    }
}

impl Engine {
    fn new(parent: &str, config: &Config, timeout: Duration) -> Result<Engine, ScriptError> {
        let runtime = Runtime::new().map_err(js_err)?;
        runtime.set_memory_limit(HEAP_BYTES);
        runtime.set_max_stack_size(STACK_BYTES);
        let limits = Rc::new(Limits {
            stop: Cell::new(None),
            deadline: Cell::new(Instant::now() + timeout),
        });
        let handler = Rc::clone(&limits);
        runtime.set_interrupt_handler(Some(Box::new(move || handler.check().is_some())));
        // No Date, no Performance: a script can't read the clock.
        let context = Context::custom::<(
            Eval,
            RegExpCompiler,
            RegExp,
            Json,
            Proxy,
            MapSet,
            TypedArrays,
            PromiseIntrinsic,
            WeakRef,
        )>(&runtime)
        .map_err(js_err)?;
        let shared = Rc::new(RefCell::new(Shared {
            parent: parent.to_owned(),
            max_calls: config.max_calls,
            made: 0,
            queue: VecDeque::new(),
            pending: HashMap::new(),
            calls: Vec::new(),
            logs: Vec::new(),
        }));
        context.with(|ctx| install(&ctx, &shared, &limits))?;
        Ok(Engine {
            shared,
            limits,
            top: None,
            config: config.clone(),
            timeout,
            context,
            runtime,
        })
    }

    fn stopped(&self, kind: Kind) -> ScriptError {
        let message = match kind {
            Kind::Timeout => format!(
                "the script ran past its {} s deadline (time waiting for approvals doesn't count)",
                self.timeout.as_secs_f64()
            ),
            Kind::MaxCalls => format!(
                "the script tried more than {} tool calls (max_calls)",
                self.config.max_calls
            ),
            _ => "the script was stopped".into(),
        };
        ScriptError::new(kind, message)
    }

    /// Runs JS jobs until none is left (or the script is stopped).
    fn run_jobs(&self) -> Result<(), ScriptError> {
        loop {
            match self.runtime.execute_pending_job() {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                // Only an uncatchable error (the interrupt) escapes a job.
                Err(e) => {
                    let thrown = e.0.with(|ctx| describe(&ctx, ctx.catch(), false));
                    return Err(match self.limits.check() {
                        Some(kind) => self.stopped(kind),
                        None => thrown,
                    });
                }
            }
            if let Some(kind) = self.limits.check() {
                return Err(self.stopped(kind));
            }
        }
    }

    async fn drive(&mut self, script: &str, dispatch: Dispatch) -> Result<Json_, ScriptError> {
        // The body goes on the wrapper's first line, so its line numbers
        // are the script's.
        let source = format!("(async () => {{{script}\n}})()");
        let top = self.context.with(|ctx| {
            let mut options = EvalOptions::default();
            options.strict = false;
            options.backtrace_barrier = true;
            options.filename = Some(crate::SCRIPT_FILE.into());
            match ctx.eval_with_options::<Value, _>(source, options) {
                Ok(v) => v
                    .into_promise()
                    .map(|p| Persistent::save(&ctx, p))
                    .ok_or_else(|| {
                        ScriptError::new(Kind::Runtime, "the script is not a function body")
                    }),
                Err(rquickjs::Error::Exception) => Err(describe(&ctx, ctx.catch(), true)),
                Err(e) => Err(js_err(e)),
            }
        });
        let top = match top {
            Ok(top) => top,
            Err(e) => return Err(self.limits.check().map_or(e, |kind| self.stopped(kind))),
        };
        self.top = Some(top.clone());

        type InFlight = Pin<Box<dyn Future<Output = (usize, Result<String, String>)>>>;
        let mut in_flight: Vec<InFlight> = Vec::new();
        loop {
            self.run_jobs()?;
            if let Some(kind) = self.limits.check() {
                return Err(self.stopped(kind));
            }
            let settled = self.context.with(|ctx| {
                let promise = top.clone().restore(&ctx).map_err(js_err)?;
                match promise.state() {
                    PromiseState::Pending => Ok(None),
                    PromiseState::Resolved => {
                        let value: Value = promise
                            .result()
                            .unwrap_or(Ok(Value::new_undefined(ctx.clone())))
                            .map_err(js_err)?;
                        to_json(&ctx, value).map(Some)
                    }
                    PromiseState::Rejected => {
                        let reason = match promise.result::<Value>() {
                            Some(Err(rquickjs::Error::Exception)) => ctx.catch(),
                            Some(Ok(v)) => v,
                            Some(Err(e)) => return Err(js_err(e)),
                            None => Value::new_undefined(ctx.clone()),
                        };
                        Err(describe(&ctx, reason, false))
                    }
                }
            })?;
            if let Some(value) = settled {
                return Ok(value);
            }
            while in_flight.len() < self.config.parallel {
                let Some(request) = self.shared.borrow_mut().queue.pop_front() else {
                    break;
                };
                let args = json!({
                    "call_id": request.call_id,
                    "name": request.name,
                    "input": request.input,
                    "parent": self.shared.borrow().parent,
                });
                self.shared.borrow_mut().calls.push(Call {
                    call_id: request.call_id,
                    name: request.name,
                    status: "pending".into(),
                });
                let call = dispatch(args);
                let id = request.id;
                in_flight.push(Box::pin(async move { (id, call.await) }));
            }
            if in_flight.is_empty() {
                return Err(ScriptError::new(
                    Kind::Runtime,
                    "the script is waiting on a promise that nothing will settle",
                ));
            }
            let (id, result) = std::future::poll_fn(|cx| {
                for i in 0..in_flight.len() {
                    if let Poll::Ready(out) = in_flight[i].as_mut().poll(cx) {
                        drop(in_flight.swap_remove(i));
                        return Poll::Ready(out);
                    }
                }
                Poll::Pending
            })
            .await;
            self.settle(id, result)?;
        }
    }

    /// A dispatch finished: record its status, give back the approval wait,
    /// and resolve its promise with the output or reject it with
    /// `{status, message}`. A `stop: true` result ends the script instead.
    fn settle(&self, id: usize, result: Result<String, String>) -> Result<(), ScriptError> {
        let result: Json_ = match result {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(
                |_| json!({ "status": "error", "message": "tool-registry returned something that isn't JSON" }),
            ),
            Err(message) => json!({ "status": "error", "message": message }),
        };
        let status = result["status"].as_str().unwrap_or("error").to_owned();
        if let Some(ms) = result["approval_ms"].as_u64().filter(|ms| *ms > 0) {
            let limits = &self.limits;
            limits
                .deadline
                .set(limits.deadline.get() + Duration::from_millis(ms));
        }
        let settlers = {
            let mut shared = self.shared.borrow_mut();
            let call_id = names::call_id(&shared.parent, id);
            if let Some(call) = shared.calls.iter_mut().find(|c| c.call_id == call_id) {
                call.status.clone_from(&status);
            }
            if result["stop"] == true {
                // Its settlers stay in `pending`; the engine drops them.
                return Err(ScriptError::new(Kind::Stopped, "stopped by the user"));
            }
            shared.pending.remove(&id)
        };
        let Some((resolve, reject)) = settlers else {
            return Ok(());
        };
        self.context.with(|ctx| {
            let (resolve, reject) = (
                resolve.restore(&ctx).map_err(js_err)?,
                reject.restore(&ctx).map_err(js_err)?,
            );
            if status == "ok" {
                let output = result.get("output").cloned().unwrap_or(Json_::Null);
                let value = ctx.json_parse(output.to_string()).map_err(js_err)?;
                resolve.call::<_, ()>((value,)).map_err(js_err)
            } else {
                let message = match &result["message"] {
                    Json_::String(s) => s.clone(),
                    Json_::Null => format!("the call finished {status}"),
                    other => other.to_string(),
                };
                let reason = ctx
                    .json_parse(json!({ "status": status, "message": message }).to_string())
                    .map_err(js_err)?;
                reject.call::<_, ()>((reason,)).map_err(js_err)
            }
        })
    }
}

/// Defines `__pdh_call` and `__pdh_log`, then runs the prelude, which hides
/// them behind `tools` and `console`.
fn install<'js>(
    ctx: &Ctx<'js>,
    shared: &Rc<RefCell<Shared>>,
    limits: &Rc<Limits>,
) -> Result<(), ScriptError> {
    let globals = ctx.globals();
    let state = Rc::clone(shared);
    let stop = Rc::clone(limits);
    let call = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, path: String, input: String| -> rquickjs::Result<Promise<'js>> {
            let (promise, resolve, reject) = ctx.promise()?;
            let refuse = |message: String| -> rquickjs::Result<Promise<'js>> {
                let reason =
                    ctx.json_parse(json!({ "status": "error", "message": message }).to_string())?;
                reject.call::<_, ()>((reason,))?;
                Ok(promise.clone())
            };
            let name = match names::tool_name(&path) {
                Ok(name) => name,
                Err(message) => return refuse(message),
            };
            let mut shared = state.borrow_mut();
            if shared.made >= shared.max_calls {
                stop.stop.set(Some(Kind::MaxCalls));
                let max = shared.max_calls;
                drop(shared);
                return refuse(format!("max_calls ({max}) reached"));
            }
            shared.made += 1;
            let id = shared.made;
            let call_id = names::call_id(&shared.parent, id);
            shared.queue.push_back(Request {
                id,
                call_id,
                name,
                input: serde_json::from_str(&input).unwrap_or(Json_::Null),
            });
            shared.pending.insert(
                id,
                (
                    Persistent::save(&ctx, resolve),
                    Persistent::save(&ctx, reject.clone()),
                ),
            );
            Ok(promise)
        },
    )
    .map_err(js_err)?;
    let state = Rc::clone(shared);
    let log = Function::new(ctx.clone(), move |line: String| {
        state.borrow_mut().logs.push(line);
    })
    .map_err(js_err)?;
    globals.set("__pdh_call", call).map_err(js_err)?;
    globals.set("__pdh_log", log).map_err(js_err)?;
    let mut options = EvalOptions::default();
    options.filename = Some("prelude".into());
    ctx.eval_with_options::<(), _>(PRELUDE, options)
        .map_err(|_| describe(ctx, ctx.catch(), false))
}

/// The script's value as JSON (`undefined` is `null`).
fn to_json<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Json_, ScriptError> {
    match ctx.json_stringify(value) {
        Ok(Some(text)) => {
            let text = text.to_string().map_err(js_err)?;
            serde_json::from_str(&text).map_err(|e| ScriptError::new(Kind::Runtime, e.to_string()))
        }
        Ok(None) => Ok(Json_::Null),
        Err(rquickjs::Error::Exception) => {
            let e = describe(ctx, ctx.catch(), false);
            Err(ScriptError::new(
                Kind::Runtime,
                format!("the script's value isn't JSON: {}", e.message),
            ))
        }
        Err(e) => Err(js_err(e)),
    }
}

/// A thrown value as an error: `Name: message` and its line for an Error,
/// its JSON (or `String(v)`) otherwise. `compiling` marks a SyntaxError
/// from compiling the script itself as `syntax`.
fn describe<'js>(ctx: &Ctx<'js>, thrown: Value<'js>, compiling: bool) -> ScriptError {
    if thrown.is_error()
        && let Some(obj) = thrown.as_object()
    {
        let get = |key: &str| obj.get::<_, Option<String>>(key).ok().flatten();
        let name = get("name").unwrap_or_else(|| "Error".into());
        let message = get("message").unwrap_or_default();
        let line_number = obj.get::<_, Option<i64>>("lineNumber").ok().flatten();
        let kind = if compiling && name == "SyntaxError" {
            Kind::Syntax
        } else {
            Kind::Runtime
        };
        return ScriptError {
            kind,
            message: format!("{name}: {message}"),
            line: names::error_line(line_number, get("stack").as_deref()),
        };
    }
    let message = match ctx.json_stringify(thrown) {
        Ok(Some(text)) => text.to_string().unwrap_or_default(),
        Ok(None) => "undefined".into(),
        Err(_) => {
            let _ = ctx.catch();
            "a value that isn't JSON".into()
        }
    };
    ScriptError::new(Kind::Runtime, format!("uncaught: {message}"))
}
