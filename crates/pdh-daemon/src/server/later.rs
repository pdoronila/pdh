//! A paused turn's "Continue?" question. When a background session's
//! continue ask at `max_steps` times out, loop-react ends the turn
//! incomplete with `paused: true`; the daemon then leaves a `later`
//! `loop.continue` approval open in that session (shown in the approval bar,
//! under the parent for a child), for the person to answer when they are
//! back. Yes continues the same session with a new turn; no leaves the turn
//! incomplete. `sessions@1.wait` answers `paused` while it is open.

use serde_json::{Value, json};

/// The end of a later offer's call id.
const SUFFIX: &str = "-later";

/// The tool name the offer asks about.
pub const NAME: &str = "loop.continue";

/// Whether `call_id` is a later offer's.
pub fn is_later(call_id: &str) -> bool {
    call_id.starts_with("loop-continue-") && call_id.ends_with(SUFFIX)
}

/// The offer's call id for the paused turn's `session.turn.incomplete` at `seq`.
pub fn call_id(seq: u64) -> String {
    format!("loop-continue-{seq}{SUFFIX}")
}

/// What the offer asks.
pub fn reason(steps: u64, more: u64) -> String {
    format!(
        "Paused at {steps} steps while you were away. Continue this task for up to {more} more steps?"
    )
}

/// The continuation turn's text, after a yes.
pub fn continuation(more: u64) -> String {
    format!("Continue the task from where you stopped; you have {more} more steps.")
}

/// The `session.turn.incomplete` payload that ends a paused turn whose
/// yes could not start its continuation (`error`): not paused, so
/// [`last_pause`] reads the turn as over.
pub fn not_continued(error: &str) -> Value {
    json!({ "message": format!("Could not continue the paused turn: {error}"),
            "continued": false })
}

/// The `tool.call.approval.requested` payload for a paused turn's
/// `session.turn.incomplete` (`seq`, `paused`): guarded, so automatic
/// approval (`--yes`) refuses it.
pub fn offer(seq: u64, paused: &Value) -> Value {
    let steps = paused["steps"].as_u64().unwrap_or(0);
    let more = paused["additional_steps"].as_u64().unwrap_or(steps);
    json!({ "call_id": call_id(seq), "name": NAME,
            "input": { "steps": steps, "additional_steps": more },
            "reason": reason(steps, more),
            "guarded": true, "external": true, "later": true })
}

/// Where a log's last turn stands, if it ended paused.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// Nobody answered yet (the offer may not be logged yet either).
    Open,
    /// Yes: a continuation turn starts (or is about to).
    Approved,
    /// No (or a new turn started instead).
    Refused,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pause {
    /// The `session.turn.incomplete` event's seq (the pause's id).
    pub seq: u64,
    /// Its payload (`steps`, `additional_steps`, `message`).
    pub payload: Value,
    /// The offer's request seq, once logged.
    pub offer: Option<u64>,
    pub answer: Answer,
}

impl Pause {
    pub fn steps(&self) -> u64 {
        self.payload["steps"].as_u64().unwrap_or(0)
    }

    pub fn more(&self) -> u64 {
        self.payload["additional_steps"]
            .as_u64()
            .unwrap_or(self.steps())
    }

    /// `sessions@1.wait`'s answer while the offer is open.
    pub fn status(&self, text: &str) -> Value {
        json!({ "status": "paused", "text": text, "pause": self.seq,
                "error": self.payload["message"], "reason": reason(self.steps(), self.more()),
                "steps": self.steps(), "additional_steps": self.more() })
    }
}

/// The events [`last_pause`] reads.
pub fn wants(topic: &str, payload: &Value) -> bool {
    match topic {
        "session.user" => true,
        t if t.starts_with("session.turn.") => true,
        "tool.call.approval.requested" | "tool.call.approval.resolved" => {
            payload["call_id"].as_str().is_some_and(is_later)
        }
        _ => false,
    }
}

/// The last turn's pause in `events` (`(seq, topic, payload)` in log
/// order), if it ended paused and no turn started since.
pub fn last_pause<'a>(
    events: impl IntoIterator<Item = (u64, &'a str, &'a Value)>,
) -> Option<Pause> {
    let mut last: Option<Pause> = None;
    for (seq, topic, payload) in events {
        match topic {
            "session.user" => last = None,
            "session.turn.incomplete" if payload["paused"] == true => {
                last = Some(Pause {
                    seq,
                    payload: payload.clone(),
                    offer: None,
                    answer: Answer::Open,
                });
            }
            "session.turn.finished"
            | "session.turn.failed"
            | "session.turn.cancelled"
            | "session.turn.incomplete" => last = None,
            "tool.call.approval.requested" | "tool.call.approval.resolved" => {
                let Some(p) = last.as_mut() else { continue };
                if payload["call_id"].as_str() != Some(call_id(p.seq).as_str()) {
                    continue;
                }
                if topic == "tool.call.approval.requested" {
                    p.offer = Some(seq);
                } else if p.answer == Answer::Open {
                    p.answer = if payload["approved"] == true {
                        Answer::Approved
                    } else {
                        Answer::Refused
                    };
                }
            }
            _ => {}
        }
    }
    last
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn pause_of(events: &[(u64, &str, Value)]) -> Option<Pause> {
        last_pause(events.iter().map(|(s, t, p)| (*s, *t, p)))
    }

    #[test]
    fn a_paused_turn_leaves_an_offer_until_it_is_answered() {
        let paused = json!({ "paused": true, "steps": 12, "additional_steps": 12,
                             "message": "Paused after 12 steps: waiting for you to continue" });
        let offer = offer(7, &paused);
        assert_eq!(offer["call_id"], "loop-continue-7-later");
        assert!(is_later(offer["call_id"].as_str().unwrap()));
        assert!(!is_later("loop-continue-3-12"));
        assert_eq!(offer["guarded"], true);
        assert_eq!(
            offer["reason"],
            "Paused at 12 steps while you were away. Continue this task for up to 12 more steps?"
        );
        let mut log = vec![
            (1, "session.user", json!({ "text": "go" })),
            (7, "session.turn.incomplete", paused.clone()),
        ];
        let p = pause_of(&log).unwrap();
        assert_eq!((p.seq, p.offer, &p.answer), (7, None, &Answer::Open));
        assert_eq!(p.status("so far")["status"], "paused");
        log.push((8, "tool.call.approval.requested", offer.clone()));
        assert_eq!(pause_of(&log).unwrap().offer, Some(8));
        let mut yes = log.clone();
        yes.push((
            9,
            "tool.call.approval.resolved",
            json!({ "call_id": "loop-continue-7-later", "approved": true }),
        ));
        assert_eq!(pause_of(&yes).unwrap().answer, Answer::Approved);
        // The continuation turn starts: no pause any more.
        yes.push((10, "session.user", json!({ "text": continuation(12) })));
        assert_eq!(pause_of(&yes), None);
        let mut no = log.clone();
        no.push((
            9,
            "tool.call.approval.resolved",
            json!({ "call_id": "loop-continue-7-later", "approved": false }),
        ));
        assert_eq!(pause_of(&no).unwrap().answer, Answer::Refused);
        // A refused (not paused) stop is no pause.
        let refused = vec![(3, "session.turn.incomplete", json!({ "steps": 12 }))];
        assert_eq!(pause_of(&refused), None);
    }
}
