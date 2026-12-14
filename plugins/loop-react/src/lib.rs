//! A plain tool-use loop: ask the model, run the tools it calls, repeat until
//! it answers without tools. At `max_steps`, a person can approve another
//! batch in the same turn. In auto mode the registry approves that ask
//! itself (`{approved, auto: true}`) and the loop notes it (`session.note`,
//! source `loop`). An ask that times out (`continue_timeout_s`) pauses the
//! turn: it ends incomplete with `paused: true`.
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
        let batch = config["max_steps"].as_u64().unwrap_or(DEFAULT_MAX_STEPS);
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
        let turn = host::emit_caused("session.user", &user.to_string(), None)?;
        let out = steps(&session_id, &config, batch, turn).await;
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

/// The `tool-registry@1` `ask` for another batch of steps. It waits for the
/// person (a missing `timeout_s` means no deadline) unless the loop config
/// sets a positive `continue_timeout_s`. Headless runs still end: `--yes`
/// refuses guarded asks, a non-terminal stdin declines and a cancel ends
/// the wait.
fn continue_request(config: &Value, turn: u64, steps: u64, more: u64) -> Value {
    let reason = format!(
        "Reached {steps} steps without a final answer. Continue this turn for up to {more} more steps?"
    );
    let mut ask = json!({ "call_id": format!("loop-continue-{turn}-{steps}"), "name": "loop.continue",
                          "input": { "steps": steps, "additional_steps": more }, "reason": reason,
                          "guarded": true, "cause": turn });
    // The registry treats 0 as an immediate timeout, so 0 means "wait".
    if let Some(s) = config["continue_timeout_s"].as_u64().filter(|s| *s > 0) {
        ask["timeout_s"] = json!(s);
    }
    ask
}

/// What the loop does with the answer to a continue ask.
#[derive(Debug, PartialEq, Eq)]
enum AfterAsk {
    Continue,
    /// Auto mode (ADR 0018): the registry approved it without asking.
    AutoContinue,
    /// The ask timed out: nobody answered, so the turn waits for the person.
    Paused,
    Refused,
}

fn after_ask(answer: &Value) -> AfterAsk {
    if answer["approved"] == true && answer["auto"] == true {
        AfterAsk::AutoContinue
    } else if answer["approved"] == true {
        AfterAsk::Continue
    } else if answer["timed_out"] == true {
        AfterAsk::Paused
    } else {
        AfterAsk::Refused
    }
}

/// The `session.turn.incomplete` payload and the turn's result when the loop
/// stops at `max_steps` (refused, or paused when `paused`).
fn stopped(
    session_id: &str,
    steps: u64,
    more: u64,
    paused: bool,
    seen: Option<u64>,
) -> (Value, Value) {
    let message = if paused {
        format!("Paused after {steps} steps: waiting for you to continue")
    } else {
        format!(
            "Stopped after {steps} steps without a final answer: continuation was not approved."
        )
    };
    let mut event = json!({ "session": session_id, "steps": steps, "reason": "max_steps",
                            "message": message, "seen": seen });
    let mut out =
        json!({ "status": "incomplete", "message": message, "steps": steps, "seen": seen });
    if paused {
        event["paused"] = json!(true);
        event["additional_steps"] = json!(more);
        out["paused"] = json!(true);
    }
    (event, out)
}

/// What a step's model request carries besides messages and tools: the
/// configured `model` and `params`, when set. The compactor gets the same
/// (`maybe_compact {step}`) so its summary request matches the step's.
fn step_fields(config: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for key in ["model", "params"] {
        if let Some(value) = config.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    Value::Object(out)
}

async fn steps(session_id: &str, config: &Value, batch: u64, turn: u64) -> Result<String, String> {
    let mut seen: Option<u64> = None;
    let mut single_reads = 0u32;
    let mut nudged = false;
    let mut max_steps = batch;
    let mut completed = 0u64;
    loop {
        if completed == max_steps {
            let more = batch.min(u64::MAX - completed);
            let next = if more == 0 {
                AfterAsk::Refused
            } else {
                let ask = continue_request(config, turn, completed, more);
                after_ask(&optional("tool-registry@1", "ask", ask).await)
            };
            if next == AfterAsk::AutoContinue {
                emit(
                    "session.note",
                    json!({ "session": session_id, "source": "loop", "auto_continue": true,
                            "text": format!("Auto mode: continuing past {completed} steps (up to {})", completed + more) }),
                );
            } else if next != AfterAsk::Continue {
                let (event, out) =
                    stopped(session_id, completed, more, next == AfterAsk::Paused, seen);
                emit("session.turn.incomplete", event);
                return Ok(out.to_string());
            }
            max_steps += more;
        }
        let step = completed;
        completed += 1;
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
        // `step`: what the request carries besides messages and tools, so a
        // summary request can match it (the provider's cached prefix).
        let mut compact = json!({ "step": step_fields(config) });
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
        let mut request = step_fields(config);
        request["messages"] = Value::Array(messages);
        request["tools"] = tools;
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
}

export!(Loop);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_fields_are_the_configured_model_and_params_only() {
        let config = json!({ "max_steps": 3, "model": "opus", "params": { "temperature": 0 } });
        assert_eq!(
            step_fields(&config),
            json!({ "model": "opus", "params": { "temperature": 0 } })
        );
        assert_eq!(step_fields(&json!({ "max_steps": 3 })), json!({}));
    }

    #[test]
    fn continue_waits_for_the_person_unless_a_timeout_is_set() {
        for config in [json!({}), json!({ "continue_timeout_s": 0 })] {
            let ask = continue_request(&config, 7, 24, 24);
            assert!(ask.get("timeout_s").is_none(), "{config}");
            assert_eq!(ask["guarded"], true);
            assert_eq!(ask["call_id"], "loop-continue-7-24");
        }
        let ask = continue_request(&json!({ "continue_timeout_s": 600 }), 7, 24, 24);
        assert_eq!(ask["timeout_s"], 600);
    }

    #[test]
    fn ask_answers_continue_pause_or_refuse() {
        assert_eq!(after_ask(&json!({ "approved": true })), AfterAsk::Continue);
        assert_eq!(
            after_ask(&json!({ "approved": true, "auto": true })),
            AfterAsk::AutoContinue,
            "auto mode: the registry approved it"
        );
        assert_eq!(
            after_ask(&json!({ "approved": false, "auto": true })),
            AfterAsk::Refused
        );
        assert_eq!(
            after_ask(&json!({ "approved": false, "timed_out": true })),
            AfterAsk::Paused
        );
        assert_eq!(after_ask(&json!({ "approved": false })), AfterAsk::Refused);
        assert_eq!(after_ask(&Value::Null), AfterAsk::Refused, "no registry");
    }

    #[test]
    fn timed_out_ask_pauses_the_turn() {
        let (event, out) = stopped("s1", 24, 24, true, Some(9));
        assert_eq!(event["paused"], true);
        assert_eq!(event["reason"], "max_steps");
        assert_eq!(event["additional_steps"], 24);
        assert_eq!(
            event["message"],
            "Paused after 24 steps: waiting for you to continue"
        );
        assert_eq!(out["status"], "incomplete");
        assert_eq!(out["paused"], true);
        assert_eq!(out["seen"], 9);
    }

    #[test]
    fn refused_ask_keeps_todays_message() {
        let (event, out) = stopped("s1", 24, 24, false, None);
        let message =
            "Stopped after 24 steps without a final answer: continuation was not approved.";
        assert_eq!(event["message"], message);
        assert_eq!(event["reason"], "max_steps");
        assert!(event.get("paused").is_none());
        assert_eq!(out["message"], message);
        assert!(out.get("paused").is_none());
    }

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
