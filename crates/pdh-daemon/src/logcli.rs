//! `pdh log`: inspect a session log. Every renderer returns text so it can be
//! tested; `main` prints it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use pdh_kernel::Event;
use serde_json::Value;

use crate::DaemonError;

/// A session argument: a session dir, a `session.jsonl` path, an id under
/// `$PDH_HOME/sessions`, or `last` (the most recently modified session).
pub fn resolve_session(arg: &str, home: &Path) -> Result<PathBuf, DaemonError> {
    let sessions = home.join("sessions");
    let candidate = if arg == "last" {
        let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(&sessions)
            .map_err(|e| DaemonError::Profile(format!("{}: {e}", sessions.display())))?
            .filter_map(Result::ok)
            .filter(|e| e.path().join("session.jsonl").is_file())
            .filter_map(|e| {
                Some((
                    e.path()
                        .join("session.jsonl")
                        .metadata()
                        .ok()?
                        .modified()
                        .ok()?,
                    e.path(),
                ))
            })
            .collect();
        dirs.sort();
        dirs.pop()
            .map(|(_, dir)| dir)
            .ok_or_else(|| DaemonError::Profile(format!("no sessions in {}", sessions.display())))?
    } else {
        let path = PathBuf::from(arg);
        if path.exists() {
            path
        } else {
            sessions.join(arg)
        }
    };
    let log = if candidate.is_dir() {
        candidate.join("session.jsonl")
    } else {
        candidate
    };
    if log.is_file() {
        Ok(log)
    } else {
        Err(DaemonError::Profile(format!(
            "no session log at {}",
            log.display()
        )))
    }
}

pub fn read(log: &Path) -> Result<Vec<Event>, DaemonError> {
    pdh_log::Reader::open(log)
        .and_then(|r| r.collect::<Result<Vec<_>, _>>())
        .map_err(|e| DaemonError::Profile(format!("reading {}: {e}", log.display())))
}

fn compact(value: &Value, max: usize) -> String {
    let text = match value {
        Value::String(s) => s.replace('\n', "⏎"),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    if text.chars().count() > max {
        format!("{}…", text.chars().take(max).collect::<String>())
    } else {
        text
    }
}

/// A one-line summary of what an event says.
pub fn summary(event: &Event) -> String {
    let p = &event.payload;
    let blob = |v: &Value| pdh_log::blob_ref(v).map(|_| format!("<blob {} bytes>", v["bytes"]));
    match event.topic.as_str() {
        "session.user" => compact(&p["text"], 80),
        "session.assistant" => {
            let calls = p["tool_calls"].as_array().map_or(0, Vec::len);
            let text = compact(&p["text"], 70);
            if calls > 0 {
                format!("{text} [{calls} tool call(s)]")
            } else {
                text
            }
        }
        "session.started" => format!(
            "profile {} in {}",
            compact(&p["profile"], 60),
            compact(&p["workspace"], 60)
        ),
        "tool.call.requested" | "tool.call.started" => {
            format!(
                "{} {}",
                compact(&p["name"], 40),
                blob(&p["input"]).unwrap_or_else(|| compact(&p["input"], 80))
            )
        }
        "tool.call.policy" => format!(
            "{} {}",
            compact(&p["decision"], 10),
            compact(&p["reason"], 60)
        )
        .trim()
        .to_owned(),
        "tool.call.approval.requested" => compact(&p["reason"], 80),
        "tool.call.approval.resolved" => {
            if p["approved"].as_bool() == Some(true) {
                "approved".into()
            } else {
                "rejected".into()
            }
        }
        "tool.call.output" => format!("{} {}", compact(&p["stream"], 6), compact(&p["text"], 80))
            .trim()
            .to_owned(),
        "tool.call.finished" => {
            let mut s = compact(&p["status"], 20);
            if let Some(code) = p["output"].get("exit_code") {
                let _ = write!(s, " exit_code={code}");
            }
            if let Some(m) = p.get("message").filter(|m| !m.is_null()) {
                let _ = write!(s, " {}", compact(m, 60));
            }
            s
        }
        "context.injected" => format!("{} {} bytes", compact(&p["kind"], 20), p["bytes"]),
        "model.request" => {
            let n = p["messages"].as_array().map_or(0, Vec::len);
            let model = compact(&p["model"], 40);
            let messages = blob(&p["messages"]).unwrap_or_else(|| format!("{n} messages"));
            format!("{model} {messages}").trim().to_owned()
        }
        "model.chunk" => {
            if !p["tool_call"].is_null() {
                format!("tool_call {}", compact(&p["tool_call"]["name"], 40))
            } else {
                compact(&p["text"], 60)
            }
        }
        "model.response" => {
            let u = &p["usage"];
            format!(
                "{} in={} out={} {}ms",
                compact(&p["stop"], 10),
                u["input_tokens"],
                u["output_tokens"],
                p["latency_ms"]
            )
        }
        "plugin.mounted" | "plugin.unmounted" | "plugin.failed" => format!(
            "{} {}",
            compact(&p["plugin"], 40),
            compact(p.get("reason").unwrap_or(&p["error"]), 60)
        )
        .trim()
        .to_owned(),
        "service.provider.changed" => format!(
            "{}: {} → {}",
            compact(&p["service"], 30),
            compact(&p["old"]["plugin"], 40),
            compact(&p["new"]["plugin"], 40)
        ),
        _ => compact(p, 80),
    }
}

/// `#seq  time  topic  source  summary`.
pub fn line(event: &Event) -> String {
    format!(
        "#{:<5} {} {:<28} {:<24} {}",
        event.seq,
        event.ts.format("%H:%M:%S%.3f"),
        event.topic,
        event.source.id,
        summary(event)
    )
}

/// What `pdh log tree` roots at.
pub enum TreeRoot {
    Call(String),
    Turn(usize),
}

/// The causal tree for one tool call, or for one turn (model calls and tool
/// calls in order, each with its own subtree).
pub fn tree(events: &[Event], root: &TreeRoot) -> Result<String, DaemonError> {
    tree_from(events, root, None)
}

/// Offsets are relative to `start` (the turn's start inside a turn tree),
/// or to the tree's first event.
fn tree_from(
    events: &[Event],
    root: &TreeRoot,
    start: Option<chrono_ts::Ts>,
) -> Result<String, DaemonError> {
    let by_seq: HashMap<u64, &Event> = events.iter().map(|e| (e.seq, e)).collect();
    let mut children: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for e in events {
        if let Some(cause) = e.cause {
            children.entry(cause).or_default().push(e.seq);
        }
    }
    let mut out = String::new();
    match root {
        TreeRoot::Call(call_id) => {
            // The lifecycle records; the loop's own `session.*` records for
            // the call are not part of it.
            let members: BTreeSet<u64> = events
                .iter()
                .filter(|e| {
                    e.payload["call_id"] == call_id.as_str() && !e.topic.starts_with("session.")
                })
                .map(|e| e.seq)
                .collect();
            let roots: Vec<u64> = members
                .iter()
                .copied()
                .filter(|s| by_seq[s].cause.is_none_or(|c| !members.contains(&c)))
                .collect();
            if roots.is_empty() {
                return Err(DaemonError::Profile(format!(
                    "no events for call {call_id}"
                )));
            }
            let start = start.unwrap_or(by_seq[&roots[0]].ts);
            for (i, seq) in roots.iter().enumerate() {
                render(
                    &by_seq,
                    &children,
                    *seq,
                    start,
                    "",
                    i + 1 == roots.len(),
                    true,
                    &mut out,
                );
            }
        }
        TreeRoot::Turn(n) => {
            let users: Vec<&Event> = events
                .iter()
                .filter(|e| e.topic == "session.user")
                .collect();
            let user = users.get(n.saturating_sub(1)).ok_or_else(|| {
                DaemonError::Profile(format!("turn {n} not found ({} turns)", users.len()))
            })?;
            let end = events
                .iter()
                .find(|e| e.seq > user.seq && e.topic == "session.turn.finished")
                .map_or(u64::MAX, |e| e.seq);
            let _ = writeln!(out, "turn {n}: {}", summary(user));
            let items: Vec<&Event> = events
                .iter()
                .filter(|e| e.seq > user.seq && e.seq <= end)
                .filter(|e| {
                    matches!(
                        e.topic.as_str(),
                        "model.request" | "tool.call.requested" | "session.turn.finished"
                    )
                })
                .collect();
            for (i, e) in items.iter().enumerate() {
                let last = i + 1 == items.len();
                if e.topic == "tool.call.requested" {
                    let call = e.payload["call_id"].as_str().unwrap_or_default().to_owned();
                    let sub = tree_from(events, &TreeRoot::Call(call), Some(user.ts))?;
                    let (head, rest) = sub.split_once('\n').unwrap_or((&sub, ""));
                    let _ = writeln!(out, "{}{head}", if last { "└─ " } else { "├─ " });
                    for l in rest.lines() {
                        let _ = writeln!(out, "{}{l}", if last { "   " } else { "│  " });
                    }
                } else {
                    let _ = writeln!(
                        out,
                        "{}{}",
                        if last { "└─ " } else { "├─ " },
                        node(e, user.ts, &by_seq, &children)
                    );
                }
            }
        }
    }
    Ok(out)
}

fn node(
    e: &Event,
    start: chrono_ts::Ts,
    by_seq: &HashMap<u64, &Event>,
    children: &BTreeMap<u64, Vec<u64>>,
) -> String {
    let offset = (e.ts - start).num_milliseconds() as f64 / 1000.0;
    let mut s = format!("#{} +{offset:.3}s {} {}", e.seq, e.topic, summary(e));
    // A model call: fold in its response.
    if e.topic == "model.request"
        && let Some(resp) = children
            .get(&e.seq)
            .into_iter()
            .flatten()
            .filter_map(|c| by_seq.get(c))
            .find(|c| c.topic == "model.response")
    {
        let _ = write!(s, " → {}", summary(resp));
    }
    s
}

#[allow(clippy::too_many_arguments)]
fn render(
    by_seq: &HashMap<u64, &Event>,
    children: &BTreeMap<u64, Vec<u64>>,
    seq: u64,
    start: chrono_ts::Ts,
    prefix: &str,
    last: bool,
    top: bool,
    out: &mut String,
) {
    let e = by_seq[&seq];
    let finished_ms = |e: &Event| -> Option<i64> {
        (e.topic == "tool.call.finished")
            .then(|| {
                e.cause
                    .and_then(|c| by_seq.get(&c))
                    .map(|s| (e.ts - s.ts).num_milliseconds())
            })
            .flatten()
    };
    let mut text = node(e, start, by_seq, children);
    if let Some(ms) = finished_ms(e) {
        let _ = write!(text, " [{ms}ms]");
    }
    if top {
        let _ = writeln!(out, "{text}");
    } else {
        let _ = writeln!(out, "{prefix}{}{text}", if last { "└─ " } else { "├─ " });
    }
    let kids = children.get(&seq).cloned().unwrap_or_default();
    let child_prefix = if top {
        String::new()
    } else {
        format!("{prefix}{}", if last { "   " } else { "│  " })
    };
    for (i, kid) in kids.iter().enumerate() {
        render(
            by_seq,
            children,
            *kid,
            start,
            &child_prefix,
            i + 1 == kids.len(),
            false,
            out,
        );
    }
}

/// Per-turn totals: events, log bytes, model calls/tokens/latency, tool calls.
pub fn stats(log: &Path, events: &[Event]) -> Result<String, DaemonError> {
    let counts = count(log, events)?;
    let mut out = String::new();
    for (turn, row) in &counts.turns {
        let label = if *turn == 0 {
            "boot".into()
        } else {
            format!("turn {turn}")
        };
        let _ = writeln!(out, "{label:<8} {row}");
    }
    let _ = writeln!(
        out,
        "{:<8} {}  blobs={}B",
        "total", counts.total, counts.blob_bytes
    );
    Ok(out)
}

/// The same numbers as [`stats`], as JSON: `{"turns": [{"turn", ...}],
/// "total": {..., "blob_bytes"}}`. The boot row is `"turn": 0`.
pub fn stats_json(log: &Path, events: &[Event]) -> Result<Value, DaemonError> {
    let counts = count(log, events)?;
    let turns: Vec<Value> = counts
        .turns
        .iter()
        .map(|(turn, row)| {
            let mut v = row.to_json();
            v["turn"] = (*turn as u64).into();
            v
        })
        .collect();
    let mut total = counts.total.to_json();
    total["blob_bytes"] = counts.blob_bytes.into();
    Ok(serde_json::json!({ "turns": turns, "total": total }))
}

/// What [`stats`] and [`stats_json`] both render.
struct Counts {
    /// `(turn, row)`, 0 = boot; rows with no events are left out.
    turns: Vec<(usize, Totals)>,
    total: Totals,
    blob_bytes: u64,
}

fn count(log: &Path, events: &[Event]) -> Result<Counts, DaemonError> {
    let lines: Vec<usize> = std::fs::read_to_string(log)
        .map_err(|e| DaemonError::Profile(e.to_string()))?
        .lines()
        .map(|l| l.len() + 1)
        .collect();
    let mut turns = Vec::new();
    let mut turn = 0usize;
    let mut row = Totals::default();
    let mut total = Totals::default();
    for (i, e) in events.iter().enumerate() {
        if e.topic == "session.user" {
            let done = std::mem::take(&mut row);
            if done.events > 0 {
                turns.push((turn, done));
            }
            turn += 1;
        }
        let bytes = lines.get(i).copied().unwrap_or(0) as u64;
        row.add(e, bytes);
        total.add(e, bytes);
    }
    if row.events > 0 {
        turns.push((turn, row));
    }
    let blob_bytes = dir_size(&log.parent().unwrap_or(Path::new(".")).join("blobs"));
    Ok(Counts {
        turns,
        total,
        blob_bytes,
    })
}

#[derive(Default)]
struct Totals {
    events: u64,
    bytes: u64,
    chunks: u64,
    model_calls: u64,
    tokens_in: u64,
    tokens_out: u64,
    model_ms: u64,
    tool_calls: u64,
    tool_errors: u64,
}

impl Totals {
    fn add(&mut self, e: &Event, bytes: u64) {
        self.events += 1;
        self.bytes += bytes;
        match e.topic.as_str() {
            "model.chunk" => self.chunks += 1,
            "model.response" => {
                self.model_calls += 1;
                self.tokens_in += e.payload["usage"]["input_tokens"].as_u64().unwrap_or(0);
                self.tokens_out += e.payload["usage"]["output_tokens"].as_u64().unwrap_or(0);
                self.model_ms += e.payload["latency_ms"].as_u64().unwrap_or(0);
            }
            "tool.call.finished" => {
                self.tool_calls += 1;
                if e.payload["status"] != "ok" {
                    self.tool_errors += 1;
                }
            }
            _ => {}
        }
    }

    fn to_json(&self) -> Value {
        serde_json::json!({
            "events": self.events,
            "log_bytes": self.bytes,
            "chunks": self.chunks,
            "model_calls": self.model_calls,
            "tokens_in": self.tokens_in,
            "tokens_out": self.tokens_out,
            "model_ms": self.model_ms,
            "tool_calls": self.tool_calls,
            "tool_errors": self.tool_errors,
        })
    }
}

impl std::fmt::Display for Totals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "events={:<4} log={:>7}B chunks={:<4} model={} ({} in / {} out, {}ms) tools={} ({} not ok)",
            self.events,
            self.bytes,
            self.chunks,
            self.model_calls,
            self.tokens_in,
            self.tokens_out,
            self.model_ms,
            self.tool_calls,
            self.tool_errors
        )
    }
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|e| {
            let path = e.path();
            if path.is_dir() {
                dir_size(&path)
            } else {
                e.metadata().map_or(0, |m| m.len())
            }
        })
        .sum()
}

/// Chain plus blob integrity.
pub fn verify(log: &Path) -> Result<String, DaemonError> {
    let report = pdh_log::verify(log).map_err(|e| DaemonError::Profile(format!("chain: {e}")))?;
    let blobs =
        pdh_log::verify_blobs(log).map_err(|e| DaemonError::Profile(format!("blobs: {e}")))?;
    Ok(format!(
        "ok: {} events, {} blob refs, head {}",
        report.count, blobs, report.head
    ))
}

mod chrono_ts {
    pub type Ts = chrono::DateTime<chrono::Utc>;
}
