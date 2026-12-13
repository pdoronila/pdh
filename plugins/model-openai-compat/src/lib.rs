//! `model-provider` for OpenAI-compatible chat completions APIs (DeepSeek,
//! OpenRouter, local servers): streaming text, reasoning and tool calls.
//!
//! Config: `base_url`, `model`, `api_key_env` (granted through the profile's
//! `env`), optional `headers` and `params`. Tool names are sent with `.`
//! encoded as `__` because the API only allows `[a-zA-Z0-9_-]`.
//!
//! Prompt caching through routers:
//! - `cache_key`: a stable per-conversation key (the session id, else a hash
//!   of the first system and user messages) so a non-sticky router sends the
//!   conversation to the same backend. `"prompt_cache_key"` (default) sends
//!   body field `prompt_cache_key`, `"session_id"` body field `session_id`
//!   (OpenRouter's sticky routing), `"both"` both, `"off"` nothing. When not
//!   off, header `x-session-id` carries the key too.
//! - `cache_control`: `"auto"` (default: on for Claude models, ids containing
//!   `claude` or starting with `anthropic/`), `true` or `false`. When on, the
//!   system message and the last user/tool message's last text part carry an
//!   Anthropic `cache_control` breakpoint (routers pass it through).
//! - `cache_ttl`: optional, e.g. `"1h"`, added as `ttl` to each breakpoint.
//!
//! `params` (config, then the request's) are applied last and override all
//! of the above.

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

struct OpenAiCompat;

/// Longest cache key sent (OpenAI's `prompt_cache_key` limit).
const MAX_KEY_LEN: usize = 64;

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

/// FNV-1a, 64 bits: a stable hash without a dependency.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// The conversation's cache key: the session id, or (outside a session) a
/// hash of the first system and first user message, which stay the same for
/// the whole conversation. At most 64 characters.
fn cache_key(session: &str, messages: &[Message]) -> String {
    let key = if session.is_empty() {
        let first = |role: &str| {
            messages
                .iter()
                .find(|m| m.role == role)
                .map(text_of)
                .unwrap_or_default()
        };
        let seed = format!("{}\u{0}{}", first("system"), first("user"));
        format!("pdh-{:016x}", fnv1a(seed.as_bytes()))
    } else {
        session.to_owned()
    };
    key.chars().take(MAX_KEY_LEN).collect()
}

/// Where the cache key goes, from config `cache_key`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum KeyMode {
    PromptCacheKey,
    SessionId,
    Both,
    Off,
}

fn key_mode(config: &Value) -> KeyMode {
    match config["cache_key"].as_str() {
        Some("session_id") => KeyMode::SessionId,
        Some("both") => KeyMode::Both,
        Some("off") => KeyMode::Off,
        _ => KeyMode::PromptCacheKey,
    }
}

/// Whether to send explicit `cache_control` breakpoints: config
/// `cache_control` true/false, or `"auto"` (default): on for Claude models.
fn wants_cache_control(config: &Value, model: &str) -> bool {
    match &config["cache_control"] {
        Value::Bool(on) => *on,
        _ => {
            let model = model.to_ascii_lowercase();
            model.contains("claude") || model.starts_with("anthropic/")
        }
    }
}

/// Marks one message's content as a cache breakpoint: string content becomes
/// a one-part text array, array content gets the mark on its last text part.
/// Returns whether a mark was placed (empty text can't carry one).
fn mark_content(message: &mut Value, control: &Value) -> bool {
    match message["content"].take() {
        Value::String(text) if !text.is_empty() => {
            message["content"] =
                json!([{ "type": "text", "text": text, "cache_control": control }]);
            true
        }
        Value::Array(mut parts) => {
            let marked = parts
                .iter_mut()
                .rev()
                .find(|p| p["type"] == "text" && p["text"].as_str().is_some_and(|t| !t.is_empty()))
                .map(|p| p["cache_control"] = control.clone())
                .is_some();
            message["content"] = parts.into();
            marked
        }
        other => {
            message["content"] = other;
            false
        }
    }
}

/// Adds the two breakpoints: the (first) system message and the last
/// message when it is a user or tool message.
fn add_cache_control(messages: &mut [Value], ttl: Option<&str>) {
    let mut control = json!({ "type": "ephemeral" });
    if let Some(ttl) = ttl {
        control["ttl"] = ttl.into();
    }
    let system = messages.iter().position(|m| m["role"] == "system");
    if let Some(i) = system {
        mark_content(&mut messages[i], &control);
    }
    if let Some((i, last)) = messages.iter_mut().enumerate().last()
        && Some(i) != system
        && matches!(last["role"].as_str(), Some("user" | "tool"))
    {
        mark_content(last, &control);
    }
}

/// The outgoing chat-completions body: messages, tools, the cache key and
/// breakpoints, then config `params` and the request's `params` on top.
fn request_body(
    config: &Value,
    model: &str,
    messages: &[Message],
    tools: &[ToolSpec],
    req_params: &str,
    key: &str,
) -> Map<String, Value> {
    let mut body = Map::new();
    body.insert("model".into(), model.into());
    let mut wire = to_openai(messages);
    if wants_cache_control(config, model) {
        add_cache_control(&mut wire, config["cache_ttl"].as_str());
    }
    body.insert("messages".into(), wire.into());
    if !tools.is_empty() {
        let tools: Vec<Value> = tools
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
    let mode = key_mode(config);
    if matches!(mode, KeyMode::PromptCacheKey | KeyMode::Both) {
        body.insert("prompt_cache_key".into(), key.into());
    }
    if matches!(mode, KeyMode::SessionId | KeyMode::Both) {
        body.insert("session_id".into(), key.into());
    }
    for params in [
        &config["params"],
        &serde_json::from_str::<Value>(req_params).unwrap_or_default(),
    ] {
        if let Some(params) = params.as_object() {
            body.extend(params.clone());
        }
    }
    body
}

/// The cache key header, unless `cache_key` is off.
fn cache_headers(config: &Value, key: &str) -> Vec<(String, String)> {
    if key_mode(config) == KeyMode::Off {
        Vec::new()
    } else {
        vec![("x-session-id".to_owned(), key.to_owned())]
    }
}

/// Usage from a chat-completions `usage` object. Cached tokens come from
/// `prompt_tokens_details.cached_tokens`, else DeepSeek's
/// `prompt_cache_hit_tokens`, else an Anthropic-style
/// `cache_read_input_tokens` passthrough. When the usage is Anthropic-style
/// and `prompt_tokens` leaves the cache reads and writes out, they are added
/// back: PDH's input is the whole prompt, cached the part read from cache.
fn parse_usage(u: &Value) -> Usage {
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let prompt = n(&u["prompt_tokens"]);
    let read = n(&u["cache_read_input_tokens"]);
    let creation = n(&u["cache_creation_input_tokens"]);
    let cached = [
        &u["prompt_tokens_details"]["cached_tokens"],
        &u["prompt_cache_hit_tokens"],
        &u["cache_read_input_tokens"],
    ]
    .into_iter()
    .map(n)
    .find(|&c| c > 0)
    .unwrap_or(0);
    let anthropic_style = u.get("cache_read_input_tokens").is_some()
        || u.get("cache_creation_input_tokens").is_some();
    let input = if anthropic_style && prompt < read + creation {
        prompt + read + creation
    } else {
        prompt
    };
    let clamp = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
    Usage {
        input_tokens: clamp(input),
        output_tokens: clamp(n(&u["completion_tokens"])),
        cached_tokens: clamp(cached.min(input)),
    }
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

        let session = serde_json::from_str::<Value>(&host::session_info())
            .ok()
            .and_then(|info| info["session"].as_str().map(str::to_owned))
            .unwrap_or_default();
        let key = cache_key(&session, &req.messages);
        let body = request_body(
            &config,
            &model,
            &req.messages,
            &req.tools,
            &req.params,
            &key,
        );

        let mut headers = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("accept".to_owned(), "text/event-stream".to_owned()),
        ];
        if let Some(var) = config["api_key_env"].as_str() {
            let key = std::env::var(var)
                .map_err(|_| format!("{var} is not set or not granted in the profile's env"))?;
            headers.push(("authorization".to_owned(), format!("Bearer {key}")));
        }
        headers.extend(cache_headers(&config, &key));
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
                        usage = parse_usage(u);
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

#[cfg(test)]
mod tests {
    use super::*;
    use pdh::core::types::{ImageRef, ToolResultPart};

    fn message(role: &str, text: &str) -> Message {
        Message {
            role: role.to_owned(),
            content: vec![ContentPart::Text(text.to_owned())],
        }
    }

    fn tool_result(output: &str) -> Message {
        Message {
            role: "tool".to_owned(),
            content: vec![ContentPart::ToolResult(ToolResultPart {
                call_id: "c1".to_owned(),
                output: output.to_owned(),
                is_error: false,
            })],
        }
    }

    fn conversation() -> Vec<Message> {
        vec![
            message("system", "You are PDH."),
            message("user", "hi"),
            message("assistant", "hello"),
            message("user", "fix it"),
        ]
    }

    fn body(config: Value, model: &str, messages: &[Message]) -> Map<String, Value> {
        request_body(&config, model, messages, &[], "", "sess-1")
    }

    #[test]
    fn the_cache_key_is_the_session_or_a_stable_hash() {
        let messages = conversation();
        assert_eq!(cache_key("sess-1", &messages), "sess-1");
        let long = "x".repeat(100);
        assert_eq!(cache_key(&long, &messages).len(), 64);
        // Without a session: a hash of the first system and user messages,
        // the same as the conversation grows.
        let key = cache_key("", &messages);
        assert!(key.starts_with("pdh-") && key.len() <= 64);
        assert_eq!(key, cache_key("", &messages[..2]));
        assert_ne!(
            key,
            cache_key(
                "",
                &[message("system", "You are PDH."), message("user", "bye")]
            )
        );
    }

    #[test]
    fn cache_key_modes_pick_the_body_fields_and_header() {
        let messages = conversation();
        let b = body(json!({}), "deepseek-chat", &messages);
        assert_eq!(b["prompt_cache_key"], "sess-1");
        assert!(b.get("session_id").is_none());
        let b = body(json!({ "cache_key": "session_id" }), "m", &messages);
        assert_eq!(b["session_id"], "sess-1");
        assert!(b.get("prompt_cache_key").is_none());
        let b = body(json!({ "cache_key": "both" }), "m", &messages);
        assert_eq!(b["session_id"], "sess-1");
        assert_eq!(b["prompt_cache_key"], "sess-1");
        let b = body(json!({ "cache_key": "off" }), "m", &messages);
        assert!(b.get("session_id").is_none() && b.get("prompt_cache_key").is_none());

        assert_eq!(
            cache_headers(&json!({}), "sess-1"),
            vec![("x-session-id".to_owned(), "sess-1".to_owned())]
        );
        assert!(cache_headers(&json!({ "cache_key": "off" }), "sess-1").is_empty());
    }

    #[test]
    fn params_override_the_cache_fields() {
        let config = json!({ "params": { "prompt_cache_key": "mine", "temperature": 0 } });
        let b = request_body(
            &config,
            "m",
            &conversation(),
            &[],
            r#"{"temperature": 1}"#,
            "k",
        );
        assert_eq!(b["prompt_cache_key"], "mine");
        assert_eq!(b["temperature"], 1);
    }

    #[test]
    fn claude_models_get_two_breakpoints_by_default() {
        for model in [
            "anthropic/claude-sonnet-5",
            "claude-opus-5-5",
            "Anthropic/x",
        ] {
            let b = body(json!({}), model, &conversation());
            let messages = b["messages"].as_array().expect("messages");
            assert_eq!(
                messages[0]["content"],
                json!([{ "type": "text", "text": "You are PDH.", "cache_control": { "type": "ephemeral" } }]),
                "{model}"
            );
            assert_eq!(messages[1]["content"], "hi");
            assert_eq!(messages[2]["content"], "hello");
            assert_eq!(
                messages[3]["content"],
                json!([{ "type": "text", "text": "fix it", "cache_control": { "type": "ephemeral" } }])
            );
        }
        // Other models: plain strings, no breakpoints.
        let b = body(json!({}), "deepseek-chat", &conversation());
        assert!(!b["messages"].to_string().contains("cache_control"));
    }

    #[test]
    fn cache_control_can_be_forced_on_or_off_with_a_ttl() {
        let b = body(
            json!({ "cache_control": false }),
            "anthropic/claude-sonnet-5",
            &conversation(),
        );
        assert!(!b["messages"].to_string().contains("cache_control"));
        let b = body(
            json!({ "cache_control": true, "cache_ttl": "1h" }),
            "glm-5",
            &conversation(),
        );
        let messages = b["messages"].as_array().expect("messages");
        assert_eq!(
            messages[0]["content"][0]["cache_control"],
            json!({ "type": "ephemeral", "ttl": "1h" })
        );
        assert_eq!(
            messages[3]["content"][0]["cache_control"],
            json!({ "type": "ephemeral", "ttl": "1h" })
        );
        assert_eq!(
            b["messages"].to_string().matches("cache_control").count(),
            2
        );
    }

    #[test]
    fn the_last_tool_message_or_text_part_is_marked_and_assistant_last_is_not() {
        let config = json!({ "cache_control": true });
        let mut messages = conversation();
        messages.push(message("assistant", "calling"));
        messages.push(tool_result("42"));
        let b = body(config.clone(), "m", &messages);
        let last = b["messages"]
            .as_array()
            .and_then(|m| m.last())
            .expect("last");
        assert_eq!(last["role"], "tool");
        assert_eq!(
            last["content"],
            json!([{ "type": "text", "text": "42", "cache_control": { "type": "ephemeral" } }])
        );

        messages.push(message("assistant", "done"));
        let b = body(config.clone(), "m", &messages);
        assert_eq!(
            b["messages"].to_string().matches("cache_control").count(),
            1
        );

        // A user message with an image: the text part carries the mark.
        let with_image = Message {
            role: "user".to_owned(),
            content: vec![
                ContentPart::Text("look".to_owned()),
                ContentPart::Image(ImageRef {
                    media_type: "image/png".to_owned(),
                    data: "AAAA".to_owned(),
                }),
            ],
        };
        let b = body(config, "m", &[message("system", "s"), with_image]);
        let parts = &b["messages"][1]["content"];
        assert_eq!(parts[0]["cache_control"]["type"], "ephemeral");
        assert!(parts[1].get("cache_control").is_none());
    }

    fn usage(u: Value) -> (u32, u32, u32) {
        let u = parse_usage(&u);
        (u.input_tokens, u.output_tokens, u.cached_tokens)
    }

    #[test]
    fn usage_reads_cached_tokens_from_each_dialect() {
        // OpenAI.
        assert_eq!(
            usage(
                json!({ "prompt_tokens": 1000, "completion_tokens": 10, "prompt_tokens_details": { "cached_tokens": 800 } })
            ),
            (1000, 10, 800)
        );
        // DeepSeek native.
        assert_eq!(
            usage(
                json!({ "prompt_tokens": 1000, "completion_tokens": 10, "prompt_cache_hit_tokens": 600, "prompt_cache_miss_tokens": 400 })
            ),
            (1000, 10, 600)
        );
        // Anthropic-style passthrough where prompt_tokens is the whole prompt.
        assert_eq!(
            usage(
                json!({ "prompt_tokens": 1000, "completion_tokens": 10, "cache_read_input_tokens": 700, "cache_creation_input_tokens": 200 })
            ),
            (1000, 10, 700)
        );
        // Anthropic-style where prompt_tokens leaves reads and writes out.
        assert_eq!(
            usage(
                json!({ "prompt_tokens": 50, "completion_tokens": 10, "cache_read_input_tokens": 700, "cache_creation_input_tokens": 200 })
            ),
            (950, 10, 700)
        );
        // An empty details object falls through to the next field.
        assert_eq!(
            usage(
                json!({ "prompt_tokens": 100, "prompt_tokens_details": { "cached_tokens": 0 }, "prompt_cache_hit_tokens": 40 })
            ),
            (100, 0, 40)
        );
        // Cached never exceeds input.
        assert_eq!(
            usage(
                json!({ "prompt_tokens": 100, "prompt_tokens_details": { "cached_tokens": 500 } })
            ),
            (100, 0, 100)
        );
        assert_eq!(usage(json!({})), (0, 0, 0));
    }
}
