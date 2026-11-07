//! Context compaction (`compactor@1`): when the model's view of the session
//! nears the context window, older messages are replaced by a summary.
//!
//! The loop calls `maybe_compact {}` before each model request. Over
//! `threshold × context_window` tokens (the last `model.response` input
//! tokens, or a chars/4 estimate of the view, whichever is larger), the
//! compactor picks a cut that keeps the last `keep_turns` user turns (or,
//! inside one long turn, the last `keep_messages` messages, cut before an
//! assistant message so tool calls stay paired with their results), and
//! emits `context.compacted {strategy, summary, keep_from_seq,
//! tokens_before, tokens_after, messages_compacted}`. The session store
//! folds that into its view; the log keeps everything.
//!
//! Strategies are separate native plugins for the same slot:
//! - `compactor-summarize` asks `model@1` for a summary;
//! - `compactor-truncate` drops the old messages with a one-line marker.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use pdh_kernel::{BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceObj};
use serde_json::{Value, json};

use crate::svc;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Strategy {
    Summarize,
    Truncate,
}

#[derive(Clone, Debug)]
struct Settings {
    threshold: f64,
    /// From config; else the catalog's window for the model last used;
    /// else 128,000.
    context_window: Option<u64>,
    keep_turns: usize,
    keep_messages: usize,
}

pub struct Compactor {
    manifest: Manifest,
    strategy: Strategy,
    settings: Settings,
}

impl Compactor {
    pub fn new(strategy: Strategy, config: &Value) -> Self {
        let mut manifest = Manifest::new(
            match strategy {
                Strategy::Summarize => "pdh.compactor.summarize",
                Strategy::Truncate => "pdh.compactor.truncate",
            },
            env!("CARGO_PKG_VERSION"),
        )
        .provides(svc("compactor@1"))
        .requires(svc("session-store@1"))
        .optionally(svc("model-catalog@1"));
        if strategy == Strategy::Summarize {
            manifest = manifest.requires(svc("model@1"));
        }
        Self {
            manifest,
            strategy,
            settings: Settings {
                threshold: config["threshold"]
                    .as_f64()
                    .unwrap_or(0.75)
                    .clamp(0.05, 1.0),
                context_window: config["context_window"].as_u64().map(|w| w.max(256)),
                keep_turns: config["keep_turns"].as_u64().unwrap_or(2).max(1) as usize,
                keep_messages: config["keep_messages"].as_u64().unwrap_or(6).max(1) as usize,
            },
        }
    }
}

impl Plugin for Compactor {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let service = Arc::new(Service {
            ctx: ctx.clone(),
            strategy: self.strategy,
            settings: self.settings.clone(),
            last_input: Arc::default(),
            last_model: Arc::default(),
        });
        let last = Arc::clone(&service.last_input);
        let model = Arc::clone(&service.last_model);
        ctx.on("model.response", move |event| {
            let last = Arc::clone(&last);
            let model = Arc::clone(&model);
            async move {
                if let Some(n) = event.payload["usage"]["input_tokens"].as_u64() {
                    last.store(n, Ordering::SeqCst);
                }
                if let (Some(p), Some(m)) = (
                    event.payload["provider"].as_str(),
                    event.payload["model"].as_str(),
                ) {
                    *model
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some((p.to_owned(), m.to_owned()));
                }
            }
        })?;
        ctx.provide(svc("compactor@1"), service)?;
        Ok(())
    }
}

struct Service {
    ctx: Context,
    strategy: Strategy,
    settings: Settings,
    /// Input tokens of the last model response (0 after a compaction).
    last_input: Arc<AtomicU64>,
    /// (provider, model) of the last response, for the catalog's window.
    last_model: Arc<std::sync::Mutex<Option<(String, String)>>>,
}

/// chars/4 over the messages' JSON.
pub fn estimate(messages: &[Value]) -> u64 {
    messages
        .iter()
        .map(|m| m.to_string().len() as u64)
        .sum::<u64>()
        / 4
}

/// Where to cut: the index of the first kept message, or `None` if there is
/// nothing worth compacting.
pub fn cut_point(messages: &[Value], keep_turns: usize, keep_messages: usize) -> Option<usize> {
    let is_turn_start = |m: &Value| {
        m["role"] == "user"
            && m["content"]
                .as_array()
                .is_some_and(|c| c.iter().all(|b| b["type"] != "tool_result"))
    };
    let turns: Vec<usize> = (0..messages.len())
        .filter(|&i| is_turn_start(&messages[i]))
        .collect();
    if turns.len() > keep_turns {
        let cut = turns[turns.len() - keep_turns];
        return (cut > 0).then_some(cut);
    }
    // One long turn: keep the last messages, cutting before an assistant
    // message (its tool calls and their results stay together).
    let earliest = messages.len().saturating_sub(keep_messages);
    let cut = (1..=earliest)
        .rev()
        .find(|&i| messages[i]["role"] == "assistant")?;
    // Compacting just the turn's opening message gains nothing.
    (cut > 1).then_some(cut)
}

/// Plain-text rendering of messages for the summarizer.
fn render(messages: &[Value]) -> String {
    let mut out = String::new();
    for m in messages {
        let role = m["role"].as_str().unwrap_or("?");
        out.push_str(&format!("--- {role}\n"));
        for b in m["content"].as_array().into_iter().flatten() {
            let line = match b["type"].as_str() {
                Some("text") => format!("{role}: {}", b["text"].as_str().unwrap_or_default()),
                Some("tool_call") => format!(
                    "{role} called {} {}",
                    b["name"].as_str().unwrap_or("?"),
                    b["input"]
                ),
                Some("tool_result") => {
                    let text = match &b["output"] {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    let clipped: String = text.chars().take(1500).collect();
                    let more = if clipped.len() < text.len() {
                        " …"
                    } else {
                        ""
                    };
                    format!(
                        "tool result{}: {clipped}{more}",
                        if b["is_error"] == true {
                            " (error)"
                        } else {
                            ""
                        }
                    )
                }
                Some("image") => format!("{role}: [image]"),
                _ => continue,
            };
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

/// The body of an earlier compaction's summary, if `old` starts with one.
fn previous_summary(old: &[Value]) -> Option<String> {
    let text = old.first()?["content"][0]["text"].as_str()?;
    let body = text.strip_prefix("[Summary of the earlier conversation")?;
    Some(body.split_once('\n').map_or("", |(_, b)| b).to_owned())
}

const SUMMARIZE: &str = "Summarize the conversation below for an agent that will continue it \
without seeing the original. Keep: the user's requests (quote the latest one verbatim), \
decisions made, files read or changed and what changed, commands run and their outcomes, \
errors still open, and what remains to do. Be concrete and brief; no preamble.";

impl Service {
    async fn catalog_window(&self) -> Option<u64> {
        let (provider, model) = self
            .last_model
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        let catalog = self.ctx.inject(&svc("model-catalog@1")).ok().flatten()?;
        let m = catalog
            .call("get", json!({ "provider": provider, "model": model }))
            .await
            .ok()?;
        m["context_window"].as_u64()
    }

    async fn maybe_compact(&self, force: bool) -> Result<Value, ServiceError> {
        let store = self
            .ctx
            .inject(&svc("session-store@1"))
            .map_err(|e| ServiceError::Failed(e.to_string()))?
            .ok_or_else(|| ServiceError::Failed("no session-store@1".into()))?;
        let view = store.call("view", json!({})).await?;
        let messages = view["messages"].as_array().cloned().unwrap_or_default();
        let seqs: Vec<u64> = view["seqs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .collect();
        let tokens = estimate(&messages).max(self.last_input.load(Ordering::SeqCst));
        let window = match self.settings.context_window {
            Some(w) => w,
            None => self.catalog_window().await.unwrap_or(128_000),
        };
        let limit = (self.settings.threshold * window as f64) as u64;
        if !force && tokens <= limit {
            return Ok(json!({ "compacted": false, "tokens": tokens, "limit": limit }));
        }
        let Some(cut) = cut_point(
            &messages,
            self.settings.keep_turns,
            self.settings.keep_messages,
        ) else {
            return Ok(
                json!({ "compacted": false, "tokens": tokens, "limit": limit, "reason": "nothing to compact" }),
            );
        };
        let Some(&keep_from_seq) = seqs.get(cut) else {
            return Err(ServiceError::Failed("session view without seqs".into()));
        };
        let old = &messages[..cut];
        let (summary, strategy) = match self.strategy {
            Strategy::Truncate => {
                let count = |role: &str| old.iter().filter(|m| m["role"] == role).count();
                let note = format!(
                    "(Dropped {} earlier messages to fit the context window: {} user, {} assistant, {} tool results.)",
                    old.len(),
                    count("user"),
                    count("assistant"),
                    count("tool")
                );
                // Earlier compaction notes are carried forward, not lost.
                let summary = match previous_summary(old) {
                    Some(prev) => format!("{prev}\n{note}"),
                    None => note,
                };
                (summary, "truncate")
            }
            Strategy::Summarize => {
                let model = self
                    .ctx
                    .inject(&svc("model@1"))
                    .map_err(|e| ServiceError::Failed(e.to_string()))?
                    .ok_or_else(|| ServiceError::Failed("no model@1".into()))?;
                let request = json!({
                    "messages": [
                        { "role": "system", "content": [{ "type": "text", "text": SUMMARIZE }] },
                        { "role": "user", "content": [{ "type": "text", "text": render(old) }] },
                    ],
                    "tools": [],
                    "purpose": "compaction",
                });
                let response = model.call("complete", request).await?;
                let text = response["text"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                if text.is_empty() {
                    return Err(ServiceError::Failed(
                        "the model returned an empty summary".into(),
                    ));
                }
                (text, "summarize")
            }
        };
        let tokens_after = estimate(&messages[cut..]) + summary.len() as u64 / 4;
        self.last_input.store(0, Ordering::SeqCst);
        self.ctx
            .emit(
                "context.compacted",
                json!({
                    "strategy": strategy,
                    "summary": summary,
                    "keep_from_seq": keep_from_seq,
                    "tokens_before": tokens,
                    "tokens_after": tokens_after,
                    "messages_compacted": cut,
                    "limit": limit,
                }),
            )
            .map_err(|e| ServiceError::Failed(e.to_string()))?;
        Ok(json!({ "compacted": true, "tokens_before": tokens, "tokens_after": tokens_after }))
    }
}

impl ServiceObj for Service {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "maybe_compact" => self.maybe_compact(args["force"] == true).await,
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn user(t: &str) -> Value {
        json!({ "role": "user", "content": [{ "type": "text", "text": t }] })
    }
    fn assistant() -> Value {
        json!({ "role": "assistant", "content": [{ "type": "tool_call", "call_id": "c", "name": "x", "input": {} }] })
    }
    fn tool() -> Value {
        json!({ "role": "tool", "content": [{ "type": "tool_result", "call_id": "c", "output": "o" }] })
    }

    #[test]
    fn cuts_at_turns_or_before_assistant_messages() {
        let turns = [
            user("a"),
            assistant(),
            tool(),
            user("b"),
            assistant(),
            user("c"),
            assistant(),
        ];
        assert_eq!(cut_point(&turns, 2, 6), Some(3));
        assert_eq!(cut_point(&turns, 3, 6), None, "only three turns");
        // One long turn.
        let mut long = vec![user("task")];
        for _ in 0..6 {
            long.push(assistant());
            long.push(tool());
        }
        let cut = cut_point(&long, 2, 4).unwrap();
        assert_eq!(long[cut]["role"], "assistant");
        assert_eq!(cut, 9);
        assert_eq!(cut_point(&long[..3], 2, 4), None);
    }
}
