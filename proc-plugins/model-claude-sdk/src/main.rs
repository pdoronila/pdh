//! `model@1` through the official `claude -p` CLI, signed in with your plan,
//! with Claude only *proposing* tool calls.
//!
//! - `claude -p` runs with its built-in tools disabled (`--tools ""`) and only
//!   one MCP server: an HTTP MCP server inside this process that lists
//!   PDH's tools.
//! - When Claude calls a tool, this plugin returns the call to PDH's loop as
//!   the model's answer and leaves the MCP request open. PDH's registry,
//!   policy and log run the tool; the next `complete` carries the result,
//!   which answers the open MCP request, and Claude continues.
//! - One `claude` process per PDH session and model (ADR 0031 decision 5):
//!   a codemax swap to another model and back finds the first process
//!   again, idle, and catches it up with what happened meanwhile (one user
//!   message), so its cached prefix is kept. A process whose history no
//!   longer matches PDH's (a resume, a rewrite) is replaced by a new one,
//!   seeded with the transcript, big tool results cut; every such start
//!   emits `model.provider.restarted {reason, seeded_tokens, model}`
//!   (`resume`, `model_swap`, `compaction`, `mismatch`).
//!
//! The system prompt comes from PDH and identifies the agent as PDH.
//! Speaks the PDH process-plugin protocol (JSON-RPC 2.0 lines) on stdio.

mod mcp;
mod pairing;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, mpsc};

use crate::mcp::McpCall;
use crate::pairing::Pairing;

#[tokio::main]
async fn main() -> Result<()> {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(message) = out_rx.recv().await {
            let line = format!("{message}\n");
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });
    let host = Host { out: out_tx };
    let plugin = Arc::new(Plugin {
        host: host.clone(),
        config: Mutex::new(Value::Null),
        session: Mutex::new(Vec::new()),
    });

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let plugin = Arc::clone(&plugin);
        tokio::spawn(async move {
            let id = message.get("id").cloned();
            let result = plugin.handle(&message).await;
            if let Some(id) = id {
                let reply = match result {
                    Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }),
                    Err(error) => {
                        json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": format!("{error:#}") } })
                    }
                };
                plugin.host.send(reply);
            }
        });
    }
    for mut session in plugin.session.lock().await.drain(..) {
        let _ = session.child.kill().await;
    }
    Ok(())
}

#[derive(Clone)]
struct Host {
    out: mpsc::UnboundedSender<Value>,
}

impl Host {
    fn send(&self, message: Value) {
        let _ = self.out.send(message);
    }

    fn emit(&self, topic: &str, payload: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": "host.emit", "params": { "topic": topic, "payload": payload } }));
    }
}

struct Plugin {
    host: Host,
    config: Mutex<Value>,
    /// The live `claude` processes, newest last; at most [`MAX_PROCESSES`].
    session: Mutex<Vec<Session>>,
}

/// How many `claude` processes one session keeps (one per model it uses:
/// a codemax plan, implement and review model).
const MAX_PROCESSES: usize = 3;

/// Tool results in a seed transcript are cut to this many bytes, except
/// in the current turn: the full ones are in PDH's log and a call away.
const SEED_RESULT_BYTES: usize = 2_000;

/// Why a new process starts with history to seed (ADR 0031 decision 5).
fn restart_reason(sessions: &[Session], model: &str, history: &[Value]) -> &'static str {
    if sessions.is_empty() {
        return "resume";
    }
    if sessions.iter().all(|s| s.model != model) {
        return "model_swap";
    }
    let compacted = history
        .first()
        .is_some_and(|m| text_of(m).contains("[Summary of the earlier conversation"));
    if compacted { "compaction" } else { "mismatch" }
}

/// How a process can take `history`.
#[derive(Debug, PartialEq)]
enum Fit {
    /// History extends what it has seen: send the new messages.
    Extends,
    /// It is idle, and the new messages include another model's turns:
    /// catch it up with one user message.
    CatchUp,
    /// A compaction it can be handed (see `compaction_of`).
    Compacted(Compaction),
    No,
}

fn fit(s: &Session, history: &[Value], system: &str, model: &str, tools_key: &str) -> Fit {
    if s.system != system || s.model != model || s.tools_key != tools_key {
        return Fit::No;
    }
    let prefix = history.len() >= s.seen.len()
        && history
            .iter()
            .zip(&s.seen)
            .all(|(a, b)| fingerprint(a) == fingerprint(b));
    if prefix {
        let foreign = history[s.seen.len()..]
            .iter()
            .any(|m| m["role"] == "assistant");
        return match (foreign, s.pairing.has_unmatched()) {
            (false, _) => Fit::Extends,
            // Another model answered in between: this one has no open calls
            // for those results, so it reads them as a transcript.
            (true, false) => Fit::CatchUp,
            (true, true) => Fit::No,
        };
    }
    match compaction_of(history, &s.seen) {
        Some(c) => Fit::Compacted(c),
        None => Fit::No,
    }
}

impl Plugin {
    async fn handle(&self, message: &Value) -> Result<Value> {
        let params = &message["params"];
        match message["method"].as_str() {
            Some("initialize") => {
                let mut config = params["config"].clone();
                // The profile slot, when this is one provider of several.
                if let (Some(label), Some(obj)) = (params["label"].as_str(), config.as_object_mut())
                {
                    obj.insert("__label".into(), label.into());
                }
                *self.config.lock().await = config;
                Ok(json!({}))
            }
            Some("service.call") => match (params["service"].as_str(), params["method"].as_str()) {
                (Some("model@1" | "model-provider@1"), Some("complete")) => {
                    self.complete(&params["args"]).await
                }
                (Some("model@1" | "model-provider@1"), Some("info")) => {
                    let config = self.config.lock().await;
                    Ok(json!({
                        "provider": config["__label"].as_str().unwrap_or("claude-plan"),
                        "plugin": "pdh.model.claude-sdk",
                        "model": config["model"],
                        "kind": "process",
                    }))
                }
                (service, method) => Err(anyhow!("unknown service method {service:?}.{method:?}")),
            },
            other => Err(anyhow!("unknown method {other:?}")),
        }
    }

    async fn complete(&self, args: &Value) -> Result<Value> {
        // The model the router chose, else the configured one.
        let model = match args["model"].as_str().filter(|m| !m.is_empty()) {
            Some(m) => m.to_owned(),
            None => self.config.lock().await["model"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        };
        let mut logged = args.clone();
        if let Some(obj) = logged.as_object_mut() {
            obj.insert("model".into(), model.clone().into());
            let provider = self.config.lock().await["__label"]
                .as_str()
                .unwrap_or("anthropic")
                .to_owned();
            obj.insert("provider".into(), provider.into());
        }
        self.host.emit("model.request", logged);
        let started = std::time::Instant::now();
        let messages = args["messages"].as_array().cloned().unwrap_or_default();
        let system = messages
            .iter()
            .filter(|m| m["role"] == "system")
            .map(text_of)
            .collect::<Vec<_>>()
            .join("\n\n");
        let history: Vec<Value> = messages
            .into_iter()
            .filter(|m| m["role"] != "system")
            .collect();
        let tools = args["tools"].as_array().cloned().unwrap_or_default();
        let tools_key = tools
            .iter()
            .map(|t| t["name"].to_string())
            .collect::<Vec<_>>()
            .join(",");
        let mut config = self.config.lock().await.clone();
        if !model.is_empty() {
            config["model"] = Value::String(model.clone());
        }

        if args["purpose"] == "compaction" {
            return self
                .compact_aside(&config, &system, &history, &model, started)
                .await;
        }

        let mut pool = self.session.lock().await;
        // A compaction rewrites the history's old messages into a summary,
        // keeping a tail, and the turn after it adds new messages, so the
        // shape is `[summary, kept tail..., new messages...]`. When found,
        // the claude process keeps its cache and its in-context memory, so
        // the note carrying the summary and the new messages around the
        // kept tail are handed over instead of reseeding the whole
        // conversation. A process of another model is kept for when the
        // session swaps back (codemax); one whose history diverged is
        // replaced.
        let found = pool
            .iter()
            .enumerate()
            .rev()
            .map(|(i, s)| (i, fit(s, &history, &system, &model, &tools_key)))
            .find(|(_, f)| *f != Fit::No);
        let (at, how) = match found {
            Some((i, how)) => (i, how),
            None => {
                let reason = restart_reason(&pool, &model, &history);
                // The same model's diverged process can't be used again.
                let mut i = 0;
                while i < pool.len() {
                    if pool[i].model == model {
                        let mut old = pool.remove(i);
                        let _ = old.child.kill().await;
                    } else {
                        i += 1;
                    }
                }
                while pool.len() >= MAX_PROCESSES {
                    let mut old = pool.remove(0);
                    let _ = old.child.kill().await;
                }
                let mut session = Session::start(&config, &system, &tools).await?;
                let images = history.last().map(images_of).unwrap_or_default();
                let text = seed(&history);
                // A first turn is a start, not a restart.
                if history.len() > 1 {
                    self.host.emit(
                        "model.provider.restarted",
                        json!({ "reason": reason, "model": model,
                                "seeded_tokens": text.len() / 4, "messages": history.len() }),
                    );
                }
                session.send_user(&text, images).await?;
                session.seen = history.clone();
                pool.push(session);
                (pool.len() - 1, Fit::No)
            }
        };
        // Newest last: the pool drops its oldest first.
        let session = pool.remove(at);
        pool.push(session);
        let Some(session) = pool.last_mut() else {
            return Err(anyhow!("no claude session"));
        };
        if let Fit::CatchUp = how {
            let text = catch_up(&history[session.seen.len()..]);
            let images = history.last().map(images_of).unwrap_or_default();
            session.send_user(&text, images).await?;
            session.seen = history.clone();
        }
        let extends = matches!(how, Fit::Extends);
        let compaction = match how {
            Fit::Compacted(c) => Some(c),
            _ => None,
        };
        if extends || compaction.is_some() {
            // On a plain extension everything after `seen` is new; on a
            // compaction handback the note carries the summary and the
            // messages after the kept window follow it.
            let (new, note) = match &compaction {
                Some(c) => {
                    let (note, delta) = handback(&history, c);
                    (delta, Some(note))
                }
                None => (&history[session.seen.len()..], None),
            };
            if let Some(note) = note {
                session.send_user(&note, Vec::new()).await?;
            }
            for message in new {
                match message["role"].as_str() {
                    Some("tool") => {
                        let parts = message["content"].as_array().cloned().unwrap_or_default();
                        // Images in a tool message belong to its result.
                        let images: Vec<Value> = parts
                            .iter()
                            .filter(|p| p["type"] == "image")
                            .map(|p| json!({ "type": "image", "data": p["data"], "mimeType": p["media_type"] }))
                            .collect();
                        for part in parts.iter().filter(|p| p["type"] == "tool_result") {
                            session.deliver_result(part, images.clone());
                        }
                    }
                    Some("user") => {
                        session
                            .send_user(&text_of(message), images_of(message))
                            .await?
                    }
                    _ => {}
                }
            }
            session.seen = history.clone();
        }

        let reply = session.drive(&self.host).await?;
        // Record the assistant message the way PDH's session store will fold it.
        let mut content = Vec::new();
        if !reply.text.is_empty() {
            content.push(json!({ "type": "text", "text": reply.text }));
        }
        for call in &reply.tool_calls {
            content.push(json!({ "type": "tool_call", "call_id": call["call_id"], "name": call["name"], "input": call["input"] }));
        }
        session
            .seen
            .push(json!({ "role": "assistant", "content": content }));

        drop(pool);
        Ok(self.respond(reply, &model, started, None).await)
    }

    /// A compaction summary (`purpose: "compaction"`): the compactor sends
    /// the session's conversation plus one instruction. Fed to the
    /// session's process it would become part of that conversation (and
    /// answer pending tool calls), so it goes to a process of its own,
    /// seeded with the transcript and offered no tools, which can only
    /// answer in text and is stopped afterwards. The pool is left as it
    /// is, so the next turn hands its process the summary
    /// (`compaction_of`) instead of reseeding it.
    async fn compact_aside(
        &self,
        config: &Value,
        system: &str,
        history: &[Value],
        model: &str,
        started: std::time::Instant,
    ) -> Result<Value> {
        let mut aside = Session::start(config, system, &[]).await?;
        let reply = match aside.send_user(&seed(history), Vec::new()).await {
            Ok(()) => aside.drive(&self.host).await,
            Err(error) => Err(error),
        };
        let _ = aside.child.kill().await;
        Ok(self
            .respond(reply?, model, started, Some("compaction"))
            .await)
    }

    /// Logs `model.response` and returns the answer.
    async fn respond(
        &self,
        reply: Reply,
        model: &str,
        started: std::time::Instant,
        purpose: Option<&str>,
    ) -> Value {
        let stop = if reply.tool_calls.is_empty() {
            "end"
        } else {
            "tool_use"
        };
        let mut response = json!({ "usage": reply.usage, "latency_ms": started.elapsed().as_millis() as u64, "stop": stop, "model": model,
                    "provider": self.config.lock().await["__label"].as_str().unwrap_or("anthropic") });
        // Readers that follow the conversation skip other purposes.
        if let Some(purpose) = purpose {
            response["purpose"] = json!(purpose);
        }
        self.host.emit("model.response", response);
        json!({ "text": reply.text, "thinking": reply.thinking, "tool_calls": reply.tool_calls, "usage": reply.usage, "stop": stop })
    }
}

fn text_of(message: &Value) -> String {
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["type"] == "text")
        .filter_map(|p| p["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A user message's images as Anthropic image blocks (stream-json input).
fn images_of(message: &Value) -> Vec<Value> {
    if message["role"] != "user" {
        return Vec::new();
    }
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["type"] == "image")
        .map(|p| {
            json!({
                "type": "image",
                "source": { "type": "base64", "media_type": p["media_type"], "data": p["data"] },
            })
        })
        .collect()
}

/// What has to match for Claude's view and PDH's history to be the same.
fn fingerprint(message: &Value) -> String {
    let parts: Vec<String> = message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| match p["type"].as_str() {
            Some("tool_call") => format!("call:{}", p["call_id"]),
            Some("tool_result") => format!("result:{}", p["call_id"]),
            _ => format!("text:{}", p["text"]),
        })
        .collect();
    format!("{}|{}", message["role"], parts.join("|"))
}

/// The compaction in `history` against what the process has `seen`, if there
/// is one. A compaction rewrites everything before a kept tail into a
/// summary, and the turn after it adds new messages, so the shape is
/// `[summary, kept tail..., new messages...]`. The matcher therefore looks
/// for the longest tail of `seen` that appears as a contiguous window
/// inside `history`, with the summary head before it and the delta after:
/// `history[1..1+j] == seen[seen.len()-j..]`. Returns how many seen
/// messages the summary replaced (`seen.len() - j`) and where the delta
/// starts. `None` when the history only extends (the delta path covers it,
/// nothing was rewritten), when nothing was in fact replaced, when the head
/// has no text to narrate, or when no such window exists — a different
/// session or model leaves unseen messages in the middle or no window at
/// all, where a restart is the only answer. Only the compactor produces the
/// `[summary, kept tail...]` shape today; any other prefix rewrite falls back
/// to a full reseed.
fn compaction_of(history: &[Value], seen: &[Value]) -> Option<Compaction> {
    // Fresh process or resume: it seeds from the whole history, whatever it
    // looks like, and compaction has nothing to hand back to.
    if seen.is_empty() {
        return None;
    }
    // A compaction leaves a summary head plus a kept tail behind, and the
    // head needs text to narrate; anything smaller or textless reseeds.
    if history.len() < 2 || text_of_value(&history[0]).is_none() {
        return None;
    }
    // Plain extension (the usual growth): `seen` is an unchanged prefix of
    // `history`, so the delta path sends the new messages and nothing was
    // rewritten.
    let hf: Vec<String> = history.iter().map(fingerprint).collect();
    let sf: Vec<String> = seen.iter().map(fingerprint).collect();
    if sf.iter().zip(&hf).all(|(a, b)| a == b) {
        return None;
    }
    // The longest tail of `seen` that is a contiguous window of `history`
    // directly behind the summary head wins; among equal lengths the
    // largest window start (the smallest resend) does.
    let mut best: Option<(usize, usize)> = None;
    'longest: for j in (1..=seen.len().min(history.len() - 1)).rev() {
        let tail = &sf[seen.len() - j..];
        for i in (1..=history.len() - j).rev() {
            if hf[i..i + j].iter().eq(tail) {
                best = Some((i, j));
                break 'longest;
            }
        }
    }
    let (start, j) = best?;
    // Nothing was rewritten when the window is the whole of `seen`: the
    // plain delta covers whatever stands around it.
    let replaced = seen.len() - j;
    if replaced == 0 {
        return None;
    }
    // The summary head is the only message allowed before the kept window;
    // anything else unseen in between is a different session, not a
    // compaction.
    if start != 1 {
        return None;
    }
    Some(Compaction {
        replaced,
        after: start + j,
    })
}

/// A compaction found by `compaction_of`: the summary head replaces
/// `replaced` seen messages, and the handback delivers the delta starting
/// at `after`.
#[derive(Debug, PartialEq)]
struct Compaction {
    replaced: usize,
    after: usize,
}

/// What a compaction handback sends: one note carrying the summary, then the
/// delta messages after the kept window (the head the note narrates is not
/// sent again, so Claude reads the summary once).
fn handback<'a>(history: &'a [Value], c: &Compaction) -> (String, &'a [Value]) {
    let n = c.replaced;
    let note = format!(
        "[Context was compacted: {n} earlier message{} replaced by a summary]\n{}",
        if n == 1 { "" } else { "s" },
        text_of(&history[0])
    );
    (note, &history[c.after..])
}

/// The text parts of a message's content, or `None` when it has none.
fn text_of_value(message: &Value) -> Option<String> {
    let text = text_of(message);
    (!text.is_empty()).then_some(text)
}

/// What an idle process missed while another model had the session (the
/// messages after what it saw), as one user message: a transcript, then
/// the current request when the newest message is one.
fn catch_up(delta: &[Value]) -> String {
    let last_user = delta.iter().rposition(|m| m["role"] == "user");
    let (before, current) = match last_user {
        Some(i) if i + 1 == delta.len() => (&delta[..i], Some(text_of(&delta[i]))),
        _ => (delta, None),
    };
    let mut out = String::from(
        "[Another model worked on this session meanwhile (tool calls were run by PDH):]\n",
    );
    out.push_str(&transcript(before, 0));
    match current {
        Some(text) => format!("{out}\n{text}"),
        None => format!("{out}\nContinue from where it left off."),
    }
}

/// `messages` as transcript lines; tool results before `full_from` are cut
/// at [`SEED_RESULT_BYTES`].
fn transcript(messages: &[Value], full_from: usize) -> String {
    let mut out = String::new();
    for (i, message) in messages.iter().enumerate() {
        let role = message["role"].as_str().unwrap_or("?");
        for part in message["content"].as_array().into_iter().flatten() {
            let line = match part["type"].as_str() {
                Some("text") => format!("[{role}] {}", part["text"].as_str().unwrap_or_default()),
                Some("tool_call") => format!(
                    "[{role} called {}] {}",
                    part["name"].as_str().unwrap_or("?"),
                    part["input"]
                ),
                Some("tool_result") => {
                    let output = match &part["output"] {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    if i < full_from && output.len() > SEED_RESULT_BYTES {
                        let mut cut = SEED_RESULT_BYTES;
                        while !output.is_char_boundary(cut) {
                            cut -= 1;
                        }
                        format!(
                            "[tool result] {}… [{} more bytes cut; call the tool again to see them]",
                            &output[..cut],
                            output.len() - cut
                        )
                    } else {
                        format!("[tool result] {output}")
                    }
                }
                _ => continue,
            };
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

/// The first user message of a fresh `claude` process: the last user message,
/// prefixed with the earlier transcript if there is one. Tool results from
/// before the current turn are cut (ADR 0031 decision 5).
fn seed(history: &[Value]) -> String {
    let last_user = history.iter().rposition(|m| m["role"] == "user");
    let (before, current) = match last_user {
        Some(i) if i + 1 == history.len() => (&history[..i], text_of(&history[i])),
        _ => (
            history,
            "Continue from where the conversation left off.".to_owned(),
        ),
    };
    if before.is_empty() {
        return current;
    }
    // The current turn's results stay whole: the model is working on them.
    // A new request starts a new turn, so everything before it is older.
    let full_from = if last_user.is_some_and(|i| i + 1 == history.len()) {
        before.len()
    } else {
        before
            .iter()
            .rposition(|m| m["role"] == "user")
            .unwrap_or(0)
    };
    let transcript = transcript(before, full_from);
    format!("Conversation so far (tool calls were run by PDH):\n{transcript}\n{current}")
}

struct Reply {
    text: String,
    thinking: String,
    tool_calls: Vec<Value>,
    usage: Value,
}

/// PDH's usage convention (the catalog prices by it): `input_tokens` is the
/// whole prompt, cache reads and writes included; `cached_tokens` is the part
/// read from the cache.
fn usage_of(u: &Value) -> Value {
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    json!({
        "input_tokens": n("input_tokens") + n("cache_creation_input_tokens") + n("cache_read_input_tokens"),
        "output_tokens": n("output_tokens"),
        "cached_tokens": n("cache_read_input_tokens"),
    })
}

/// `model.plan_limits` from a `rate_limit_event`'s info (ADR 0035): one
/// entry per window in `unifiedWindows` (`five_hour`, `seven_day`, ...),
/// else the single window the event names.
fn plan_limits(info: &Value) -> Option<Value> {
    let entry = |kind: &str, w: &Value| {
        json!({ "type": kind, "status": w["status"], "utilization": w["utilization"],
                "resets_at": w["resetsAt"], "surpassed_threshold": w["surpassedThreshold"] })
    };
    let mut limits: Vec<Value> = info["unifiedWindows"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(kind, w)| entry(kind, w))
        .collect();
    if limits.is_empty() {
        let kind = info["rateLimitType"].as_str()?;
        limits.push(entry(kind, info));
    }
    Some(json!({ "limits": limits, "status": info["status"],
                 "using_overage": info["isUsingOverage"] }))
}

/// The last step's usage, with the output tokens `result` reports for the
/// whole turn that the earlier steps (`reported`) and this one did not.
fn settle(mut step: Value, result_usage: &Value, reported: u64) -> Value {
    let total = result_usage["output_tokens"].as_u64().unwrap_or(0);
    let own = step["output_tokens"].as_u64().unwrap_or(0);
    let missing = total.saturating_sub(reported + own);
    if missing > 0 {
        if !step.is_object() {
            step = json!({});
        }
        step["output_tokens"] = json!(own + missing);
    }
    step
}

/// Usage per API message. `claude` prints one `assistant` event per content
/// block, each carrying its message's usage, so a message is counted once,
/// with the largest numbers any of its events reported.
#[derive(Default)]
struct Metered {
    by_message: BTreeMap<String, Value>,
}

impl Metered {
    fn record(&mut self, message: &Value) {
        let (Some(id), true) = (message["id"].as_str(), message["usage"].is_object()) else {
            return;
        };
        let u = usage_of(&message["usage"]);
        let entry = self
            .by_message
            .entry(id.to_owned())
            .or_insert_with(|| u.clone());
        for k in ["input_tokens", "output_tokens", "cached_tokens"] {
            let max = entry[k]
                .as_u64()
                .unwrap_or(0)
                .max(u[k].as_u64().unwrap_or(0));
            entry[k] = json!(max);
        }
    }

    /// The total of the messages not yet billed, which are then billed.
    fn take(&mut self, billed: &mut BTreeSet<String>) -> Option<Value> {
        let mut total = json!({ "input_tokens": 0, "output_tokens": 0, "cached_tokens": 0 });
        let mut any = false;
        for (id, u) in &self.by_message {
            if billed.insert(id.clone()) {
                any = true;
                for k in ["input_tokens", "output_tokens", "cached_tokens"] {
                    total[k] = json!(total[k].as_u64().unwrap_or(0) + u[k].as_u64().unwrap_or(0));
                }
            }
        }
        self.by_message.clear();
        any.then_some(total)
    }
}

struct Session {
    child: Child,
    stdin: ChildStdin,
    events: mpsc::UnboundedReceiver<Value>,
    calls: mpsc::UnboundedReceiver<McpCall>,
    _workdir: TempDir,
    system: String,
    /// `--model` the process runs; a different one starts a new process.
    model: String,
    tools_key: String,
    seen: Vec<Value>,
    pairing: Pairing,
    /// API messages whose usage a step already reported.
    billed: BTreeSet<String>,
    /// Output tokens the steps of Claude's current turn reported so far.
    /// `assistant` events carry each message's usage as it started (one or
    /// a few output tokens); `result` has the turn's real output total, and
    /// the last step gets the difference (ADR 0031 decision 8).
    turn_output: u64,
}

/// An empty working directory for `claude`, so no project settings,
/// CLAUDE.md or hooks from anywhere are picked up. Removed on drop.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn encode_name(name: &str) -> String {
    name.replace('.', "__")
}

fn decode_name(name: &str) -> String {
    name.strip_prefix("mcp__pdh__")
        .unwrap_or(name)
        .replace("__", ".")
}

/// Tool calls can take as long as PDH lets them: a full test suite, or a
/// human answering an approval prompt. PDH's own per-tool timeouts and policy
/// decide that, so `claude` must not give up on a held MCP request first; when
/// it does, Claude moves on while PDH is still running the call, and the two
/// fall out of step. One day, in milliseconds.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The error for a turn `claude` ended with `is_error`, worded so the router
/// can tell a rate limit (or an outage) from a real failure and fall back:
/// `HTTP <status>` plus `retry-after: <seconds>` when Claude reported when
/// the plan limit resets. `refused` is a `rate_limit_event` with status
/// `rejected` seen during the turn.
fn turn_error(result: &Value, refused: Option<&Value>, now: u64) -> String {
    let text = result["result"].as_str().unwrap_or("error");
    let lower = text.to_ascii_lowercase();
    let plan_limit =
        refused.is_some() || lower.contains("hit your limit") || lower.contains("usage limit");
    if plan_limit {
        let kind = refused
            .and_then(|r| r["rateLimitType"].as_str())
            .map(|k| format!(" ({k})"))
            .unwrap_or_default();
        let retry = refused
            .and_then(|r| r["resetsAt"].as_u64())
            .map(|at| format!("; retry-after: {}", at.saturating_sub(now).max(1)))
            .unwrap_or_default();
        return format!("claude: plan rate limit reached{kind}, HTTP 429{retry}: {text}");
    }
    match result["api_error_status"].as_u64() {
        Some(status) => format!("claude: HTTP {status}: {text}"),
        None => format!("claude: {text}"),
    }
}

const TOOL_TIMEOUT_MS: u64 = 86_400_000;

/// Inherited variables that would bill an API key or send traffic elsewhere
/// instead of the signed-in plan.
const STRIPPED_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
];

/// The `claude -p` invocation: stream-json both ways, built-in tools off,
/// PDH's MCP server (on `port`) as the only tool source, no tool-call timeouts,
/// and the environment cleaned so the plan login is what gets used.
fn claude_command(config: &Value, system: &str, port: u16, workdir: &std::path::Path) -> Command {
    let timeout = config["tool_timeout_ms"]
        .as_u64()
        .unwrap_or(TOOL_TIMEOUT_MS);
    let mcp_config = json!({ "mcpServers": { "pdh": {
        "type": "http",
        "url": format!("http://127.0.0.1:{port}/mcp"),
        "timeout": timeout,
    } } });
    let bin = config["claude_bin"].as_str().unwrap_or("claude");
    let mut command = Command::new(bin);
    command
        .current_dir(workdir)
        .args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
        ])
        .args(["--tools", ""])
        .args(["--strict-mcp-config", "--mcp-config"])
        .arg(mcp_config.to_string())
        .args(["--allowedTools", "mcp__pdh"])
        .args(["--setting-sources", "project"])
        .arg("--no-session-persistence")
        .arg("--system-prompt")
        .arg(system)
        .env("MCP_TOOL_TIMEOUT", timeout.to_string())
        // 0 disables the idle timeout that fails a silent tool call.
        .env("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT", "0")
        .env("CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS", "0");
    let keep: Vec<&str> = config["keep_env"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    for name in STRIPPED_ENV {
        if !keep.contains(name) {
            command.env_remove(name);
        }
    }
    // A custom Claude CLI (Settings → Agent CLIs): its gateway and model
    // variables, set after the stripping so they win.
    for (name, value) in config["env"].as_object().into_iter().flatten() {
        if let Some(value) = value.as_str() {
            command.env(name, value);
        }
    }
    // `--setting-sources project` keeps the user's settings (hooks,
    // permissions, MCP servers) out, so the one setting a gateway needs,
    // the key helper, comes in through `--settings`.
    if let Some(helper) = api_key_helper(config, user_settings_path().as_deref()) {
        command
            .arg("--settings")
            .arg(json!({ "apiKeyHelper": helper }).to_string());
    }
    if let Some(model) = config["model"].as_str() {
        command.args(["--model", model]);
    }
    for arg in config["extra_args"].as_array().into_iter().flatten() {
        command.arg(arg.as_str().unwrap_or_default());
    }
    command
}

/// The command `claude` runs for a key: config `api_key_helper`, else,
/// with `user_api_key_helper`, the `apiKeyHelper` of the user's
/// `settings.json` (read at every start, so edits there apply).
fn api_key_helper(config: &Value, user_settings: Option<&std::path::Path>) -> Option<String> {
    let own = config["api_key_helper"]
        .as_str()
        .map(str::trim)
        .filter(|h| !h.is_empty());
    if let Some(helper) = own {
        return Some(helper.to_owned());
    }
    if config["user_api_key_helper"] != true {
        return None;
    }
    let text = std::fs::read_to_string(user_settings?).ok()?;
    let settings: Value = serde_json::from_str(&text).ok()?;
    settings["apiKeyHelper"]
        .as_str()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_owned)
}

/// `$CLAUDE_CONFIG_DIR/settings.json`, else `~/.claude/settings.json`.
fn user_settings_path() -> Option<std::path::PathBuf> {
    let dir = match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => std::path::PathBuf::from(dir),
        None => std::path::PathBuf::from(std::env::var_os("HOME")?).join(".claude"),
    };
    Some(dir.join("settings.json"))
}

impl Session {
    async fn start(config: &Value, system: &str, tools: &[Value]) -> Result<Self> {
        let mcp_tools: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "name": encode_name(t["name"].as_str().unwrap_or_default()),
                    "description": t["description"],
                    "inputSchema": t.get("input_schema").cloned().unwrap_or_else(|| json!({ "type": "object" })),
                })
            })
            .collect();
        let (port, calls) = mcp::serve(mcp_tools).await?;

        let workdir =
            std::env::temp_dir().join(format!("pdh-claude-{}-{port}", std::process::id()));
        std::fs::create_dir_all(&workdir).context("creating claude workdir")?;
        let bin = config["claude_bin"].as_str().unwrap_or("claude");
        let mut command = claude_command(config, system, port, &workdir);
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("spawning {bin}"))?;
        let stdin = child.stdin.take().context("claude stdin")?;
        let stdout = child.stdout.take().context("claude stdout")?;
        let (tx, events) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(event) = serde_json::from_str::<Value>(&line) {
                    let _ = tx.send(event);
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            events,
            calls,
            _workdir: TempDir(workdir),
            system: system.to_owned(),
            model: config["model"].as_str().unwrap_or_default().to_owned(),
            tools_key: tools
                .iter()
                .map(|t| t["name"].to_string())
                .collect::<Vec<_>>()
                .join(","),
            seen: Vec::new(),
            pairing: Pairing::default(),
            billed: BTreeSet::new(),
            turn_output: 0,
        })
    }

    async fn send_user(&mut self, text: &str, images: Vec<Value>) -> Result<()> {
        let mut content = images;
        content.push(json!({ "type": "text", "text": text }));
        let message = json!({ "type": "user", "message": { "role": "user", "content": content } });
        self.stdin
            .write_all(format!("{message}\n").as_bytes())
            .await
            .context("writing to claude")?;
        self.stdin.flush().await.context("writing to claude")?;
        Ok(())
    }

    /// PDH ran a proposed call: answer Claude's waiting MCP request.
    fn deliver_result(&mut self, part: &Value, images: Vec<Value>) {
        let Some(call_id) = part["call_id"].as_str() else {
            return;
        };
        let output = match &part["output"] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let is_error = part["is_error"].as_bool().unwrap_or(false);
        self.pairing.deliver(call_id, (output, is_error, images));
    }

    /// Pairs an MCP request with the proposed call it belongs to.
    fn attach(&mut self, call: McpCall) {
        self.pairing
            .attach(decode_name(&call.name), call.arguments, call.reply);
    }

    /// Reads Claude's output until it either proposes tool calls (it starts
    /// calling the MCP server) or finishes the turn.
    async fn drive(&mut self, host: &Host) -> Result<Reply> {
        let mut reply = Reply {
            text: String::new(),
            thinking: String::new(),
            tool_calls: Vec::new(),
            usage: json!({}),
        };
        let mut fresh: Vec<Value> = Vec::new();
        // Each step reports the usage of the API messages it saw, so budgets
        // see every step, not one total at the end of Claude's turn.
        let mut metered = Metered::default();
        // The last plan rate-limit report that refused this turn, if any.
        let mut refused: Option<Value> = None;
        // Claude has started running tools (an MCP request came in).
        let mut requested = false;
        loop {
            // Hand the proposals to PDH once Claude is running them and every
            // request it made has its proposal. The two streams race: stdout
            // (proposals) and MCP (requests) are read by different tasks, so
            // either can be seen first, and whichever completes the pair has
            // to end the turn: Claude prints nothing more on stdout until its
            // requests are answered.
            if requested && !fresh.is_empty() && !self.pairing.has_unmatched() {
                reply.tool_calls = fresh;
                if let Some(u) = metered.take(&mut self.billed) {
                    self.turn_output += u["output_tokens"].as_u64().unwrap_or(0);
                    reply.usage = u;
                }
                return Ok(reply);
            }
            tokio::select! {
                event = self.events.recv() => {
                    let event = event.ok_or_else(|| anyhow!("claude exited"))?;
                    match event["type"].as_str() {
                        Some("assistant") => {
                            metered.record(&event["message"]);
                            self.absorb(&event, host, &mut reply, &mut fresh)
                        }
                        Some("rate_limit_event") => {
                            let info = &event["rate_limit_info"];
                            // How much of the plan is used (ADR 0035).
                            if let Some(limits) = plan_limits(info) {
                                host.emit("model.plan_limits", limits);
                            }
                            if info["status"] == "rejected" {
                                refused = Some(info.clone());
                            }
                        }
                        Some("result") => {
                            // `result` sums Claude's whole turn, which earlier
                            // steps already reported; it is only the fallback
                            // when no message carried usage.
                            let step = match metered.take(&mut self.billed) {
                                Some(u) => u,
                                None if self.billed.is_empty() => usage_of(&event["usage"]),
                                None => json!({}),
                            };
                            reply.usage = settle(step, &event["usage"], self.turn_output);
                            self.turn_output = 0;
                            if event["is_error"].as_bool().unwrap_or(false) {
                                return Err(anyhow!(turn_error(&event, refused.as_ref(), unix_now())));
                            }
                            reply.tool_calls = fresh;
                            return Ok(reply);
                        }
                        _ => {}
                    }
                }
                call = self.calls.recv() => {
                    let call = call.ok_or_else(|| anyhow!("MCP server stopped"))?;
                    // Claude only executes tools after its whole message is out;
                    // collect any tool_use blocks still queued, then hand off.
                    while let Ok(event) = self.events.try_recv() {
                        if event["type"] == "assistant" {
                            metered.record(&event["message"]);
                            self.absorb(&event, host, &mut reply, &mut fresh);
                        }
                    }
                    self.attach(call);
                    requested = true;
                }
            }
        }
    }

    fn absorb(&mut self, event: &Value, host: &Host, reply: &mut Reply, fresh: &mut Vec<Value>) {
        for block in event["message"]["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("text") => {
                    let text = block["text"].as_str().unwrap_or_default();
                    reply.text.push_str(text);
                    host.emit("model.chunk", json!({ "text": text }));
                }
                Some("thinking") => {
                    let text = block["thinking"].as_str().unwrap_or_default();
                    reply.thinking.push_str(text);
                    host.emit("model.chunk", json!({ "thinking": text }));
                }
                Some("tool_use") => {
                    let call = json!({
                        "call_id": block["id"],
                        "name": decode_name(block["name"].as_str().unwrap_or_default()),
                        "input": block["input"],
                    });
                    host.emit("model.chunk", json!({ "tool_call": call }));
                    self.pairing.propose(
                        block["id"].as_str().unwrap_or_default(),
                        call["name"].as_str().unwrap_or_default(),
                        block["input"].clone(),
                    );
                    fresh.push(call);
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn each_api_message_is_billed_once_with_its_cache() {
        let msg = |id: &str, out: u64| {
            json!({ "id": id, "usage": { "input_tokens": 3, "cache_creation_input_tokens": 100,
                    "cache_read_input_tokens": 4000, "output_tokens": out } })
        };
        let mut billed = BTreeSet::new();
        let mut m = Metered::default();
        // Two content blocks of one message, the second with the final count.
        m.record(&msg("a", 1));
        m.record(&msg("a", 40));
        assert_eq!(
            m.take(&mut billed),
            Some(json!({ "input_tokens": 4103, "output_tokens": 40, "cached_tokens": 4000 }))
        );
        // A later step sees "a" again (never twice billed) and "b".
        m.record(&msg("a", 40));
        m.record(&msg("b", 7));
        assert_eq!(m.take(&mut billed).unwrap()["output_tokens"], 7);
        assert_eq!(m.take(&mut billed), None);
        assert!(m.by_message.is_empty());
    }

    #[test]
    fn the_result_settles_output_tokens_the_stream_undercounted() {
        // A recorded turn: two API messages whose `assistant` events carry
        // the stream's first usage (2 and 3 output tokens), then `result`
        // with the turn's real totals.
        let msg = |id: &str, out: u64| {
            json!({ "id": id, "usage": { "input_tokens": 5, "cache_read_input_tokens": 9000,
                    "output_tokens": out } })
        };
        let result = json!({ "input_tokens": 10, "cache_read_input_tokens": 18000,
                             "output_tokens": 812 });
        let mut billed = BTreeSet::new();
        let mut m = Metered::default();
        m.record(&msg("a", 2));
        let first = m.take(&mut billed).unwrap();
        let reported = first["output_tokens"].as_u64().unwrap();
        m.record(&msg("b", 3));
        let last = settle(m.take(&mut billed).unwrap(), &result, reported);
        let out = reported + last["output_tokens"].as_u64().unwrap();
        assert_eq!(out, 812);
        assert_eq!(last["input_tokens"], 9005);
        assert_eq!(last["cached_tokens"], 9000);
        // Already right (or over): nothing changes.
        let same = settle(json!({ "output_tokens": 900 }), &result, 0);
        assert_eq!(same["output_tokens"], 900);
        assert_eq!(settle(json!({}), &json!({}), 0), json!({}));
    }

    #[test]
    fn plan_limits_come_from_every_rate_limit_event() {
        let info = json!({ "status": "allowed_warning", "rateLimitType": "seven_day", "utilization": 0.93,
            "resetsAt": 2, "isUsingOverage": false, "unifiedWindows": {
                "five_hour": { "utilization": 0.37, "resetsAt": 1, "status": "allowed" },
                "seven_day": { "utilization": 0.93, "resetsAt": 2, "status": "allowed_warning", "surpassedThreshold": 0.75 } } });
        let v = plan_limits(&info).unwrap();
        assert_eq!(v["status"], "allowed_warning");
        let five = &v["limits"][0];
        assert_eq!(
            (five["type"].as_str(), five["utilization"].as_f64()),
            (Some("five_hour"), Some(0.37))
        );
        assert_eq!(v["limits"][1]["surpassed_threshold"], 0.75);
        // An older shape: only the one window.
        let old = plan_limits(
            &json!({ "status": "rejected", "rateLimitType": "five_hour", "resetsAt": 9 }),
        )
        .unwrap();
        assert_eq!(old["limits"][0]["type"], "five_hour");
        assert_eq!(old["limits"][0]["resets_at"], 9);
        assert!(plan_limits(&json!({})).is_none());
    }

    #[test]
    fn plan_rate_limits_read_as_429_with_the_reset_time() {
        let result = json!({ "type": "result", "is_error": true, "result": "You've hit your limit · resets 3pm" });
        let refused =
            json!({ "status": "rejected", "resetsAt": 1_000_600, "rateLimitType": "five_hour" });
        assert_eq!(
            turn_error(&result, Some(&refused), 1_000_000),
            "claude: plan rate limit reached (five_hour), HTTP 429; retry-after: 600: You've hit your limit · resets 3pm"
        );
        // The message alone is enough; without a reset time the router's
        // own cooldown applies.
        assert_eq!(
            turn_error(&result, None, 0),
            "claude: plan rate limit reached, HTTP 429: You've hit your limit · resets 3pm"
        );
    }

    #[test]
    fn api_errors_keep_their_status_and_others_stay_plain() {
        let overloaded =
            json!({ "is_error": true, "api_error_status": 529, "result": "API Error: Overloaded" });
        assert_eq!(
            turn_error(&overloaded, None, 0),
            "claude: HTTP 529: API Error: Overloaded"
        );
        let bad = json!({ "is_error": true, "api_error_status": 400, "result": "API Error: prompt is too long" });
        assert_eq!(
            turn_error(&bad, None, 0),
            "claude: HTTP 400: API Error: prompt is too long"
        );
        let other = json!({ "is_error": true, "result": "something broke" });
        assert_eq!(turn_error(&other, None, 0), "claude: something broke");
    }

    fn env_of(command: &Command) -> Vec<(String, Option<String>)> {
        command
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    fn mcp_config(command: &Command) -> Value {
        let args: Vec<&OsStr> = command.as_std().get_args().collect();
        let at = args.iter().position(|a| *a == "--mcp-config").unwrap();
        serde_json::from_str(args[at + 1].to_str().unwrap()).unwrap()
    }

    #[test]
    fn tool_calls_never_time_out_inside_claude() {
        let command = claude_command(&json!({}), "PDH", 4000, std::path::Path::new("."));
        let server = &mcp_config(&command)["mcpServers"]["pdh"];
        assert_eq!(server["timeout"], TOOL_TIMEOUT_MS);
        assert_eq!(server["url"], "http://127.0.0.1:4000/mcp");
        let env = env_of(&command);
        let set = |k: &str| {
            env.iter()
                .find(|(n, _)| n == k)
                .and_then(|(_, v)| v.clone())
        };
        assert_eq!(set("MCP_TOOL_TIMEOUT"), Some(TOOL_TIMEOUT_MS.to_string()));
        assert_eq!(
            set("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT").as_deref(),
            Some("0")
        );
        assert_eq!(
            set("CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS").as_deref(),
            Some("0")
        );
    }

    #[test]
    fn api_keys_and_base_urls_are_not_inherited() {
        let command = claude_command(&json!({}), "PDH", 1, std::path::Path::new("."));
        let env = env_of(&command);
        for name in STRIPPED_ENV {
            assert!(
                env.contains(&((*name).to_owned(), None)),
                "{name} is not removed"
            );
        }
    }

    #[test]
    fn keep_env_and_tool_timeout_are_configurable() {
        let config = json!({ "keep_env": ["ANTHROPIC_BASE_URL"], "tool_timeout_ms": 5000 });
        let command = claude_command(&config, "PDH", 1, std::path::Path::new("."));
        let env = env_of(&command);
        assert!(!env.iter().any(|(n, _)| n == "ANTHROPIC_BASE_URL"));
        assert!(env.contains(&("ANTHROPIC_API_KEY".to_owned(), None)));
        assert_eq!(mcp_config(&command)["mcpServers"]["pdh"]["timeout"], 5000);
    }

    fn settings_arg(command: &Command) -> Option<Value> {
        let args: Vec<&OsStr> = command.as_std().get_args().collect();
        let at = args.iter().position(|a| *a == "--settings")?;
        serde_json::from_str(args[at + 1].to_str().unwrap()).ok()
    }

    #[test]
    fn a_custom_cli_sets_its_env_over_the_stripped_one() {
        let config = json!({ "env": { "ANTHROPIC_BASE_URL": "https://gw.example",
                                      "ANTHROPIC_DEFAULT_OPUS_MODEL": "gov.opus[1m]" },
                             "model": "opus" });
        let command = claude_command(&config, "PDH", 1, std::path::Path::new("."));
        let env = env_of(&command);
        assert!(env.contains(&(
            "ANTHROPIC_BASE_URL".to_owned(),
            Some("https://gw.example".to_owned())
        )));
        assert!(env.contains(&(
            "ANTHROPIC_DEFAULT_OPUS_MODEL".to_owned(),
            Some("gov.opus[1m]".to_owned())
        )));
        assert!(env.contains(&("ANTHROPIC_API_KEY".to_owned(), None)));
        assert_eq!(settings_arg(&command), None);
    }

    #[test]
    fn the_key_helper_is_its_own_or_the_users() {
        let dir = std::env::temp_dir().join(format!("pdh-helper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        std::fs::write(&file, r#"{ "apiKeyHelper": "~/bin/key.sh", "hooks": {} }"#).unwrap();
        let helper = |config: Value| api_key_helper(&config, Some(&file));
        assert_eq!(helper(json!({})), None);
        assert_eq!(
            helper(json!({ "user_api_key_helper": true })).as_deref(),
            Some("~/bin/key.sh")
        );
        assert_eq!(
            helper(json!({ "user_api_key_helper": true, "api_key_helper": " own.sh " })).as_deref(),
            Some("own.sh")
        );
        assert_eq!(
            api_key_helper(
                &json!({ "user_api_key_helper": true }),
                Some(&dir.join("none.json"))
            ),
            None
        );
        std::fs::remove_dir_all(&dir).unwrap();

        let command = claude_command(
            &json!({ "api_key_helper": "own.sh" }),
            "PDH",
            1,
            std::path::Path::new("."),
        );
        assert_eq!(
            settings_arg(&command),
            Some(json!({ "apiKeyHelper": "own.sh" }))
        );
    }

    fn user(text: &str) -> Value {
        json!({ "role": "user", "content": [{ "type": "text", "text": text }] })
    }

    fn assistant(text: &str) -> Value {
        json!({ "role": "assistant", "content": [{ "type": "text", "text": text }] })
    }

    #[test]
    fn a_rewritten_prefix_with_a_matching_tail_is_a_compaction() {
        let seen = vec![
            user("read the file"),
            assistant("did"),
            user("run the tests"),
            assistant("green"),
        ];
        // The first two messages become a summary; the tail still matches.
        let history = vec![
            user("Summary: read the file, then did."),
            user("run the tests"),
            assistant("green"),
        ];
        let c = compaction_of(&history, &seen).expect("compaction");
        assert_eq!(c.replaced, 2);
        let (note, delta) = handback(&history, &c);
        assert_eq!(
            note,
            "[Context was compacted: 2 earlier messages replaced by a summary]\nSummary: read the file, then did."
        );
        assert!(delta.is_empty());
    }

    #[test]
    fn a_pure_extension_is_not_a_compaction() {
        let seen = vec![user("one"), assistant("two")];
        // The whole old history is still there; the normal delta path sends
        // only the new messages, so no handback is needed.
        let history = vec![user("one"), assistant("two"), user("three")];
        assert_eq!(compaction_of(&history, &seen), None);
    }

    #[test]
    fn a_divergent_history_is_not_a_compaction() {
        let seen = vec![user("one"), assistant("two"), user("three")];
        // A different session or model: the tails disagree, so no `k` matches.
        let history = vec![user("other"), assistant("things"), user("three")];
        assert_eq!(compaction_of(&history, &seen), None);
    }

    #[test]
    fn an_empty_seen_is_not_a_compaction() {
        // A fresh process (a resume) seeds from the whole history, whatever
        // it looks like; compaction has nothing to hand back to.
        let history = vec![user("Summary of everything"), user("next")];
        assert_eq!(compaction_of(&history, &[]), None);
    }

    #[test]
    fn a_compaction_without_a_summary_text_is_ignored() {
        let seen = vec![user("one"), assistant("two")];
        // A compaction whose summary is an image-only block, or merged into a
        // message with no text at all, has nothing to narrate to Claude, so
        // the reseed path runs. (The tail still matches — this is not a
        // divergent history; only the missing summary text rejects it.)
        let history = vec![
            json!({ "role": "user", "content": [{ "type": "image", "source": {} }] }),
            assistant("two"),
        ];
        assert_eq!(compaction_of(&history, &seen), None);
    }

    #[test]
    fn a_tail_preserving_rewrite_is_a_compaction() {
        let seen = vec![
            user("one"),
            assistant("two"),
            user("three"),
            assistant("four"),
        ];
        // The tail is kept; the earlier messages are rewritten into the head,
        // which is a different message than the seen one it replaces.
        let history = vec![user("rewritten"), assistant("four")];
        let c = compaction_of(&history, &seen).expect("compaction");
        assert_eq!(c.replaced, 3);
        assert_eq!(
            handback(&history, &c).0,
            "[Context was compacted: 3 earlier messages replaced by a summary]\nrewritten"
        );
    }

    #[test]
    fn a_compaction_counts_every_replaced_message() {
        let seen = vec![user("A1"), assistant("A2"), user("A3"), assistant("B")];
        // Three seen messages went into the summary; only `B` is kept.
        let history = vec![user("S"), assistant("B")];
        let c = compaction_of(&history, &seen).expect("compaction");
        assert_eq!(c.replaced, 3);
        let (note, _) = handback(&history, &c);
        assert!(
            note.starts_with("[Context was compacted: 3 earlier messages replaced"),
            "{note}"
        );
    }

    #[test]
    fn a_handback_sends_the_summary_once() {
        let seen = vec![
            user("one"),
            assistant("two"),
            user("three"),
            assistant("four"),
        ];
        let history = vec![user("the summary text"), assistant("four")];
        let c = compaction_of(&history, &seen).expect("compaction");
        let (note, delta) = handback(&history, &c);
        // The note carries the summary; the summary head is not sent again.
        let sent = std::iter::once(note.clone())
            .chain(delta.iter().map(text_of))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(sent.matches("the summary text").count(), 1, "{sent}");
        assert!(delta.is_empty());
    }

    #[test]
    fn a_single_replaced_message_reads_singular() {
        let seen = vec![user("one"), assistant("two")];
        let history = vec![user("sum"), assistant("two")];
        let c = compaction_of(&history, &seen).expect("compaction");
        let (note, _) = handback(&history, &c);
        assert_eq!(
            note,
            "[Context was compacted: 1 earlier message replaced by a summary]\nsum"
        );
    }

    #[test]
    fn a_handback_fires_with_new_messages_after_the_kept_tail() {
        // The real compaction flow: the summary head, the kept tail, then
        // the user's next turn — every candidate suffix of the history ends
        // with a new message, so only the window matcher finds the handback.
        let seen = vec![user("A1"), assistant("A2"), user("T1"), assistant("T2")];
        let history = vec![
            user("Summary of A1 and A2."),
            user("T1"),
            assistant("T2"),
            user("U1"),
        ];
        let c = compaction_of(&history, &seen).expect("compaction");
        assert_eq!(c.replaced, 2);
        let (note, delta) = handback(&history, &c);
        assert_eq!(
            note,
            "[Context was compacted: 2 earlier messages replaced by a summary]\nSummary of A1 and A2."
        );
        // Only the new turn is delivered after the note; the summary head
        // and the kept tail are not sent again.
        assert_eq!(delta, &[user("U1")][..]);
    }

    #[test]
    fn a_compaction_with_no_new_messages_still_fires() {
        let seen = vec![user("A1"), assistant("A2"), user("T1"), assistant("T2")];
        let history = vec![user("Summary of A1 and A2."), user("T1"), assistant("T2")];
        let c = compaction_of(&history, &seen).expect("compaction");
        assert_eq!(c.replaced, 2);
        let (_, delta) = handback(&history, &c);
        assert!(delta.is_empty());
    }

    #[test]
    fn a_window_that_takes_in_the_whole_of_seen_is_not_a_compaction() {
        // The kept window reaches back over all of `seen`, so nothing was
        // replaced; the plain delta path covers the view that dropped
        // messages without summarising them.
        let seen = vec![user("one"), assistant("two"), user("three")];
        let history = vec![
            user("a summary"),
            user("one"),
            assistant("two"),
            user("three"),
        ];
        assert_eq!(compaction_of(&history, &seen), None);
    }

    #[test]
    fn a_shorter_view_that_repeats_the_head_is_not_a_compaction() {
        // The window is the whole of `seen`, so nothing was replaced; the
        // head is just the message the compacted view dropped.
        let seen = vec![user("one"), assistant("two")];
        let history = vec![user("one"), assistant("two")];
        assert_eq!(compaction_of(&history, &seen), None);
    }

    #[test]
    fn a_partly_kept_tail_in_front_of_a_summary_is_not_a_compaction() {
        // Two unseen messages stand between the summary head and the kept
        // window: that is a different conversation bleeding through, not a
        // compaction, and the handback would leave Claude with a hole.
        let seen = vec![
            user("one"),
            assistant("two"),
            user("three"),
            assistant("four"),
        ];
        let history = vec![
            user("summary"),
            user("one"),
            assistant("two"),
            user("three"),
            assistant("four"),
            user("five"),
        ];
        assert_eq!(compaction_of(&history, &seen), None);
    }
}
