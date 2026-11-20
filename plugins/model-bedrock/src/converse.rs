//! PDH messages and tools to the Converse API's JSON, and stream events
//! back to chunks.

use serde_json::{Value, json};

/// Tool names: Bedrock allows `[a-zA-Z0-9_-]`; PDH names are dotted.
pub fn encode_name(name: &str) -> String {
    name.replace('.', "__")
}

pub fn decode_name(name: &str) -> String {
    name.replace("__", ".")
}

/// A PDH message, as the plugin sees it (role + parts as JSON).
pub enum Part {
    Text(String),
    Image {
        media_type: String,
        data: String,
    },
    ToolCall {
        call_id: String,
        name: String,
        input: String,
    },
    ToolResult {
        call_id: String,
        output: String,
        is_error: bool,
    },
}

/// `(system, messages)` for Converse: system text blocks; alternating
/// user/assistant turns with tool results in user turns.
pub fn messages(input: &[(String, Vec<Part>)]) -> (Vec<Value>, Vec<Value>) {
    let mut system = Vec::new();
    let mut turns: Vec<(String, Vec<Value>)> = Vec::new();
    for (role, parts) in input {
        if role == "system" {
            for p in parts {
                if let Part::Text(t) = p {
                    system.push(json!({ "text": t }));
                }
            }
            continue;
        }
        let role = if role == "assistant" {
            "assistant"
        } else {
            "user"
        };
        let blocks: Vec<Value> = parts
            .iter()
            .filter_map(|p| match p {
                Part::Text(t) if !t.is_empty() => Some(json!({ "text": t })),
                Part::Image { media_type, data } => Some(json!({
                    "image": { "format": media_type.rsplit('/').next().unwrap_or("png"), "source": { "bytes": data } },
                })),
                Part::ToolCall { call_id, name, input } => Some(json!({
                    "toolUse": { "toolUseId": call_id, "name": encode_name(name),
                                 "input": serde_json::from_str::<Value>(input).unwrap_or_else(|_| json!({})) },
                })),
                Part::ToolResult { call_id, output, is_error } => {
                    let content = match serde_json::from_str::<Value>(output) {
                        Ok(Value::String(s)) => json!([{ "text": s }]),
                        Ok(v @ Value::Object(_)) => json!([{ "json": v }]),
                        Ok(v) => json!([{ "text": v.to_string() }]),
                        Err(_) => json!([{ "text": output }]),
                    };
                    Some(json!({ "toolResult": { "toolUseId": call_id, "content": content,
                                                 "status": if *is_error { "error" } else { "success" } } }))
                }
                _ => None,
            })
            .collect();
        // An image following a tool result belongs to it (a screenshot
        // tool's output): Converse takes images inside toolResult content.
        let mut merged: Vec<Value> = Vec::new();
        for block in blocks {
            if block.get("image").is_some()
                && let Some(content) = merged
                    .last_mut()
                    .and_then(|b| b["toolResult"]["content"].as_array_mut())
            {
                content.push(block);
                continue;
            }
            merged.push(block);
        }
        let blocks = merged;
        if blocks.is_empty() {
            continue;
        }
        match turns.last_mut() {
            Some((last, content)) if last == role => content.extend(blocks),
            _ => turns.push((role.to_owned(), blocks)),
        }
    }
    (
        system,
        turns
            .into_iter()
            .map(|(role, content)| json!({ "role": role, "content": content }))
            .collect(),
    )
}

pub fn tools(specs: &[(String, String, String)]) -> Value {
    let tools: Vec<Value> = specs
        .iter()
        .map(|(name, description, schema)| {
            let schema: Value = serde_json::from_str(schema).unwrap_or_else(|_| json!({ "type": "object" }));
            json!({ "toolSpec": { "name": encode_name(name), "description": description, "inputSchema": { "json": schema } } })
        })
        .collect();
    json!({ "tools": tools })
}

/// What one stream event means for the caller.
#[derive(Debug, PartialEq)]
pub enum Out {
    Text(String),
    Thinking(String),
    ToolCall(Value),
    Usage {
        input: u64,
        output: u64,
        cached: u64,
    },
    Error(String),
    Stop,
    Nothing,
}

/// Open tool-use blocks, by content block index.
#[derive(Default)]
pub struct Stream {
    tools: std::collections::BTreeMap<u64, (String, String, String)>,
}

impl Stream {
    pub fn event(
        &mut self,
        event_type: &str,
        message_type: &str,
        exception: Option<&str>,
        payload: &Value,
    ) -> Out {
        if message_type == "exception" || message_type == "error" {
            let kind = exception.unwrap_or("error");
            let status = match kind {
                "throttlingException" => "HTTP 429",
                "serviceUnavailableException"
                | "internalServerException"
                | "modelStreamErrorException" => "HTTP 503",
                "validationException" => "HTTP 400",
                _ => "HTTP 500",
            };
            return Out::Error(format!(
                "{status} from bedrock ({kind}): {}",
                payload["message"].as_str().unwrap_or_default()
            ));
        }
        let index = payload["contentBlockIndex"].as_u64().unwrap_or(0);
        match event_type {
            "contentBlockStart" => {
                let t = &payload["start"]["toolUse"];
                if let (Some(id), Some(name)) = (t["toolUseId"].as_str(), t["name"].as_str()) {
                    self.tools
                        .insert(index, (id.to_owned(), name.to_owned(), String::new()));
                }
                Out::Nothing
            }
            "contentBlockDelta" => {
                let d = &payload["delta"];
                if let Some(t) = d["text"].as_str() {
                    Out::Text(t.to_owned())
                } else if let Some(t) = d["reasoningContent"]["text"].as_str() {
                    Out::Thinking(t.to_owned())
                } else if let Some(j) = d["toolUse"]["input"].as_str() {
                    if let Some(tool) = self.tools.get_mut(&index) {
                        tool.2.push_str(j);
                    }
                    Out::Nothing
                } else {
                    Out::Nothing
                }
            }
            "contentBlockStop" => match self.tools.remove(&index) {
                Some((id, name, input)) => {
                    let input: Value = serde_json::from_str(&input).unwrap_or_else(|_| json!({}));
                    Out::ToolCall(
                        json!({ "call_id": id, "name": decode_name(&name), "input": input }),
                    )
                }
                None => Out::Nothing,
            },
            "metadata" => {
                let u = &payload["usage"];
                Out::Usage {
                    // PDH counts the whole prompt as input; Converse leaves
                    // cache reads and writes out of `inputTokens`.
                    input: u["inputTokens"].as_u64().unwrap_or(0)
                        + u["cacheReadInputTokens"].as_u64().unwrap_or(0)
                        + u["cacheWriteInputTokens"].as_u64().unwrap_or(0),
                    output: u["outputTokens"].as_u64().unwrap_or(0),
                    cached: u["cacheReadInputTokens"].as_u64().unwrap_or(0),
                }
            }
            "messageStop" => Out::Stop,
            _ => Out::Nothing,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_after_a_tool_result_go_inside_it() {
        let (_, turns) = messages(&[(
            "tool".into(),
            vec![
                Part::ToolResult {
                    call_id: "c".into(),
                    output: "\"shot\"".into(),
                    is_error: false,
                },
                Part::Image {
                    media_type: "image/png".into(),
                    data: "iVBO".into(),
                },
            ],
        )]);
        let content = &turns[0]["content"];
        assert_eq!(content.as_array().unwrap().len(), 1);
        assert_eq!(
            content[0]["toolResult"]["content"][1]["image"]["format"],
            "png"
        );
    }

    #[test]
    fn messages_alternate_and_tools_round_trip() {
        let input = vec![
            ("system".to_owned(), vec![Part::Text("be brief".into())]),
            ("user".to_owned(), vec![Part::Text("read it".into())]),
            (
                "assistant".to_owned(),
                vec![Part::ToolCall {
                    call_id: "t1".into(),
                    name: "fs.read".into(),
                    input: r#"{"path":"a"}"#.into(),
                }],
            ),
            (
                "tool".to_owned(),
                vec![Part::ToolResult {
                    call_id: "t1".into(),
                    output: r#""contents""#.into(),
                    is_error: false,
                }],
            ),
            (
                "tool".to_owned(),
                vec![Part::ToolResult {
                    call_id: "t2".into(),
                    output: r#"{"k":1}"#.into(),
                    is_error: true,
                }],
            ),
        ];
        let (system, turns) = messages(&input);
        assert_eq!(system, vec![json!({ "text": "be brief" })]);
        assert_eq!(turns.len(), 3, "tool results merge into one user turn");
        assert_eq!(turns[1]["content"][0]["toolUse"]["name"], "fs__read");
        assert_eq!(
            turns[2]["content"][0]["toolResult"]["content"][0]["text"],
            "contents"
        );
        assert_eq!(turns[2]["content"][1]["toolResult"]["status"], "error");
        assert_eq!(
            turns[2]["content"][1]["toolResult"]["content"][0]["json"]["k"],
            1
        );

        let mut s = Stream::default();
        assert_eq!(s.event("contentBlockStart", "event", None, &json!({ "contentBlockIndex": 1, "start": { "toolUse": { "toolUseId": "x", "name": "fs__read" } } })), Out::Nothing);
        s.event(
            "contentBlockDelta",
            "event",
            None,
            &json!({ "contentBlockIndex": 1, "delta": { "toolUse": { "input": "{\"path\":" } } }),
        );
        s.event(
            "contentBlockDelta",
            "event",
            None,
            &json!({ "contentBlockIndex": 1, "delta": { "toolUse": { "input": "\"b\"}" } } }),
        );
        assert_eq!(
            s.event(
                "contentBlockStop",
                "event",
                None,
                &json!({ "contentBlockIndex": 1 })
            ),
            Out::ToolCall(json!({ "call_id": "x", "name": "fs.read", "input": { "path": "b" } }))
        );
        match s.event(
            "",
            "exception",
            Some("throttlingException"),
            &json!({ "message": "slow down" }),
        ) {
            Out::Error(e) => assert!(e.starts_with("HTTP 429 from bedrock"), "{e}"),
            other => panic!("{other:?}"),
        }
    }
}
