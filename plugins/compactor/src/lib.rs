//! Context compaction (`compactor@1`, world `service-plugin`): when the
//! model's view of the session nears the context window, older messages are
//! replaced by a summary.
//!
//! The trigger is `min(threshold × context_window, max_context_tokens)`
//! (ADR 0031): `max_context_tokens` (default 512,000) is an absolute cap, so
//! a model with a 1M window doesn't wait for 750k. `model_limits`
//! (`{"provider/model": tokens}`, from Settings → Models) sets it per model.
//!
//! Before that, old tool results are trimmed without a model call (ADR 0031
//! decision 4): once the context passes `trim_at` (default 100,000 tokens,
//! or three quarters of the compaction limit when that is lower),
//! every tool result older than the last `trim_after_turns` user turns
//! (default 3) and larger than `trim_min_bytes` (default 2 KB) is replaced
//! by a stub (tool, input, size, "call again to see it") in one
//! `context.trimmed {trimmed: [{call_id, stub, bytes}], tokens_before,
//! tokens_after}` event. Batches only start above `trim_at`, so the cached
//! prefix stays the same between them. The log keeps the results.
//!
//! The loop calls `maybe_compact {force?, model?, step?}` before each model request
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
//! The summary request reuses the conversation prefix the provider cached
//! on the last turn: the same system prompt (`prompt@1`), the session's
//! messages unchanged and the same tool specs (`tool-registry@1`), as the
//! loop sends them, then one user message asking for a summary of the
//! messages before the cut ([`summary_request`]). It goes where the step
//! went ([`Target`]): the loop's `model` and `params` (`maybe_compact
//! {step}`) and a `route` to the model the window was taken from (the
//! override, else the last step's), so the router doesn't pick another
//! one. When this call trimmed results first, the prefix is still the view
//! as the last step sent it, untrimmed. Tools stay in the request
//! (with no `tool_choice`) because they are part of the cached prefix and
//! changing `tool_choice` invalidates Anthropic's cached messages; the
//! instruction asks for text only instead. When that request would not fit
//! the window, fails, or comes back without a text-only answer, the old
//! fresh prompt (a plain-text rendering of the old messages under a
//! summarizer system prompt, [`fallback_request`]) is sent instead.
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
    pub trim: Trim,
}

/// The default absolute trigger.
pub const MAX_CONTEXT_TOKENS: u64 = 512_000;

/// Tool-result trimming (ADR 0031 decision 4).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Trim {
    /// Off with `trim = false`.
    pub on: bool,
    /// Trim only once the context is above this many tokens.
    pub at: u64,
    /// Results in the last this many user turns are kept.
    pub after_turns: usize,
    /// Results this size or smaller (JSON bytes) are kept.
    pub min_bytes: usize,
}

impl Trim {
    /// Where trimming starts under a compaction `limit`: `at`, or three
    /// quarters of the limit when that is lower, so a 128k-window model
    /// (compacting at 96k) trims before it compacts.
    pub fn threshold(&self, limit: u64) -> u64 {
        self.at.min(limit / 4 * 3)
    }

    fn from_config(config: &Value) -> Self {
        Self {
            on: config["trim"].as_bool().unwrap_or(true),
            at: config["trim_at"].as_u64().unwrap_or(100_000),
            after_turns: config["trim_after_turns"].as_u64().unwrap_or(3) as usize,
            min_bytes: config["trim_min_bytes"].as_u64().unwrap_or(2048) as usize,
        }
    }
}

/// Text a trimmed result starts with, so it is never trimmed twice.
pub const TRIMMED: &str = "[trimmed:";

/// A tool input in one line, cut at 160 characters.
fn input_summary(input: &Value) -> String {
    let text = match input {
        Value::Object(o) if o.is_empty() => String::new(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    match text.char_indices().nth(160) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text,
    }
}

/// The results to trim in `messages` under `trim`: `(call_id, stub,
/// bytes)`, oldest first. Results inside the last `after_turns` user turns
/// stay, as do small ones and those already trimmed.
pub fn trim_candidates(messages: &[Value], trim: &Trim) -> Vec<(Value, String, usize)> {
    let starts: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| is_turn_start(m))
        .map(|(i, _)| i)
        .collect();
    if starts.len() <= trim.after_turns {
        return Vec::new();
    }
    let keep_from = starts[starts.len() - trim.after_turns..]
        .first()
        .copied()
        .unwrap_or(messages.len());
    let mut calls: std::collections::HashMap<String, (String, Value)> = Default::default();
    let mut out = Vec::new();
    for m in &messages[..keep_from] {
        for block in m["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("tool_call") => {
                    if let Some(id) = block["call_id"].as_str() {
                        calls.insert(
                            id.to_owned(),
                            (
                                block["name"].as_str().unwrap_or("tool").to_owned(),
                                block["input"].clone(),
                            ),
                        );
                    }
                }
                Some("tool_result") => {
                    let output = &block["output"];
                    if output.as_str().is_some_and(|t| t.starts_with(TRIMMED)) {
                        continue;
                    }
                    let bytes = match output {
                        Value::String(t) => t.len(),
                        other => other.to_string().len(),
                    };
                    if bytes <= trim.min_bytes {
                        continue;
                    }
                    let id = block["call_id"].as_str().unwrap_or_default();
                    let (name, input) = calls
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| ("tool".to_owned(), Value::Null));
                    let args = input_summary(&input);
                    let stub = format!(
                        "{TRIMMED} {name}({args}) returned {bytes} bytes, cleared from the context to save tokens; call it again to see it]"
                    );
                    out.push((block["call_id"].clone(), stub, bytes));
                }
                _ => {}
            }
        }
    }
    out
}

/// `messages` with the `trimmed` results replaced by their stubs.
pub fn apply_trim(messages: &[Value], trimmed: &[(Value, String, usize)]) -> Vec<Value> {
    let mut out = messages.to_vec();
    for m in &mut out {
        for block in m["content"].as_array_mut().into_iter().flatten() {
            if block["type"] != "tool_result" {
                continue;
            }
            if let Some((_, stub, _)) = trimmed.iter().find(|(id, _, _)| *id == block["call_id"]) {
                block["output"] = Value::String(stub.clone());
            }
        }
    }
    out
}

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
            trim: Trim::from_config(config),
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

/// What a summary keeps, for both requests.
macro_rules! summary_rules {
    () => {
        "Keep: the user's requests (quote the latest one verbatim), \
decisions made, files read or changed and what changed, commands run and their outcomes, \
errors still open, and what remains to do toward the user's request. Things the agent \
came across along the way (other tasks, other sessions' work) are not requests: never \
describe them, or the agent's own plans, as what the user asked for. Be concrete and \
brief; no preamble."
    };
}

/// The fallback request's system prompt.
const SUMMARIZE: &str = concat!(
    "Summarize the conversation below for an agent that will continue it \
without seeing the original. ",
    summary_rules!()
);

/// Opens the instruction appended to the conversation (the mock model
/// knows a compaction request by it).
pub const INSTRUCTION_HEAD: &str = "[Compaction request]";

/// The first kept message, as the instruction names it.
fn describe(m: &Value) -> String {
    let role = m["role"].as_str().unwrap_or("?");
    let blocks: Vec<&Value> = m["content"].as_array().into_iter().flatten().collect();
    if let Some(text) = blocks
        .iter()
        .filter_map(|b| b["text"].as_str())
        .map(str::trim)
        .find(|t| !t.is_empty())
    {
        let line = text.lines().next().unwrap_or_default();
        let snippet: String = line.chars().take(80).collect();
        let more = if snippet.len() < text.len() {
            "…"
        } else {
            ""
        };
        return format!("the {role} message that begins \"{snippet}{more}\"");
    }
    if let Some(name) = blocks
        .iter()
        .find(|b| b["type"] == "tool_call")
        .and_then(|b| b["name"].as_str())
    {
        return format!("the {role} message calling {name}");
    }
    format!("the {role} message")
}

/// The user message that ends a summary request: summarize the first `cut`
/// messages of `messages` (the rest stay in the view).
pub fn instruction(messages: &[Value], cut: usize) -> String {
    let kept = &messages[cut.min(messages.len())..];
    let first = kept
        .first()
        .map(describe)
        .unwrap_or_else(|| "the end".to_owned());
    format!(
        "{INSTRUCTION_HEAD} Stop working on the task for this one answer: call no tools and \
answer with text only. The context window is nearly full, so the first {cut} messages of \
this conversation (everything before {first}) are about to be replaced by your summary; the \
last {} messages stay as they are. Summarize those first {cut} messages, including any \
summary of earlier work they open with, for an agent that will continue the conversation \
without seeing them. {}",
        kept.len(),
        summary_rules!()
    )
}

/// Where a summary request goes: the model the loop's next request goes to
/// (`maybe_compact {model}`, a codemax handback) or else the one the last
/// step used, the window that model has, and what the loop's step request
/// carries besides messages and tools (`maybe_compact {step}`: its
/// `model`, `params`).
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    /// `{provider, model}` (either may be null when unknown).
    pub model: Value,
    /// The model's context window (or the configured one).
    pub window: u64,
    /// `{model?, params?}` as the loop sends them.
    pub step: Value,
}

impl Target {
    /// The model for `override_model` (`provider/model`), else `last`
    /// (the session's `last_response`).
    pub fn model_of(override_model: Option<&str>, last: &Value) -> Value {
        match override_model.and_then(|m| m.split_once('/')) {
            Some((provider, model)) => json!({ "provider": provider, "model": model }),
            None => json!({ "provider": last["provider"], "model": last["model"] }),
        }
    }

    /// `provider/model`, when both are known: the router tries it first,
    /// so the summary goes to the model that has the prefix cached and
    /// whose window [`Target::fits`] checks.
    pub fn route(&self) -> Option<String> {
        let provider = self.model["provider"].as_str().filter(|p| !p.is_empty())?;
        let model = self.model["model"].as_str().filter(|m| !m.is_empty())?;
        Some(format!("{provider}/{model}"))
    }

    /// The cache-friendly summary request ([`summary_request`]) sent where
    /// the step went: the step's `model` and `params`, and a `route` to
    /// the target model.
    pub fn request(
        &self,
        system: Option<&str>,
        messages: &[Value],
        tools: &Value,
        cut: usize,
    ) -> Value {
        let mut request = summary_request(system, messages, tools, cut);
        for key in ["model", "params"] {
            if let Some(value) = self.step.get(key).filter(|v| !v.is_null()) {
                request[key] = value.clone();
            }
        }
        if let Some(route) = self.route() {
            request["route"] = json!([route]);
        }
        request
    }

    /// Whether `request` fits this model's window ([`fits`]).
    pub fn fits(&self, request: &Value, tokens: u64) -> bool {
        fits(request, tokens, self.window)
    }
}

/// The cache-friendly summary request: what the loop sends on a step
/// (`system` first, the view's `messages` unchanged, the same `tools`),
/// plus one user message asking for a summary of the first `cut` messages.
/// [`Target::request`] adds where it goes.
pub fn summary_request(
    system: Option<&str>,
    messages: &[Value],
    tools: &Value,
    cut: usize,
) -> Value {
    let mut all: Vec<Value> = system
        .filter(|t| !t.is_empty())
        .map(|text| json!({ "role": "system", "content": [{ "type": "text", "text": text }] }))
        .into_iter()
        .collect();
    all.extend(messages.iter().cloned());
    all.push(json!({ "role": "user", "content": [{ "type": "text", "text": instruction(messages, cut) }] }));
    json!({ "messages": all, "tools": tools, "purpose": "compaction" })
}

/// The fresh summary request: `old` rendered as text under [`SUMMARIZE`].
pub fn fallback_request(old: &[Value]) -> Value {
    json!({
        "messages": [
            { "role": "system", "content": [{ "type": "text", "text": SUMMARIZE }] },
            { "role": "user", "content": [{ "type": "text", "text": render(old) }] },
        ],
        "tools": [],
        "purpose": "compaction",
    })
}

/// Whether `request` fits a `window`-token context with room for the
/// answer (nine tenths of it); `tokens` is the view's size as measured.
pub fn fits(request: &Value, tokens: u64, window: u64) -> bool {
    let messages = request["messages"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let size = estimate(messages) + request["tools"].to_string().len() as u64 / 4;
    size.max(tokens) <= window / 10 * 9
}

/// A summary from a model response: its text, when it called no tools.
pub fn summary_text(response: &Value) -> Option<String> {
    let calls = response["tool_calls"]
        .as_array()
        .is_some_and(|c| !c.is_empty());
    let text = response["text"].as_str().unwrap_or_default().trim();
    (!calls && !text.is_empty()).then(|| text.to_owned())
}

/// Asks `model@1` for a summary of the first `cut` messages: first with
/// the conversation prefix the provider has cached (`sent`, the view as the
/// last step sent it, then what came since; to `target`'s model), then, if
/// that doesn't fit its window, fails or calls a tool, with the fresh
/// fallback prompt over `messages[..cut]` (the view as it is now).
async fn summarize(
    sent: &[Value],
    messages: &[Value],
    cut: usize,
    tokens: u64,
    target: &Target,
) -> Result<String, String> {
    let system = call("prompt@1", "assemble", json!({}))
        .await
        .ok()
        .and_then(|p| p["text"].as_str().map(str::to_owned));
    let tools = call("tool-registry@1", "specs", json!({}))
        .await
        .unwrap_or_else(|_| json!([]));
    let request = target.request(system.as_deref(), sent, &tools, cut);
    if target.fits(&request, tokens) {
        match call("model@1", "complete", request).await {
            Ok(response) => match summary_text(&response) {
                Some(text) => return Ok(text),
                None => host::log(
                    "warn",
                    "the summary request came back without a text-only answer; asking with a fresh prompt",
                ),
            },
            Err(error) => host::log(
                "warn",
                &format!("the summary request failed ({error}); asking with a fresh prompt"),
            ),
        }
    }
    let response = call("model@1", "complete", fallback_request(&messages[..cut])).await?;
    summary_text(&response).ok_or_else(|| "the model returned an empty summary".to_owned())
}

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

thread_local! {
    /// The last `context.limit` this instance logged.
    static ANNOUNCED: std::cell::RefCell<Option<Value>> = const { std::cell::RefCell::new(None) };
}

/// Logs `context.limit {limit, window, trim_at, model}` when the numbers
/// differ from the last ones logged (ADR 0035: the context meter's limit).
fn announce_limit(limit: u64, window: u64, trim_at: u64, target: &Value) {
    let now = json!({ "limit": limit, "window": window, "trim_at": trim_at,
                      "model": target["model"], "provider": target["provider"] });
    let numbers = json!([limit, window, trim_at]);
    let changed = ANNOUNCED.with(|a| {
        let mut a = a.borrow_mut();
        let changed = a.as_ref() != Some(&numbers);
        if changed {
            *a = Some(numbers);
        }
        changed
    });
    if changed {
        host::emit("context.limit", &now.to_string());
    }
}

/// `model` (`provider/model`): the model the next request goes to, when it
/// isn't the last one (a codemax handback, ADR 0029); its window decides,
/// and a summary request goes to it. `step`: what the loop's step request
/// carries besides messages and tools (`{model?, params?}`).
async fn maybe_compact(
    settings: &Settings,
    force: bool,
    model: Option<&str>,
    step: &Value,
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
    let mut tokens = estimate(&messages).max(last["input_tokens"].as_u64().unwrap_or(0));
    let target = Target::model_of(model, last);
    let window = match settings.context_window {
        Some(w) => w,
        None => catalog_window(&target).await.unwrap_or(128_000),
    };
    let limit = settings.limit(&target, window);
    announce_limit(limit, window, settings.trim.threshold(limit), &target);
    // The view as the last step sent it (plus what came since): a summary
    // request extends this prefix even when results are trimmed below.
    let sent = messages.clone();
    let measured = tokens;
    let mut messages = messages;
    let mut trimmed_note = None;
    if settings.trim.on && !force && tokens > settings.trim.threshold(limit) {
        let trimmed = trim_candidates(&messages, &settings.trim);
        if !trimmed.is_empty() {
            messages = apply_trim(&messages, &trimmed);
            let after = estimate(&messages);
            let bytes: usize = trimmed.iter().map(|(_, _, b)| b).sum();
            host::emit(
                "context.trimmed",
                &json!({
                    "trimmed": trimmed
                        .iter()
                        .map(|(id, stub, b)| json!({ "call_id": id, "stub": stub, "bytes": b }))
                        .collect::<Vec<_>>(),
                    "bytes": bytes,
                    "tokens_before": tokens,
                    "tokens_after": after,
                })
                .to_string(),
            );
            trimmed_note = Some(json!({ "results": trimmed.len(), "bytes": bytes,
                                        "tokens_before": tokens, "tokens_after": after }));
            tokens = after;
        }
    }
    if !force && tokens <= limit {
        let mut out = json!({ "compacted": false, "tokens": tokens, "limit": limit });
        if let Some(t) = trimmed_note {
            out["trimmed"] = t;
        }
        return Ok(out);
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
            let target = Target {
                model: target,
                window,
                step: step.clone(),
            };
            // Trimming keeps every message in place, so `cut` indexes
            // `sent` too; its size is the one measured before trimming.
            (
                summarize(&sent, &messages, cut, measured, &target).await?,
                "summarize",
            )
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
            "maybe_compact" => maybe_compact(
                &settings,
                args["force"] == true,
                args["model"].as_str(),
                &args["step"],
            )
            .await
            .map(|v| v.to_string()),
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

    fn call(id: &str, name: &str, input: Value) -> Value {
        json!({ "role": "assistant", "content": [{ "type": "tool_call", "call_id": id, "name": name, "input": input }] })
    }

    fn result(id: &str, output: Value) -> Value {
        json!({ "role": "tool", "content": [{ "type": "tool_result", "call_id": id, "output": output, "is_error": false }] })
    }

    /// Five turns, each reading a big file and running a small command.
    fn turns() -> Vec<Value> {
        let mut m = Vec::new();
        for t in 1..=5 {
            m.push(user(&format!("turn {t}")));
            m.push(call(
                &format!("r{t}"),
                "fs.read",
                json!({ "path": format!("f{t}.rs") }),
            ));
            m.push(result(
                &format!("r{t}"),
                json!({ "content": "x".repeat(5_000) }),
            ));
            m.push(call(
                &format!("s{t}"),
                "shell.exec",
                json!({ "cmd": "true" }),
            ));
            m.push(result(
                &format!("s{t}"),
                json!({ "exit_code": 0, "output": "" }),
            ));
            m.push(json!({ "role": "assistant", "content": [{ "type": "text", "text": "ok" }] }));
        }
        m
    }

    #[test]
    fn old_big_results_are_trimmed_recent_and_small_ones_kept() {
        let trim = Settings::from_config(&json!({})).trim;
        assert_eq!(
            (trim.at, trim.after_turns, trim.min_bytes),
            (100_000, 3, 2048)
        );
        let m = turns();
        let cut = trim_candidates(&m, &trim);
        let ids: Vec<&str> = cut.iter().map(|(id, _, _)| id.as_str().unwrap()).collect();
        // Turns 1 and 2 are older than the last 3; only their reads are big.
        assert_eq!(ids, ["r1", "r2"]);
        let stub = &cut[0].1;
        assert!(stub.starts_with(TRIMMED), "{stub}");
        assert!(
            stub.contains(r#"fs.read({"path":"f1.rs"}) returned 5014 bytes"#),
            "{stub}"
        );
        assert!(stub.contains("call it again to see it"));
        let after = apply_trim(&m, &cut);
        assert_eq!(after[2]["content"][0]["output"], json!(stub));
        assert_eq!(after[10], m[10], "turn 2's small result is kept");
        assert_eq!(after[14], m[14], "turn 3's read is recent enough");
        assert!(estimate(&after) < estimate(&m));
        // Already trimmed: nothing more to do.
        assert!(trim_candidates(&after, &trim).is_empty());
        // Too few turns: nothing.
        assert!(trim_candidates(&m[..18], &trim).is_empty());
        let off = Settings::from_config(&json!({ "trim": false, "trim_at": 5 })).trim;
        assert!(!off.on && off.at == 5);
        // Before compaction: at 100k under a 160k limit, at 72k under
        // a 128k window's 96k.
        assert_eq!(trim.threshold(160_000), 100_000);
        assert_eq!(trim.threshold(96_000), 72_000);
    }

    #[test]
    fn the_summary_request_reuses_the_loops_prefix_and_ends_with_the_instruction() {
        let mut view = vec![
            user("earlier question"),
            assistant(),
            user("write the plan as a markdown file"),
        ];
        for _ in 0..6 {
            view.extend([assistant(), tool()]);
        }
        let tools = json!([{ "name": "fs.read", "description": "read", "input_schema": { "type": "object" } }]);
        let cut = cut_point(&view, 2, 6).unwrap();
        let request = summary_request(Some("You are PDH."), &view, &tools, cut);

        // What the loop sends on a step: system, then the view, same tools.
        let mut step = vec![
            json!({ "role": "system", "content": [{ "type": "text", "text": "You are PDH." }] }),
        ];
        step.extend(view.iter().cloned());
        let sent = request["messages"].as_array().unwrap();
        assert_eq!(sent.len(), step.len() + 1);
        assert_eq!(&sent[..step.len()], &step[..], "the prefix is unchanged");
        assert_eq!(request["tools"], tools);
        assert_eq!(request["purpose"], "compaction");
        assert!(
            request.get("params").is_none(),
            "no tool_choice (params only when the loop sends them)"
        );

        // One user message at the end asks for the summary of the cut.
        let last = sent.last().unwrap();
        assert_eq!(last["role"], "user");
        let text = last["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with(INSTRUCTION_HEAD), "{text}");
        assert!(
            text.contains(&format!("the first {cut} messages")),
            "{text}"
        );
        assert!(text.contains(&format!("the last {} messages", view.len() - cut)));
        assert!(text.contains("the assistant message calling x"), "{text}");
        assert!(text.contains("call no tools") && text.contains("quote the latest one verbatim"));

        // Without a system prompt there is none, as in the loop.
        let bare = summary_request(None, &view, &json!([]), cut);
        assert_eq!(bare["messages"][0], view[0]);
        assert_eq!(bare["messages"].as_array().unwrap().len(), view.len() + 1);

        // The answer is pinned as before.
        let summary = summary_text(&json!({ "text": "  **Done:** read files.  " })).unwrap();
        let (old, kept) = view.split_at(cut);
        let pinned = with_pinned(&summary, pinned_request(old, kept).as_deref());
        assert!(pinned.starts_with("**Done:** read files.\n\n"), "{pinned}");
        assert!(pinned.ends_with(&format!("{PIN_NOTE}\n\nwrite the plan as a markdown file")));
    }

    #[test]
    fn a_tool_call_or_no_text_is_no_summary() {
        assert_eq!(summary_text(&json!({ "text": "s" })).as_deref(), Some("s"));
        assert_eq!(summary_text(&json!({ "text": "  " })), None);
        assert_eq!(
            summary_text(&json!({ "text": "let me look", "tool_calls": [{ "name": "fs.read" }] })),
            None
        );
        assert_eq!(
            summary_text(&json!({ "text": "s", "tool_calls": [] })).as_deref(),
            Some("s")
        );
    }

    #[test]
    fn the_fallback_renders_the_old_messages_under_the_summarizer_prompt() {
        let old = [user("a"), assistant(), tool()];
        let request = fallback_request(&old);
        let sent = request["messages"].as_array().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(
            sent[0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("Summarize the conversation below")
        );
        assert!(SUMMARIZE.ends_with("no preamble."));
        assert_eq!(sent[1]["content"][0]["text"], render(&old));
        assert_eq!(request["tools"], json!([]));
        assert_eq!(request["purpose"], "compaction");
    }

    #[test]
    fn the_prefix_request_must_fit_the_window() {
        let view = [user(&"x".repeat(4_000)), assistant(), tool()];
        let request = summary_request(Some("sys"), &view, &json!([]), 1);
        assert!(fits(&request, 0, 128_000));
        assert!(
            !fits(&request, 0, 1_000),
            "the view alone is over 1k tokens"
        );
        assert!(
            !fits(&request, 120_000, 128_000),
            "measured over nine tenths"
        );
    }

    #[test]
    fn the_summary_request_goes_where_the_step_went() {
        let view = [user(&"x".repeat(4_000)), assistant(), tool()];
        let last =
            json!({ "input_tokens": 900, "provider": "claude-plan", "model": "claude-opus-5-5" });
        let step = json!({ "model": "opus", "params": { "temperature": 0.2 } });

        // The last step's model, the loop's model and params.
        let target = Target {
            model: Target::model_of(None, &last),
            window: 128_000,
            step: step.clone(),
        };
        let request = target.request(Some("sys"), &view, &json!([]), 1);
        assert_eq!(request["route"], json!(["claude-plan/claude-opus-5-5"]));
        assert_eq!(request["model"], "opus");
        assert_eq!(request["params"], step["params"]);
        assert_eq!(
            request["messages"],
            summary_request(Some("sys"), &view, &json!([]), 1)["messages"],
            "the prefix is unchanged"
        );

        // A handback's model wins over the last step's.
        let handback = Target::model_of(Some("big/plan"), &last);
        assert_eq!(handback, json!({ "provider": "big", "model": "plan" }));
        let target = Target {
            model: handback,
            window: 1_000,
            step: json!(null),
        };
        let request = target.request(Some("sys"), &view, &json!([]), 1);
        assert_eq!(request["route"], json!(["big/plan"]));
        assert!(request.get("model").is_none() && request.get("params").is_none());
        // The window checked is that model's.
        assert!(!target.fits(&request, 0), "over big/plan's 1k window");
        let roomy = Target {
            window: 128_000,
            ..target
        };
        assert!(roomy.fits(&request, 0));

        // No known model: no route (the router picks as for a step).
        let unknown = Target {
            model: Target::model_of(None, &Value::Null),
            window: 128_000,
            step: json!({}),
        };
        assert!(
            unknown
                .request(None, &view, &json!([]), 1)
                .get("route")
                .is_none()
        );
    }

    #[test]
    fn a_big_window_compacts_at_the_absolute_cap() {
        let s = Settings::from_config(&json!({ "threshold": 0.75 }));
        let opus = json!({ "provider": "claude-plan", "model": "claude-opus-5-5" });
        assert_eq!(s.limit(&opus, 1_000_000), 512_000);
        // A small window still uses its share.
        assert_eq!(s.limit(&opus, 200_000), 150_000);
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
