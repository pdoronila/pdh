//! `codemax-guard@1` (world `service-plugin`, docs/adr/0029): watches a
//! codemax session's implement model for friction and logs
//! `codemax.escalated {turn, signal, evidence, step, at}` when a signal
//! fires. Phase 1 logs only; the handback comes next.
//!
//! Events arrive live through `[events] subscribe` (`call("event", ...)`).
//! On the first one the guard folds the session's log so far (`read-log`),
//! so a resumed session refolds the same state; an escalation already in
//! the log (same `at`) is never logged twice, and one from a turn that has
//! ended is not logged late. The fold lives in `fold`.
//!
//! Methods: `event {seq, topic, payload}`; `status` → the open turn's
//! counters.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "service-plugin",
});

pub mod fold;

use std::cell::RefCell;

use exports::pdh::core::service::Guest;
use pdh::core::host;
use serde_json::{Value, json};

thread_local! {
    /// The fold and the newest seq it has seen.
    static STATE: RefCell<Option<(fold::Guard, u64)>> = const { RefCell::new(None) };
}

fn log_escalation(guard: &mut fold::Guard, e: &fold::Escalation) {
    if guard.is_logged(e.at) || guard.open_turn() != Some(e.turn) {
        return;
    }
    host::emit("codemax.escalated", &e.payload().to_string());
    guard.mark_logged(e.at);
}

/// Folds the log up to now (this event included).
fn catch_up() -> Result<(fold::Guard, u64), String> {
    let cfg: Value = serde_json::from_str(&host::config()).unwrap_or_default();
    let mut guard = fold::Guard::new(fold::Config::from_json(&cfg));
    let topics: Vec<String> = fold::TOPICS.iter().map(|t| (*t).to_owned()).collect();
    let read: Value =
        serde_json::from_str(&host::read_log(None, &topics)?).map_err(|e| e.to_string())?;
    let mut fired = Vec::new();
    for e in read["events"].as_array().into_iter().flatten() {
        fired.extend(guard.apply(e));
    }
    for e in &fired {
        log_escalation(&mut guard, e);
    }
    Ok((guard, read["last"].as_u64().unwrap_or(0)))
}

fn event(e: &Value) -> Result<Value, String> {
    let seq = e["seq"].as_u64().unwrap_or(0);
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if s.is_none() {
            *s = Some(catch_up()?);
            return Ok(json!({}));
        }
        let Some((guard, last)) = s.as_mut() else {
            return Ok(json!({}));
        };
        if seq <= *last {
            return Ok(json!({}));
        }
        *last = seq;
        if let Some(fired) = guard.apply(e) {
            log_escalation(guard, &fired);
            return Ok(json!({ "escalated": fired.payload() }));
        }
        Ok(json!({}))
    })
}

struct Plugin;

impl Guest for Plugin {
    async fn call(method: String, args: String) -> Result<String, String> {
        let args: Value = serde_json::from_str(&args).unwrap_or_default();
        let out = match method.as_str() {
            "event" => event(&args)?,
            "status" => STATE.with(|s| s.borrow().as_ref().map_or(json!({}), |(g, _)| g.status())),
            other => return Err(format!("unknown method {other}")),
        };
        Ok(out.to_string())
    }
}

export!(Plugin);
