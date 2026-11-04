use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use pdh_kernel::{BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceObj};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::svc;

/// `tool-registry@1`: the one path every tool call takes.
///
/// `dispatch` logs `tool.call.requested` → `tool.call.policy` →
/// (`tool.call.approval.requested` … `tool.call.approval.resolved`) →
/// `tool.call.started` → `tool.call.output`* → `tool.call.finished` →
/// `context.injected`, all sharing a `call_id`, each caused by the one before.
pub struct ToolRegistry {
    manifest: Manifest,
    replay: Option<Recording>,
}

/// Recorded calls, each with whether replay has used it yet.
type Recording = Arc<Mutex<Vec<(RecordedCall, bool)>>>;

/// A tool call and its result, as recorded in an earlier session.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedCall {
    pub name: String,
    pub input: Value,
    /// `{status, output | message}` as `dispatch` returned it.
    pub result: Value,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            manifest: Manifest::new("pdh.tool-registry", env!("CARGO_PKG_VERSION"))
                .provides(svc("tool-registry@1"))
                .requires(svc("policy@1"))
                .optionally(svc("tool@1")),
            replay: None,
        }
    }

    /// Replay mode: `dispatch` answers from `recorded` instead of running
    /// tools (or asking policy). Each recorded call is used once, matched by
    /// tool name and input; a call that was never recorded gets an error
    /// result marked `diverged`. The lifecycle is still logged, marked
    /// `replayed`.
    pub fn replaying(recorded: Vec<RecordedCall>) -> Self {
        let mut registry = Self::new();
        registry.replay = Some(Arc::new(Mutex::new(
            recorded.into_iter().map(|r| (r, false)).collect(),
        )));
        registry
    }
}

/// The tool calls of a session log (hydrated), with their results.
pub fn recorded_calls(events: &[pdh_kernel::Event]) -> Vec<RecordedCall> {
    let mut out = Vec::new();
    for requested in events.iter().filter(|e| e.topic == "tool.call.requested") {
        let call_id = &requested.payload["call_id"];
        let Some(finished) = events.iter().find(|e| {
            e.seq > requested.seq
                && e.topic == "tool.call.finished"
                && &e.payload["call_id"] == call_id
        }) else {
            continue;
        };
        let p = &finished.payload;
        let mut result = json!({ "status": p["status"] });
        for key in ["output", "message"] {
            if let Some(v) = p.get(key).filter(|v| !v.is_null()) {
                result[key] = v.clone();
            }
        }
        out.push(RecordedCall {
            name: requested.payload["name"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            input: requested.payload["input"].clone(),
            result,
        });
    }
    out
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Approvals waiting for a `tool.call.approval.resolved`, by call id.
type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<(bool, u64)>>>>;

impl Plugin for ToolRegistry {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let pending: Pending = Arc::default();
        let waiting = Arc::clone(&pending);
        ctx.on("tool.call.approval.resolved", move |event| {
            let waiting = Arc::clone(&waiting);
            async move {
                let Some(call_id) = event.payload["call_id"].as_str() else {
                    return;
                };
                let approved = event.payload["approved"].as_bool().unwrap_or(false);
                let tx = waiting
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(call_id);
                if let Some(tx) = tx {
                    let _ = tx.send((approved, event.seq));
                }
            }
        })?;
        let service = Arc::new(Registry {
            ctx: ctx.clone(),
            pending,
            replay: self.replay.clone(),
        });
        ctx.provide(svc("tool-registry@1"), service)?;
        Ok(())
    }
}

struct Registry {
    ctx: Context,
    pending: Pending,
    replay: Option<Recording>,
}

impl ServiceObj for Registry {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "specs" => Ok(Value::Array(
                    self.specs().await?.into_iter().map(|(_, s)| s).collect(),
                )),
                "dispatch" => self.dispatch(args).await,
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

/// Closes a tool call with `status: "cancelled"` if `dispatch` is dropped
/// before it finishes (a cancelled turn aborts the loop's call mid-flight).
struct Unfinished {
    ctx: Context,
    call_id: String,
    name: String,
    /// Seq of the call's latest lifecycle event (the cause of `finished`).
    last: std::sync::atomic::AtomicU64,
    armed: std::sync::atomic::AtomicBool,
}

impl Unfinished {
    fn at(&self, seq: u64) {
        self.last.store(seq, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if !self.armed.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let cause = self.last.load(std::sync::atomic::Ordering::SeqCst);
        let payload = json!({
            "call_id": self.call_id,
            "name": self.name,
            "status": "cancelled",
            "message": "cancelled by the user",
        });
        if let Err(error) = self.ctx.emit_caused("tool.call.finished", payload, cause) {
            tracing::warn!(%error, "could not record a cancelled tool call");
        }
    }
}

fn kernel_err(e: pdh_kernel::KernelError) -> ServiceError {
    ServiceError::Failed(e.to_string())
}

impl Registry {
    /// Every provider's specs, tagged with the provider's index.
    async fn specs(&self) -> Result<Vec<(usize, Value)>, ServiceError> {
        let providers = self.ctx.inject_all(&svc("tool@1")).map_err(kernel_err)?;
        let mut out = Vec::new();
        for (i, provider) in providers.iter().enumerate() {
            match provider.call("specs", json!({})).await {
                Ok(Value::Array(specs)) => out.extend(specs.into_iter().map(|s| (i, s))),
                Ok(other) => tracing::warn!(?other, "tool provider returned non-list specs"),
                Err(error) => tracing::warn!(%error, "tool provider failed to list specs"),
            }
        }
        Ok(out)
    }

    fn emit(&self, topic: &str, payload: Value, cause: Option<u64>) -> Result<u64, ServiceError> {
        match cause {
            Some(cause) => self.ctx.emit_caused(topic, payload, cause),
            None => self.ctx.emit(topic, payload),
        }
        .map_err(kernel_err)
    }

    async fn dispatch(&self, args: Value) -> Result<Value, ServiceError> {
        let field = |name: &str| {
            args[name]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| ServiceError::Failed(format!("dispatch needs a string `{name}`")))
        };
        let (call_id, name) = (field("call_id")?, field("name")?);
        let input = args.get("input").cloned().unwrap_or(Value::Null);
        let call = json!({ "call_id": call_id, "name": name, "input": input });

        let requested = self.emit("tool.call.requested", call.clone(), args["cause"].as_u64())?;
        // If this future is dropped before `finish` (the turn was cancelled),
        // the guard still closes the call in the log.
        let unfinished = Unfinished {
            ctx: self.ctx.clone(),
            call_id: call_id.clone(),
            name: name.clone(),
            last: std::sync::atomic::AtomicU64::new(requested),
            armed: std::sync::atomic::AtomicBool::new(true),
        };
        let finish = |status: &str, detail: Value, cause: u64| -> Result<Value, ServiceError> {
            unfinished
                .armed
                .store(false, std::sync::atomic::Ordering::SeqCst);
            let mut payload = json!({ "call_id": call_id, "name": name, "status": status });
            let mut result = json!({ "status": status });
            if let (Some(p), Some(r), Some(d)) = (
                payload.as_object_mut(),
                result.as_object_mut(),
                detail.as_object(),
            ) {
                for (k, v) in d {
                    p.insert(k.clone(), v.clone());
                    r.insert(k.clone(), v.clone());
                }
            }
            let finished = self.emit("tool.call.finished", payload, Some(cause))?;
            let bytes = result.to_string().len();
            self.emit(
                "context.injected",
                json!({ "call_id": call_id, "source": name, "kind": "tool_result", "bytes": bytes }),
                Some(finished),
            )?;
            Ok(result)
        };

        if let Some(recording) = &self.replay {
            let found = {
                let mut calls = recording.lock().unwrap_or_else(PoisonError::into_inner);
                calls
                    .iter_mut()
                    .find(|(r, used)| !*used && r.name == name && r.input == input)
                    .map(|(r, used)| {
                        *used = true;
                        r.result.clone()
                    })
            };
            let mut start = call.clone();
            start["replayed"] = true.into();
            let started = self.emit("tool.call.started", start, Some(requested))?;
            return match found {
                Some(result) => {
                    let status = result["status"].as_str().unwrap_or("error").to_owned();
                    let mut detail = json!({ "replayed": true });
                    for key in ["output", "message"] {
                        if let Some(v) = result.get(key) {
                            detail[key] = v.clone();
                        }
                    }
                    finish(&status, detail, started)
                }
                None => finish(
                    "error",
                    json!({
                        "replayed": true,
                        "diverged": true,
                        "message": format!("replay: no recorded result for {name} {input}"),
                    }),
                    started,
                ),
            };
        }

        let specs = self.specs().await?;
        let Some((provider, guarded)) = specs
            .iter()
            .find(|(_, s)| s["name"] == name.as_str())
            .map(|(i, s)| (*i, s["requires_approval"] == true))
        else {
            return finish(
                "error",
                json!({ "message": format!("unknown tool {name}") }),
                requested,
            );
        };

        let Some(policy) = self.ctx.inject(&svc("policy@1")).ok().flatten() else {
            return finish(
                "error",
                json!({ "message": "no policy@1 provider" }),
                requested,
            );
        };
        let verdict = match policy.call("decide", json!({ "call": call })).await {
            Ok(verdict) => verdict,
            Err(error) => {
                return finish(
                    "error",
                    json!({ "message": format!("policy: {error}") }),
                    requested,
                );
            }
        };
        let mut decision = verdict["decision"].as_str().unwrap_or("deny").to_owned();
        let mut reason = verdict["reason"].clone();
        // Guarded tools (spec `requires_approval`) always ask a human,
        // whatever the policy says; a policy deny still stands.
        let overridden = guarded && decision == "allow";
        if overridden {
            decision = "ask".into();
            reason = json!("requires a human's approval (guarded tool)");
        }
        let decided = self.emit(
            "tool.call.policy",
            json!({ "call_id": call_id, "decision": decision, "reason": reason, "guarded": guarded, "policy_overridden": overridden }),
            Some(requested),
        )?;
        unfinished.at(decided);

        let approved_at = match decision.as_str() {
            "allow" => decided,
            "ask" => {
                let (tx, rx) = oneshot::channel();
                self.pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(call_id.clone(), tx);
                let mut ask = call.clone();
                if let Some(obj) = ask.as_object_mut() {
                    obj.insert("reason".into(), reason.clone());
                    if guarded {
                        obj.insert("guarded".into(), json!(true));
                    }
                }
                unfinished.at(self.emit("tool.call.approval.requested", ask, Some(decided))?);
                let cancel = self.ctx.cancel_token();
                let answer = tokio::select! {
                    () = cancel.cancelled() => None,
                    answer = rx => answer.ok(),
                };
                match answer {
                    Some((true, resolved)) => resolved,
                    Some((false, resolved)) => {
                        return finish(
                            "denied",
                            json!({ "message": "rejected by user" }),
                            resolved,
                        );
                    }
                    None => return finish("aborted_by_reload", json!({}), decided),
                }
            }
            _ => {
                let message = reason.as_str().unwrap_or("denied by policy").to_owned();
                return finish("denied", json!({ "message": message }), decided);
            }
        };

        let started = self.emit("tool.call.started", call.clone(), Some(approved_at))?;
        unfinished.at(started);
        let providers = self.ctx.inject_all(&svc("tool@1")).map_err(kernel_err)?;
        let Some(tool) = providers.get(provider) else {
            return finish(
                "error",
                json!({ "message": "tool provider went away" }),
                started,
            );
        };
        let mut invoke = call.clone();
        if let Some(obj) = invoke.as_object_mut() {
            obj.insert("cause".into(), started.into());
        }
        match tool.call("invoke", invoke).await {
            Ok(out) => {
                let result = &out["result"];
                let status = result["status"].as_str().unwrap_or("error").to_owned();
                let detail = match result.get("output") {
                    Some(output) => json!({ "output": output }),
                    None => json!({ "message": result["message"] }),
                };
                finish(&status, detail, started)
            }
            Err(ServiceError::Failed(message)) if message == "aborted_by_reload" => {
                finish("aborted_by_reload", json!({}), started)
            }
            Err(error) => finish("error", json!({ "message": error.to_string() }), started),
        }
    }
}
