//! `session-store@1` (world `service-plugin`): the transcript, folded from
//! `session.user`, `session.assistant`, `session.tool_result`,
//! `session.note`, `session.turn.cancelled`, `context.compacted` and
//! `context.trimmed` events (ADR 0031: old tool results replaced by stubs).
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
//! - `view` → `{messages, seqs, last_response, head, last_steer}`: each
//!   message with the seq of the event that started it (compactors cut by
//!   seq), `{input_tokens, provider, model}` of the last `model.response`
//!   since the last compaction, the newest seq folded, and the seq of the
//!   newest steer in the messages.
//!
//! Steers (`session.steer`, ADR 0021: a message sent while a turn runs)
//! become user messages at the next safe point: after the model's reply
//! when it calls no tools, or once every tool call it made has a result,
//! never between a call and its result or right before a reply. A turn
//! started for steers it never read (`session.user` with `steer_seqs`)
//! drops their earlier copies, so the model sees them once.
//!
//! A codemax handoff (`codemax.handoff {brief}`, ADR 0029: the brief for the
//! model taking the turn) is placed the same way, as a user message marked
//! `handoff`, and never dropped.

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
    "session.steer",
    "codemax.handoff",
    "session.turn.finished",
    "session.turn.incomplete",
    "session.turn.failed",
    "session.note",
    "session.assistant",
    "session.tool_result",
    "session.turn.cancelled",
    "context.compacted",
    "context.trimmed",
    "model.response",
];

/// The model's view of the session.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct View {
    pub messages: Vec<Value>,
    pub seqs: Vec<u64>,
    pub last_response: Option<Value>,
    /// The seq of the newest steer placed in `messages`.
    pub last_steer: Option<u64>,
    /// Steers waiting for a safe point: `(seq, payload)`.
    held: Vec<(u64, Value)>,
    /// A reply or tool results are on their way (a steer would land in the
    /// middle of a step).
    busy: bool,
}

/// A `model.response` whose `purpose` is anything but a turn (absent = turn).
fn is_side_call(payload: &Value) -> bool {
    payload["purpose"]
        .as_str()
        .is_some_and(|p| !p.is_empty() && p != "turn")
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
            "context.trimmed" => {
                self.trim(p);
                self.last_response = None;
                return;
            }
            // Compaction, extraction and other side calls are not the
            // conversation: they must not move its context-size reading.
            "model.response" if is_side_call(p) => return,
            "model.response" => {
                self.last_response = Some(json!({
                    "input_tokens": p["usage"]["input_tokens"],
                    "provider": p["provider"],
                    "model": p["model"],
                }));
                return;
            }
            "session.steer" | "codemax.handoff" => {
                let mut p = p.clone();
                if event["topic"] == "codemax.handoff" {
                    p = json!({ "handoff": true, "text": p["brief"] });
                }
                // A handoff is logged between steps (the next request is
                // the new model's) or while a codemax tool runs: it waits
                // only for open calls.
                let wait = if p["handoff"] == true {
                    !open_calls(&self.messages).is_empty()
                } else {
                    self.busy
                };
                if wait {
                    self.held.push((seq, p));
                } else {
                    self.place(vec![(seq, p)]);
                }
                return;
            }
            "session.user" => {
                self.drop_steers(p["steer_seqs"].as_array());
                // Leftovers of a turn that ended without saying so.
                let held = std::mem::take(&mut self.held);
                self.place(held);
                fold(&mut self.messages, "session.user", p);
            }
            topic => fold(&mut self.messages, topic, p),
        }
        // New messages get this event's seq; merged ones keep theirs.
        self.seqs.truncate(self.messages.len().min(self.seqs.len()));
        while self.seqs.len() < self.messages.len() {
            self.seqs.push(seq);
        }
        match event["topic"].as_str().unwrap_or_default() {
            "session.user" => self.busy = true,
            "session.assistant" => {
                let calls = p["tool_calls"].as_array().is_some_and(|c| !c.is_empty());
                self.busy = calls;
                if !calls {
                    self.flush();
                }
            }
            "session.tool_result" if open_calls(&self.messages).is_empty() => self.flush(),
            "session.turn.cancelled"
            | "session.turn.finished"
            | "session.turn.failed"
            | "session.turn.incomplete" => {
                self.busy = false;
                self.flush();
            }
            _ => {}
        }
    }

    fn flush(&mut self) {
        let held = std::mem::take(&mut self.held);
        self.place(held);
    }

    /// Steers (and handoffs) as user messages, each with its own seq.
    fn place(&mut self, steers: Vec<(u64, Value)>) {
        for (seq, p) in steers {
            if p["handoff"] == true {
                let text = p["text"].as_str().unwrap_or_default();
                self.messages.push(json!({ "role": "user", "handoff": true,
                    "content": [{ "type": "text", "text": text }] }));
                self.seqs.push(seq);
                continue;
            }
            let mut content = Vec::new();
            for image in p["images"].as_array().into_iter().flatten() {
                content.push(json!({
                    "type": "image",
                    "media_type": image["media_type"],
                    "data": image["data"],
                }));
            }
            let text = format!(
                "[The user sent this while you were working]\n{}",
                p["text"].as_str().unwrap_or_default()
            );
            content.push(json!({ "type": "text", "text": text }));
            self.messages
                .push(json!({ "role": "user", "steer": true, "content": content }));
            self.seqs.push(seq);
            self.last_steer = Some(self.last_steer.map_or(seq, |l| l.max(seq)));
        }
    }

    /// Removes steers a new turn carries again (by the seqs they were
    /// logged at).
    fn drop_steers(&mut self, seqs: Option<&Vec<Value>>) {
        let Some(seqs) = seqs else {
            return;
        };
        let seqs: Vec<u64> = seqs.iter().filter_map(Value::as_u64).collect();
        self.held.retain(|(s, _)| !seqs.contains(s));
        let mut i = 0;
        while i < self.messages.len() {
            if self.messages[i]["steer"] == true
                && self.seqs.get(i).is_some_and(|s| seqs.contains(s))
            {
                self.messages.remove(i);
                self.seqs.remove(i);
            } else {
                i += 1;
            }
        }
    }

    /// `context.trimmed {trimmed: [{call_id, stub}]}`: those tool results'
    /// outputs become their stubs.
    fn trim(&mut self, p: &Value) {
        let stubs: std::collections::HashMap<&str, &Value> = p["trimmed"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| Some((t["call_id"].as_str()?, &t["stub"])))
            .collect();
        if stubs.is_empty() {
            return;
        }
        for m in &mut self.messages {
            let Some(blocks) = m["content"].as_array_mut() else {
                continue;
            };
            let mut dropped_images = false;
            for block in blocks.iter_mut() {
                if block["type"] != "tool_result" {
                    continue;
                }
                if let Some(stub) = block["call_id"].as_str().and_then(|id| stubs.get(id)) {
                    block["output"] = (*stub).clone();
                    dropped_images = true;
                }
            }
            // A trimmed result's images go with it.
            if dropped_images {
                blocks.retain(|b| b["type"] != "image");
            }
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

/// Tool calls in the newest assistant message without a result yet.
fn open_calls(messages: &[Value]) -> Vec<Value> {
    let Some(start) = messages.iter().rposition(|m| m["role"] == "assistant") else {
        return Vec::new();
    };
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
    open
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

/// The view, caught up with the log, and the newest seq it covers.
fn current() -> Result<(View, Option<u64>), String> {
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
    Ok((view.clone(), *last))
}

struct Store;

impl Guest for Store {
    async fn call(method: String, _args: String) -> Result<String, String> {
        let out = match method.as_str() {
            "messages" => Value::Array(current()?.0.messages),
            "view" => {
                let (view, head) = current()?;
                json!({ "messages": view.messages, "seqs": view.seqs, "last_response": view.last_response,
                        "head": head, "last_steer": view.last_steer })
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
    fn side_call_responses_do_not_move_last_response() {
        let resp = |seq, input, purpose: Option<&str>| {
            let mut p =
                json!({ "usage": { "input_tokens": input }, "provider": "p", "model": "m" });
            if let Some(purpose) = purpose {
                p["purpose"] = purpose.into();
            }
            ev(seq, "model.response", p)
        };
        let view = folded(&[
            resp(1, 900, None),
            resp(2, 50, Some("web.extract")),
            resp(3, 40, Some("compaction")),
        ]);
        assert_eq!(view.last_response.unwrap()["input_tokens"], 900);
        let view = folded(&[resp(1, 900, Some("web.extract")), resp(2, 70, Some("turn"))]);
        assert_eq!(view.last_response.unwrap()["input_tokens"], 70);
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
    fn a_trim_replaces_those_results_with_their_stubs() {
        let view = folded(&[
            ev(1, "session.user", json!({ "text": "read" })),
            ev(
                2,
                "session.assistant",
                json!({ "tool_calls": [
                { "call_id": "a", "name": "fs.read", "input": {} },
                { "call_id": "b", "name": "fs.read", "input": {} }] }),
            ),
            ev(
                3,
                "session.tool_result",
                json!({ "call_id": "a", "output": { "content": "big" } }),
            ),
            ev(
                4,
                "session.tool_result",
                json!({ "call_id": "b", "output": { "content": "small" } }),
            ),
            ev(
                5,
                "model.response",
                json!({ "usage": { "input_tokens": 900 } }),
            ),
            ev(
                6,
                "context.trimmed",
                json!({ "trimmed": [{ "call_id": "a", "stub": "[trimmed: fs.read]" }] }),
            ),
        ]);
        assert_eq!(
            view.messages[2]["content"][0]["output"],
            "[trimmed: fs.read]"
        );
        assert_eq!(view.messages[3]["content"][0]["output"]["content"], "small");
        assert_eq!(view.seqs, [1, 2, 3, 4]);
        assert!(view.last_response.is_none(), "the size reading is stale");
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
    #[test]
    fn a_codemax_handoff_waits_for_the_tool_results_and_stays() {
        let call = json!({ "call_id": "c1", "name": "codemax.delegate", "input": {} });
        let v = folded(&[
            ev(1, "session.user", json!({ "text": "fix it" })),
            ev(
                2,
                "session.assistant",
                json!({ "text": "", "tool_calls": [call] }),
            ),
            ev(
                3,
                "codemax.handoff",
                json!({ "to": "implement", "brief": "do b" }),
            ),
            ev(
                4,
                "session.tool_result",
                json!({ "call_id": "c1", "output": "ok" }),
            ),
            ev(
                5,
                "session.user",
                json!({ "text": "next", "steer_seqs": [3] }),
            ),
        ]);
        let roles: Vec<&str> = v
            .messages
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "tool", "user", "user"]);
        assert_eq!(v.messages[3]["handoff"], true);
        assert_eq!(v.messages[3]["content"][0]["text"], "do b");
        assert_eq!(v.seqs, [1, 2, 4, 3, 5]);
        assert_eq!(v.last_steer, None, "a handoff is not a steer");

        // Between steps (every call answered) it goes in at once.
        let v = folded(&[
            ev(1, "session.user", json!({ "text": "fix it" })),
            ev(
                2,
                "session.assistant",
                json!({ "text": "", "tool_calls": [call] }),
            ),
            ev(
                3,
                "session.tool_result",
                json!({ "call_id": "c1", "output": "ok" }),
            ),
            ev(
                4,
                "codemax.handoff",
                json!({ "to": "plan", "brief": "take over" }),
            ),
        ]);
        assert_eq!(v.messages.len(), 4);
        assert_eq!(v.messages[3]["handoff"], true);
    }

    #[test]
    fn steers_wait_for_a_safe_point_and_a_new_turn_drops_unread_copies() {
        let call = json!({ "call_id": "c1", "name": "fs.read", "input": {} });
        let roles = |v: &View| -> Vec<String> {
            v.messages
                .iter()
                .map(|m| {
                    let steer = if m["steer"] == true { "*" } else { "" };
                    format!("{}{steer}", m["role"].as_str().unwrap())
                })
                .collect()
        };
        // Sent while a tool runs: after its result, never between.
        let v = folded(&[
            ev(1, "session.user", json!({ "text": "fix it" })),
            ev(
                2,
                "session.assistant",
                json!({ "text": "", "tool_calls": [call] }),
            ),
            ev(3, "session.steer", json!({ "text": "use b.rs" })),
            ev(
                4,
                "session.tool_result",
                json!({ "call_id": "c1", "output": "x" }),
            ),
        ]);
        assert_eq!(roles(&v), ["user", "assistant", "tool", "user*"]);
        assert_eq!(v.seqs, [1, 2, 4, 3]);
        assert_eq!(v.last_steer, Some(3));
        assert!(
            v.messages[3]["content"][0]["text"]
                .as_str()
                .unwrap()
                .ends_with("use b.rs")
        );
        // Sent while the model answers: after the reply, never before it.
        let v = folded(&[
            ev(1, "session.user", json!({ "text": "fix it" })),
            ev(2, "session.steer", json!({ "text": "and c" })),
            ev(3, "session.assistant", json!({ "text": "done" })),
        ]);
        assert_eq!(roles(&v), ["user", "assistant", "user*"]);
        // After the turn: at once. The next turn carries it again
        // (`steer_seqs`), so the first copy goes.
        let v = folded(&[
            ev(1, "session.user", json!({ "text": "fix it" })),
            ev(2, "session.assistant", json!({ "text": "done" })),
            ev(3, "session.turn.finished", json!({})),
            ev(4, "session.steer", json!({ "text": "late" })),
            ev(
                5,
                "session.user",
                json!({ "text": "late", "steer_seqs": [4] }),
            ),
        ]);
        assert_eq!(roles(&v), ["user", "assistant", "user"]);
        assert_eq!(v.seqs, [1, 2, 5]);
        // A cancelled turn keeps a held steer as history.
        let v = folded(&[
            ev(1, "session.user", json!({ "text": "fix it" })),
            ev(
                2,
                "session.assistant",
                json!({ "text": "", "tool_calls": [call] }),
            ),
            ev(3, "session.steer", json!({ "text": "stop that" })),
            ev(4, "session.turn.cancelled", json!({})),
        ]);
        assert_eq!(roles(&v), ["user", "assistant", "tool", "user*"]);
    }
}
