//! {{name}}: a PDH agent loop (world `loop-plugin`) that asks the model once
//! and records the exchange. A real loop also runs tools (see loop-react).

wit_bindgen::generate!({
    path: "{{wit}}",
    world: "loop-plugin",
});

use exports::pdh::core::agent_loop::Guest;
use pdh::core::host;
use serde_json::{Value, json};

struct Plugin;

async fn call(service: &str, method: &str, args: Value) -> Result<Value, String> {
    let out = host::call_service(service.into(), method.into(), args.to_string()).await?;
    serde_json::from_str(&out).map_err(|e| e.to_string())
}

impl Guest for Plugin {
    async fn run_turn(session_id: String, input: String) -> Result<String, String> {
        let input: Value = serde_json::from_str(&input).unwrap_or(Value::String(input));
        let text = input["text"].as_str().or(input.as_str()).unwrap_or_default().to_owned();
        host::emit("session.user", &json!({ "session": session_id, "text": text }).to_string());
        let history = call("session-store@1", "messages", json!({})).await?;
        let response = call("model@1", "complete", json!({ "messages": history, "tools": [] })).await?;
        host::emit(
            "session.assistant",
            &json!({ "session": session_id, "step": 0, "text": response["text"], "tool_calls": [] }).to_string(),
        );
        host::emit("session.turn.finished", &json!({ "session": session_id, "steps": 1 }).to_string());
        Ok(json!({ "text": response["text"], "steps": 1 }).to_string())
    }
}

export!(Plugin);
