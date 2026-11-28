//! A plain tool-use loop: ask the model, run the tools it calls, repeat until
//! it answers without tools or `max_steps` is reached.
//!
//! Before each model request it asks `codemax-guard@1` (when there is one,
//! ADR 0029) to `check` the turn, which may hand it to the plan model, then
//! `compactor@1` (when there is one) to shrink the view near the context
//! window of the model the request goes to. After the turn it tells the
//! guard (`end`).
//!
//! The loop keeps no conversation state. Every step reads the transcript from
//! `session-store@1` and records what happened as `session.*` events, so the
//! model or the loop itself can be swapped between steps without losing
//! history.
//!
//! Steers (ADR 0021) reach the model through the store at the next step. If
//! one lands after the model's final reply, the loop runs another step
//! instead of finishing. The turn reports `seen`, the newest seq its last
//! look at the store covered, so the daemon can run any steer that came
//! later as the next turn.
//!
//! In code mode (`code.run` offered), three steps in a row that each make a
//! single read call get one note per turn (`session.note`, source
//! `code-mode`) suggesting a script instead (ADR 0031 decision 6).

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "loop-plugin",
});

use exports::pdh::core::agent_loop::Guest;
use pdh::core::host;
use serde_json::{Value, json};

const DEFAULT_MAX_STEPS: u64 = 24;

/// Single read calls in a row before the code-mode nudge.
const NUDGE_AFTER: u32 = 3;

const NUDGE: &str = "That is several single read calls in a row. In code mode, do the reading \
in one code.run script: run independent searches and reads together with Promise.all and return \
only what you need.";

/// Tools that only read (the ones code mode offers inside scripts).
fn is_read(name: &str) -> bool {
    matches!(
        name,
        "fs.read" | "fs.list" | "fs.search" | "git.status" | "git.diff" | "git.log" | "git.show"
    ) || name.starts_with("search.")
}

/// Counts steps that made exactly one call, a read; anything else resets
/// it. Returns the new count.
fn count_single_reads(count: u32, tool_calls: &[Value]) -> u32 {
    match tool_calls {
        [one] if is_read(one["name"].as_str().unwrap_or_default()) => count + 1,
        _ => 0,
    }
}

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
        for key in ["images", "steer_seqs"] {
            if let Some(v) = input.get(key).filter(|v| v.is_array()) {
                user[key] = v.clone();
            }
        }
        emit("session.user", user);
        let out = steps(&session_id, &config, max_steps).await;
        optional("codemax-guard@1", "end", json!({})).await;
        out
    }
}

/// An optional service's answer; null when there is no provider. Other
/// errors are logged and also null: the turn goes on without it.
async fn optional(service: &str, method: &str, args: Value) -> Value {
    match call(service, method, args).await {
        Ok(v) => v,
        Err(error) => {
            if !error.starts_with("no provider for") {
                host::log("warn", &format!("{service} {method} failed: {error}"));
            }
            Value::Null
        }
    }
}

async fn steps(session_id: &str, config: &Value, max_steps: u64) -> Result<String, String> {
    let mut seen: Option<u64> = None;
    let mut single_reads = 0u32;
    let mut nudged = false;
    for step in 0..max_steps {
        // Codemax may hand the turn to the plan model (ADR 0029).
        let guard = optional(
            "codemax-guard@1",
            "check",
            json!({ "step": step, "max_steps": max_steps }),
        )
        .await;
        // Shrink the model's view first if it nears the context window
        // of the model the request goes to (optional; the log keeps
        // everything either way).
        let mut compact = json!({});
        if let Some(model) = guard["model"].as_str() {
            compact["model"] = json!(model);
        }
        optional("compactor@1", "maybe_compact", compact).await;
        let view = call("session-store@1", "view", json!({})).await?;
        let asked_at = view["head"].as_u64();
        seen = asked_at.or(seen);
        let history = view["messages"].clone();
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
        let code_mode = tools
            .as_array()
            .is_some_and(|t| t.iter().any(|s| s["name"] == "code.run"));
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
            // A steer that came while the model answered: answer it too.
            let after = call("session-store@1", "view", json!({})).await?;
            seen = after["head"].as_u64().or(seen);
            if after["last_steer"].as_u64() > asked_at {
                continue;
            }
            emit(
                "session.turn.finished",
                json!({ "session": session_id, "steps": step + 1, "seen": seen }),
            );
            return Ok(
                json!({ "text": response["text"], "steps": step + 1, "seen": seen }).to_string(),
            );
        }
        single_reads = count_single_reads(single_reads, &tool_calls);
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
        // After the results, so the note sits at a safe point.
        if code_mode && !nudged && single_reads >= NUDGE_AFTER {
            nudged = true;
            emit(
                "session.note",
                json!({ "session": session_id, "source": "code-mode", "text": NUDGE, "nudge": "single_reads" }),
            );
        }
    }
    emit(
        "session.turn.finished",
        json!({ "session": session_id, "steps": max_steps, "error": "max_steps", "seen": seen }),
    );
    Err(format!(
        "stopped after max_steps ({max_steps}) without a final answer"
    ))
}

export!(Loop);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_reads_count_until_anything_else() {
        let read = json!({ "name": "fs.read" });
        let grep = json!({ "name": "search.grep" });
        let edit = json!({ "name": "edit.replace" });
        let mut n = 0;
        for calls in [vec![read.clone()], vec![grep.clone()], vec![read.clone()]] {
            n = count_single_reads(n, &calls);
        }
        assert_eq!(n, NUDGE_AFTER);
        assert_eq!(
            count_single_reads(n, &[read.clone(), grep]),
            0,
            "a batch resets it"
        );
        assert_eq!(count_single_reads(2, &[edit]), 0);
        assert_eq!(count_single_reads(2, &[json!({ "name": "code.run" })]), 0);
    }
}
