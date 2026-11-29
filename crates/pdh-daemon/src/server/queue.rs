//! Messages sent while a turn runs (ADR 0021): steers go into the running
//! turn, queued ones wait for the next.
//!
//! The daemon keeps the queue in memory and logs every change
//! (`session.queued`, `session.unqueued`), so a resumed session (a daemon
//! upgrade, say) rebuilds it from the log with [`Queue::restore`]. A steer is
//! logged as `session.steer`; the session store folds it into the model's
//! view at the next safe point, and the loop reports the newest seq its last
//! request covered (`seen`), so a steer the turn never read runs as the next
//! turn instead of being lost.

use std::collections::VecDeque;

use pdh_protocol as proto;
use serde_json::{Value, json};

/// A message waiting for the next turn.
#[derive(Debug, Clone, PartialEq)]
pub struct Queued {
    pub id: String,
    pub text: String,
    pub images: Vec<proto::Image>,
}

/// A steer sent during the running turn, by the seq it was logged at.
#[derive(Debug, Clone, PartialEq)]
pub struct Steer {
    pub seq: u64,
    pub text: String,
    pub images: Vec<proto::Image>,
}

#[derive(Debug, Default)]
pub struct Queue {
    pub items: VecDeque<Queued>,
    next: u64,
}

impl Queue {
    /// The queue a log leaves (its events' `(topic, payload)` in order):
    /// every `session.queued` not yet unqueued.
    /// The topics [`Self::restore`] folds.
    pub fn wants(topic: &str) -> bool {
        matches!(topic, "session.queued" | "session.unqueued")
    }

    pub fn restore<'a>(events: impl IntoIterator<Item = (&'a str, &'a Value)>) -> Self {
        let mut q = Self::default();
        for (topic, payload) in events {
            match topic {
                "session.queued" => {
                    let id = payload["id"].as_str().unwrap_or_default().to_owned();
                    q.bump_past(&id);
                    q.items.push_back(Queued {
                        id,
                        text: payload["text"].as_str().unwrap_or_default().to_owned(),
                        images: serde_json::from_value(payload["images"].clone())
                            .unwrap_or_default(),
                    });
                }
                "session.unqueued" => {
                    let id = payload["id"].as_str().unwrap_or_default();
                    q.items.retain(|i| i.id != id);
                }
                _ => {}
            }
        }
        q
    }

    /// Adds a message; returns its id (`q1`, `q2`, … per session).
    pub fn push(&mut self, text: String, images: Vec<proto::Image>) -> Queued {
        self.next += 1;
        let item = Queued {
            id: format!("q{}", self.next),
            text,
            images,
        };
        self.items.push_back(item.clone());
        item
    }

    pub fn take(&mut self, id: &str) -> Option<Queued> {
        let at = self.items.iter().position(|i| i.id == id)?;
        self.items.remove(at)
    }

    fn bump_past(&mut self, id: &str) {
        if let Some(n) = id.strip_prefix('q').and_then(|n| n.parse::<u64>().ok()) {
            self.next = self.next.max(n);
        }
    }
}

/// `session.queued`'s payload.
pub fn queued_payload(item: &Queued) -> Value {
    let mut p = json!({ "id": item.id, "text": item.text });
    if !item.images.is_empty() {
        p["images"] = serde_json::to_value(&item.images).unwrap_or_default();
    }
    p
}

/// A turn's input: `{text, images?}`, plus `steer_seqs` when it carries
/// steers the last turn never read (the store then drops their earlier
/// copies from the model's view).
pub fn turn_input(text: &str, images: &[proto::Image], steer_seqs: &[u64]) -> Value {
    let mut input = json!({ "text": text });
    if !images.is_empty() {
        input["images"] = serde_json::to_value(images).unwrap_or_default();
    }
    if !steer_seqs.is_empty() {
        input["steer_seqs"] = json!(steer_seqs);
    }
    input
}

/// The steers a finished turn never read: those logged after the newest
/// seq its last model request covered (`seen` in the loop's result). A loop
/// that reports no `seen` read none of them.
pub fn unread(steers: Vec<Steer>, result: &Value) -> Vec<Steer> {
    let result = match result {
        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
        other => other.clone(),
    };
    match result["seen"].as_u64() {
        Some(seen) => steers.into_iter().filter(|s| s.seq > seen).collect(),
        None => steers,
    }
}

/// Unread steers as one turn's input, in the order they were sent.
pub fn steers_input(steers: &[Steer]) -> Value {
    let text = steers
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let images: Vec<proto::Image> = steers.iter().flat_map(|s| s.images.clone()).collect();
    let seqs: Vec<u64> = steers.iter().map(|s| s.seq).collect();
    turn_input(&text, &images, &seqs)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn the_queue_comes_back_from_the_log_and_ids_keep_counting() {
        let events = [
            ("session.queued", json!({ "id": "q1", "text": "one" })),
            ("session.queued", json!({ "id": "q2", "text": "two" })),
            ("session.unqueued", json!({ "id": "q1", "reason": "sent" })),
        ];
        let mut q = Queue::restore(events.iter().map(|(t, p)| (*t, p)));
        assert_eq!(q.items.len(), 1);
        assert_eq!(q.items[0].text, "two");
        assert_eq!(q.push("three".into(), Vec::new()).id, "q3");
        assert_eq!(q.take("q2").unwrap().text, "two");
        assert!(q.take("q2").is_none());
    }

    #[test]
    fn steers_after_the_last_request_are_unread() {
        let steers = vec![
            Steer {
                seq: 10,
                text: "a".into(),
                images: Vec::new(),
            },
            Steer {
                seq: 20,
                text: "b".into(),
                images: Vec::new(),
            },
        ];
        let left = unread(steers.clone(), &json!({ "seen": 15 }));
        assert_eq!(left.len(), 1);
        assert_eq!(
            steers_input(&left),
            json!({ "text": "b", "steer_seqs": [20] })
        );
        // A JSON string result reads the same; no `seen` reads none.
        assert_eq!(unread(steers.clone(), &json!("{\"seen\":25}")), vec![]);
        assert_eq!(unread(steers.clone(), &json!({})).len(), 2);
        assert_eq!(
            steers_input(&steers)["text"],
            json!("a\n\nb"),
            "joined in the order sent"
        );
    }
}
