//! `pdh log`: inspect a session log. Every renderer returns text so it can be
//! tested; `main` prints it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use pdh_kernel::Event;
use serde_json::Value;

use crate::DaemonError;

/// A session argument: a session dir, a `session.jsonl` path, an id under
/// `$PDH_HOME/sessions` or a unique prefix of one (`01a21403`), or `last`
/// (the most recently modified session).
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
        } else if sessions.join(arg).exists() {
            sessions.join(arg)
        } else {
            by_prefix(arg, &sessions)?.unwrap_or_else(|| sessions.join(arg))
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

/// The one session under `sessions` whose id starts with `prefix` (at least
/// four hex digits or dashes); `None` when none does.
fn by_prefix(prefix: &str, sessions: &Path) -> Result<Option<PathBuf>, DaemonError> {
    if prefix.len() < 4 || !prefix.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return Ok(None);
    }
    let Ok(entries) = std::fs::read_dir(sessions) else {
        return Ok(None);
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
        .map(|e| e.path())
        .filter(|p| p.join("session.jsonl").is_file())
        .collect();
    found.sort();
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.pop()),
        n => Err(DaemonError::Profile(format!(
            "session prefix {prefix} matches {n} sessions: {}",
            found
                .iter()
                .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Flags of `pdh log` that take no value.
const SWITCHES: [&str; 6] = ["--json", "--time", "--tokens", "--all", "--tree", "-f"];

/// Splits `pdh log <cmd>`'s arguments into the session log and the rest:
/// the session is the first positional argument (anywhere, skipping flag
/// values like `--limit 5`) that resolves as one, else `last`. Commands
/// that take no positionals (`tail`, `stats`, `verify`, `export`) refuse
/// one that doesn't resolve instead of quietly reading `last`.
pub fn split_args(
    cmd: &str,
    args: &[String],
    home: &Path,
) -> Result<(PathBuf, Vec<String>), DaemonError> {
    let mut positionals = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a.starts_with('-') {
            // `--flag=value` carries its value; only a bare flag takes the next one.
            if !a.contains('=') && !SWITCHES.contains(&a.as_str()) {
                i += 1;
            }
        } else {
            positionals.push(i);
        }
        i += 1;
    }
    let takes_none = matches!(cmd, "tail" | "stats" | "verify" | "export");
    let mut rest = args.to_vec();
    for &at in &positionals {
        match resolve_session(&args[at], home) {
            Ok(log) => {
                rest.remove(at);
                return Ok((log, rest));
            }
            Err(error) if takes_none => {
                return Err(DaemonError::Profile(format!(
                    "pdh log {cmd}: {} is not a session ({error})",
                    args[at]
                )));
            }
            Err(_) => {}
        }
    }
    Ok((resolve_session("last", home)?, rest))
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

/// A slow call's input: for `shell.exec` the whole command on one line (up
/// to [`COMMAND_PREVIEW`] characters, keeping both ends: chained commands
/// put the expensive part last), else the compact JSON.
fn preview(name: &str, input: &Value) -> String {
    match input["cmd"].as_str() {
        Some(cmd) if name == "shell.exec" => ends(
            &cmd.split_whitespace().collect::<Vec<_>>().join(" "),
            COMMAND_PREVIEW,
        ),
        _ => compact(input, 60),
    }
}

const COMMAND_PREVIEW: usize = 160;

/// `text` if it fits in `max` characters, else its start and end around ` … `.
fn ends(text: &str, max: usize) -> String {
    let n = text.chars().count();
    if n <= max {
        return text.to_owned();
    }
    let keep = max.saturating_sub(3);
    let head = keep * 2 / 5;
    let tail = keep - head;
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(n - tail).collect();
    format!("{start} … {end}")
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
                .find(|e| {
                    e.seq > user.seq && (turn_terminal(&e.topic) || e.topic == "session.user")
                })
                .map_or(u64::MAX, |e| e.seq);
            let _ = writeln!(out, "turn {n}: {}", summary(user));
            let items: Vec<&Event> = events
                .iter()
                .filter(|e| e.seq > user.seq && e.seq <= end)
                .filter(|e| {
                    matches!(e.topic.as_str(), "model.request" | "tool.call.requested")
                        || turn_terminal(&e.topic)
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
    /// Tokens read from the model's prompt cache (`cached_tokens`).
    tokens_cached: u64,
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
                self.tokens_cached += e.payload["usage"]["cached_tokens"].as_u64().unwrap_or(0);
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
            "tokens_cached": self.tokens_cached,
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
            "events={:<4} log={:>7}B chunks={:<4} model={} ({} in / {} cached / {} out, {}ms) tools={} ({} not ok)",
            self.events,
            self.bytes,
            self.chunks,
            self.model_calls,
            self.tokens_in,
            self.tokens_cached,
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

/// One tool's timings in a [`Breakdown`].
#[derive(Default, Clone)]
struct ToolTime {
    /// Every `tool.call.started`, finished or not.
    count: u64,
    /// The ones with a matching `tool.call.finished`.
    timed: u64,
    total_ms: i64,
    max_ms: i64,
}

/// One finished tool call, for the slowest-calls list.
#[derive(Clone)]
struct SlowCall {
    /// The call's own time, without its hooks.
    ms: i64,
    /// Time in its `hook@1.before` and `.after` hooks.
    hooks_ms: i64,
    name: String,
    input: String,
    /// The subagent the call ran in (`--tree`); `None` for the log itself.
    child: Option<String>,
}

/// Where a session's time went (`pdh log stats --time`), all in ms.
struct Breakdown {
    wall_ms: i64,
    active_ms: i64,
    idle_ms: i64,
    model_calls: u64,
    model_ms: i64,
    tools: BTreeMap<String, ToolTime>,
    tools_ms: i64,
    /// Time in tool hooks (`hooks_ms` on `tool.call.finished`), apart from
    /// `tools_ms`.
    hooks_ms: i64,
    hook_calls: u64,
    overhead_ms: i64,
    /// Slowest first, at most [`SLOWEST`].
    slowest: Vec<SlowCall>,
}

const SLOWEST: usize = 10;

/// Sorts and merges `(start, end)` intervals (ms) so they don't overlap.
fn merge(mut spans: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    spans.retain(|(s, e)| e > s);
    spans.sort_unstable();
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (s, e) in spans {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

fn total(spans: &[(i64, i64)]) -> i64 {
    spans.iter().map(|(s, e)| e - s).sum()
}

/// The length of the overlap of two merged interval lists.
fn overlap(a: &[(i64, i64)], b: &[(i64, i64)]) -> i64 {
    let mut sum = 0;
    for (s1, e1) in a {
        for (s2, e2) in b {
            let (s, e) = ((*s1).max(*s2), (*e1).min(*e2));
            if e > s {
                sum += e - s;
            }
        }
    }
    sum
}

fn turn_terminal(topic: &str) -> bool {
    matches!(
        topic,
        "session.turn.finished"
            | "session.turn.incomplete"
            | "session.turn.failed"
            | "session.turn.cancelled"
    )
}

fn breakdown(events: &[Event]) -> Breakdown {
    let (Some(first), Some(last)) = (events.first(), events.last()) else {
        return Breakdown {
            wall_ms: 0,
            active_ms: 0,
            idle_ms: 0,
            model_calls: 0,
            model_ms: 0,
            tools: BTreeMap::new(),
            tools_ms: 0,
            hooks_ms: 0,
            hook_calls: 0,
            overhead_ms: 0,
            slowest: Vec::new(),
        };
    };
    let origin: chrono_ts::Ts = first.ts;
    let at = |ts: chrono_ts::Ts| (ts - origin).num_milliseconds();
    let end = at(last.ts);
    let by_seq: HashMap<u64, &Event> = events.iter().map(|e| (e.seq, e)).collect();

    // Turns: session.user → a terminal event (or the next turn in a partial log).
    let turns = merge(
        events
            .iter()
            .filter(|e| e.topic == "session.user")
            .map(|u| {
                let done = events
                    .iter()
                    .find(|e| {
                        e.seq > u.seq && (turn_terminal(&e.topic) || e.topic == "session.user")
                    })
                    .map_or(end, |e| at(e.ts));
                (at(u.ts), done)
            })
            .collect(),
    );
    let active_ms = total(&turns);

    // Model calls: a response paired with its request through the cause
    // link (as `node()` does), else its own latency_ms.
    let mut busy = Vec::new();
    let mut model_calls = 0;
    let mut model_ms = 0;
    for resp in events.iter().filter(|e| e.topic == "model.response") {
        let request = resp
            .cause
            .and_then(|c| by_seq.get(&c))
            .filter(|r| r.topic == "model.request");
        let span = match request {
            Some(req) => Some((at(req.ts), at(resp.ts))),
            None => resp.payload["latency_ms"]
                .as_i64()
                .map(|ms| (at(resp.ts) - ms, at(resp.ts))),
        };
        model_calls += 1;
        if let Some((s, e)) = span {
            model_ms += (e - s).max(0);
            busy.push((s, e));
        }
    }

    // Tool calls: started → finished by call_id.
    let finished: HashMap<&str, &Event> = events
        .iter()
        .filter(|e| e.topic == "tool.call.finished")
        .filter_map(|e| Some((e.payload["call_id"].as_str()?, e)))
        .collect();
    let mut tools: BTreeMap<String, ToolTime> = BTreeMap::new();
    let mut calls = Vec::new();
    let (mut hooks_ms, mut hook_calls) = (0, 0);
    for started in events.iter().filter(|e| e.topic == "tool.call.started") {
        let name = started.payload["name"].as_str().unwrap_or("?").to_owned();
        let t = tools.entry(name.clone()).or_default();
        t.count += 1;
        let Some(fin) = started.payload["call_id"]
            .as_str()
            .and_then(|id| finished.get(id))
        else {
            continue;
        };
        // `before` hooks run ahead of `started`, `after` hooks inside the
        // started → finished span: take them out of the tool's time.
        let hook = |k: &str| fin.payload["hooks_ms"][k].as_i64().unwrap_or(0).max(0);
        let (before, after) = (hook("before"), hook("after"));
        let span = (fin.ts - started.ts).num_milliseconds().max(0);
        let ms = (span - after).max(0);
        t.timed += 1;
        t.total_ms += ms;
        t.max_ms = t.max_ms.max(ms);
        if before + after > 0 {
            hooks_ms += before + after;
            hook_calls += 1;
        }
        busy.push((at(started.ts) - before, at(fin.ts)));
        calls.push(SlowCall {
            ms,
            hooks_ms: before + after,
            input: preview(&name, &started.payload["input"]),
            name,
            child: None,
        });
    }
    let tools_ms = tools.values().map(|t| t.total_ms).sum();
    let covered = overlap(&merge(busy), &turns);
    calls.sort_by_key(|a| std::cmp::Reverse(a.ms + a.hooks_ms));
    calls.truncate(SLOWEST);
    Breakdown {
        wall_ms: end,
        active_ms,
        idle_ms: (end - active_ms).max(0),
        model_calls,
        model_ms,
        tools,
        tools_ms,
        hooks_ms,
        hook_calls,
        overhead_ms: (active_ms - covered).max(0),
        slowest: calls,
    }
}

impl Breakdown {
    fn to_json(&self) -> Value {
        let tools: serde_json::Map<String, Value> = self
            .tools
            .iter()
            .map(|(name, t)| {
                (
                    name.clone(),
                    serde_json::json!({ "count": t.count, "timed": t.timed,
                                        "total_ms": t.total_ms, "max_ms": t.max_ms }),
                )
            })
            .collect();
        serde_json::json!({
            "wall_ms": self.wall_ms,
            "active_ms": self.active_ms,
            "idle_ms": self.idle_ms,
            "model_calls": self.model_calls,
            "model_ms": self.model_ms,
            "tools": tools,
            "tools_ms": self.tools_ms,
            "hooks_ms": self.hooks_ms,
            "hook_calls": self.hook_calls,
            "overhead_ms": self.overhead_ms,
            "slowest": self.slowest.iter().map(slow_json).collect::<Vec<_>>(),
        })
    }

    fn render(&self, indent: &str, out: &mut String) {
        let _ = writeln!(
            out,
            "{indent}wall {}ms  active {}ms  idle {}ms",
            self.wall_ms, self.active_ms, self.idle_ms
        );
        let _ = writeln!(
            out,
            "{indent}model {}ms ({} calls)  tools {}ms  pdh overhead {}ms",
            self.model_ms, self.model_calls, self.tools_ms, self.overhead_ms
        );
        if self.hooks_ms > 0 {
            let _ = writeln!(
                out,
                "{indent}hooks {}ms ({} calls; not in the tool times)",
                self.hooks_ms, self.hook_calls
            );
        }
        if !self.tools.is_empty() {
            let _ = writeln!(out, "{indent}tools:");
            for (name, t) in &self.tools {
                let _ = writeln!(
                    out,
                    "{indent}  {name:<24} count={:<4} total={}ms max={}ms{}",
                    t.count,
                    t.total_ms,
                    t.max_ms,
                    if t.timed < t.count {
                        format!(" ({} unfinished)", t.count - t.timed)
                    } else {
                        String::new()
                    }
                );
            }
            let _ = writeln!(
                out,
                "{indent}  (per-tool sums can exceed the wall time when calls run in parallel)"
            );
        }
        if !self.slowest.is_empty() {
            let _ = writeln!(out, "{indent}slowest tool calls:");
            slow_lines(&self.slowest, indent, out);
        }
    }
}

fn slow_json(c: &SlowCall) -> Value {
    serde_json::json!({ "ms": c.ms, "hooks_ms": c.hooks_ms, "name": c.name,
                        "input": c.input, "child": c.child })
}

fn slow_lines(calls: &[SlowCall], indent: &str, out: &mut String) {
    for c in calls {
        let tag = c
            .child
            .as_deref()
            .map(|c| format!("[{c}] "))
            .unwrap_or_default();
        let hooks = if c.hooks_ms > 0 {
            format!(" (+hooks {}ms)", c.hooks_ms)
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "{indent}  {:>8}ms {tag}{} {}{hooks}",
            c.ms, c.name, c.input
        );
    }
}

/// A subagent's breakdown for `--tree`, or why there is none.
struct ChildTime {
    id: String,
    log: PathBuf,
    /// `Err(reason)` when the log is missing or unreadable.
    breakdown: Result<Breakdown, String>,
    children: Vec<ChildTime>,
}

/// The subagents started in `events`, recursively (each log once).
fn children(events: &[Event], visited: &mut BTreeSet<PathBuf>) -> Vec<ChildTime> {
    let mut out = Vec::new();
    for e in events.iter().filter(|e| e.topic == "subagent.started") {
        let Some(log) = e.payload["log"].as_str().map(PathBuf::from) else {
            continue;
        };
        if !visited.insert(log.clone()) {
            continue;
        }
        let id = e.payload["child"].as_str().unwrap_or("?").to_owned();
        let (breakdown, kids) = if log.is_file() {
            match read(&log) {
                Ok(child) => (Ok(breakdown(&child)), children(&child, visited)),
                Err(err) => (Err(err.to_string()), Vec::new()),
            }
        } else {
            (Err(format!("no log at {}", log.display())), Vec::new())
        };
        out.push(ChildTime {
            id,
            log,
            breakdown,
            children: kids,
        });
    }
    out
}

/// Every child's slowest calls, tagged with its id.
fn child_calls(kids: &[ChildTime], out: &mut Vec<SlowCall>) {
    for k in kids {
        if let Ok(b) = &k.breakdown {
            out.extend(b.slowest.iter().cloned().map(|mut c| {
                c.child = Some(k.id.clone());
                c
            }));
        }
        child_calls(&k.children, out);
    }
}

fn render_children(kids: &[ChildTime], indent: &str, out: &mut String) {
    for k in kids {
        let _ = writeln!(out, "{indent}subagent {} ({})", k.id, k.log.display());
        let inner = format!("{indent}  ");
        match &k.breakdown {
            Ok(b) => b.render(&inner, out),
            Err(why) => {
                let _ = writeln!(out, "{inner}skipped: {why}");
            }
        }
        render_children(&k.children, &inner, out);
    }
}

fn children_json(kids: &[ChildTime]) -> Vec<Value> {
    kids.iter()
        .map(|k| {
            let mut v = match &k.breakdown {
                Ok(b) => b.to_json(),
                Err(why) => serde_json::json!({ "error": why }),
            };
            v["child"] = k.id.clone().into();
            v["log"] = k.log.display().to_string().into();
            v["children"] = children_json(&k.children).into();
            v
        })
        .collect()
}

/// The log plus every subagent's slowest calls, slowest first.
fn combined(own: &Breakdown, kids: &[ChildTime]) -> Vec<SlowCall> {
    let mut all = own.slowest.clone();
    child_calls(kids, &mut all);
    all.sort_by_key(|a| std::cmp::Reverse(a.ms + a.hooks_ms));
    all.truncate(SLOWEST);
    all
}

const TREE_NOTE: &str = "the parent's agent.run time includes its subagents' time";

/// `pdh log stats --time`: wall, active and idle time, model and tool time,
/// PDH's own overhead, the slowest tool calls; with `tree`, the same for
/// every subagent log the session started.
pub fn time_breakdown(log: &Path, events: &[Event], tree: bool) -> Result<String, DaemonError> {
    let own = breakdown(events);
    let mut out = String::new();
    own.render("", &mut out);
    if tree {
        let mut visited = BTreeSet::from([log.to_path_buf()]);
        let kids = children(events, &mut visited);
        render_children(&kids, "", &mut out);
        if !kids.is_empty() {
            let _ = writeln!(out, "slowest tool calls, with subagents:");
            slow_lines(&combined(&own, &kids), "", &mut out);
            let _ = writeln!(out, "note: {TREE_NOTE}");
        }
    }
    Ok(out)
}

/// [`time_breakdown`] as JSON; with `tree`, `children` and `slowest_all`.
pub fn time_breakdown_json(log: &Path, events: &[Event], tree: bool) -> Result<Value, DaemonError> {
    let own = breakdown(events);
    let mut v = own.to_json();
    v["note"] = "per-tool sums can exceed the wall time when calls run in parallel".into();
    if tree {
        let mut visited = BTreeSet::from([log.to_path_buf()]);
        let kids = children(events, &mut visited);
        v["slowest_all"] = combined(&own, &kids)
            .iter()
            .map(slow_json)
            .collect::<Vec<_>>()
            .into();
        v["children"] = children_json(&kids).into();
        v["tree_note"] = TREE_NOTE.into();
    }
    Ok(v)
}

mod chrono_ts {
    pub type Ts = chrono::DateTime<chrono::Utc>;
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use serde_json::json;

    fn ts(ms: i64) -> chrono_ts::Ts {
        chrono::DateTime::from_timestamp_millis(1_700_000_000_000 + ms).unwrap()
    }

    /// Events from `(ms, topic, cause, payload)`, seq in order.
    fn events(spec: &[(i64, &str, Option<u64>, Value)]) -> Vec<Event> {
        let session = pdh_log::SessionId::new();
        spec.iter()
            .enumerate()
            .map(|(i, (ms, topic, cause, payload))| Event {
                seq: i as u64,
                ts: ts(*ms),
                session,
                topic: (*topic).to_owned(),
                source: pdh_log::PluginRef::new("test", "0"),
                scope: pdh_log::ScopeId(0),
                cause: *cause,
                span: None,
                payload: payload.clone(),
                prev_hash: [0; 32],
            })
            .collect()
    }

    fn started(id: &str, name: &str, input: Value) -> Value {
        json!({ "call_id": id, "name": name, "input": input })
    }

    fn finished(id: &str) -> Value {
        json!({ "call_id": id, "status": "ok" })
    }

    #[test]
    fn incomplete_turn_ends_log_tree_and_active_time() {
        let ev = events(&[
            (0, "session.user", None, json!({"text": "first"})),
            (
                1000,
                "session.turn.incomplete",
                None,
                json!({"message": "Step limit"}),
            ),
            (5000, "session.user", None, json!({"text": "second"})),
            (5100, "model.request", None, json!({"model": "next-model"})),
            (6000, "session.turn.finished", None, json!({})),
        ]);
        let b = breakdown(&ev);
        assert_eq!((b.active_ms, b.idle_ms), (2000, 4000));
        let tree = tree_from(&ev, &TreeRoot::Turn(1), None).unwrap();
        assert!(tree.contains("session.turn.incomplete"), "{tree}");
        assert!(!tree.contains("next-model"), "{tree}");
        assert!(!tree.contains("session.turn.finished"), "{tree}");
    }

    #[test]
    fn wall_active_idle_model_and_tools_add_up() {
        let ev = events(&[
            (0, "session.started", None, json!({})),
            (1000, "session.user", None, json!({ "text": "go" })),
            (1100, "model.request", None, json!({})),
            (
                1600,
                "model.response",
                Some(2),
                json!({ "latency_ms": 999 }),
            ),
            (
                1700,
                "tool.call.started",
                None,
                started("a", "shell.exec", json!({ "cmd": "ls" })),
            ),
            (
                1900,
                "tool.call.started",
                None,
                started("b", "fs.read", json!({ "path": "x" })),
            ),
            (2000, "tool.call.finished", None, finished("b")),
            (2700, "tool.call.finished", None, finished("a")),
            // A response with no request link: its latency_ms counts.
            (3000, "model.response", None, json!({ "latency_ms": 200 })),
            (
                3000,
                "tool.call.started",
                None,
                started("c", "shell.exec", json!({ "cmd": "pwd" })),
            ),
            (3500, "session.turn.finished", None, json!({})),
            (9000, "session.idle", None, json!({})),
        ]);
        let b = breakdown(&ev);
        assert_eq!((b.wall_ms, b.active_ms, b.idle_ms), (9000, 2500, 6500));
        assert_eq!((b.model_calls, b.model_ms), (2, 700));
        let shell = &b.tools["shell.exec"];
        assert_eq!(
            (shell.count, shell.timed, shell.total_ms, shell.max_ms),
            (2, 1, 1000, 1000)
        );
        let read = &b.tools["fs.read"];
        assert_eq!((read.count, read.total_ms), (1, 100));
        assert_eq!(b.tools_ms, 1100);
        // Busy: 1100-1600, 1700-2700, 2800-3000 = 1700 of 2500 active.
        assert_eq!(b.overhead_ms, 800);
        let text = time_breakdown(Path::new("x"), &ev, false).unwrap();
        assert!(
            text.contains("wall 9000ms  active 2500ms  idle 6500ms"),
            "{text}"
        );
        assert!(text.contains("pdh overhead 800ms"), "{text}");
        assert!(text.contains("(1 unfinished)"), "{text}");
        assert!(text.contains("can exceed the wall time"), "{text}");
        let j = time_breakdown_json(Path::new("x"), &ev, false).unwrap();
        assert_eq!(j["tools"]["shell.exec"]["total_ms"], 1000);
        assert_eq!(j["overhead_ms"], 800);
    }

    #[test]
    fn overhead_floors_at_zero_when_parallel_calls_cover_the_turn() {
        let ev = events(&[
            (0, "session.user", None, json!({})),
            (0, "tool.call.started", None, started("a", "t", json!(null))),
            (0, "tool.call.started", None, started("b", "t", json!(null))),
            (1000, "tool.call.finished", None, finished("a")),
            (1000, "tool.call.finished", None, finished("b")),
            (1000, "session.turn.finished", None, json!({})),
        ]);
        let b = breakdown(&ev);
        assert_eq!((b.active_ms, b.tools_ms, b.overhead_ms), (1000, 2000, 0));
    }

    #[test]
    fn slowest_calls_are_the_ten_longest_in_order() {
        let mut spec = vec![(0, "session.user", None, json!({}))];
        for i in 0..12i64 {
            let id = format!("c{i}");
            spec.push((
                0,
                "tool.call.started",
                None,
                started(&id, "t", json!({ "i": i })),
            ));
            spec.push(((i + 1) * 10, "tool.call.finished", None, finished(&id)));
        }
        let b = breakdown(&events(&spec));
        let ms: Vec<i64> = b.slowest.iter().map(|c| c.ms).collect();
        assert_eq!(ms, [120, 110, 100, 90, 80, 70, 60, 50, 40, 30]);
        assert_eq!(b.slowest[0].input, r#"{"i":11}"#);
    }

    #[test]
    fn tree_includes_child_logs_and_notes_missing_ones() {
        let dir = tempfile::tempdir().unwrap();
        let child_log = dir.path().join("child.jsonl");
        let mut sink = pdh_log::JsonlSink::create(&child_log, pdh_log::SessionId::new()).unwrap();
        for (ms, topic, payload) in [
            (0, "session.user", json!({})),
            (
                0,
                "tool.call.started",
                started("k", "cargo.test", json!({ "p": 1 })),
            ),
            (4000, "tool.call.finished", finished("k")),
            (4000, "session.turn.finished", json!({})),
        ] {
            let mut d = pdh_log::EventDraft::new(
                topic,
                pdh_log::PluginRef::new("test", "0"),
                pdh_log::ScopeId(0),
                payload,
            );
            d.ts = ts(ms);
            sink.append(d).unwrap();
        }
        sink.close().unwrap();
        let ev = events(&[
            (0, "session.user", None, json!({})),
            (
                0,
                "tool.call.started",
                None,
                started("r", "agent.run", json!({})),
            ),
            (
                1,
                "subagent.started",
                None,
                json!({ "log": child_log, "child": "kid" }),
            ),
            (
                2,
                "subagent.started",
                None,
                json!({ "log": dir.path().join("gone.jsonl"), "child": "ghost" }),
            ),
            (5000, "tool.call.finished", None, finished("r")),
            (5000, "session.turn.finished", None, json!({})),
        ]);
        let text = time_breakdown(Path::new("parent"), &ev, true).unwrap();
        assert!(text.contains("subagent kid"), "{text}");
        assert!(text.contains("  wall 4000ms  active 4000ms"), "{text}");
        assert!(text.contains("subagent ghost"), "{text}");
        assert!(text.contains("skipped: no log at"), "{text}");
        assert!(text.contains("[kid] cargo.test"), "{text}");
        assert!(text.contains(TREE_NOTE), "{text}");
        let j = time_breakdown_json(Path::new("parent"), &ev, true).unwrap();
        assert_eq!(j["children"][0]["child"], "kid");
        assert_eq!(j["children"][0]["tools"]["cargo.test"]["total_ms"], 4000);
        assert_eq!(j["slowest_all"][1]["child"], "kid");
        // Without the flag: the log's own numbers only.
        assert!(
            !time_breakdown(Path::new("p"), &ev, false)
                .unwrap()
                .contains("subagent")
        );
    }

    #[test]
    fn hook_time_is_its_own_line_and_not_in_the_tools() {
        let ev = events(&[
            (0, "session.user", None, json!({})),
            (
                200,
                "tool.call.started",
                None,
                started("a", "fs.edit", json!({ "path": "x" })),
            ),
            (
                1200,
                "tool.call.finished",
                None,
                json!({ "call_id": "a", "status": "ok",
                        "hooks_ms": { "before": 200, "after": 300 } }),
            ),
            (1200, "session.turn.finished", None, json!({})),
        ]);
        let b = breakdown(&ev);
        assert_eq!((b.tools_ms, b.hooks_ms, b.hook_calls), (700, 500, 1));
        assert_eq!(b.tools["fs.edit"].total_ms, 700);
        // The before hook (0-200) counts as busy, not as PDH overhead.
        assert_eq!(b.overhead_ms, 0);
        let text = time_breakdown(Path::new("x"), &ev, false).unwrap();
        assert!(text.contains("tools 700ms"), "{text}");
        assert!(text.contains("\nhooks 500ms (1 calls"), "{text}");
        assert!(
            text.contains(r#"fs.edit {"path":"x"} (+hooks 500ms)"#),
            "{text}"
        );
        let j = time_breakdown_json(Path::new("x"), &ev, false).unwrap();
        assert_eq!(j["hooks_ms"], 500);
        assert_eq!(j["slowest"][0]["hooks_ms"], 500);
        assert_eq!(j["slowest"][0]["ms"], 700);
        // No hooks: no hooks line, no suffix.
        let plain = events(&[
            (0, "session.user", None, json!({})),
            (0, "tool.call.started", None, started("b", "t", json!(null))),
            (10, "tool.call.finished", None, finished("b")),
        ]);
        let text = time_breakdown(Path::new("x"), &plain, false).unwrap();
        assert!(!text.contains("hooks"), "{text}");
    }

    #[test]
    fn shell_commands_show_whole_or_both_ends() {
        let short = json!({ "cmd": "cargo clippy -p x\n  -- -D warnings" });
        assert_eq!(
            preview("shell.exec", &short),
            "cargo clippy -p x -- -D warnings"
        );
        let long = format!(
            "cargo clippy -p pdh-daemon --all-targets -- -D warnings; {}; cargo nextest run --workspace",
            "echo filler ".repeat(20)
        );
        let shown = preview("shell.exec", &json!({ "cmd": long }));
        assert_eq!(shown.chars().count(), COMMAND_PREVIEW);
        assert!(shown.starts_with("cargo clippy -p pdh-daemon"), "{shown}");
        assert!(
            shown.ends_with("; cargo nextest run --workspace"),
            "{shown}"
        );
        assert!(shown.contains(" … "), "{shown}");
        // Other tools keep the 60-character JSON preview.
        let other = preview("fs.read", &json!({ "path": "a".repeat(100) }));
        assert_eq!(other.chars().count(), 61);
    }

    /// `$PDH_HOME` with sessions `01a21403-aaaa`, `01a21403-bbbb`, `01b00000-cccc`.
    fn home_with_sessions() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        for id in ["01a21403-aaaa", "01a21403-bbbb", "01b00000-cccc"] {
            let dir = home.path().join("sessions").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("session.jsonl"), "").unwrap();
        }
        home
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    fn id_of(log: &Path) -> String {
        log.parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn sessions_resolve_by_unique_prefix() {
        let home = home_with_sessions();
        let log = resolve_session("01b0", home.path()).unwrap();
        assert_eq!(id_of(&log), "01b00000-cccc");
        let ambiguous = resolve_session("01a21403", home.path()).unwrap_err();
        assert!(
            ambiguous.to_string().contains("matches 2 sessions"),
            "{ambiguous}"
        );
        assert!(resolve_session("01a21403-b", home.path()).is_ok());
        // Too short, or not an id: no prefix lookup.
        assert!(resolve_session("01", home.path()).is_err());
        assert!(resolve_session("tests", home.path()).is_err());
    }

    #[test]
    fn the_session_argument_may_come_anywhere() {
        let home = home_with_sessions();
        let h = home.path();
        let (log, rest) = split_args("stats", &args(&["--time", "01b0"]), h).unwrap();
        assert_eq!(
            (id_of(&log).as_str(), rest),
            ("01b00000-cccc", args(&["--time"]))
        );
        let (log, rest) = split_args("list", &args(&["--limit", "5", "01a21403-a"]), h).unwrap();
        assert_eq!(id_of(&log), "01a21403-aaaa");
        assert_eq!(rest, args(&["--limit", "5"]));
        // A flag's value is never the session.
        let (_, rest) = split_args("list", &args(&["--call-id", "01b0"]), h).unwrap();
        assert_eq!(rest, args(&["--call-id", "01b0"]));
        // `--flag=value` is one argument: the next one is still the session.
        let (log, rest) = split_args("list", &args(&["--limit=5", "01b0"]), h).unwrap();
        assert_eq!(
            (id_of(&log).as_str(), rest),
            ("01b00000-cccc", args(&["--limit=5"]))
        );
        // `tree <call_id> <session>`: the call id stays.
        let (log, rest) = split_args("tree", &args(&["call_7", "01b0"]), h).unwrap();
        assert_eq!(
            (id_of(&log).as_str(), rest),
            ("01b00000-cccc", args(&["call_7"]))
        );
        // A tree call id alone falls back to `last`.
        assert!(split_args("tree", &args(&["call_7"]), h).is_ok());
        // Commands without positionals refuse what isn't a session.
        for cmd in ["stats", "verify", "export"] {
            let err = split_args(cmd, &args(&["--time", "nope"]), h).unwrap_err();
            assert!(err.to_string().contains("nope is not a session"), "{err}");
        }
        assert!(split_args("stats", &args(&["--time"]), h).is_ok());
    }
}
