//! `model-plugin` adapter: `complete`, with `model.request`, `model.chunk`
//! and `model.response` logged through the plugin's Context.

use std::time::Instant;

use pdh_kernel::{BoxFuture, ServiceError, ServiceObj};
use pdh_wit::model::ModelPlugin;
use pdh_wit::model::exports::pdh::core::model_provider::{Chunk, Request};
use pdh_wit::types::{ContentPart, ImageRef, Message, ToolCall, ToolResultPart, ToolSpec, Usage};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::load::Pre;
use crate::plugin::Service;
use crate::runtime::{ChannelSink, OnceSink, bad_args, failed, guarded, instance, parse_or_string};

impl ServiceObj for Service<ModelPlugin> {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        guarded(&self.ctx, self.dispatch(method, args))
    }
}

impl Service<ModelPlugin> {
    async fn dispatch(&self, method: &str, args: Value) -> Result<Value, ServiceError> {
        if method != "complete" {
            return Err(ServiceError::UnknownMethod(method.to_owned()));
        }
        let Pre::Model(pre) = &self.loaded.pre else {
            return Err(bad_args("not a model plugin"));
        };
        let request = request_from_json(&args)?;
        let emit = |topic: &str, payload: Value, cause: Option<u64>| {
            let result = match cause {
                Some(cause) => self.ctx.emit_caused(topic, payload, cause),
                None => self.ctx.emit(topic, payload),
            };
            result.map_err(|e| ServiceError::Failed(e.to_string()))
        };
        let request_seq = emit("model.request", args.clone(), args["cause"].as_u64())?;
        let started = Instant::now();

        let mut slot = instance!(self, pre);
        let Some(crate::runtime::Instance { store, bindings }) = slot.as_mut() else {
            return Err(bad_args("instance unavailable"));
        };
        let provider = bindings.pdh_core_model_provider();
        let outcome = store
            .run_concurrent(async |accessor| {
                let returned = provider
                    .call_complete(accessor, request)
                    .await
                    .map_err(failed("complete"))?;
                let (stream, future) = returned.map_err(ServiceError::Failed)?;
                let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel();
                let (usage_tx, usage_rx) = oneshot::channel();
                accessor
                    .with(|mut access| {
                        stream.pipe(&mut access, ChannelSink(chunk_tx))?;
                        future.pipe(&mut access, OnceSink(Some(usage_tx)))
                    })
                    .map_err(failed("reading model output"))?;
                let (mut text, mut thinking, mut tool_calls) =
                    (String::new(), String::new(), Vec::new());
                while let Some(chunk) = chunk_rx.recv().await {
                    let payload = match chunk {
                        Chunk::Text(t) => {
                            text.push_str(&t);
                            json!({ "text": t })
                        }
                        Chunk::Thinking(t) => {
                            thinking.push_str(&t);
                            json!({ "thinking": t })
                        }
                        Chunk::ToolCallDelta(call) => {
                            let call = parse_or_string(&call);
                            tool_calls.push(call.clone());
                            json!({ "tool_call": call })
                        }
                    };
                    emit("model.chunk", payload, Some(request_seq))?;
                }
                let usage = usage_rx
                    .await
                    .unwrap_or_else(|_| Err("model dropped its usage future".into()))
                    .map_err(ServiceError::Failed)?;
                Ok((text, thinking, tool_calls, usage))
            })
            .await
            .map_err(failed("complete"))?;
        let (text, thinking, tool_calls, usage) = outcome?;
        let stop = if tool_calls.is_empty() {
            "end"
        } else {
            "tool_use"
        };
        let usage = usage_json(&usage);
        emit(
            "model.response",
            json!({ "usage": usage, "latency_ms": started.elapsed().as_millis() as u64, "stop": stop }),
            Some(request_seq),
        )?;
        Ok(
            json!({ "text": text, "thinking": thinking, "tool_calls": tool_calls, "usage": usage, "stop": stop }),
        )
    }
}

fn usage_json(usage: &Usage) -> Value {
    json!({
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "cached_tokens": usage.cached_tokens,
    })
}

fn request_from_json(args: &Value) -> Result<Request, ServiceError> {
    let messages = args["messages"]
        .as_array()
        .ok_or_else(|| bad_args("complete needs `messages`"))?
        .iter()
        .map(message_from_json)
        .collect::<Result<_, _>>()?;
    let tools = args["tools"]
        .as_array()
        .map(|tools| tools.iter().map(spec_from_json).collect())
        .unwrap_or_default();
    Ok(Request {
        model: args["model"].as_str().unwrap_or_default().to_owned(),
        messages,
        tools,
        params: args
            .get("params")
            .cloned()
            .unwrap_or_else(|| json!({}))
            .to_string(),
    })
}

fn spec_from_json(spec: &Value) -> ToolSpec {
    ToolSpec {
        name: spec["name"].as_str().unwrap_or_default().to_owned(),
        description: spec["description"].as_str().unwrap_or_default().to_owned(),
        input_schema: spec
            .get("input_schema")
            .cloned()
            .unwrap_or_else(|| json!({}))
            .to_string(),
    }
}

/// Message JSON (ADR 0003) to the WIT record.
pub(crate) fn message_from_json(message: &Value) -> Result<Message, ServiceError> {
    let role = message["role"]
        .as_str()
        .ok_or_else(|| bad_args("message needs a role"))?
        .to_owned();
    let parts = message["content"]
        .as_array()
        .ok_or_else(|| bad_args("message needs content"))?;
    let str_of = |v: &Value, key: &str| v[key].as_str().unwrap_or_default().to_owned();
    let content = parts
        .iter()
        .map(|part| match part["type"].as_str() {
            Some("text") => Ok(ContentPart::Text(str_of(part, "text"))),
            Some("image") => Ok(ContentPart::Image(ImageRef {
                blob: str_of(part, "blob"),
                media_type: str_of(part, "media_type"),
            })),
            Some("tool_call") => Ok(ContentPart::ToolCall(ToolCall {
                call_id: str_of(part, "call_id"),
                name: str_of(part, "name"),
                input: part
                    .get("input")
                    .cloned()
                    .unwrap_or(Value::Null)
                    .to_string(),
            })),
            Some("tool_result") => Ok(ContentPart::ToolResult(ToolResultPart {
                call_id: str_of(part, "call_id"),
                output: part
                    .get("output")
                    .cloned()
                    .unwrap_or(Value::Null)
                    .to_string(),
                is_error: part["is_error"].as_bool().unwrap_or(false),
            })),
            other => Err(bad_args(format!("unknown content part type {other:?}"))),
        })
        .collect::<Result<_, _>>()?;
    Ok(Message { role, content })
}
