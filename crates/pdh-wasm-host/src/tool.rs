//! `tool-plugin` adapter: `specs` and `invoke`.

use pdh_kernel::{BoxFuture, ServiceError, ServiceObj};
use pdh_wit::tool::ToolPlugin;
use pdh_wit::types::{ToolCall, ToolResult, ToolSpec};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{mpsc, oneshot};

use crate::load::Pre;
use crate::plugin::Service;
use crate::runtime::{ChannelSink, OnceSink, bad_args, failed, guarded, instance, parse_or_string};

impl ServiceObj for Service<ToolPlugin> {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        guarded(&self.ctx, self.dispatch(method, args))
    }
}

impl Service<ToolPlugin> {
    async fn dispatch(&self, method: &str, args: Value) -> Result<Value, ServiceError> {
        let Pre::Tool(pre) = &self.loaded.pre else {
            return Err(bad_args("not a tool plugin"));
        };
        // While an `invoke` holds the instance (a `code.run` script whose
        // nested calls go back through the registry, which lists every
        // tool's specs), answer from the last list rather than wait on it:
        // waiting would deadlock. With no list yet (`invoke` came before any
        // `specs`) the answer is empty; loading runs no guest code, so there
        // is nothing to fill the cache with earlier. Any other holder (a
        // first `specs`, instantiation) finishes on its own, so callers wait.
        if method == "specs" && self.invoking.load(Ordering::Acquire) {
            let cached = self
                .specs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            return Ok(cached.unwrap_or_else(|| Value::Array(Vec::new())));
        }
        let mut slot = instance!(self, pre);
        let Some(crate::runtime::Instance { store, bindings }) = slot.as_mut() else {
            return Err(bad_args("instance unavailable"));
        };
        let tool = bindings.pdh_core_tool();
        match method {
            "specs" => {
                let specs = tool
                    .call_specs(&mut *store)
                    .await
                    .map_err(failed("specs"))?;
                slot.done();
                let specs = Value::Array(specs.iter().map(spec_json).collect());
                *self
                    .specs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(specs.clone());
                Ok(specs)
            }
            "invoke" => {
                let call = tool_call(&args)?;
                let cause = args["cause"].as_u64();
                let call_id = call.call_id.clone();
                let ctx = self.ctx.clone();
                store.data_mut().cause = cause;
                // Cleared on every way out, cancellation included.
                let _invoking = Invoking::set(&self.invoking);
                let output = store
                    .run_concurrent(async |accessor| {
                        let (stream, future) = tool
                            .call_invoke(accessor, call)
                            .await
                            .map_err(failed("invoke"))?;
                        let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel();
                        let (result_tx, result_rx) = oneshot::channel();
                        accessor
                            .with(|mut access| {
                                stream.pipe(&mut access, ChannelSink(chunk_tx))?;
                                future.pipe(&mut access, OnceSink(Some(result_tx)))
                            })
                            .map_err(failed("reading invoke output"))?;
                        let mut chunks = Vec::new();
                        while let Some(text) = chunk_rx.recv().await {
                            let payload =
                                json!({ "call_id": call_id, "seq": chunks.len(), "text": text });
                            let emitted = match cause {
                                Some(cause) => ctx.emit_caused("tool.call.output", payload, cause),
                                None => ctx.emit("tool.call.output", payload),
                            };
                            emitted.map_err(|e| ServiceError::Failed(e.to_string()))?;
                            chunks.push(text);
                        }
                        let result = result_rx.await.unwrap_or_else(|_| {
                            ToolResult::Error("tool dropped its result".into())
                        });
                        Ok(json!({ "result": result_json(result), "chunks": chunks }))
                    })
                    .await
                    .map_err(failed("invoke"))??;
                slot.done();
                Ok(output)
            }
            other => Err(ServiceError::UnknownMethod(other.to_owned())),
        }
    }
}

/// Holds [`Service::invoking`] set while an `invoke` runs.
struct Invoking<'a>(&'a AtomicBool);

impl<'a> Invoking<'a> {
    fn set(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag)
    }
}

impl Drop for Invoking<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn tool_call(args: &Value) -> Result<ToolCall, ServiceError> {
    let field = |name: &str| {
        args[name]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| bad_args(format!("invoke needs a string `{name}`")))
    };
    Ok(ToolCall {
        call_id: field("call_id")?,
        name: field("name")?,
        input: args
            .get("input")
            .cloned()
            .unwrap_or(Value::Null)
            .to_string(),
    })
}

/// Spec flags a WASM tool can't express in the WIT record ride in its input
/// schema as `"x-pdh": {"requires_approval": true, "untrusted": true,
/// "catalog": true, "callers": ["direct"]}`; they are lifted to the spec and
/// removed from the schema the model sees. `catalog` asks the registry to
/// append the callable tools' declarations to the description, `callers`
/// says who may call the tool (`direct`, `code`; ADR 0030).
fn spec_json(spec: &ToolSpec) -> Value {
    let mut schema = parse_or_string(&spec.input_schema);
    let flags = schema
        .as_object_mut()
        .and_then(|o| o.remove("x-pdh"))
        .unwrap_or(Value::Null);
    let mut out = json!({
        "name": spec.name,
        "description": spec.description,
        "input_schema": schema,
    });
    for flag in ["requires_approval", "untrusted", "catalog"] {
        if flags[flag] == true {
            out[flag] = Value::Bool(true);
        }
    }
    if let Some(callers) = flags["callers"].as_array() {
        let callers: Vec<Value> = callers.iter().filter(|c| c.is_string()).cloned().collect();
        out["callers"] = Value::Array(callers);
    }
    out
}

pub(crate) fn result_json(result: ToolResult) -> Value {
    match result {
        ToolResult::Ok(output) => json!({ "status": "ok", "output": parse_or_string(&output) }),
        ToolResult::Error(message) => json!({ "status": "error", "message": message }),
        ToolResult::Denied(message) => json!({ "status": "denied", "message": message }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(schema: Value) -> ToolSpec {
        ToolSpec {
            name: "code.run".into(),
            description: "d".into(),
            input_schema: schema.to_string(),
        }
    }

    #[test]
    fn spec_json_lifts_every_x_pdh_flag_out_of_the_schema() {
        let out = spec_json(&spec(json!({
            "type": "object",
            "x-pdh": { "catalog": true, "callers": ["direct", 3, "code"], "untrusted": true },
        })));
        assert_eq!(out["catalog"], true);
        assert_eq!(out["callers"], json!(["direct", "code"]));
        assert_eq!(out["untrusted"], true);
        assert!(out.get("requires_approval").is_none());
        assert_eq!(out["input_schema"], json!({ "type": "object" }));
    }

    #[test]
    fn spec_json_without_x_pdh_adds_no_flags() {
        let out = spec_json(&spec(json!({ "type": "object" })));
        for flag in ["catalog", "callers", "untrusted", "requires_approval"] {
            assert!(out.get(flag).is_none(), "{flag}: {out}");
        }
        let out = spec_json(&spec(
            json!({ "x-pdh": { "catalog": false, "callers": "direct" } }),
        ));
        assert!(
            out.get("catalog").is_none() && out.get("callers").is_none(),
            "{out}"
        );
    }
}
