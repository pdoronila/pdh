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
        if method == "info" {
            return Ok(self.info());
        }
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
        let (model_name, provider_name) = self.identity(&args);
        let mut logged = args.clone();
        if let Some(obj) = logged.as_object_mut() {
            obj.insert("model".into(), model_name.clone().into());
            obj.insert("provider".into(), provider_name.clone().into());
        }
        let request_seq = emit("model.request", logged, args["cause"].as_u64())?;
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
                // Text and thinking are batched: one `model.chunk` per
                // batch window of streaming (and at the end). Tool calls flush
                // the batch and go out on their own.
                let mut batch = Batch::default();
                let batch_window = self.loaded.host.config.chunk_batch;
                let mut deadline: Option<tokio::time::Instant> = None;
                loop {
                    let next = match deadline {
                        Some(at) => tokio::select! {
                            chunk = chunk_rx.recv() => Some(chunk),
                            () = tokio::time::sleep_until(at) => None,
                        },
                        None => Some(chunk_rx.recv().await),
                    };
                    match next {
                        None => {
                            deadline = None;
                            batch.flush(&emit, request_seq)?;
                        }
                        Some(None) => break,
                        Some(Some(Chunk::Text(t))) => {
                            text.push_str(&t);
                            batch.text.push_str(&t);
                            batch.chunks += 1;
                            if batch_window.is_zero() {
                                batch.flush(&emit, request_seq)?;
                                continue;
                            }
                            deadline
                                .get_or_insert_with(|| tokio::time::Instant::now() + batch_window);
                        }
                        Some(Some(Chunk::Thinking(t))) => {
                            thinking.push_str(&t);
                            batch.thinking.push_str(&t);
                            batch.chunks += 1;
                            if batch_window.is_zero() {
                                batch.flush(&emit, request_seq)?;
                                continue;
                            }
                            deadline
                                .get_or_insert_with(|| tokio::time::Instant::now() + batch_window);
                        }
                        Some(Some(Chunk::ToolCallDelta(call))) => {
                            batch.flush(&emit, request_seq)?;
                            deadline = None;
                            let call = parse_or_string(&call);
                            tool_calls.push(call.clone());
                            emit(
                                "model.chunk",
                                json!({ "tool_call": call }),
                                Some(request_seq),
                            )?;
                        }
                    }
                }
                batch.flush(&emit, request_seq)?;
                let usage = usage_rx
                    .await
                    .unwrap_or_else(|_| Err("model dropped its usage future".into()))
                    .map_err(ServiceError::Failed)?;
                Ok((text, thinking, tool_calls, usage))
            })
            .await
            .map_err(failed("complete"))?;
        // The guest finished the call; an error it returned leaves the
        // instance usable.
        slot.done();
        let (text, thinking, tool_calls, usage) = outcome?;
        let stop = if tool_calls.is_empty() {
            "end"
        } else {
            "tool_use"
        };
        let usage = usage_json(&usage);
        let mut response = json!({ "usage": usage, "latency_ms": started.elapsed().as_millis() as u64, "stop": stop, "model": model_name, "provider": provider_name });
        // Absent means a turn; readers that follow the conversation skip
        // responses with any other purpose.
        if let Some(purpose) = response_purpose(&args) {
            response["purpose"] = purpose.into();
        }
        emit("model.response", response, Some(request_seq))?;
        Ok(
            json!({ "text": text, "thinking": thinking, "tool_calls": tool_calls, "usage": usage, "stop": stop }),
        )
    }
}

#[derive(Default)]
struct Batch {
    text: String,
    thinking: String,
    chunks: u64,
}

impl Batch {
    fn flush(
        &mut self,
        emit: &impl Fn(&str, Value, Option<u64>) -> Result<u64, ServiceError>,
        cause: u64,
    ) -> Result<(), ServiceError> {
        if self.chunks == 0 {
            return Ok(());
        }
        let mut payload = json!({ "chunks": self.chunks });
        if !self.text.is_empty() {
            payload["text"] = std::mem::take(&mut self.text).into();
        }
        if !self.thinking.is_empty() {
            payload["thinking"] = std::mem::take(&mut self.thinking).into();
        }
        self.chunks = 0;
        emit("model.chunk", payload, Some(cause)).map(drop)
    }
}

impl Service<ModelPlugin> {
    /// The model (request, else the plugin's config) and provider name for
    /// the log and telemetry.
    /// What the router and the catalog need to know about this provider.
    fn info(&self) -> Value {
        let config: Value = serde_json::from_str(&self.loaded.config).unwrap_or_default();
        let (model, provider) = self.identity(&json!({}));
        json!({
            "provider": provider,
            "plugin": self.loaded.manifest.id.as_str(),
            "model": model,
            "base_url": config["base_url"],
            "models_url": config["models_url"],
            "api_key_env": config["api_key_env"].as_str().map(str::to_owned).or_else(|| {
                let id = self.loaded.manifest.id.as_str();
                id.contains("anthropic").then(|| {
                    if config["auth"] == "oauth" { "CLAUDE_CODE_OAUTH_TOKEN" } else { "ANTHROPIC_API_KEY" }.to_owned()
                })
            }),
            "auth": config["auth"],
            "region": config["region"],
            "kind": "wasm",
        })
    }

    fn identity(&self, args: &Value) -> (String, String) {
        let config: Value = serde_json::from_str(&self.loaded.config).unwrap_or_default();
        let model = args["model"]
            .as_str()
            .filter(|m| !m.is_empty())
            .or(config["model"].as_str())
            .unwrap_or_default()
            .to_owned();
        if let Some(label) = &self.loaded.options.label {
            return (model, label.clone());
        }
        let id = self.loaded.manifest.id.as_str();
        let provider = if id.contains("anthropic") {
            "anthropic"
        } else if id.contains("openai") {
            "openai"
        } else {
            id
        };
        (model, provider.to_owned())
    }
}

/// The request's `purpose` when it is not a plain turn.
fn response_purpose(args: &Value) -> Option<&str> {
    args["purpose"]
        .as_str()
        .filter(|p| !p.is_empty() && *p != "turn")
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
                media_type: str_of(part, "media_type"),
                data: str_of(part, "data"),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_non_turn_purposes_are_carried_to_the_response() {
        assert_eq!(response_purpose(&json!({})), None);
        assert_eq!(response_purpose(&json!({ "purpose": "turn" })), None);
        assert_eq!(response_purpose(&json!({ "purpose": "" })), None);
        assert_eq!(
            response_purpose(&json!({ "purpose": "compaction" })),
            Some("compaction")
        );
    }
}
