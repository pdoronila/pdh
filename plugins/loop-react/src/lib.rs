//! A plain tool-use loop: ask the model, run the tools it calls, repeat until
//! it answers without tools or `max_steps` is reached.
//!
//! Before each model request it asks `compactor@1` (when there is one) to
//! shrink the view near the context window.
//!
//! The loop keeps no conversation state. Every step reads the transcript from
//! `session-store@1` and records what happened as `session.*` events, so the
//! model or the loop itself can be swapped between steps without losing
//! history.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "loop-plugin",
});

use exports::pdh::core::agent_loop::Guest;
use pdh::core::host;
use serde_json::{Value, json};

const DEFAULT_MAX_STEPS: u64 = 24;

struct Loop;

async fn call(service: &str, method: &str, args: Value) -> Result<Value, String> {
    let out = host::call_service(service.into(), method.into(), args.to_string()).await?;
    serde_json::from_str(&out).map_err(|e| format!("{service}.{method} returned non-JSON: {e}"))
}

fn emit(topic: &str, payload: Value) {
    host::emit(topic, &payload.to_string());
}

impl Guest for Loop {
    async fn run_turn(session_id: String, user_input: String) -> Result<String, String> {
        let config: Value = serde_json::from_str(&host::config()).unwrap_or_default();
        let max_steps = config["max_steps"].as_u64().unwrap_or(DEFAULT_MAX_STEPS);
        let input: Value = serde_json::from_str(&user_input).unwrap_or(Value::String(user_input));
        let text = input
            .as_str()
            .map(str::to_owned)
            .or_else(|| input["text"].as_str().map(str::to_owned))
            .ok_or("run_turn needs text input")?;

        let mut user = json!({ "session": session_id, "text": text });
        if let Some(images) = input.get("images").filter(|i| i.is_array()) {
            user["images"] = images.clone();
        }
        emit("session.user", user);
        for step in 0..max_steps {
            // Shrink the model's view first if it nears the context window
            // (optional; the log keeps everything either way).
            if let Err(error) = call("compactor@1", "maybe_compact", json!({})).await
                && !error.starts_with("no provider for")
            {
                host::log("warn", &format!("compaction failed: {error}"));
            }
            let history = call("session-store@1", "messages", json!({})).await?;
            // The system prompt is assembled from prompt-section plugins; the
            // loop owns no prompt text. Without an assembler there is none.
            let system = call("prompt@1", "assemble", json!({}))
                .await
                .ok()
                .and_then(|p| p["text"].as_str().map(str::to_owned))
                .filter(|t| !t.is_empty());
            let mut messages: Vec<Value> = system
                .map(|text| json!({ "role": "system", "content": [{ "type": "text", "text": text }] }))
                .into_iter()
                .collect();
            messages.extend(history.as_array().cloned().unwrap_or_default());
            let tools = call("tool-registry@1", "specs", json!({})).await?;
            let mut request = json!({ "messages": messages, "tools": tools });
            for key in ["model", "params"] {
                if let (Some(value), Some(obj)) = (config.get(key), request.as_object_mut()) {
                    obj.insert(key.into(), value.clone());
                }
            }
            let response = call("model@1", "complete", request).await?;
            let tool_calls = response["tool_calls"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            emit(
                "session.assistant",
                json!({ "session": session_id, "step": step, "text": response["text"], "tool_calls": tool_calls }),
            );
            if tool_calls.is_empty() {
                emit(
                    "session.turn.finished",
                    json!({ "session": session_id, "steps": step + 1 }),
                );
                return Ok(json!({ "text": response["text"], "steps": step + 1 }).to_string());
            }
            for tool_call in tool_calls {
                let result = call(
                    "tool-registry@1",
                    "dispatch",
                    json!({ "call_id": tool_call["call_id"], "name": tool_call["name"], "input": tool_call["input"] }),
                )
                .await?;
                let ok = result["status"] == "ok";
                let output = if ok {
                    result["output"].clone()
                } else {
                    json!({ "status": result["status"], "message": result["message"] })
                };
                emit(
                    "session.tool_result",
                    json!({ "session": session_id, "call_id": tool_call["call_id"], "output": output, "is_error": !ok }),
                );
            }
        }
        emit(
            "session.turn.finished",
            json!({ "session": session_id, "steps": max_steps, "error": "max_steps" }),
        );
        Err(format!(
            "stopped after max_steps ({max_steps}) without a final answer"
        ))
    }
}

export!(Loop);
