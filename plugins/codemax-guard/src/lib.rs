//! `codemax-guard@1` (world `service-plugin`, docs/adr/0029): watches a
//! codemax session's implement model for friction and hands the turn to the
//! plan model when it gets stuck.
//!
//! The loop calls `check {step, max_steps}` before each model request. The
//! guard folds what the log gained since its last call (`read-log`, so a
//! resumed session refolds the same state), and when a signal fired in the
//! open turn it:
//! 1. logs `codemax.escalated {turn, signal, evidence, step, at}`;
//! 2. emits `model.selected {provider, model, by: "codemax"}` for the plan
//!    model (the router routes it ahead of a `/model` pick);
//! 3. logs `codemax.handoff {turn, to: "plan", brief}`, which the session
//!    store places in the view as a user message.
//!
//! `check` answers `{model}`: the model the next request goes to after a
//! handback (the loop passes it to the compactor, whose window must fit), or
//! null. The loop calls `end` after a turn; a turn that ended without it (a
//! cancel) is settled by the next `check`. Settling clears the override and
//! logs `codemax.turn` for a turn the implement model drove, appending the
//! same record to `/data/handbacks.jsonl` (one line per turn, across
//! sessions). `stats {since?, implement?}` sums that file per implement
//! model.
//!
//! Review (decision 6): when a turn the implement model drove ends having
//! changed files, settling logs `codemax.queued {key, kind: "review", round,
//! of, text}` and queues `text` as this session's next turn (`sessions@1`
//! `send`, `notify: false`). That turn runs on the review model (an override
//! with `purpose: "review"`) with no codemax tools; at its end the verdict
//! (the reviewer's JSON block, `pdh-review`) is logged as `codemax.reviewed
//! {turn, of, round, verdict, findings}` and added to the ledger. `changes`
//! queues a fix turn for the implement model (then a review again), at most
//! `review_rounds` rounds; `block`, no verdict, or the last round's findings
//! stay with the user.
//!
//! Tools (`tool@1`): `codemax.escalate {why}` while the implementer drives;
//! `codemax.delegate {instructions}` while the planner has the turn.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "service-plugin",
});

pub mod fold;
pub mod stats;

use std::cell::RefCell;
use std::io::Write as _;

use exports::pdh::core::service::Guest;
use pdh::core::host;
use serde_json::{Value, json};

const LEDGER: &str = "/data/handbacks.jsonl";

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn emit(topic: &str, payload: Value) {
    host::emit(topic, &payload.to_string());
}

/// Splits `provider/model` (a bare provider has no model).
fn model_ref(m: &str) -> Value {
    match m.split_once('/') {
        Some((provider, model)) => json!({ "provider": provider, "model": model }),
        None => json!({ "provider": m, "model": null }),
    }
}

struct State {
    guard: fold::Guard,
    /// The newest seq read.
    last: Option<u64>,
    /// An escalation the fold fired that the next `check` acts on.
    pending: Option<fold::Escalation>,
}

/// Runs `f` on the fold after folding what the log has gained. With `act`
/// (a `check` or `end`) a pending escalation hands back and an ended turn
/// is settled; tools and specs only read.
fn with_guard<T>(
    act: bool,
    max_steps: Option<u64>,
    f: impl FnOnce(&mut fold::Guard, bool) -> T,
) -> Result<(T, Vec<String>), String> {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let State {
            guard,
            last,
            pending,
        } = s.get_or_insert_with(|| {
            let cfg: Value = serde_json::from_str(&host::config()).unwrap_or_default();
            State {
                guard: fold::Guard::new(fold::Config::from_json(&cfg)),
                last: None,
                pending: None,
            }
        });
        if let Some(max_steps) = max_steps {
            guard.set_max_steps(max_steps);
        }
        let topics: Vec<String> = fold::TOPICS.iter().map(|t| (*t).to_owned()).collect();
        let read: Value =
            serde_json::from_str(&host::read_log(*last, &topics)?).map_err(|e| e.to_string())?;
        let mut fired = Vec::new();
        for e in read["events"].as_array().into_iter().flatten() {
            fired.extend(guard.apply(e));
        }
        if let Some(seq) = read["last"].as_u64() {
            *last = Some(seq);
        }
        // Only the open turn's newest unlogged escalation hands back; older
        // ones (a refold) are history.
        if let Some(e) = fired.into_iter().rev().find(|e| !guard.is_logged(e.at)) {
            *pending = Some(e);
        }
        if pending
            .as_ref()
            .is_some_and(|e| guard.open_turn() != Some(e.turn))
        {
            *pending = None;
        }
        let mut queue = Vec::new();
        if act {
            if let Some(e) = pending.take() {
                hand_back(guard, &e);
            }
            if guard.reviewing() && !guard.overridden() {
                route_review(guard);
            }
            queue = settle(guard);
        }
        let waiting = pending.is_some();
        Ok((f(guard, waiting), queue))
    })
}

/// Decision 3: log the escalation, route to the plan model, brief it.
fn hand_back(guard: &mut fold::Guard, e: &fold::Escalation) {
    guard.mark_logged(e.at);
    emit("codemax.escalated", e.payload());
    let Some(plan) = guard.config().plan.clone() else {
        host::log(
            "warn",
            "codemax-guard: no plan model configured; not handing back",
        );
        return;
    };
    let mut selected = model_ref(&plan);
    selected["by"] = json!("codemax");
    emit("model.selected", selected.clone());
    // The fold reads its own events on the next call; mark it now.
    guard.apply(&json!({ "topic": "model.selected", "payload": selected }));
    emit(
        "codemax.handoff",
        json!({ "turn": e.turn, "to": "plan", "model": plan, "brief": guard.brief(e) }),
    );
}

/// A review turn runs on the review model.
fn route_review(guard: &mut fold::Guard) {
    let Some(model) = guard.review_model() else {
        return;
    };
    let mut selected = model_ref(&model);
    selected["by"] = json!("codemax");
    selected["purpose"] = json!("review");
    emit("model.selected", selected.clone());
    guard.apply(&json!({ "topic": "model.selected", "payload": selected }));
}

/// After a turn: clear the override, record the turn (decision 9), log
/// reviews, and return the turns to queue.
fn settle(guard: &mut fold::Guard) -> Vec<String> {
    if guard.open_turn().is_none() && guard.overridden() {
        let cleared = json!({ "provider": null, "cleared": true, "by": "codemax" });
        emit("model.selected", cleared.clone());
        guard.apply(&json!({ "topic": "model.selected", "payload": cleared }));
    }
    let session = serde_json::from_str::<Value>(&host::session_info())
        .ok()
        .and_then(|i| i["session"].as_str().map(str::to_owned))
        .unwrap_or_default();
    for mut record in guard.take_records() {
        emit("codemax.turn", record.clone());
        record["session"] = json!(session);
        if let Err(error) = append(&record) {
            host::log("warn", &format!("codemax-guard: ledger: {error}"));
        }
    }
    let mut queue = Vec::new();
    for action in guard.take_actions() {
        match action {
            fold::Action::Queue {
                key,
                kind,
                of,
                text,
            } => {
                let (name, round) = match kind {
                    fold::Kind::Review { round, .. } => ("review", round),
                    fold::Kind::Fix { round } => ("fix", round),
                    fold::Kind::User => continue,
                };
                let queued =
                    json!({ "key": key, "kind": name, "round": round, "of": of, "text": text });
                emit("codemax.queued", queued.clone());
                guard.apply(&json!({ "topic": "codemax.queued", "payload": queued }));
                queue.push(text);
            }
            fold::Action::Reviewed {
                turn,
                of,
                round,
                verdict,
                date,
            } => {
                emit(
                    "codemax.reviewed",
                    json!({ "turn": turn, "of": of, "round": round,
                            "verdict": verdict["verdict"], "findings": verdict["findings"] }),
                );
                let line = json!({
                    "kind": "review", "session": session, "turn": turn, "of": of, "round": round,
                    "implement": guard.config().implement, "verdict": verdict["verdict"],
                    "findings": verdict["findings"].as_array().map_or(0, Vec::len), "date": date,
                });
                if let Err(error) = append(&line) {
                    host::log("warn", &format!("codemax-guard: ledger: {error}"));
                }
            }
        }
    }
    queue
}

/// Queues `text` as this session's next turn.
async fn queue_turn(text: String) {
    let session = serde_json::from_str::<Value>(&host::session_info())
        .ok()
        .and_then(|i| i["session"].as_str().map(str::to_owned))
        .unwrap_or_default();
    let args = json!({ "id": session, "text": text, "when": "queue", "notify": false });
    if let Err(error) =
        host::call_service("sessions@1".into(), "send".into(), args.to_string()).await
    {
        host::log(
            "warn",
            &format!("codemax-guard: queuing a review turn: {error}"),
        );
    }
}

fn append(record: &Value) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(LEDGER)?;
    writeln!(file, "{record}")
}

fn specs(guard: &fold::Guard) -> Value {
    let mut out = Vec::new();
    if guard.reviewing() {
        return json!(out);
    }
    if guard.offers_escalate() {
        out.push(json!({
            "name": "codemax.escalate",
            "description": "Hand this turn to the plan model when you are stuck (the same error keeps coming back, the plan doesn't fit the code, or you don't know how to go on). Say why; it takes over at the next step.",
            "input_schema": { "type": "object", "properties": {
                "why": { "type": "string", "description": "What you tried and what blocks you" }
            }, "required": ["why"] }
        }));
    }
    if guard.handed() && guard.config().mode != "plan" {
        out.push(json!({
            "name": "codemax.delegate",
            "description": "Hand the turn back to the implement model with a narrower, concrete instruction (what to change, where, and how to check it). Use it once you've unblocked the work; otherwise finish the task yourself.",
            "input_schema": { "type": "object", "properties": {
                "instructions": { "type": "string" }
            }, "required": ["instructions"] }
        }));
    }
    json!(out)
}

fn result(status: &str, text: &str) -> Value {
    if status == "ok" {
        json!({ "result": { "status": "ok", "output": text } })
    } else {
        json!({ "result": { "status": status, "message": text } })
    }
}

/// `pending`: an escalation waits for the next check (the fold fires
/// `asked` from this very call's request).
fn invoke(guard: &mut fold::Guard, pending: bool, args: &Value) -> Value {
    match args["name"].as_str().unwrap_or("") {
        "codemax.escalate" if guard.handed() => result(
            "error",
            "You are the plan model on this turn: finish the work, or hand it back with codemax.delegate.",
        ),
        "codemax.escalate" if pending => result(
            "ok",
            "Handing this turn to the plan model at the next step.",
        ),
        "codemax.escalate" => result(
            "error",
            "No more handbacks on this turn: carry on and finish as well as you can.",
        ),
        "codemax.delegate" if !guard.handed() => result(
            "error",
            "Only the plan model, after a handback, can delegate.",
        ),
        "codemax.delegate" if !guard.can_delegate() => result(
            "error",
            "The handback limit for this turn is reached: finish the task yourself.",
        ),
        "codemax.delegate" => {
            let instructions = args["input"]["instructions"].as_str().unwrap_or("").trim();
            if instructions.is_empty() {
                return result("error", "Say what the implement model should do.");
            }
            let turn = guard.open_turn();
            emit(
                "codemax.delegated",
                json!({ "turn": turn, "instructions": instructions }),
            );
            let cleared = json!({ "provider": null, "cleared": true, "by": "codemax" });
            emit("model.selected", cleared.clone());
            guard.apply(&json!({ "topic": "model.selected", "payload": cleared }));
            let brief = format!(
                "[Codemax] The plan model hands this back to you with these instructions:\n{instructions}\n\nIf you get stuck again, call codemax.escalate."
            );
            emit(
                "codemax.handoff",
                json!({ "turn": turn, "to": "implement", "model": guard.config().implement, "brief": brief }),
            );
            result(
                "ok",
                "Handed back to the implement model; it continues at the next step.",
            )
        }
        other => result("error", &format!("unknown tool {other}")),
    }
}

fn dispatch(method: &str, args: &Value) -> Result<(Value, Vec<String>), String> {
    Ok(match method {
        "check" => with_guard(true, args["max_steps"].as_u64(), |g, _| {
            let model = g.handed().then(|| g.config().plan.clone()).flatten();
            json!({ "model": model, "handed": g.handed() })
        })?,
        "end" => with_guard(true, None, |_, _| json!({}))?,
        "status" => with_guard(false, None, |g, _| g.status())?,
        "specs" => with_guard(false, None, |g, _| specs(g))?,
        "invoke" => with_guard(false, None, |g, pending| invoke(g, pending, args))?,
        "stats" => {
            let text = std::fs::read_to_string(LEDGER).unwrap_or_default();
            (
                stats::sum(&text, args["since"].as_str(), args["implement"].as_str()),
                Vec::new(),
            )
        }
        other => return Err(format!("unknown method {other}")),
    })
}

struct Plugin;

impl Guest for Plugin {
    async fn call(method: String, args: String) -> Result<String, String> {
        let args: Value = serde_json::from_str(&args).unwrap_or_default();
        let (out, queue) = dispatch(&method, &args)?;
        for text in queue {
            queue_turn(text).await;
        }
        Ok(out.to_string())
    }
}

export!(Plugin);
