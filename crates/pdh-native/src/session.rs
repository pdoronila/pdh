use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use pdh_kernel::{
    BoxError, BoxFuture, Context, Event, Kernel, Manifest, Plugin, ServiceError, ServiceObj,
    Subscription,
};
use serde_json::{Value, json};

use crate::svc;

/// `session-store@1`: the transcript, folded from `session.user`,
/// `session.assistant`, `session.tool_result`, `session.note` and
/// `context.compacted` events. A compaction only shrinks this view; the log
/// keeps every event, and a resumed session refolds to the same view.
///
/// The log is the session: on every mount the store re-reads the session
/// file, so remounting the loop, swapping the model or resuming in a new
/// process loses nothing. Nothing else holds conversation state.
pub struct SessionStore {
    manifest: Manifest,
    kernel: Kernel,
    log_path: PathBuf,
}

impl SessionStore {
    pub fn new(kernel: Kernel, log_path: PathBuf) -> Self {
        Self {
            manifest: Manifest::new("pdh.session-store", env!("CARGO_PKG_VERSION"))
                .provides(svc("session-store@1")),
            kernel,
            log_path,
        }
    }
}

/// Folds session events, in log order, into message JSON (ADR 0003).
pub fn fold_messages<'a>(events: impl IntoIterator<Item = &'a Event>) -> Vec<Value> {
    let mut view = View::default();
    for event in events {
        view.fold(event);
    }
    view.messages
}

/// The model's view of the session: messages, each with the seq of the
/// event that started it (so a compaction can say where to cut).
#[derive(Default, Clone)]
pub struct View {
    pub messages: Vec<Value>,
    pub seqs: Vec<u64>,
    /// `{input_tokens, provider, model}` of the last `model.response` since
    /// the last compaction: how big the model's view really was.
    pub last_response: Option<Value>,
}

impl View {
    pub fn fold(&mut self, event: &Event) {
        match event.topic.as_str() {
            "context.compacted" => {
                self.compact(&event.payload);
                self.last_response = None;
                return;
            }
            "model.response" => {
                let p = &event.payload;
                self.last_response = Some(json!({
                    "input_tokens": p["usage"]["input_tokens"],
                    "provider": p["provider"],
                    "model": p["model"],
                }));
                return;
            }
            _ => {}
        }
        fold(&mut self.messages, event);
        // New messages get this event's seq; merged ones keep theirs.
        self.seqs.truncate(self.messages.len().min(self.seqs.len()));
        while self.seqs.len() < self.messages.len() {
            self.seqs.push(event.seq);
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

fn fold(messages: &mut Vec<Value>, event: &Event) {
    let p = &event.payload;
    match event.topic.as_str() {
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
        "session.tool_result" => messages.push(json!({
            "role": "tool",
            "content": [{
                "type": "tool_result",
                "call_id": p["call_id"],
                "output": p["output"],
                "is_error": p["is_error"].as_bool().unwrap_or(false),
            }],
        })),
        _ => {}
    }
}

impl Plugin for SessionStore {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        // Subscribe before reading the file so nothing falls between the two;
        // events already folded from the file are skipped by seq.
        let live = self.kernel.subscribe("*", 1 << 16)?;
        let store = Arc::new(Store {
            kernel: self.kernel.clone(),
            log_path: self.log_path.clone(),
            state: Mutex::new(State {
                live,
                view: View::default(),
                last_seq: None,
            }),
        });
        store.rebuild()?;
        ctx.provide(svc("session-store@1"), store)?;
        Ok(())
    }
}

struct Store {
    kernel: Kernel,
    log_path: PathBuf,
    state: Mutex<State>,
}

struct State {
    /// Every bus event since mount; drained on each query. Lives as long as
    /// the service, so it goes away with the scope.
    live: Subscription,
    view: View,
    last_seq: Option<u64>,
}

impl Store {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Re-folds the whole session file.
    fn rebuild(&self) -> Result<(), BoxError> {
        self.kernel.flush_log()?;
        let events: Vec<Event> = pdh_log::Reader::open(&self.log_path)?
            .hydrated()
            .collect::<Result<_, _>>()?;
        let mut view = View::default();
        for event in &events {
            view.fold(event);
        }
        let mut state = self.lock();
        state.view = view;
        state.last_seq = events.last().map(|e| e.seq);
        Ok(())
    }

    /// Folds what arrived on the bus since the last query. Emits happen
    /// synchronously into the channel, so an event emitted before this call
    /// is always seen. A gap (lagged channel) falls back to the file.
    fn catch_up(&self) -> Result<(), BoxError> {
        let gap = {
            let mut state = self.lock();
            let mut gap = false;
            while let Some(event) = state.live.try_recv() {
                match state.last_seq {
                    Some(last) if event.seq <= last => continue,
                    Some(last) if event.seq != last + 1 => gap = true,
                    _ => {}
                }
                state.view.fold(&event);
                state.last_seq = Some(event.seq);
            }
            gap
        };
        if gap {
            tracing::warn!("session-store missed bus events; re-reading the log");
            self.rebuild()?;
        }
        Ok(())
    }
}

impl ServiceObj for Store {
    fn call<'a>(
        &'a self,
        method: &'a str,
        _args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "messages" => {
                    self.catch_up()
                        .map_err(|e| ServiceError::Failed(e.to_string()))?;
                    Ok(Value::Array(self.lock().view.messages.clone()))
                }
                // The messages with the seq that started each, and the last
                // model response's size and model (compactors).
                "view" => {
                    self.catch_up()
                        .map_err(|e| ServiceError::Failed(e.to_string()))?;
                    let state = self.lock();
                    Ok(json!({
                        "messages": state.view.messages,
                        "seqs": state.view.seqs,
                        "last_response": state.view.last_response,
                    }))
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}
