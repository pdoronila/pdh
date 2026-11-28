//! Context compaction (`compactor@1`, world `service-plugin`): when the
//! model's view of the session nears the context window, older messages are
//! replaced by a summary.
//!
//! The trigger is `min(threshold × context_window, max_context_tokens)`
//! (ADR 0031): `max_context_tokens` (default 160,000) is an absolute cap, so
//! a model with a 1M window doesn't wait for 750k. `model_limits`
//! (`{"provider/model": tokens}`, from Settings → Models) sets it per model.
//!
//! The loop calls `maybe_compact {force?, model?}` before each model request
//! (`model`, `provider/model`: where the next request goes when that changed,
//! a codemax handback; its window decides). Over
//! `threshold × context_window` tokens (the last `model.response` input
//! tokens, or a chars/4 estimate of the view, whichever is larger), the
//! compactor picks a cut that keeps the last `keep_turns` user turns (or,
//! inside one long turn, the last `keep_messages` messages, cut before an
//! assistant message so tool calls stay paired with their results), and
//! emits `context.compacted {strategy, summary, keep_from_seq,
//! tokens_before, tokens_after, messages_compacted, limit}`. The session
//! store folds that into its view; the log keeps everything.
//!
//! Strategies (config `strategy`):
//! - `summarize` (default) asks `model@1` for a summary;
//! - `truncate` drops the old messages with a one-line note.
//!
//! The user's current request is never left to the summarizer: when the cut
//! falls inside the current turn (so its opening message is compacted), the
//! compactor appends that message verbatim to the summary, and carries it
//! forward from an earlier summary on the next compaction. A model that
//! summarizes loosely can't swap the request for its own plans.
//!
//! The plugin keeps no state: the view and the last response's size come
//! from `session-store@1` on every call.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "service-plugin",
});

use exports::pdh::core::service::Guest;
use pdh::core::host;
use serde_json::{Value, json};

struct Compactor;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Strategy {
    Summarize,
    Truncate,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub strategy: Strategy,
    pub threshold: f64,
    /// From config; else the catalog's window for the model last used;
    /// else 128,000.
    pub context_window: Option<u64>,
    pub keep_turns: usize,
    pub keep_messages: usize,
    /// Compact above this many tokens whatever the window (ADR 0031).
    pub max_context_tokens: u64,
    /// `max_context_tokens` per `provider/model`.
    pub model_limits: std::collections::BTreeMap<String, u64>,
}

/// The default absolute trigger.
pub const MAX_CONTEXT_TOKENS: u64 = 160_000;

impl Settings {
    pub fn from_config(config: &Value) -> Self {
        Self {
            strategy: match config["strategy"].as_str() {
                Some("truncate") => Strategy::Truncate,
                _ => Strategy::Summarize,
            },
            threshold: config["threshold"]
                .as_f64()
                .unwrap_or(0.75)
                .clamp(0.05, 1.0),
            context_window: config["context_window"].as_u64().map(|w| w.max(256)),
            keep_turns: config["keep_turns"].as_u64().unwrap_or(2).max(1) as usize,
            keep_messages: config["keep_messages"].as_u64().unwrap_or(6).max(1) as usize,
            max_context_tokens: config["max_context_tokens"]
                .as_u64()
                .unwrap_or(MAX_CONTEXT_TOKENS)
                .max(256),
            model_limits: config["model_limits"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| Some((k.clone(), v.as_u64()?.max(256))))
                .collect(),
        }
    }

    /// Where compaction starts for `target` (`{provider, model}`) with a
    /// context window of `window` tokens.
    pub fn limit(&self, target: &Value, window: u64) -> u64 {
        let by_share = (self.threshold * window as f64) as u64;
        let key = format!(
            "{}/{}",
            target["provider"].as_str().unwrap_or_default(),
            target["model"].as_str().unwrap_or_default()
        );
        let cap = self
            .model_limits
            .get(&key)
            .copied()
            .unwrap_or(self.max_context_tokens);
        by_share.min(cap)
    }
}

/// What one image costs a model, roughly (Anthropic: about 1,600 tokens for
/// a 1568 px image); its base64 is not text the model reads.
const IMAGE_TOKENS: u64 = 1600;

/// chars/4 over the messages' JSON, with images at a flat cost.
pub fn estimate(messages: &[Value]) -> u64 {
    let mut images = 0;
    let chars: u64 = messages
        .iter()
        .map(|m| {
            let mut m = m.clone();
            for part in m["content"].as_array_mut().into_iter().flatten() {
                if part["type"] == "image" {
                    images += 1;
                    part["data"] = Value::Null;
                }
            }
            m.to_string().len() as u64
        })
        .sum();
    chars / 4 + images * IMAGE_TOKENS
}

/// A user message that opens a turn (not tool results).
fn is_turn_start(m: &Value) -> bool {
    m["role"] == "user"
        && m["content"]
            .as_array()
            .is_some_and(|c| c.iter().all(|b| b["type"] != "tool_result"))
}

/// What a user message says, text blocks joined.
fn text_of(m: &Value) -> String {
    m["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Heads the user's request appended to a summary.
pub const PINNED: &str = "## The user's current request (verbatim)";

/// Under [`PINNED`], before the request.
const PIN_NOTE: &str = "This is what the user asked for in this turn; it comes first, whatever the summary above says you were doing.";

/// The longest request pinned (characters).
const PIN_MAX: usize = 6000;

/// The request to pin under the summary: the current turn's opening
/// message when the cut compacts it (`kept` opens no turn), else nothing.
/// Found in `old`, or in an earlier summary's pinned request.
pub fn pinned_request(old: &[Value], kept: &[Value]) -> Option<String> {
    if kept.iter().any(is_turn_start) {
        return None;
    }
    let opening = old
        .iter()
        .rev()
        .find(|m| is_turn_start(m) && !text_of(m).starts_with(SUMMARY_HEAD))
        .map(text_of);
    let text = opening.or_else(|| {
        let prev = previous_summary(old)?;
        let (_, pinned) = prev.split_once(PINNED)?;
        let pinned = pinned.trim();
        Some(
            pinned
                .strip_prefix(PIN_NOTE)
                .unwrap_or(pinned)
                .trim()
                .to_owned(),
        )
    })?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.chars().take(PIN_MAX).collect())
}

/// `summary` without the pinned request that ends it.
pub fn without_pinned(summary: &str) -> &str {
    summary.split(PINNED).next().unwrap_or_default().trim_end()
}

/// `summary` with the pinned request (if any) under it; a pinned block the
/// summarizer copied from an earlier summary is replaced, not repeated.
pub fn with_pinned(summary: &str, pinned: Option<&str>) -> String {
    let body = without_pinned(summary);
    match pinned {
        Some(request) => format!("{body}\n\n{PINNED}\n{PIN_NOTE}\n\n{request}"),
        None => body.to_owned(),
    }
}

/// Where to cut: the index of the first kept message, or `None` if there is
/// nothing worth compacting.
pub fn cut_point(messages: &[Value], keep_turns: usize, keep_messages: usize) -> Option<usize> {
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
pub fn render(messages: &[Value]) -> String {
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
                    let error = if b["is_error"] == true {
                        " (error)"
                    } else {
                        ""
                    };
                    format!("tool result{error}: {clipped}{more}")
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

/// How the session store opens a summary message.
const SUMMARY_HEAD: &str = "[Summary of the earlier conversation";

/// The body of an earlier compaction's summary, if `old` starts with one.
pub fn previous_summary(old: &[Value]) -> Option<String> {
    let text = old.first()?["content"][0]["text"].as_str()?;
    let body = text.strip_prefix(SUMMARY_HEAD)?;
    Some(body.split_once('\n').map_or("", |(_, b)| b).to_owned())
}

/// The truncate strategy's note, carrying earlier notes forward.
pub fn truncate_note(old: &[Value]) -> String {
    let count = |role: &str| old.iter().filter(|m| m["role"] == role).count();
    let note = format!(
        "(Dropped {} earlier messages to fit the context window: {} user, {} assistant, {} tool results.)",
        old.len(),
        count("user"),
        count("assistant"),
        count("tool")
    );
    // The pinned request ends a summary; it is pinned again after this.
    match previous_summary(old) {
        Some(prev) => format!("{}\n{note}", without_pinned(&prev)),
        None => note,
    }
}

const SUMMARIZE: &str = "Summarize the conversation below for an agent that will continue it \
without seeing the original. Keep: the user's requests (quote the latest one verbatim), \
decisions made, files read or changed and what changed, commands run and their outcomes, \
errors still open, and what remains to do toward the user's request. Things the agent \
came across along the way (other tasks, other sessions' work) are not requests: never \
describe them, or the agent's own plans, as what the user asked for. Be concrete and \
brief; no preamble.";

async fn call(service: &str, method: &str, args: Value) -> Result<Value, String> {
    let out = host::call_service(service.into(), method.into(), args.to_string()).await?;
    serde_json::from_str(&out).map_err(|e| format!("{service}.{method} returned non-JSON: {e}"))
}

/// The catalog's context window for the last model used, if known.
async fn catalog_window(last: &Value) -> Option<u64> {
    let (provider, model) = (last["provider"].as_str()?, last["model"].as_str()?);
    let m = call(
        "model-catalog@1",
        "get",
        json!({ "provider": provider, "model": model }),
    )
    .await
    .ok()?;
    m["context_window"].as_u64()
}

/// `model` (`provider/model`): the model the next request goes to, when it
/// isn't the last one (a codemax handback, ADR 0029); its window decides.
async fn maybe_compact(
    settings: &Settings,
    force: bool,
    model: Option<&str>,
) -> Result<Value, String> {
    let view = call("session-store@1", "view", json!({})).await?;
    let messages = view["messages"].as_array().cloned().unwrap_or_default();
    let seqs: Vec<u64> = view["seqs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
        .collect();
    let last = &view["last_response"];
    let tokens = estimate(&messages).max(last["input_tokens"].as_u64().unwrap_or(0));
    let target = match model.and_then(|m| m.split_once('/')) {
        Some((provider, model)) => json!({ "provider": provider, "model": model }),
        None => last.clone(),
    };
    let window = match settings.context_window {
        Some(w) => w,
        None => catalog_window(&target).await.unwrap_or(128_000),
    };
    let limit = settings.limit(&target, window);
    if !force && tokens <= limit {
        return Ok(json!({ "compacted": false, "tokens": tokens, "limit": limit }));
    }
    let Some(cut) = cut_point(&messages, settings.keep_turns, settings.keep_messages) else {
        return Ok(
            json!({ "compacted": false, "tokens": tokens, "limit": limit, "reason": "nothing to compact" }),
        );
    };
    let Some(&keep_from_seq) = seqs.get(cut) else {
        return Err("session view without seqs".into());
    };
    let old = &messages[..cut];
    let (summary, strategy) = match settings.strategy {
        Strategy::Truncate => (truncate_note(old), "truncate"),
        Strategy::Summarize => {
            let request = json!({
                "messages": [
                    { "role": "system", "content": [{ "type": "text", "text": SUMMARIZE }] },
                    { "role": "user", "content": [{ "type": "text", "text": render(old) }] },
                ],
                "tools": [],
                "purpose": "compaction",
            });
            let response = call("model@1", "complete", request).await?;
            let text = response["text"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_owned();
            if text.is_empty() {
                return Err("the model returned an empty summary".into());
            }
            (text, "summarize")
        }
    };
    let summary = with_pinned(&summary, pinned_request(old, &messages[cut..]).as_deref());
    let tokens_after = estimate(&messages[cut..]) + summary.len() as u64 / 4;
    host::emit(
        "context.compacted",
        &json!({
            "strategy": strategy,
            "summary": summary,
            "keep_from_seq": keep_from_seq,
            "tokens_before": tokens,
            "tokens_after": tokens_after,
            "messages_compacted": cut,
            "limit": limit,
        })
        .to_string(),
    );
    Ok(json!({ "compacted": true, "tokens_before": tokens, "tokens_after": tokens_after }))
}

impl Guest for Compactor {
    async fn call(method: String, args: String) -> Result<String, String> {
        let args: Value = serde_json::from_str(&args).unwrap_or_default();
        let config: Value = serde_json::from_str(&host::config()).unwrap_or_default();
        let settings = Settings::from_config(&config);
        match method.as_str() {
            "maybe_compact" => {
                maybe_compact(&settings, args["force"] == true, args["model"].as_str())
                    .await
                    .map(|v| v.to_string())
            }
            other => Err(format!("unknown method {other}")),
        }
    }
}

export!(Compactor);

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn user(t: &str) -> Value {
        json!({ "role": "user", "content": [{ "type": "text", "text": t }] })
    }

    #[test]
    fn images_cost_a_flat_estimate_not_their_base64() {
        let big = "A".repeat(400_000);
        let m = json!({ "role": "tool", "content": [
            { "type": "tool_result", "call_id": "c", "output": "ok", "is_error": false },
            { "type": "image", "media_type": "image/png", "data": big },
        ] });
        let e = estimate(&[m]);
        assert!((IMAGE_TOKENS..IMAGE_TOKENS + 100).contains(&e), "{e}");
    }
    fn assistant() -> Value {
        json!({ "role": "assistant", "content": [{ "type": "tool_call", "call_id": "c", "name": "x", "input": {} }] })
    }
    fn tool() -> Value {
        json!({ "role": "tool", "content": [{ "type": "tool_result", "call_id": "c", "output": "o" }] })
    }

    #[test]
    fn a_long_turn_keeps_its_request_verbatim_through_every_compaction() {
        // One long turn: the request is in the compacted part.
        let mut turn = vec![
            user("earlier question"),
            assistant(),
            user("write the plan as a markdown file"),
        ];
        for _ in 0..6 {
            turn.extend([assistant(), tool()]);
        }
        let cut = cut_point(&turn, 2, 6).unwrap();
        let (old, kept) = turn.split_at(cut);
        let pinned = pinned_request(old, kept);
        assert_eq!(pinned.as_deref(), Some("write the plan as a markdown file"));
        // The summarizer swapped in its own plan; the request stays on top
        // of what the agent reads next.
        let summary = with_pinned(
            "**Current request:** look at the pending worktree",
            pinned.as_deref(),
        );
        assert!(
            summary.ends_with(&format!("{PIN_NOTE}\n\nwrite the plan as a markdown file")),
            "{summary}"
        );

        // The next compaction sees only the summary: the request carries
        // forward once, not twice, whatever the summarizer copied.
        let mut next = vec![user(&format!("{SUMMARY_HEAD}, compacted]\n{summary}"))];
        for _ in 0..6 {
            next.extend([assistant(), tool()]);
        }
        let cut = cut_point(&next, 2, 6).unwrap();
        let (old, kept) = next.split_at(cut);
        let again = pinned_request(old, kept);
        assert_eq!(again.as_deref(), Some("write the plan as a markdown file"));
        let resummarized = with_pinned(&summary, again.as_deref());
        assert_eq!(resummarized.matches(PINNED).count(), 1, "{resummarized}");
        assert_eq!(resummarized.matches(PIN_NOTE).count(), 1);
    }

    #[test]
    fn truncate_notes_keep_counting_under_a_pinned_request() {
        let mut turn = vec![user("read it eight times")];
        for _ in 0..4 {
            turn.extend([assistant(), tool()]);
        }
        let first = with_pinned(&truncate_note(&turn[..3]), Some("read it eight times"));
        let mut next = vec![user(&format!("{SUMMARY_HEAD}, compacted]\n{first}"))];
        next.extend([assistant(), tool(), assistant()]);
        let second = with_pinned(
            &truncate_note(&next[..3]),
            pinned_request(&next[..3], &next[3..]).as_deref(),
        );
        assert_eq!(second.matches("(Dropped").count(), 2, "{second}");
        assert!(second.ends_with("\n\nread it eight times"), "{second}");
        assert_eq!(second.matches(PINNED).count(), 1);
    }

    #[test]
    fn a_cut_between_turns_pins_nothing() {
        let turns = [
            user("a"),
            assistant(),
            tool(),
            user("b"),
            assistant(),
            user("c"),
            assistant(),
        ];
        let cut = cut_point(&turns, 2, 6).unwrap();
        let (old, kept) = turns.split_at(cut);
        assert_eq!(
            pinned_request(old, kept),
            None,
            "the request is still in view"
        );
        assert_eq!(with_pinned("summary", None), "summary");
        // A long request is capped.
        let long = [
            user(&"x".repeat(PIN_MAX + 10)),
            assistant(),
            tool(),
            assistant(),
        ];
        assert_eq!(
            pinned_request(&long[..1], &long[1..]).unwrap().len(),
            PIN_MAX
        );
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

    #[test]
    fn truncate_notes_carry_earlier_summaries_forward() {
        let first = truncate_note(&[user("a"), assistant(), tool()]);
        assert!(first.starts_with("(Dropped 3 earlier messages"), "{first}");
        let summary = user(&format!(
            "[Summary of the earlier conversation, compacted to fit the context window]\n{first}"
        ));
        let second = truncate_note(&[summary, assistant()]);
        assert!(second.starts_with(&first), "{second}");
        assert!(second.ends_with("1 user, 1 assistant, 0 tool results.)"));
    }

    #[test]
    fn settings_default_to_summarize() {
        let s = Settings::from_config(&json!({}));
        assert_eq!(s.strategy, Strategy::Summarize);
        assert_eq!((s.keep_turns, s.keep_messages), (2, 6));
        let t = Settings::from_config(&json!({ "strategy": "truncate", "threshold": 9.0 }));
        assert_eq!(t.strategy, Strategy::Truncate);
        assert!((t.threshold - 1.0).abs() < f64::EPSILON);
        assert_eq!(s.max_context_tokens, MAX_CONTEXT_TOKENS);
    }

    #[test]
    fn a_big_window_compacts_at_the_absolute_cap() {
        let s = Settings::from_config(&json!({ "threshold": 0.75 }));
        let opus = json!({ "provider": "claude-plan", "model": "claude-opus-5-5" });
        assert_eq!(s.limit(&opus, 1_000_000), 160_000);
        // A small window still uses its share.
        assert_eq!(s.limit(&opus, 128_000), 96_000);
        let s = Settings::from_config(&json!({
            "threshold": 0.75,
            "max_context_tokens": 200_000,
            "model_limits": { "claude-plan/claude-opus-5-5": 120_000, "bad": "x" },
        }));
        assert_eq!(s.limit(&opus, 1_000_000), 120_000);
        let other = json!({ "provider": "commandcode", "model": "glm" });
        assert_eq!(s.limit(&other, 1_000_000), 200_000);
        assert_eq!(s.model_limits.len(), 1);
    }
}
