//! `model-provider` for the Anthropic Messages API: streaming text,
//! thinking and tool use.
//!
//! Auth (`auth` in config):
//! - `api_key` (default): a Console API key, sent as `x-api-key`.
//! - `oauth`: a long-lived token from `claude setup-token`, sent as
//!   `Authorization: Bearer` with the OAuth beta header. See the README for
//!   how such usage is billed.
//!
//! Tool names are sent with `.` encoded as `__` because the API only allows
//! `[a-zA-Z0-9_-]`.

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

const API_VERSION: &str = "2023-06-01";
const OAUTH_BETA: &str = "oauth-2025-04-20";
const DEFAULT_MAX_TOKENS: u64 = 8192;

struct Anthropic;

fn encode_name(name: &str) -> String {
    name.replace('.', "__")
}

fn decode_name(name: &str) -> String {
    name.replace("__", ".")
}

/// PDH messages to Messages API `system` + alternating user/assistant turns.
/// Tool results ride in user turns; consecutive same-role turns are merged.
fn to_anthropic(messages: &[Message]) -> (String, Vec<Value>) {
    let mut system = Vec::new();
    let mut turns: Vec<(String, Vec<Value>)> = Vec::new();
    for message in messages {
        let role = match message.role.as_str() {
            "system" => {
                for part in &message.content {
                    if let ContentPart::Text(t) = part {
                        system.push(t.clone());
                    }
                }
                continue;
            }
            "assistant" => "assistant",
            _ => "user",
        };
        let mut blocks: Vec<Value> = Vec::new();
        for part in &message.content {
            // An image following a tool result belongs to it (a screenshot
            // tool's output): Anthropic takes images inside tool_result.
            if let (ContentPart::Image(i), Some(last)) = (part, blocks.last_mut())
                && last["type"] == "tool_result"
            {
                let image = json!({
                    "type": "image",
                    "source": { "type": "base64", "media_type": i.media_type, "data": i.data },
                });
                match last["content"].take() {
                    Value::Array(mut parts) => {
                        parts.push(image);
                        last["content"] = parts.into();
                    }
                    text => last["content"] = json!([{ "type": "text", "text": text }, image]),
                }
                continue;
            }
            blocks.extend(block_of(part));
        }
        if blocks.is_empty() {
            continue;
        }
        match turns.last_mut() {
            Some((last, content)) if last == role => content.extend(blocks),
            _ => turns.push((role.to_owned(), blocks)),
        }
    }
    let turns = turns
        .into_iter()
        .map(|(role, content)| json!({ "role": role, "content": content }))
        .collect();
    (system.join("\n\n"), turns)
}

fn block_of(part: &ContentPart) -> Option<Value> {
    match part {
        ContentPart::Text(t) if !t.is_empty() => Some(json!({ "type": "text", "text": t })),
        ContentPart::Image(i) => Some(json!({
            "type": "image",
            "source": { "type": "base64", "media_type": i.media_type, "data": i.data },
        })),
        ContentPart::ToolCall(c) => Some(json!({
            "type": "tool_use",
            "id": c.call_id,
            "name": encode_name(&c.name),
            "input": serde_json::from_str::<Value>(&c.input).unwrap_or_else(|_| json!({})),
        })),
        ContentPart::ToolResult(r) => Some(json!({
            "type": "tool_result",
            "tool_use_id": r.call_id,
            "content": r.output,
            "is_error": r.is_error,
        })),
        _ => None,
    }
}

enum Block {
    Text,
    Thinking,
    ToolUse {
        id: String,
        name: String,
        json: String,
    },
}

impl Guest for Anthropic {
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
            .unwrap_or("https://api.anthropic.com")
            .trim_end_matches('/');
        let model = if req.model.is_empty() {
            config["model"]
                .as_str()
                .ok_or("config needs model")?
                .to_owned()
        } else {
            req.model.clone()
        };
        let oauth = config["auth"].as_str() == Some("oauth");
        let var = config["api_key_env"].as_str().unwrap_or(if oauth {
            "CLAUDE_CODE_OAUTH_TOKEN"
        } else {
            "ANTHROPIC_API_KEY"
        });
        let secret = std::env::var(var)
            .map_err(|_| format!("{var} is not set or not granted in the profile's env"))?;

        let (system, messages) = to_anthropic(&req.messages);
        let mut body = Map::new();
        body.insert("model".into(), model.into());
        body.insert(
            "max_tokens".into(),
            config["max_tokens"]
                .as_u64()
                .unwrap_or(DEFAULT_MAX_TOKENS)
                .into(),
        );
        body.insert("messages".into(), messages.into());
        if !system.is_empty() {
            body.insert("system".into(), system.into());
        }
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    let schema: Value = serde_json::from_str(&t.input_schema).unwrap_or_else(|_| json!({ "type": "object" }));
                    json!({ "name": encode_name(&t.name), "description": t.description, "input_schema": schema })
                })
                .collect();
            body.insert("tools".into(), tools.into());
        }
        body.insert("stream".into(), true.into());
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
            ("anthropic-version".to_owned(), API_VERSION.to_owned()),
        ];
        if oauth {
            headers.push(("authorization".to_owned(), format!("Bearer {secret}")));
            headers.push(("anthropic-beta".to_owned(), OAUTH_BETA.to_owned()));
        } else {
            headers.push(("x-api-key".to_owned(), secret));
        }

        let url = format!("{base}/v1/messages");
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
            let mut blocks: BTreeMap<u64, Block> = BTreeMap::new();
            let mut usage = Usage {
                input_tokens: 0,
                output_tokens: 0,
                cached_tokens: 0,
            };
            let mut error = None;
            'read: while let Some(bytes) = response.chunk().await {
                for event in parser.push(&bytes) {
                    let Ok(data) = serde_json::from_str::<Value>(&event.data) else {
                        continue;
                    };
                    let index = data["index"].as_u64().unwrap_or(0);
                    let mut out = Vec::new();
                    match data["type"].as_str().unwrap_or_default() {
                        "message_start" => {
                            let u = &data["message"]["usage"];
                            // PDH counts the whole prompt as input; the
                            // API leaves cache reads and writes out of it.
                            let n = |k: &str| u[k].as_u64().unwrap_or(0) as u32;
                            usage.input_tokens = n("input_tokens")
                                + n("cache_creation_input_tokens")
                                + n("cache_read_input_tokens");
                            usage.cached_tokens = n("cache_read_input_tokens");
                        }
                        "content_block_start" => {
                            let block = &data["content_block"];
                            let kind = match block["type"].as_str() {
                                Some("tool_use") => Block::ToolUse {
                                    id: block["id"].as_str().unwrap_or_default().to_owned(),
                                    name: block["name"].as_str().unwrap_or_default().to_owned(),
                                    json: String::new(),
                                },
                                Some("thinking") => Block::Thinking,
                                _ => Block::Text,
                            };
                            blocks.insert(index, kind);
                        }
                        "content_block_delta" => {
                            let delta = &data["delta"];
                            match (delta["type"].as_str(), blocks.get_mut(&index)) {
                                (Some("text_delta"), _) => {
                                    out.push(Chunk::Text(
                                        delta["text"].as_str().unwrap_or_default().to_owned(),
                                    ));
                                }
                                (Some("thinking_delta"), _) => {
                                    out.push(Chunk::Thinking(
                                        delta["thinking"].as_str().unwrap_or_default().to_owned(),
                                    ));
                                }
                                (Some("input_json_delta"), Some(Block::ToolUse { json, .. })) => {
                                    json.push_str(
                                        delta["partial_json"].as_str().unwrap_or_default(),
                                    );
                                }
                                _ => {}
                            }
                        }
                        "content_block_stop" => {
                            if let Some(Block::ToolUse { id, name, json }) = blocks.remove(&index) {
                                let input: Value =
                                    serde_json::from_str(&json).unwrap_or_else(|_| json!({}));
                                let call = json!({ "call_id": id, "name": decode_name(&name), "input": input });
                                out.push(Chunk::ToolCallDelta(call.to_string()));
                            }
                        }
                        "message_delta" => {
                            if let Some(n) = data["usage"]["output_tokens"].as_u64() {
                                usage.output_tokens = n as u32;
                            }
                        }
                        "error" => {
                            error = Some(
                                data["error"]["message"]
                                    .as_str()
                                    .unwrap_or("stream error")
                                    .to_owned(),
                            );
                            break 'read;
                        }
                        "message_stop" => break 'read,
                        _ => {}
                    }
                    if !out.is_empty() {
                        chunks.write_all(out).await;
                    }
                }
            }
            drop(chunks);
            let _ = usage_tx.write(error.map_or(Ok(usage), Err)).await;
        });
        Ok((chunks_rx, usage_rx))
    }
}

export!(Anthropic);
