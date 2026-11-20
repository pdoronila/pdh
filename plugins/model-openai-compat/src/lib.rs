//! `model-provider` for OpenAI-compatible chat completions APIs (DeepSeek,
//! OpenRouter, local servers): streaming text, reasoning and tool calls.
//!
//! Config: `base_url`, `model`, `api_key_env` (granted through the profile's
//! `env`), optional `headers` and `params`. Tool names are sent with `.`
//! encoded as `__` because the API only allows `[a-zA-Z0-9_-]`.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "model-plugin",
});

use std::collections::BTreeMap;

use exports::pdh::core::model_provider::{Chunk, Guest, Request};
use pdh::core::host;
use pdh::core::types::{ContentPart, Message, Usage};
use pdh_guest::{http, sse};
use serde_json::{Map, Value, json};

struct OpenAiCompat;

fn encode_name(name: &str) -> String {
    name.replace('.', "__")
}

fn decode_name(name: &str) -> String {
    name.replace("__", ".")
}

fn text_of(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|p| match p {
            ContentPart::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// PDH messages to chat-completions messages. Tool results become one
/// `tool` message each.
fn to_openai(messages: &[Message]) -> Vec<Value> {
    let mut out = Vec::new();
    for message in messages {
        match message.role.as_str() {
            "assistant" => {
                let calls: Vec<Value> = message
                    .content
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::ToolCall(c) => Some(json!({
                            "id": c.call_id,
                            "type": "function",
                            "function": { "name": encode_name(&c.name), "arguments": c.input },
                        })),
                        _ => None,
                    })
                    .collect();
                let text = text_of(message);
                let mut m = json!({ "role": "assistant", "content": if text.is_empty() { Value::Null } else { text.into() } });
                if !calls.is_empty() {
                    m["tool_calls"] = calls.into();
                }
                out.push(m);
            }
            "tool" => {
                let mut images = Vec::new();
                for part in &message.content {
                    match part {
                        ContentPart::ToolResult(r) => out.push(
                            json!({ "role": "tool", "tool_call_id": r.call_id, "content": r.output }),
                        ),
                        ContentPart::Image(i) => images.push(json!({
                            "type": "image_url",
                            "image_url": { "url": format!("data:{};base64,{}", i.media_type, i.data) },
                        })),
                        _ => {}
                    }
                }
                // Chat completions take no images in tool messages; they
                // follow as a user message.
                if !images.is_empty() {
                    let mut parts = vec![
                        json!({ "type": "text", "text": "Images from the tool result above:" }),
                    ];
                    parts.extend(images);
                    out.push(json!({ "role": "user", "content": parts }));
                }
            }
            role => {
                let images: Vec<Value> = message
                    .content
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Image(i) => Some(json!({
                            "type": "image_url",
                            "image_url": { "url": format!("data:{};base64,{}", i.media_type, i.data) },
                        })),
                        _ => None,
                    })
                    .collect();
                if images.is_empty() {
                    out.push(json!({ "role": role, "content": text_of(message) }));
                } else {
                    let mut parts = vec![json!({ "type": "text", "text": text_of(message) })];
                    parts.extend(images);
                    out.push(json!({ "role": role, "content": parts }));
                }
            }
        }
    }
    out
}

#[derive(Default)]
struct PendingCall {
    id: String,
    name: String,
    arguments: String,
}

impl Guest for OpenAiCompat {
    async fn complete(
        req: Request,
    ) -> Result<
        (
            wit_bindgen::StreamReader<Chunk>,
            wit_bindgen::FutureReader<Result<Usage, String>>,
        ),
        String,
    > {
        let config: Value = serde_json::from_str(&host::config()).map_err(|e| e.to_string())?;
        let base = config["base_url"]
            .as_str()
            .ok_or("config needs base_url")?
            .trim_end_matches('/');
        let model = if req.model.is_empty() {
            config["model"]
                .as_str()
                .ok_or("config needs model")?
                .to_owned()
        } else {
            req.model.clone()
        };

        let mut body = Map::new();
        body.insert("model".into(), model.into());
        body.insert("messages".into(), to_openai(&req.messages).into());
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    let schema: Value = serde_json::from_str(&t.input_schema).unwrap_or_else(|_| json!({ "type": "object" }));
                    json!({ "type": "function", "function": { "name": encode_name(&t.name), "description": t.description, "parameters": schema } })
                })
                .collect();
            body.insert("tools".into(), tools.into());
        }
        body.insert("stream".into(), true.into());
        body.insert("stream_options".into(), json!({ "include_usage": true }));
        for params in [
            &config["params"],
            &serde_json::from_str::<Value>(&req.params).unwrap_or_default(),
        ] {
            if let Some(params) = params.as_object() {
                body.extend(params.clone());
            }
        }

        let mut headers = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("accept".to_owned(), "text/event-stream".to_owned()),
        ];
        if let Some(var) = config["api_key_env"].as_str() {
            let key = std::env::var(var)
                .map_err(|_| format!("{var} is not set or not granted in the profile's env"))?;
            headers.push(("authorization".to_owned(), format!("Bearer {key}")));
        }
        if let Some(extra) = config["headers"].as_object() {
            headers.extend(
                extra
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned())),
            );
        }

        let url = format!("{base}/chat/completions");
        let mut response =
            http::post(&url, &headers, Value::Object(body).to_string().into_bytes()).await?;
        if response.status != 200 {
            let status = response.status;
            return Err(format!(
                "HTTP {status} from {url}: {}",
                response.text().await
            ));
        }

        let (mut chunks, chunks_rx) = wit_stream::new::<Chunk>();
        let (usage_tx, usage_rx) =
            wit_future::new::<Result<Usage, String>>(|| Err("cancelled".into()));
        wit_bindgen::spawn_local(async move {
            let mut parser = sse::Parser::default();
            let mut calls: BTreeMap<u64, PendingCall> = BTreeMap::new();
            let mut usage = Usage {
                input_tokens: 0,
                output_tokens: 0,
                cached_tokens: 0,
            };
            let mut error = None;
            'read: while let Some(bytes) = response.chunk().await {
                for event in parser.push(&bytes) {
                    if event.data.trim() == "[DONE]" {
                        break 'read;
                    }
                    let Ok(data) = serde_json::from_str::<Value>(&event.data) else {
                        continue;
                    };
                    if let Some(message) = data["error"]["message"].as_str() {
                        error = Some(message.to_owned());
                        break 'read;
                    }
                    if let Some(u) = data.get("usage").filter(|u| u.is_object()) {
                        usage.input_tokens = u["prompt_tokens"].as_u64().unwrap_or(0) as u32;
                        usage.output_tokens = u["completion_tokens"].as_u64().unwrap_or(0) as u32;
                        usage.cached_tokens = u["prompt_tokens_details"]["cached_tokens"]
                            .as_u64()
                            .unwrap_or(0) as u32;
                    }
                    let delta = &data["choices"][0]["delta"];
                    let mut out = Vec::new();
                    if let Some(t) = delta["reasoning_content"]
                        .as_str()
                        .or(delta["reasoning"].as_str())
                        .filter(|t| !t.is_empty())
                    {
                        out.push(Chunk::Thinking(t.to_owned()));
                    }
                    if let Some(t) = delta["content"].as_str().filter(|t| !t.is_empty()) {
                        out.push(Chunk::Text(t.to_owned()));
                    }
                    for call in delta["tool_calls"].as_array().into_iter().flatten() {
                        let pending = calls
                            .entry(call["index"].as_u64().unwrap_or(0))
                            .or_default();
                        if let Some(id) = call["id"].as_str() {
                            pending.id = id.to_owned();
                        }
                        if let Some(name) = call["function"]["name"].as_str() {
                            pending.name.push_str(name);
                        }
                        if let Some(args) = call["function"]["arguments"].as_str() {
                            pending.arguments.push_str(args);
                        }
                    }
                    if !out.is_empty() {
                        chunks.write_all(out).await;
                    }
                }
            }
            for (index, call) in calls {
                let input: Value =
                    serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                let id = if call.id.is_empty() {
                    format!("call_{index}")
                } else {
                    call.id
                };
                let call =
                    json!({ "call_id": id, "name": decode_name(&call.name), "input": input });
                chunks
                    .write_all(vec![Chunk::ToolCallDelta(call.to_string())])
                    .await;
            }
            drop(chunks);
            let _ = usage_tx.write(error.map_or(Ok(usage), Err)).await;
        });
        Ok((chunks_rx, usage_rx))
    }
}

export!(OpenAiCompat);
