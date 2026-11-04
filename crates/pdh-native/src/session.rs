use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use pdh_kernel::{
    BoxError, BoxFuture, Context, Event, Kernel, Manifest, Plugin, ServiceError, ServiceObj,
    Subscription,
};
use serde_json::{Value, json};

use crate::svc;

/// `session-store@1`: the transcript, folded from `session.user`,
/// `session.assistant` and `session.tool_result` events.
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
    let mut messages = Vec::new();
    for event in events {
        fold(&mut messages, event);
    }
    messages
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
            messages.push(json!({ "role": "user", "content": content }));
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
                messages: Vec::new(),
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
    messages: Vec<Value>,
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
        let mut state = self.lock();
        state.messages = fold_messages(&events);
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
                fold(&mut state.messages, &event);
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
                    Ok(Value::Array(self.lock().messages.clone()))
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}
