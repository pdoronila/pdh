//! `session-store@1` (world `service-plugin`): the transcript, folded from
//! `session.user`, `session.assistant`, `session.tool_result`,
//! `session.note`, `session.turn.cancelled` and `context.compacted` events.
//! A compaction only shrinks this view; the log keeps every event, and a
//! resumed session refolds to the same view.
//!
//! The log is the session: each call reads the events since the last one
//! (`host.read-log`, which includes everything emitted before the call), so
//! remounting the loop, swapping the model or resuming in a new process
//! loses nothing. The fold is a cache: a fresh instance refolds from the
//! start.
//!
//! Methods:
//! - `messages` → the messages, as the loop sends them to the model;
//! - `view` → `{messages, seqs, last_response}`: each message with the seq
//!   of the event that started it (compactors cut by seq), and
//!   `{input_tokens, provider, model}` of the last `model.response` since the
//!   last compaction.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "service-plugin",
});

use std::sync::Mutex;

use exports::pdh::core::service::Guest;
use pdh::core::host;
use serde_json::{Value, json};

/// The topics the fold reads.
pub const TOPICS: &[&str] = &[
    "session.user",
    "session.note",
    "session.assistant",
    "session.tool_result",
    "session.turn.cancelled",
    "context.compacted",
    "model.response",
];

/// The model's view of the session.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct View {
    pub messages: Vec<Value>,
    pub seqs: Vec<u64>,
    pub last_response: Option<Value>,
}

impl View {
    /// Folds one event (`{seq, topic, payload}`), in log order.
    pub fn fold(&mut self, event: &Value) {
        let seq = event["seq"].as_u64().unwrap_or(0);
        let p = &event["payload"];
        match event["topic"].as_str().unwrap_or_default() {
            "context.compacted" => {
                self.compact(p);
                self.last_response = None;
                return;
            }
            "model.response" => {
                self.last_response = Some(json!({
                    "input_tokens": p["usage"]["input_tokens"],
                    "provider": p["provider"],
                    "model": p["model"],
                }));
                return;
            }
            topic => fold(&mut self.messages, topic, p),
        }
        // New messages get this event's seq; merged ones keep theirs.
        self.seqs.truncate(self.messages.len().min(self.seqs.len()));
        while self.seqs.len() < self.messages.len() {
            self.seqs.push(seq);
        }
    }

    /// `context.compacted {summary, keep_from_seq}`: everything before
    /// `keep_from_seq` becomes one summary, which leads the first kept
    /// message (or stands alone as a user message before an assistant one).
    fn compact(&mut self, p: &Value) {
        let Some(keep_from) = p["keep_from_seq"].as_u64() else {
            return;
        };
        let cut = self
            .seqs
            .iter()
            .position(|s| *s >= keep_from)
            .unwrap_or(self.seqs.len());
        let summary_seq = self.seqs.first().copied().unwrap_or(keep_from);
        self.messages.drain(..cut);
        self.seqs.drain(..cut);
        let text = format!(
            "[Summary of the earlier conversation, compacted to fit the context window]\n{}",
            p["summary"].as_str().unwrap_or_default()
        );
        let block = json!({ "type": "text", "text": text });
        match self.messages.first_mut() {
            Some(first) if first["role"] == "user" => {
                if let Some(blocks) = first["content"].as_array_mut() {
                    blocks.insert(0, block);
                }
            }
            _ => {
                self.messages
                    .insert(0, json!({ "role": "user", "content": [block] }));
                self.seqs.insert(0, summary_seq);
            }
        }
    }
}

fn fold(messages: &mut Vec<Value>, topic: &str, p: &Value) {
    match topic {
        "session.user" => {
            let mut content = Vec::new();
            for image in p["images"].as_array().into_iter().flatten() {
                content.push(json!({
                    "type": "image",
                    "media_type": image["media_type"],
                    "data": image["data"],
                }));
            }
            content.push(json!({ "type": "text", "text": p["text"] }));
            // Notes since the last turn (end-of-turn hooks) lead this message.
            match messages.last_mut() {
                Some(last) if last["note"] == true => {
                    if let Some(blocks) = last["content"].as_array_mut() {
                        blocks.extend(content);
                    }
                    if let Some(obj) = last.as_object_mut() {
                        obj.remove("note");
                    }
                }
                _ => messages.push(json!({ "role": "user", "content": content })),
            }
        }
        "session.note" => {
            let text = format!(
                "[note from {}]\n{}",
                p["source"].as_str().unwrap_or("pdh"),
                p["text"].as_str().unwrap_or_default()
            );
            match messages.last_mut() {
                Some(last) if last["note"] == true => {
                    if let Some(blocks) = last["content"].as_array_mut() {
                        blocks.push(json!({ "type": "text", "text": text }));
                    }
                }
                _ => messages.push(json!({ "role": "user", "note": true, "content": [{ "type": "text", "text": text }] })),
            }
        }
        // A cancelled turn can leave tool calls without results, which
        // providers reject on the next request: answer them.
        "session.turn.cancelled" => {
            let start = messages
                .iter()
                .rposition(|m| m["role"] == "user")
                .unwrap_or(0);
            let mut open: Vec<Value> = Vec::new();
            for m in &messages[start..] {
                for block in m["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("tool_call") => open.push(block["call_id"].clone()),
                        Some("tool_result") => open.retain(|id| *id != block["call_id"]),
                        _ => {}
                    }
                }
            }
            for call_id in open {
                messages.push(json!({
                    "role": "tool",
                    "content": [{
                        "type": "tool_result",
                        "call_id": call_id,
                        "output": "cancelled by the user",
                        "is_error": true,
                    }],
                }));
            }
        }
        "session.assistant" => {
            let mut content = Vec::new();
            if let Some(text) = p["text"].as_str().filter(|t| !t.is_empty()) {
                content.push(json!({ "type": "text", "text": text }));
            }
            for call in p["tool_calls"].as_array().into_iter().flatten() {
                content.push(json!({
                    "type": "tool_call",
                    "call_id": call["call_id"],
                    "name": call["name"],
                    "input": call["input"],
                }));
            }
            messages.push(json!({ "role": "assistant", "content": content }));
        }
        "session.tool_result" => {
            let (output, images) = split_images(&p["output"]);
            let mut content = vec![json!({
                "type": "tool_result",
                "call_id": p["call_id"],
                "output": output,
                "is_error": p["is_error"].as_bool().unwrap_or(false),
            })];
            content.extend(images);
            messages.push(json!({ "role": "tool", "content": content }));
        }
        _ => {}
    }
}

/// A tool output `{..., "images": [{media_type, data}, ...]}` (a screenshot,
/// say) as the output without them and one image part each, which follow
/// the tool result in its message so models see them as part of it.
fn split_images(output: &Value) -> (Value, Vec<Value>) {
    let is_image = |i: &Value| i["media_type"].is_string() && i["data"].is_string();
    match output["images"].as_array() {
        Some(images) if !images.is_empty() && images.iter().all(is_image) => {
            let parts = images
                .iter()
                .map(|i| json!({ "type": "image", "media_type": i["media_type"], "data": i["data"] }))
                .collect();
            let mut rest = output.clone();
            if let Some(obj) = rest.as_object_mut() {
                obj.remove("images");
                obj.insert("images_attached".into(), json!(images.len()));
            }
            (rest, parts)
        }
        _ => (output.clone(), Vec::new()),
    }
}

/// The fold so far and the newest seq it covers.
static CACHE: Mutex<Option<(View, Option<u64>)>> = Mutex::new(None);

/// The view, caught up with the log.
fn current() -> Result<View, String> {
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (view, last) = cache.get_or_insert_with(|| (View::default(), None));
    let topics: Vec<String> = TOPICS.iter().map(|t| (*t).to_owned()).collect();
    let read: Value =
        serde_json::from_str(&host::read_log(*last, &topics)?).map_err(|e| e.to_string())?;
    for event in read["events"].as_array().into_iter().flatten() {
        view.fold(event);
    }
    if let Some(seq) = read["last"].as_u64() {
        *last = Some(seq);
    }
    Ok(view.clone())
}

struct Store;

impl Guest for Store {
    async fn call(method: String, _args: String) -> Result<String, String> {
        let out = match method.as_str() {
            "messages" => Value::Array(current()?.messages),
            "view" => {
                let view = current()?;
                json!({ "messages": view.messages, "seqs": view.seqs, "last_response": view.last_response })
            }
            other => return Err(format!("unknown method {other}")),
        };
        Ok(out.to_string())
    }
}

export!(Store);

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn ev(seq: u64, topic: &str, payload: Value) -> Value {
        json!({ "seq": seq, "topic": topic, "payload": payload })
    }

    fn folded(events: &[Value]) -> View {
        let mut view = View::default();
        for e in events {
            view.fold(e);
        }
        view
    }

    #[test]
    fn images_in_a_tool_output_follow_its_result() {
        let img = json!({ "media_type": "image/png", "data": "iVBORw0" });
        let view = folded(&[ev(
            1,
            "session.tool_result",
            json!({ "call_id": "c1", "output": { "window": "PDH", "images": [img] } }),
        )]);
        let content = &view.messages[0]["content"];
        assert_eq!(
            content[0]["output"],
            json!({ "window": "PDH", "images_attached": 1 })
        );
        assert_eq!(
            content[1],
            json!({ "type": "image", "media_type": "image/png", "data": "iVBORw0" })
        );
        // Anything else called `images` is left alone.
        let view = folded(&[ev(
            1,
            "session.tool_result",
            json!({ "call_id": "c1", "output": { "images": ["a.png"] } }),
        )]);
        assert_eq!(view.messages[0]["content"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_turn_folds_into_messages_with_their_seqs() {
        let view = folded(&[
            ev(1, "session.user", json!({ "text": "fix it" })),
            ev(
                2,
                "model.response",
                json!({ "usage": { "input_tokens": 900 }, "provider": "p", "model": "m" }),
            ),
            ev(
                3,
                "session.assistant",
                json!({ "text": "reading", "tool_calls": [{ "call_id": "c1", "name": "fs.read", "input": { "path": "a" } }] }),
            ),
            ev(
                4,
                "session.tool_result",
                json!({ "call_id": "c1", "output": "hi", "is_error": false }),
            ),
        ]);
        assert_eq!(
            Value::Array(view.messages.clone()),
            json!([
                { "role": "user", "content": [{ "type": "text", "text": "fix it" }] },
                { "role": "assistant", "content": [
                    { "type": "text", "text": "reading" },
                    { "type": "tool_call", "call_id": "c1", "name": "fs.read", "input": { "path": "a" } },
                ] },
                { "role": "tool", "content": [{ "type": "tool_result", "call_id": "c1", "output": "hi", "is_error": false }] },
            ])
        );
        assert_eq!(view.seqs, [1, 3, 4]);
        assert_eq!(view.last_response.unwrap()["input_tokens"], 900);
    }

    #[test]
    fn notes_lead_the_next_user_message_and_cancels_close_open_calls() {
        let view = folded(&[
            ev(1, "session.user", json!({ "text": "go" })),
            ev(
                2,
                "session.assistant",
                json!({ "tool_calls": [{ "call_id": "c1", "name": "x", "input": {} }] }),
            ),
            ev(3, "session.turn.cancelled", json!({})),
            ev(
                4,
                "session.note",
                json!({ "source": "hooks", "text": "check failed" }),
            ),
            ev(5, "session.user", json!({ "text": "again" })),
        ]);
        assert_eq!(
            view.messages[2]["content"][0]["output"],
            "cancelled by the user"
        );
        let last = &view.messages[3];
        assert_eq!(
            last["content"][0]["text"],
            "[note from hooks]\ncheck failed"
        );
        assert_eq!(last["content"][1]["text"], "again");
        assert!(last.get("note").is_none());
    }

    #[test]
    fn a_compaction_replaces_older_messages_with_its_summary() {
        let view = folded(&[
            ev(1, "session.user", json!({ "text": "one" })),
            ev(2, "session.assistant", json!({ "text": "a" })),
            ev(3, "session.user", json!({ "text": "two" })),
            ev(
                4,
                "model.response",
                json!({ "usage": { "input_tokens": 5 } }),
            ),
            ev(
                5,
                "context.compacted",
                json!({ "summary": "S", "keep_from_seq": 3 }),
            ),
        ]);
        assert_eq!(view.messages.len(), 1);
        assert!(
            view.messages[0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .ends_with("\nS")
        );
        assert_eq!(view.messages[0]["content"][1]["text"], "two");
        assert!(view.last_response.is_none());
    }
}
