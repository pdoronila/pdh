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
//!
//! Prompt caching: breakpoints on the last tool, the system prompt and the
//! last message (see `request_body`). Config `cache = false` turns them off;
//! `cache_ttl` (e.g. `"1h"`) sets their `ttl`.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "model-plugin",
});

use std::collections::BTreeMap;

use exports::pdh::core::model_provider::{Chunk, Guest, Request};
use pdh::core::host;
use pdh::core::types::{ContentPart, Message, ToolSpec, Usage};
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

/// The `cache_control` value for each breakpoint, from config: `None` when
/// `cache` is false, else ephemeral, with `cache_ttl` (e.g. `"1h"`) as `ttl`.
fn cache_control(config: &Value) -> Option<Value> {
    if config["cache"] == false {
        return None;
    }
    let mut control = json!({ "type": "ephemeral" });
    if let Some(ttl) = config["cache_ttl"].as_str() {
        control["ttl"] = ttl.into();
    }
    Some(control)
}

/// Puts the rolling breakpoint on the last message's last content block that
/// can carry one (thinking blocks can't).
fn mark_last_message(messages: &mut [Value], control: &Value) {
    let Some(blocks) = messages
        .last_mut()
        .and_then(|m| m["content"].as_array_mut())
    else {
        return;
    };
    if let Some(block) = blocks
        .iter_mut()
        .rev()
        .find(|b| !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
    {
        block["cache_control"] = control.clone();
    }
}

/// The outgoing Messages API request body. With `cache` set, three
/// `cache_control` breakpoints (of the API's four) mark prefixes for prompt
/// caching: the last tool (the tool list), the system prompt, and the last
/// message's last block, which rolls forward each turn so the conversation
/// so far is read from cache on the next request. A cache write costs a
/// one-time surcharge (25%, or 100% with a `1h` ttl) on what is new since the
/// last breakpoint; reads cost a tenth, so this is set on every request.
fn request_body(
    model: &str,
    max_tokens: u64,
    system: &str,
    mut messages: Vec<Value>,
    tools: &[ToolSpec],
    cache: Option<&Value>,
) -> Map<String, Value> {
    let mut body = Map::new();
    body.insert("model".into(), model.into());
    body.insert("max_tokens".into(), max_tokens.into());
    if let Some(control) = cache {
        mark_last_message(&mut messages, control);
    }
    body.insert("messages".into(), messages.into());
    if !system.is_empty() {
        // The API takes `system` as a string or as content blocks; as
        // blocks, the breakpoint rides on the text block.
        let mut block = json!({ "type": "text", "text": system });
        if let Some(control) = cache {
            block["cache_control"] = control.clone();
        }
        body.insert("system".into(), json!([block]));
    }
    if !tools.is_empty() {
        let mut tools: Vec<Value> = tools
            .iter()
            .map(|t| {
                let schema: Value =
                    serde_json::from_str(&t.input_schema).unwrap_or_else(|_| json!({ "type": "object" }));
                json!({ "name": encode_name(&t.name), "description": t.description, "input_schema": schema })
            })
            .collect();
        // The tool block list is cached up to and including the marked tool,
        // so one breakpoint on the last one covers every tool.
        if let Some(control) = cache
            && let Some(last) = tools.last_mut()
        {
            last["cache_control"] = control.clone();
        }
        body.insert("tools".into(), tools.into());
    }
    body
}

/// Anthropic content blocks from a PDH message. An image following a tool
/// result belongs to it (a screenshot tool's output): Anthropic takes images
/// inside tool_result.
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

/// The Messages endpoint for a base URL given with or without `/v1`.
fn messages_url(base: &str) -> String {
    let base = base.trim_end_matches('/');
    let base = base.strip_suffix("/v1").unwrap_or(base);
    format!("{base}/v1/messages")
}

/// Credential headers: `oauth` (Bearer plus the OAuth beta header), `bearer`
/// (Bearer alone, for gateways) or `api_key` (x-api-key, the default).
fn auth_headers(auth: &str, secret: String) -> Vec<(String, String)> {
    match auth {
        "oauth" => vec![
            ("authorization".to_owned(), format!("Bearer {secret}")),
            ("anthropic-beta".to_owned(), OAUTH_BETA.to_owned()),
        ],
        "bearer" => vec![("authorization".to_owned(), format!("Bearer {secret}"))],
        _ => vec![("x-api-key".to_owned(), secret)],
    }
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
        let auth = config["auth"].as_str().unwrap_or("api_key");
        let oauth = auth == "oauth";
        let var = config["api_key_env"].as_str().unwrap_or(if oauth {
            "CLAUDE_CODE_OAUTH_TOKEN"
        } else {
            "ANTHROPIC_API_KEY"
        });
        let secret = std::env::var(var)
            .map_err(|_| format!("{var} is not set or not granted in the profile's env"))?;

        let (system, messages) = to_anthropic(&req.messages);
        let mut body = request_body(
            &model,
            config["max_tokens"].as_u64().unwrap_or(DEFAULT_MAX_TOKENS),
            &system,
            messages,
            &req.tools,
            cache_control(&config).as_ref(),
        );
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
        headers.extend(auth_headers(auth, secret));

        let url = messages_url(base);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, schema: &str) -> ToolSpec {
        ToolSpec {
            name: name.to_owned(),
            description: format!("the {name} tool"),
            input_schema: schema.to_owned(),
        }
    }

    fn message(role: &str, text: &str) -> Message {
        Message {
            role: role.to_owned(),
            content: vec![ContentPart::Text(text.to_owned())],
        }
    }

    #[test]
    fn bearer_auth_has_no_beta_header_and_base_url_may_end_in_v1() {
        let h = auth_headers("bearer", "k".into());
        assert_eq!(h, vec![("authorization".to_owned(), "Bearer k".to_owned())]);
        assert_eq!(auth_headers("api_key", "k".into())[0].0, "x-api-key");
        assert_eq!(auth_headers("oauth", "k".into()).len(), 2);
        for base in ["https://h", "https://h/", "https://h/v1", "https://h/v1/"] {
            assert_eq!(messages_url(base), "https://h/v1/messages");
        }
    }

    #[test]
    fn the_stable_prefix_is_marked_for_caching() {
        let req = request_body(
            "claude-sonnet-5",
            1024,
            "You are PDH.",
            vec![
                to_anthropic(&[message("user", "hi")]).1.remove(0),
                to_anthropic(&[message("assistant", "hello")]).1.remove(0),
            ],
            &[
                tool("fs.read", "{ \"type\": \"object\" }"),
                tool("fs.write", "{}"),
            ],
            cache_control(&json!({})).as_ref(),
        );
        let system = &req["system"].as_array().expect("system as blocks")[0];
        assert_eq!(system["type"], "text");
        assert_eq!(system["text"], "You are PDH.");
        assert_eq!(system["cache_control"]["type"], "ephemeral");
        let tools = req["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), 2);
        // Only the last tool carries the breakpoint: the tool block list is
        // cached up to and including it, which covers them all.
        assert!(tools[0].get("cache_control").is_none());
        assert_eq!(tools[1]["cache_control"]["type"], "ephemeral");
        assert_eq!(tools[1]["name"], "fs__write");
        // The last message's last block is the rolling breakpoint; earlier
        // messages carry none.
        let messages = req["messages"].as_array().expect("messages");
        assert!(messages[0]["content"][0].get("cache_control").is_none());
        assert_eq!(
            messages[1]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        let wire = serde_json::to_string(&req).expect("json");
        assert_eq!(wire.matches("cache_control").count(), 3);
    }

    #[test]
    fn no_system_prompt_means_no_system_breakpoint() {
        let control = cache_control(&json!({}));
        let req = request_body("claude-sonnet-5", 1024, "", vec![], &[], control.as_ref());
        assert!(req.get("system").is_none());
        assert!(req.get("tools").is_none());
        assert_eq!(req["max_tokens"], 1024);
    }

    #[test]
    fn a_tool_result_last_carries_the_breakpoint_with_the_ttl() {
        let (_, turns) = to_anthropic(&[
            message("user", "read it"),
            Message {
                role: "assistant".to_owned(),
                content: vec![ContentPart::ToolCall(pdh::core::types::ToolCall {
                    call_id: "c1".to_owned(),
                    name: "fs.read".to_owned(),
                    input: "{}".to_owned(),
                })],
            },
            Message {
                role: "tool".to_owned(),
                content: vec![ContentPart::ToolResult(pdh::core::types::ToolResultPart {
                    call_id: "c1".to_owned(),
                    output: "contents".to_owned(),
                    is_error: false,
                })],
            },
        ]);
        let control = cache_control(&json!({ "cache_ttl": "1h" }));
        let req = request_body(
            "m",
            1024,
            "sys",
            turns,
            &[tool("fs.read", "{}")],
            control.as_ref(),
        );
        let last = &req["messages"][2]["content"][0];
        assert_eq!(last["type"], "tool_result");
        assert_eq!(
            last["cache_control"],
            json!({ "type": "ephemeral", "ttl": "1h" })
        );
        assert_eq!(req["system"][0]["cache_control"]["ttl"], "1h");
        assert_eq!(req["tools"][0]["cache_control"]["ttl"], "1h");
        assert!(
            req["messages"][1]["content"][0]
                .get("cache_control")
                .is_none()
        );
    }

    #[test]
    fn thinking_blocks_are_skipped_for_the_breakpoint() {
        let control = cache_control(&json!({}));
        let messages = vec![json!({
            "role": "assistant",
            "content": [
                { "type": "text", "text": "answer" },
                { "type": "thinking", "thinking": "hmm", "signature": "s" },
                { "type": "redacted_thinking", "data": "x" },
            ],
        })];
        let req = request_body("m", 1024, "", messages, &[], control.as_ref());
        let blocks = req["messages"][0]["content"].as_array().expect("blocks");
        assert_eq!(blocks[0]["cache_control"]["type"], "ephemeral");
        assert!(blocks[1].get("cache_control").is_none());
        assert!(blocks[2].get("cache_control").is_none());

        // Only thinking: no block can carry it.
        let messages = vec![json!({
            "role": "assistant",
            "content": [{ "type": "thinking", "thinking": "hmm", "signature": "s" }],
        })];
        let req = request_body("m", 1024, "", messages, &[], control.as_ref());
        assert!(
            !serde_json::to_string(&req)
                .expect("json")
                .contains("cache_control")
        );
    }

    #[test]
    fn cache_false_sends_no_breakpoints() {
        let config = json!({ "cache": false, "cache_ttl": "1h" });
        assert!(cache_control(&config).is_none());
        let req = request_body(
            "m",
            1024,
            "sys",
            to_anthropic(&[message("user", "hi")]).1,
            &[tool("fs.read", "{}")],
            cache_control(&config).as_ref(),
        );
        assert!(
            !serde_json::to_string(&req)
                .expect("json")
                .contains("cache_control")
        );
        assert_eq!(req["system"], json!([{ "type": "text", "text": "sys" }]));
    }
}
