//! Session events as OpenTelemetry traces, per the GenAI semantic
//! conventions: the session is a trace (root span `pdh.session`), each turn
//! an `invoke_agent pdh` span, each model call a `chat {model}` span and each
//! tool call an `execute_tool {name}` span.
//!
//! IDs are deterministic (trace id from the session id, span ids from event
//! seqs), so exporting a session twice produces the same spans.
//!
//! Pure data, so it builds for WASM too:
//! - [`spans`]: the mapping, from events as JSON (`{seq, ts, topic, source,
//!   cause, payload}`, the shape `read-log` returns);
//! - [`otlp_json`]: spans as an OTLP/HTTP JSON export request;
//! - [`turn`]: the spans a finished turn adds (the live exporter plugin,
//!   `plugins/otel-exporter`, sends them as each turn ends).
//!
//! `pdh log export` sends a whole session (crates/pdh-daemon/src/export.rs).

use std::collections::HashMap;

use serde_json::{Value, json};

/// GenAI semantic-convention attribute names (spelled out: they live in the
/// separate GenAI conventions repo).
pub mod semconv {
    pub const GEN_AI_AGENT_NAME: &str = "gen_ai.agent.name";
    pub const GEN_AI_CONVERSATION_ID: &str = "gen_ai.conversation.id";
    pub const GEN_AI_OPERATION_NAME: &str = "gen_ai.operation.name";
    pub const GEN_AI_PROVIDER_NAME: &str = "gen_ai.provider.name";
    pub const GEN_AI_REQUEST_MODEL: &str = "gen_ai.request.model";
    pub const GEN_AI_RESPONSE_FINISH_REASONS: &str = "gen_ai.response.finish_reasons";
    pub const GEN_AI_TOOL_CALL_ID: &str = "gen_ai.tool.call.id";
    pub const GEN_AI_TOOL_NAME: &str = "gen_ai.tool.name";
    pub const GEN_AI_TOOL_TYPE: &str = "gen_ai.tool.type";
    pub const GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS: &str = "gen_ai.usage.cache_read.input_tokens";
    pub const GEN_AI_USAGE_INPUT_TOKENS: &str = "gen_ai.usage.input_tokens";
    pub const GEN_AI_USAGE_OUTPUT_TOKENS: &str = "gen_ai.usage.output_tokens";
}
use semconv::*;

/// The topics [`spans`] reads; everything else can be left out.
pub const TOPICS: &[&str] = &[
    "session.user",
    "session.turn.finished",
    "model.request",
    "model.response",
    "tool.call.*",
];

/// Span id reserved for the session's root span.
pub const ROOT: u64 = u64::MAX - 1;

/// An attribute value.
#[derive(Debug, Clone, PartialEq)]
pub enum Attr {
    Str(String),
    Int(i64),
    Strs(Vec<String>),
}

impl Attr {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    fn otlp(&self) -> Value {
        match self {
            Self::Str(s) => json!({ "stringValue": s }),
            // OTLP/JSON encodes 64-bit integers as strings.
            Self::Int(i) => json!({ "intValue": i.to_string() }),
            Self::Strs(v) => {
                json!({ "arrayValue": { "values": v.iter().map(|s| json!({ "stringValue": s })).collect::<Vec<_>>() } })
            }
        }
    }
}

impl From<&str> for Attr {
    fn from(s: &str) -> Self {
        Self::Str(s.to_owned())
    }
}

impl From<String> for Attr {
    fn from(s: String) -> Self {
        Self::Str(s)
    }
}

impl From<i64> for Attr {
    fn from(i: i64) -> Self {
        Self::Int(i)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Internal,
    Client,
}

/// One span. Times are unix nanoseconds.
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    /// The seq it is keyed by ([`ROOT`] for the session).
    pub id: u64,
    pub parent: Option<u64>,
    pub name: String,
    pub kind: Kind,
    pub start: u64,
    pub end: u64,
    pub attributes: Vec<(String, Attr)>,
    /// Point events: `(name, time)`.
    pub events: Vec<(String, u64)>,
    /// An error message when the span failed.
    pub error: Option<String>,
}

impl Span {
    pub fn attr(&self, key: &str) -> Option<&Attr> {
        self.attributes
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }
}

/// The span id for a seq, as 16 hex digits.
pub fn span_id(seq: u64) -> String {
    format!("{:016x}", seq + 1)
}

/// The trace id for a session id (a UUID): its 32 hex digits.
pub fn trace_id(session: &str) -> String {
    let hex: String = session.chars().filter(char::is_ascii_hexdigit).collect();
    format!("{:0>32}", hex.get(..32).unwrap_or(&hex)).to_ascii_lowercase()
}

/// Unix nanoseconds of an RFC 3339 UTC time (`2026-11-19T10:00:00.123Z`).
pub fn unix_nanos(ts: &str) -> u64 {
    let num = |s: &str| s.parse::<i64>().unwrap_or(0);
    let (date, time) = ts.split_once('T').unwrap_or((ts, "0:0:0"));
    let mut d = date.splitn(3, '-').map(num);
    let (y, m, day) = (
        d.next().unwrap_or(1970),
        d.next().unwrap_or(1),
        d.next().unwrap_or(1),
    );
    let time = time.trim_end_matches('Z');
    let (time, offset) = match time.rfind(['+', '-']) {
        Some(i) if i > 0 => {
            let (t, o) = time.split_at(i);
            let sign = if o.starts_with('-') { -1 } else { 1 };
            let mut hm = o[1..].splitn(2, ':').map(num);
            (
                t,
                sign * (hm.next().unwrap_or(0) * 3600 + hm.next().unwrap_or(0) * 60),
            )
        }
        _ => (time, 0),
    };
    let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
    let mut t = hms.splitn(3, ':').map(num);
    let secs_of_day =
        t.next().unwrap_or(0) * 3600 + t.next().unwrap_or(0) * 60 + t.next().unwrap_or(0);
    // days_from_civil (Howard Hinnant).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + secs_of_day - offset;
    let nanos: u64 = format!("{frac:0<9}")
        .get(..9)
        .and_then(|f| f.parse().ok())
        .unwrap_or(0);
    u64::try_from(secs).unwrap_or(0) * 1_000_000_000 + nanos
}

fn seq(e: &Value) -> u64 {
    e["seq"].as_u64().unwrap_or(0)
}

fn topic(e: &Value) -> &str {
    e["topic"].as_str().unwrap_or_default()
}

fn time(e: &Value) -> u64 {
    unix_nanos(e["ts"].as_str().unwrap_or_default())
}

/// `gen_ai.provider.name` for a plugin, when its events don't say.
fn provider_of(e: &Value) -> String {
    if let Some(p) = e["payload"]["provider"].as_str().filter(|p| !p.is_empty()) {
        return p.to_owned();
    }
    let id = e["source"].as_str().unwrap_or_default();
    if id.contains("anthropic") || id.contains("claude") {
        "anthropic".into()
    } else if id.contains("openai") {
        "openai".into()
    } else {
        id.to_owned()
    }
}

/// Maps a session's events (in log order) to spans. `events_total` is the
/// session's event count for the root span (`events.len()` when they are
/// all there).
pub fn spans(session: &str, events: &[Value], events_total: usize) -> Vec<Span> {
    let (Some(first), Some(last)) = (events.first(), events.last()) else {
        return Vec::new();
    };
    let conversation = || (GEN_AI_CONVERSATION_ID.to_owned(), Attr::from(session));
    let kv = |k: &str, v: Attr| (k.to_owned(), v);
    let mut out = Vec::new();

    // Turns: `session.user` to a terminal event (or the next turn in a partial log).
    let mut turns: Vec<(u64, u64)> = Vec::new();
    for (i, e) in events.iter().enumerate() {
        if topic(e) != "session.user" {
            continue;
        }
        let end = events[i + 1..]
            .iter()
            .find(|x| {
                matches!(
                    topic(x),
                    "session.turn.finished"
                        | "session.turn.incomplete"
                        | "session.turn.failed"
                        | "session.turn.cancelled"
                        | "session.user"
                )
            })
            .unwrap_or(last);
        turns.push((seq(e), seq(end)));
    }
    let by_seq: HashMap<u64, &Value> = events.iter().map(|e| (seq(e), e)).collect();
    let turn_of = |s: u64| {
        turns
            .iter()
            .rev()
            .find(|(a, b)| s >= *a && s <= *b)
            .map(|(a, _)| *a)
    };

    out.push(Span {
        id: ROOT,
        parent: None,
        name: "pdh.session".into(),
        kind: Kind::Internal,
        start: time(first),
        end: time(last),
        attributes: vec![
            conversation(),
            kv("pdh.events", Attr::Int(events_total as i64)),
        ],
        events: Vec::new(),
        error: None,
    });

    for (n, (start, end)) in turns.iter().enumerate() {
        let (user, finished) = (by_seq[start], by_seq[end]);
        let mut attributes = vec![
            kv(GEN_AI_OPERATION_NAME, "invoke_agent".into()),
            kv(GEN_AI_AGENT_NAME, "pdh".into()),
            conversation(),
            kv("pdh.turn", Attr::Int((n + 1) as i64)),
            kv(
                "pdh.input",
                user["payload"]["text"].as_str().unwrap_or_default().into(),
            ),
        ];
        if let Some(steps) = finished["payload"]["steps"].as_i64() {
            attributes.push(kv("pdh.steps", Attr::Int(steps)));
        }
        out.push(Span {
            id: *start,
            parent: Some(ROOT),
            name: "invoke_agent pdh".into(),
            kind: Kind::Internal,
            start: time(user),
            end: time(finished),
            attributes,
            events: Vec::new(),
            error: finished["payload"]["error"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| {
                    (topic(finished) == "session.turn.incomplete").then(|| {
                        finished["payload"]["message"]
                            .as_str()
                            .unwrap_or("Turn incomplete")
                            .to_owned()
                    })
                }),
        });
    }

    for e in events {
        match topic(e) {
            "model.request" => {
                let response = events
                    .iter()
                    .find(|r| topic(r) == "model.response" && r["cause"].as_u64() == Some(seq(e)));
                let model = e["payload"]["model"]
                    .as_str()
                    .or(response.and_then(|r| r["payload"]["model"].as_str()))
                    .unwrap_or_default()
                    .to_owned();
                let name = if model.is_empty() {
                    "chat".to_owned()
                } else {
                    format!("chat {model}")
                };
                let mut attributes = vec![
                    kv(GEN_AI_OPERATION_NAME, "chat".into()),
                    kv(
                        GEN_AI_PROVIDER_NAME,
                        provider_of(response.unwrap_or(e)).into(),
                    ),
                    conversation(),
                    kv(
                        "pdh.plugin",
                        e["source"].as_str().unwrap_or_default().into(),
                    ),
                ];
                if !model.is_empty() {
                    attributes.push(kv(GEN_AI_REQUEST_MODEL, model.into()));
                }
                if let Some(r) = response {
                    let usage = &r["payload"]["usage"];
                    for (key, field) in [
                        (GEN_AI_USAGE_INPUT_TOKENS, "input_tokens"),
                        (GEN_AI_USAGE_OUTPUT_TOKENS, "output_tokens"),
                        (GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS, "cached_tokens"),
                    ] {
                        if let Some(n) = usage[field].as_i64() {
                            attributes.push(kv(key, Attr::Int(n)));
                        }
                    }
                    if let Some(stop) = r["payload"]["stop"].as_str() {
                        attributes.push(kv(
                            GEN_AI_RESPONSE_FINISH_REASONS,
                            Attr::Strs(vec![stop.to_owned()]),
                        ));
                    }
                }
                out.push(Span {
                    id: seq(e),
                    parent: turn_of(seq(e)).or(Some(ROOT)),
                    name,
                    kind: Kind::Client,
                    start: time(e),
                    end: response.map_or(time(e), time),
                    attributes,
                    events: Vec::new(),
                    error: response.is_none().then(|| "no model.response".to_owned()),
                });
            }
            "tool.call.requested" => {
                let call_id = e["payload"]["call_id"].as_str().unwrap_or_default();
                let related: Vec<&Value> = events
                    .iter()
                    .filter(|x| seq(x) > seq(e) && x["payload"]["call_id"] == call_id)
                    .collect();
                let finished = related.iter().find(|x| topic(x) == "tool.call.finished");
                let name = e["payload"]["name"].as_str().unwrap_or("tool").to_owned();
                let mut attributes = vec![
                    kv(GEN_AI_OPERATION_NAME, "execute_tool".into()),
                    kv(GEN_AI_TOOL_NAME, name.clone().into()),
                    kv(GEN_AI_TOOL_CALL_ID, call_id.into()),
                    kv(GEN_AI_TOOL_TYPE, "function".into()),
                    conversation(),
                ];
                let outputs = related
                    .iter()
                    .filter(|x| topic(x) == "tool.call.output")
                    .count();
                attributes.push(kv("pdh.tool.output_chunks", Attr::Int(outputs as i64)));
                let mut marks = Vec::new();
                for x in &related {
                    let label = match topic(x) {
                        "tool.call.policy" => format!(
                            "policy: {}",
                            x["payload"]["decision"].as_str().unwrap_or("?")
                        ),
                        "tool.call.approval.requested" => "approval requested".into(),
                        "tool.call.approval.resolved" => {
                            if x["payload"]["approved"].as_bool() == Some(true) {
                                "approved".into()
                            } else {
                                "rejected".into()
                            }
                        }
                        "tool.call.started" => "started".into(),
                        _ => continue,
                    };
                    marks.push((label, time(x)));
                }
                let error = match finished {
                    None => Some("never finished".to_owned()),
                    Some(f) => {
                        let s = f["payload"]["status"]
                            .as_str()
                            .unwrap_or("error")
                            .to_owned();
                        attributes.push(kv("pdh.tool.status", s.clone().into()));
                        (s != "ok")
                            .then(|| f["payload"]["message"].as_str().map_or(s, str::to_owned))
                    }
                };
                out.push(Span {
                    id: seq(e),
                    parent: turn_of(seq(e)).or(Some(ROOT)),
                    name: format!("execute_tool {name}"),
                    kind: Kind::Internal,
                    start: time(e),
                    end: finished.map_or(time(e), |f| time(f)),
                    attributes,
                    events: marks,
                    error,
                });
            }
            _ => {}
        }
    }
    for span in &mut out {
        span.end = span.end.max(span.start);
    }
    out
}

/// The spans the turn ending at `finished` (a `session.turn.finished` seq)
/// adds: the turn and what ran inside it, plus the session root, updated.
pub fn turn(spans: Vec<Span>, finished_turn_start: u64) -> Vec<Span> {
    spans
        .into_iter()
        .filter(|s| {
            s.id == ROOT || s.id == finished_turn_start || s.parent == Some(finished_turn_start)
        })
        .collect()
}

/// The `session.user` seq that started the turn ending at `finished`.
pub fn turn_start(events: &[Value], finished: u64) -> Option<u64> {
    events
        .iter()
        .rev()
        .find(|e| seq(e) < finished && topic(e) == "session.user")
        .map(seq)
}

/// `/v1/traces` under an OTLP/HTTP endpoint (`http://localhost:4318`).
pub fn traces_url(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    if base.ends_with("/v1/traces") {
        base.to_owned()
    } else {
        format!("{base}/v1/traces")
    }
}

/// An OTLP/HTTP JSON `ExportTraceServiceRequest` for `spans` of `session`.
pub fn otlp_json(session: &str, spans: &[Span]) -> Value {
    let trace = trace_id(session);
    let spans: Vec<Value> = spans
        .iter()
        .map(|s| {
            let mut span = json!({
                "traceId": trace,
                "spanId": span_id(s.id),
                "name": s.name,
                // SPAN_KIND_INTERNAL = 1, SPAN_KIND_CLIENT = 3.
                "kind": match s.kind { Kind::Internal => 1, Kind::Client => 3 },
                "startTimeUnixNano": s.start.to_string(),
                "endTimeUnixNano": s.end.to_string(),
                "attributes": s.attributes.iter().map(|(k, v)| json!({ "key": k, "value": v.otlp() })).collect::<Vec<_>>(),
                "events": s.events.iter().map(|(name, t)| json!({ "name": name, "timeUnixNano": t.to_string() })).collect::<Vec<_>>(),
                // STATUS_CODE_ERROR = 2.
                "status": match &s.error { Some(m) => json!({ "code": 2, "message": m }), None => json!({}) },
            });
            if let Some(p) = s.parent {
                span["parentSpanId"] = json!(span_id(p));
            }
            span
        })
        .collect();
    json!({ "resourceSpans": [{
        "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "pdh" } }] },
        "scopeSpans": [{
            "scope": { "name": "pdh", "version": env!("CARGO_PKG_VERSION") },
            "spans": spans,
        }],
    }] })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_times_become_unix_nanos() {
        assert_eq!(unix_nanos("1970-01-01T00:00:00Z"), 0);
        assert_eq!(
            unix_nanos("2026-11-19T23:30:00.5Z"),
            1_795_131_000_500_000_000
        );
        assert_eq!(
            unix_nanos("2026-11-20T00:30:00+01:00"),
            1_795_131_000_000_000_000
        );
        assert_eq!(
            unix_nanos("2000-02-29T00:00:00.000000001Z"),
            951_782_400_000_000_001
        );
    }

    #[test]
    fn ids_are_hex() {
        assert_eq!(span_id(0), "0000000000000001");
        assert_eq!(
            trace_id("0193a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b"),
            "0193a1b2c3d47e5f8a9b0c1d2e3f4a5b"
        );
    }
}
