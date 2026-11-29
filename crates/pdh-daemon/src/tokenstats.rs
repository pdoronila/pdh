//! `pdh log stats --tokens` (ADR 0031 decision 1): where a session's tokens
//! went. Sums `model.cost` by provider, model, agent and purpose; tool-result
//! bytes (what went back into the context) by tool; the context size per
//! model call (median, p90, max); and the calls whose uncached input was
//! above [`MISS_TOKENS`] (cache misses).

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, Utc};
use pdh_kernel::Event;
use serde_json::{Value, json};

use crate::DaemonError;

/// A call whose uncached input is above this is listed as a cache miss.
pub const MISS_TOKENS: u64 = 20_000;

/// How many cache misses the text report lists (the JSON has all).
const MISSES_SHOWN: usize = 15;

/// Parses `--since`: a date (`2026-11-25`, midnight UTC) or RFC 3339.
pub fn parse_since(text: &str) -> Result<DateTime<Utc>, DaemonError> {
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Ok(t.with_timezone(&Utc));
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc())
        .ok_or_else(|| {
            DaemonError::Profile(format!(
                "--since {text}: expected a date (2026-11-25) or an RFC 3339 time"
            ))
        })
}

/// Input, cache and output tokens over some model calls.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub calls: u64,
    pub input: u64,
    pub cached: u64,
    pub output: u64,
}

impl Usage {
    pub fn uncached(&self) -> u64 {
        self.input.saturating_sub(self.cached)
    }

    fn add(&mut self, other: &Usage) {
        self.calls += other.calls;
        self.input += other.input;
        self.cached += other.cached;
        self.output += other.output;
    }

    fn to_json(self) -> Value {
        json!({
            "calls": self.calls,
            "input": self.input,
            "cached": self.cached,
            "uncached": self.uncached(),
            "output": self.output,
        })
    }
}

/// `(provider, model, agent, purpose)`.
type Key = (String, String, String, String);

/// One call with more than [`MISS_TOKENS`] uncached input tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Miss {
    pub session: String,
    pub seq: u64,
    pub ts: DateTime<Utc>,
    pub provider: String,
    pub model: String,
    pub purpose: String,
    pub input: u64,
    pub uncached: u64,
}

/// Tool results that went back into the model's context.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ToolBytes {
    pub calls: u64,
    pub bytes: u64,
}

/// The token numbers over one or more session logs.
#[derive(Debug, Default)]
pub struct TokenStats {
    pub sessions: usize,
    pub by_key: BTreeMap<Key, Usage>,
    pub tools: BTreeMap<String, ToolBytes>,
    /// Input tokens of every model call, the context size it was sent with.
    pub contexts: Vec<u64>,
    pub misses: Vec<Miss>,
    /// `model.provider.restarted` by reason: `(count, seeded tokens)`.
    pub restarts: BTreeMap<String, (u64, u64)>,
    /// The newest `model.plan_limits` seen (ADR 0035), and its time.
    pub plan_limits: Option<(DateTime<Utc>, Value)>,
}

fn text(v: &Value, fallback: &str) -> String {
    v.as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

/// The size of a tool result as logged: a blob's recorded size, else the
/// JSON text's length.
fn result_bytes(output: &Value) -> u64 {
    if let Some(b) = output["bytes"]
        .as_u64()
        .filter(|_| output["$blob"].is_string())
    {
        return b;
    }
    match output {
        Value::String(s) => s.len() as u64,
        Value::Null => 0,
        other => other.to_string().len() as u64,
    }
}

impl TokenStats {
    /// Adds one session's events (those at or after `since`).
    pub fn add(&mut self, events: &[Event], since: Option<DateTime<Utc>>) {
        self.sessions += 1;
        let mut names: HashMap<String, String> = HashMap::new();
        let has_cost = events.iter().any(|e| e.topic == "model.cost");
        for e in events {
            if since.is_some_and(|s| e.ts < s) {
                continue;
            }
            let p = &e.payload;
            match e.topic.as_str() {
                "tool.call.requested" | "tool.call.finished" => {
                    if let (Some(id), Some(name)) = (p["call_id"].as_str(), p["name"].as_str()) {
                        names.insert(id.to_owned(), name.to_owned());
                    }
                }
                "session.tool_result" => {
                    let name = p["call_id"]
                        .as_str()
                        .and_then(|id| names.get(id))
                        .cloned()
                        .unwrap_or_else(|| "?".to_owned());
                    let t = self.tools.entry(name).or_default();
                    t.calls += 1;
                    t.bytes += result_bytes(&p["output"]);
                }
                "model.cost" => self.call(e, None),
                "model.plan_limits" => {
                    if self.plan_limits.as_ref().is_none_or(|(t, _)| *t <= e.ts) {
                        self.plan_limits = Some((e.ts, p.clone()));
                    }
                }
                "model.provider.restarted" => {
                    let r = self.restarts.entry(text(&p["reason"], "?")).or_default();
                    r.0 += 1;
                    r.1 += p["seeded_tokens"].as_u64().unwrap_or(0);
                }
                // Sessions without a router (the mock profiles) log no
                // `model.cost`; their responses carry the same usage.
                "model.response" if !has_cost => self.call(e, Some("-")),
                _ => {}
            }
        }
    }

    /// One model call from `model.cost` (or `model.response`, with `agent`).
    fn call(&mut self, e: &Event, agent: Option<&str>) {
        let p = &e.payload;
        let u = &p["usage"];
        let usage = Usage {
            calls: 1,
            input: u["input_tokens"].as_u64().unwrap_or(0),
            cached: u["cached_tokens"].as_u64().unwrap_or(0),
            output: u["output_tokens"].as_u64().unwrap_or(0),
        };
        let key = (
            text(&p["provider"], "?"),
            text(&p["model"], "?"),
            agent.map_or_else(|| text(&p["agent"], "-"), str::to_owned),
            text(
                &p["purpose"],
                if agent.is_some() { "turn" } else { "(none)" },
            ),
        );
        self.contexts.push(usage.input);
        if usage.uncached() > MISS_TOKENS {
            self.misses.push(Miss {
                session: e.session.to_string(),
                seq: e.seq,
                ts: e.ts,
                provider: key.0.clone(),
                model: key.1.clone(),
                purpose: key.3.clone(),
                input: usage.input,
                uncached: usage.uncached(),
            });
        }
        self.by_key.entry(key).or_default().add(&usage);
    }

    pub fn total(&self) -> Usage {
        let mut t = Usage::default();
        for u in self.by_key.values() {
            t.add(u);
        }
        t
    }

    /// Totals grouped by one part of the key (0 provider, 1 model, 2 agent,
    /// 3 purpose), largest input first.
    pub fn group(&self, part: usize) -> Vec<(String, Usage)> {
        let mut out: BTreeMap<String, Usage> = BTreeMap::new();
        for (k, u) in &self.by_key {
            let name = match part {
                0 => &k.0,
                1 => &k.1,
                2 => &k.2,
                _ => &k.3,
            };
            out.entry(name.clone()).or_default().add(u);
        }
        let mut rows: Vec<_> = out.into_iter().collect();
        rows.sort_by(|a, b| b.1.input.cmp(&a.1.input).then(a.0.cmp(&b.0)));
        rows
    }

    /// `(median, p90, max)` of the context sizes; zeros when there are none.
    pub fn context_spread(&self) -> (u64, u64, u64) {
        let mut v = self.contexts.clone();
        if v.is_empty() {
            return (0, 0, 0);
        }
        v.sort_unstable();
        let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
        (at(0.5), at(0.9), v[v.len() - 1])
    }

    fn tools_sorted(&self) -> Vec<(&String, &ToolBytes)> {
        let mut rows: Vec<_> = self.tools.iter().collect();
        rows.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes).then(a.0.cmp(b.0)));
        rows
    }

    fn misses_sorted(&self) -> Vec<&Miss> {
        let mut rows: Vec<_> = self.misses.iter().collect();
        rows.sort_by(|a, b| b.uncached.cmp(&a.uncached).then(a.ts.cmp(&b.ts)));
        rows
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        let t = self.total();
        let pct = |part: u64, whole: u64| (part * 100 + whole / 2).checked_div(whole).unwrap_or(0);
        let _ = writeln!(
            out,
            "sessions {}  calls {}  input {}  cached {} ({}%)  uncached {}  output {}",
            self.sessions,
            t.calls,
            t.input,
            t.cached,
            pct(t.cached, t.input),
            t.uncached(),
            t.output
        );
        for (title, part) in [("provider", 0), ("model", 1), ("agent", 2), ("purpose", 3)] {
            let _ = writeln!(out, "by {title}:");
            for (name, u) in self.group(part) {
                let _ = writeln!(
                    out,
                    "  {name:<28} calls {:>6}  input {:>11}  cached {:>3}%  uncached {:>10}  output {:>9}",
                    u.calls,
                    u.input,
                    pct(u.cached, u.input),
                    u.uncached(),
                    u.output
                );
            }
        }
        let (median, p90, max) = self.context_spread();
        let _ = writeln!(
            out,
            "context per call: median {median}  p90 {p90}  max {max}"
        );
        let total_bytes: u64 = self.tools.values().map(|t| t.bytes).sum();
        let _ = writeln!(out, "tool results into the context: {total_bytes} bytes");
        for (name, t) in self.tools_sorted() {
            let avg = t.bytes.checked_div(t.calls).unwrap_or(0);
            let _ = writeln!(
                out,
                "  {name:<28} calls {:>6}  bytes {:>10}  avg {:>7}  share {:>3}%",
                t.calls,
                t.bytes,
                avg,
                pct(t.bytes, total_bytes)
            );
        }
        if !self.restarts.is_empty() {
            let parts: Vec<String> = self
                .restarts
                .iter()
                .map(|(reason, (n, seeded))| format!("{reason} {n} ({seeded} seeded tokens)"))
                .collect();
            let _ = writeln!(out, "claude -p restarts: {}", parts.join(", "));
        }
        if let Some((at, limits)) = &self.plan_limits {
            let parts: Vec<String> = limits["limits"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|l| {
                    format!(
                        "{} {:.0}% ({})",
                        l["type"].as_str().unwrap_or("?"),
                        l["utilization"].as_f64().unwrap_or(0.0) * 100.0,
                        l["status"].as_str().unwrap_or("?")
                    )
                })
                .collect();
            let _ = writeln!(
                out,
                "plan limits ({}): {}",
                at.format("%Y-%m-%d %H:%M"),
                parts.join(", ")
            );
        }
        let misses = self.misses_sorted();
        let lost: u64 = misses.iter().map(|m| m.uncached).sum();
        let _ = writeln!(
            out,
            "cache misses (uncached > {MISS_TOKENS}): {}, {lost} uncached tokens",
            misses.len()
        );
        for m in misses.iter().take(MISSES_SHOWN) {
            let _ = writeln!(
                out,
                "  {} {} seq {:<6} {}/{} {}  uncached {} of {}",
                m.ts.format("%Y-%m-%d %H:%M"),
                short(&m.session),
                m.seq,
                m.provider,
                m.model,
                m.purpose,
                m.uncached,
                m.input
            );
        }
        if misses.len() > MISSES_SHOWN {
            let _ = writeln!(
                out,
                "  ... {} more (--json lists all)",
                misses.len() - MISSES_SHOWN
            );
        }
        out
    }

    pub fn to_json(&self) -> Value {
        let (median, p90, max) = self.context_spread();
        let rows: Vec<Value> = self
            .by_key
            .iter()
            .map(|((provider, model, agent, purpose), u)| {
                let mut v = u.to_json();
                v["provider"] = provider.clone().into();
                v["model"] = model.clone().into();
                v["agent"] = agent.clone().into();
                v["purpose"] = purpose.clone().into();
                v
            })
            .collect();
        let tools: Vec<Value> = self
            .tools_sorted()
            .into_iter()
            .map(|(name, t)| json!({ "tool": name, "calls": t.calls, "bytes": t.bytes }))
            .collect();
        let misses: Vec<Value> = self
            .misses_sorted()
            .into_iter()
            .map(|m| {
                json!({ "session": m.session, "seq": m.seq, "ts": m.ts.to_rfc3339(),
                        "provider": m.provider, "model": m.model, "purpose": m.purpose,
                        "input": m.input, "uncached": m.uncached })
            })
            .collect();
        json!({
            "sessions": self.sessions,
            "total": self.total().to_json(),
            "rows": rows,
            "context": { "median": median, "p90": p90, "max": max, "calls": self.contexts.len() },
            "tools": tools,
            "misses": misses,
            "plan_limits": self.plan_limits.as_ref().map(|(at, v)| json!({ "at": at.to_rfc3339(), "limits": v["limits"] })),
            "restarts": self.restarts.iter().map(|(reason, (n, seeded))| {
                json!({ "reason": reason, "count": n, "seeded_tokens": seeded })
            }).collect::<Vec<_>>(),
        })
    }
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// The logs to read: every session under `home` with `all`, else `log` and,
/// with `tree`, the subagent logs it started (recursively, each once).
pub fn logs(log: &Path, home: &Path, all: bool, tree: bool) -> Vec<PathBuf> {
    if all {
        let mut out: Vec<PathBuf> = std::fs::read_dir(home.join("sessions"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|d| d.path().join("session.jsonl"))
            .filter(|p| p.is_file())
            .collect();
        out.sort();
        return out;
    }
    let mut out = vec![log.to_path_buf()];
    if tree {
        let mut i = 0;
        while i < out.len() {
            if let Ok(events) = crate::logcli::read(&out[i]) {
                for e in events.iter().filter(|e| e.topic == "subagent.started") {
                    if let Some(child) = e.payload["log"].as_str().map(PathBuf::from)
                        && child.is_file()
                        && !out.contains(&child)
                    {
                        out.push(child);
                    }
                }
            }
            i += 1;
        }
    }
    out
}

/// Reads `logs` into one [`TokenStats`]. An unreadable log is skipped and
/// named in the second value.
pub fn collect(logs: &[PathBuf], since: Option<DateTime<Utc>>) -> (TokenStats, Vec<String>) {
    let mut stats = TokenStats::default();
    let mut skipped = Vec::new();
    for log in logs {
        match crate::logcli::read(log) {
            Ok(events) => stats.add(&events, since),
            Err(e) => skipped.push(e.to_string()),
        }
    }
    (stats, skipped)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn ev(seq: u64, ms: i64, topic: &str, payload: Value) -> Event {
        Event {
            seq,
            ts: DateTime::from_timestamp_millis(1_764_000_000_000 + ms).unwrap(),
            session: pdh_log::SessionId::new(),
            topic: topic.to_owned(),
            source: pdh_log::PluginRef::new("test", "0"),
            scope: pdh_log::ScopeId(0),
            cause: None,
            span: None,
            payload,
            prev_hash: [0; 32],
        }
    }

    fn cost(
        seq: u64,
        ms: i64,
        provider: &str,
        purpose: &str,
        input: u64,
        cached: u64,
        out: u64,
    ) -> Event {
        ev(
            seq,
            ms,
            "model.cost",
            json!({ "provider": provider, "model": "m", "agent": "default", "purpose": purpose,
                    "usage": { "input_tokens": input, "cached_tokens": cached, "output_tokens": out } }),
        )
    }

    fn sample() -> Vec<Event> {
        vec![
            cost(1, 0, "claude-plan", "turn", 50_000, 49_000, 300),
            ev(
                2,
                1,
                "tool.call.requested",
                json!({ "call_id": "c1", "name": "fs.read" }),
            ),
            ev(
                3,
                2,
                "session.tool_result",
                json!({ "call_id": "c1", "output": { "$blob": "ab", "bytes": 30_000 } }),
            ),
            ev(
                4,
                3,
                "tool.call.requested",
                json!({ "call_id": "c2", "name": "shell.exec" }),
            ),
            ev(
                5,
                4,
                "session.tool_result",
                json!({ "call_id": "c2", "output": "hello" }),
            ),
            cost(6, 5, "claude-plan", "turn", 90_000, 10_000, 500),
            cost(7, 6, "commandcode", "compaction", 10_000, 0, 1_000),
            ev(
                8,
                7,
                "model.provider.restarted",
                json!({ "reason": "resume", "seeded_tokens": 4000 }),
            ),
            ev(
                9,
                8,
                "model.plan_limits",
                json!({ "limits": [
                    { "type": "five_hour", "utilization": 0.37, "status": "allowed" },
                    { "type": "seven_day", "utilization": 0.93, "status": "allowed_warning" }] }),
            ),
        ]
    }

    #[test]
    fn sums_by_provider_purpose_tool_and_lists_misses() {
        let mut s = TokenStats::default();
        s.add(&sample(), None);
        assert_eq!(
            s.total(),
            Usage {
                calls: 3,
                input: 150_000,
                cached: 59_000,
                output: 1_800
            }
        );
        let providers = s.group(0);
        assert_eq!(providers[0].0, "claude-plan");
        assert_eq!(providers[0].1.uncached(), 81_000);
        let purposes: Vec<_> = s.group(3).into_iter().map(|(p, _)| p).collect();
        assert_eq!(purposes, ["turn", "compaction"]);
        assert_eq!(
            s.tools["fs.read"],
            ToolBytes {
                calls: 1,
                bytes: 30_000
            }
        );
        assert_eq!(s.tools["shell.exec"], ToolBytes { calls: 1, bytes: 5 });
        assert_eq!(s.context_spread(), (50_000, 90_000, 90_000));
        assert_eq!(s.misses.len(), 1);
        assert_eq!(s.misses[0].uncached, 80_000);
        let text = s.render();
        assert!(
            text.contains("cache misses (uncached > 20000): 1, 80000 uncached tokens"),
            "{text}"
        );
        assert!(
            text.contains("context per call: median 50000  p90 90000  max 90000"),
            "{text}"
        );
        assert!(
            text.contains("claude -p restarts: resume 1 (4000 seeded tokens)"),
            "{text}"
        );
        assert!(
            text.contains("five_hour 37% (allowed), seven_day 93% (allowed_warning)"),
            "{text}"
        );
        let j = s.to_json();
        assert_eq!(j["total"]["uncached"], 91_000);
        assert_eq!(j["restarts"][0]["count"], 1);
        assert_eq!(j["tools"][0]["tool"], "fs.read");
    }

    #[test]
    fn since_skips_older_events_and_parses_dates() {
        let since = parse_since("2025-11-24T16:00:00.005Z").unwrap();
        let mut s = TokenStats::default();
        s.add(&sample(), Some(since));
        assert_eq!(s.total().calls, 2);
        assert!(s.tools.is_empty());
        assert_eq!(
            parse_since("2026-11-25").unwrap().to_rfc3339(),
            "2026-11-25T00:00:00+00:00"
        );
        assert!(parse_since("yesterday").is_err());
    }

    #[test]
    fn missing_purpose_and_agent_are_named() {
        let mut s = TokenStats::default();
        s.add(
            &[ev(
                1,
                0,
                "model.cost",
                json!({ "provider": "p", "usage": { "input_tokens": 5 } }),
            )],
            None,
        );
        let key = s.by_key.keys().next().unwrap();
        assert_eq!((key.2.as_str(), key.3.as_str()), ("-", "(none)"));
        assert_eq!(TokenStats::default().context_spread(), (0, 0, 0));
    }

    #[test]
    fn responses_count_only_in_sessions_without_costs() {
        let resp = |seq| {
            ev(
                seq,
                0,
                "model.response",
                json!({ "provider": "mock", "model": "m", "usage": { "input_tokens": 100, "output_tokens": 5 } }),
            )
        };
        let mut s = TokenStats::default();
        s.add(&[resp(1), resp(2)], None);
        assert_eq!(s.total().calls, 2);
        assert_eq!(s.group(3)[0].0, "turn");
        let mut s = TokenStats::default();
        let mut with_cost = sample();
        with_cost.push(resp(9));
        s.add(&with_cost, None);
        assert_eq!(s.total().calls, 3);
    }
}
