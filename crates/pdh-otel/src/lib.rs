//! Session events as OpenTelemetry traces, per the GenAI semantic
//! conventions: the session is a trace (root span `pdh.session`), each turn
//! an `invoke_agent pdh` span, each model call a `chat {model}` span and each
//! tool call an `execute_tool {name}` span.
//!
//! IDs are deterministic (trace id from the session id, span ids from event
//! seqs), so exporting a session twice produces the same spans.
//!
//! - [`spans`]: the mapping, shared by both exporters.
//! - [`export_log`]: offline, from a session log (works on any past session).
//! - [`OtelExporter`]: a native plugin that exports live as turns finish. It
//!   only subscribes to the bus, so unloading it never affects the log.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use opentelemetry::trace::{
    SpanContext, SpanId, SpanKind, Status, TraceFlags, TraceId, TraceState,
};
use opentelemetry::{InstrumentationScope, KeyValue};
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::trace::{SpanData, SpanEvents, SpanExporter, SpanLinks};
use pdh_kernel::{BoxError, Context, Event, Manifest};
use serde_json::Value;

/// GenAI semantic-convention attribute names. They live in the separate
/// GenAI conventions repo now (the Rust semconv crate deprecates its copies),
/// so they are spelled out here.
mod semconv {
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

#[derive(Debug, thiserror::Error)]
pub enum OtelError {
    #[error("reading the log: {0}")]
    Log(#[from] pdh_log::LogError),
    #[error("building the OTLP exporter: {0}")]
    Build(String),
    #[error("exporting: {0}")]
    Export(String),
}

/// Span id reserved for the session's root span.
const ROOT: u64 = u64::MAX - 1;

fn span_id(seq: u64) -> SpanId {
    SpanId::from_bytes((seq + 1).to_be_bytes())
}

fn time(e: &Event) -> SystemTime {
    e.ts.into()
}

fn scope() -> InstrumentationScope {
    InstrumentationScope::builder("pdh")
        .with_version(env!("CARGO_PKG_VERSION"))
        .build()
}

/// `gen_ai.provider.name` for a plugin, when its events don't say.
fn provider_of(e: &Event) -> String {
    if let Some(p) = e.payload["provider"].as_str().filter(|p| !p.is_empty()) {
        return p.to_owned();
    }
    let id = e.source.id.as_str();
    if id.contains("anthropic") || id.contains("claude") {
        "anthropic".into()
    } else if id.contains("openai") {
        "openai".into()
    } else {
        id.to_owned()
    }
}

struct Builder {
    trace: TraceId,
    out: Vec<SpanData>,
}

impl Builder {
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        id: u64,
        parent: Option<u64>,
        name: String,
        kind: SpanKind,
        start: SystemTime,
        end: SystemTime,
        attributes: Vec<KeyValue>,
        events: Vec<opentelemetry::trace::Event>,
        status: Status,
    ) {
        let mut span_events = SpanEvents::default();
        span_events.events = events;
        self.out.push(SpanData {
            span_context: SpanContext::new(
                self.trace,
                span_id(id),
                TraceFlags::SAMPLED,
                false,
                TraceState::default(),
            ),
            parent_span_id: parent.map_or(SpanId::INVALID, span_id),
            parent_span_is_remote: false,
            span_kind: kind,
            name: Cow::Owned(name),
            start_time: start,
            end_time: end.max(start),
            attributes,
            dropped_attributes_count: 0,
            events: span_events,
            links: SpanLinks::default(),
            status,
            instrumentation_scope: scope(),
        });
    }
}

/// Maps a session's events (in log order) to spans.
pub fn spans(events: &[Event]) -> Vec<SpanData> {
    let (Some(first), Some(last)) = (events.first(), events.last()) else {
        return Vec::new();
    };
    let session = first.session.to_string();
    let mut b = Builder {
        trace: TraceId::from_bytes(*first.session.0.as_bytes()),
        out: Vec::new(),
    };
    let conversation = KeyValue::new(semconv::GEN_AI_CONVERSATION_ID, session.clone());

    // Turns: `session.user` to the next `session.turn.finished`.
    let mut turns: Vec<(u64, u64)> = Vec::new();
    for (i, e) in events.iter().enumerate() {
        if e.topic != "session.user" {
            continue;
        }
        let end = events[i..]
            .iter()
            .find(|x| x.topic == "session.turn.finished")
            .or_else(|| events[i + 1..].iter().find(|x| x.topic == "session.user"))
            .unwrap_or(last);
        turns.push((e.seq, end.seq));
    }
    let by_seq: HashMap<u64, &Event> = events.iter().map(|e| (e.seq, e)).collect();
    let turn_of = |seq: u64| {
        turns
            .iter()
            .find(|(s, e)| seq >= *s && seq <= *e)
            .map(|(s, _)| *s)
    };

    b.push(
        ROOT,
        None,
        "pdh.session".into(),
        SpanKind::Internal,
        time(first),
        time(last),
        vec![
            conversation.clone(),
            KeyValue::new("pdh.events", events.len() as i64),
        ],
        Vec::new(),
        Status::Unset,
    );

    for (n, (start, end)) in turns.iter().enumerate() {
        let (user, finished) = (by_seq[start], by_seq[end]);
        let error = finished.payload["error"].as_str().map(str::to_owned);
        let mut attrs = vec![
            KeyValue::new(semconv::GEN_AI_OPERATION_NAME, "invoke_agent"),
            KeyValue::new(semconv::GEN_AI_AGENT_NAME, "pdh"),
            conversation.clone(),
            KeyValue::new("pdh.turn", (n + 1) as i64),
            KeyValue::new(
                "pdh.input",
                user.payload["text"].as_str().unwrap_or_default().to_owned(),
            ),
        ];
        if let Some(steps) = finished.payload["steps"].as_i64() {
            attrs.push(KeyValue::new("pdh.steps", steps));
        }
        let status = error.map_or(Status::Unset, Status::error);
        b.push(
            *start,
            Some(ROOT),
            "invoke_agent pdh".into(),
            SpanKind::Internal,
            time(user),
            time(finished),
            attrs,
            Vec::new(),
            status,
        );
    }

    for e in events {
        match e.topic.as_str() {
            "model.request" => {
                let response = events
                    .iter()
                    .find(|r| r.topic == "model.response" && r.cause == Some(e.seq));
                let model = e.payload["model"]
                    .as_str()
                    .or(response.and_then(|r| r.payload["model"].as_str()))
                    .unwrap_or_default()
                    .to_owned();
                let name = if model.is_empty() {
                    "chat".to_owned()
                } else {
                    format!("chat {model}")
                };
                let mut attrs = vec![
                    KeyValue::new(semconv::GEN_AI_OPERATION_NAME, "chat"),
                    KeyValue::new(
                        semconv::GEN_AI_PROVIDER_NAME,
                        provider_of(response.unwrap_or(e)),
                    ),
                    conversation.clone(),
                    KeyValue::new("pdh.plugin", e.source.id.clone()),
                ];
                if !model.is_empty() {
                    attrs.push(KeyValue::new(semconv::GEN_AI_REQUEST_MODEL, model));
                }
                let end = response.map_or(time(e), time);
                if let Some(r) = response {
                    let usage = &r.payload["usage"];
                    for (key, field) in [
                        (semconv::GEN_AI_USAGE_INPUT_TOKENS, "input_tokens"),
                        (semconv::GEN_AI_USAGE_OUTPUT_TOKENS, "output_tokens"),
                        (
                            semconv::GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS,
                            "cached_tokens",
                        ),
                    ] {
                        if let Some(n) = usage[field].as_i64() {
                            attrs.push(KeyValue::new(key, n));
                        }
                    }
                    if let Some(stop) = r.payload["stop"].as_str() {
                        attrs.push(KeyValue::new(
                            semconv::GEN_AI_RESPONSE_FINISH_REASONS,
                            opentelemetry::Value::Array(opentelemetry::Array::String(vec![
                                stop.to_owned().into(),
                            ])),
                        ));
                    }
                }
                let status = if response.is_none() {
                    Status::error("no model.response")
                } else {
                    Status::Unset
                };
                b.push(
                    e.seq,
                    turn_of(e.seq).or(Some(ROOT)),
                    name,
                    SpanKind::Client,
                    time(e),
                    end,
                    attrs,
                    Vec::new(),
                    status,
                );
            }
            "tool.call.requested" => {
                let call_id = e.payload["call_id"].as_str().unwrap_or_default();
                let related: Vec<&Event> = events
                    .iter()
                    .filter(|x| x.seq > e.seq && x.payload["call_id"] == call_id)
                    .collect();
                let finished = related.iter().find(|x| x.topic == "tool.call.finished");
                let name = e.payload["name"].as_str().unwrap_or("tool").to_owned();
                let mut attrs = vec![
                    KeyValue::new(semconv::GEN_AI_OPERATION_NAME, "execute_tool"),
                    KeyValue::new(semconv::GEN_AI_TOOL_NAME, name.clone()),
                    KeyValue::new(semconv::GEN_AI_TOOL_CALL_ID, call_id.to_owned()),
                    KeyValue::new(semconv::GEN_AI_TOOL_TYPE, "function"),
                    conversation.clone(),
                ];
                let outputs = related
                    .iter()
                    .filter(|x| x.topic == "tool.call.output")
                    .count();
                attrs.push(KeyValue::new("pdh.tool.output_chunks", outputs as i64));
                let mut span_events = Vec::new();
                for x in &related {
                    let label = match x.topic.as_str() {
                        "tool.call.policy" => {
                            format!("policy: {}", x.payload["decision"].as_str().unwrap_or("?"))
                        }
                        "tool.call.approval.requested" => "approval requested".into(),
                        "tool.call.approval.resolved" => {
                            if x.payload["approved"].as_bool() == Some(true) {
                                "approved".into()
                            } else {
                                "rejected".into()
                            }
                        }
                        "tool.call.started" => "started".into(),
                        _ => continue,
                    };
                    span_events.push(opentelemetry::trace::Event::new(
                        label,
                        time(x),
                        Vec::new(),
                        0,
                    ));
                }
                let status = match finished {
                    None => Status::error("never finished"),
                    Some(f) => {
                        let s = f.payload["status"].as_str().unwrap_or("error").to_owned();
                        attrs.push(KeyValue::new("pdh.tool.status", s.clone()));
                        if s == "ok" {
                            Status::Unset
                        } else {
                            Status::error(f.payload["message"].as_str().map_or(s, str::to_owned))
                        }
                    }
                };
                let end = finished.map_or(time(e), |f| time(f));
                b.push(
                    e.seq,
                    turn_of(e.seq).or(Some(ROOT)),
                    format!("execute_tool {name}"),
                    SpanKind::Internal,
                    time(e),
                    end,
                    attrs,
                    span_events,
                    status,
                );
            }
            _ => {}
        }
    }
    b.out
}

fn resource() -> Resource {
    Resource::builder().with_service_name("pdh").build()
}

fn exporter(endpoint: &str) -> Result<opentelemetry_otlp::SpanExporter, OtelError> {
    let base = endpoint.trim_end_matches('/');
    let url = if base.ends_with("/v1/traces") {
        base.to_owned()
    } else {
        format!("{base}/v1/traces")
    };
    let mut exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_endpoint(url)
        .with_headers(HashMap::new())
        .build()
        .map_err(|e| OtelError::Build(e.to_string()))?;
    exporter.set_resource(&resource());
    Ok(exporter)
}

/// What an export sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportSummary {
    pub trace_id: String,
    pub spans: usize,
}

impl std::fmt::Display for ExportSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "exported {} spans in trace {}",
            self.spans, self.trace_id
        )
    }
}

/// Exports a session log over OTLP/HTTP (protobuf) to `endpoint`
/// (e.g. `http://localhost:4318`; `/v1/traces` is added if missing).
pub async fn export_log(log: &Path, endpoint: &str) -> Result<ExportSummary, OtelError> {
    let events: Vec<Event> = pdh_log::Reader::open(log)?.collect::<Result<_, _>>()?;
    let batch = spans(&events);
    let summary = ExportSummary {
        trace_id: batch
            .first()
            .map(|s| s.span_context.trace_id().to_string())
            .unwrap_or_default(),
        spans: batch.len(),
    };
    exporter(endpoint)?
        .export(batch)
        .await
        .map_err(|e| OtelError::Export(e.to_string()))?;
    Ok(summary)
}

/// Live exporter plugin: collects bus events and, whenever a turn finishes,
/// exports the spans it has not sent yet (plus the session root, updated).
/// Config: `{ "endpoint": "http://localhost:4318" }`.
pub struct OtelExporter {
    manifest: Manifest,
    endpoint: String,
}

impl OtelExporter {
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            manifest: Manifest::new("pdh.otel-exporter", env!("CARGO_PKG_VERSION")),
            endpoint: endpoint.into(),
        }
    }
}

impl pdh_kernel::Plugin for OtelExporter {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let exporter = Arc::new(tokio::sync::Mutex::new(exporter(&self.endpoint)?));
        let state: Arc<Mutex<(Vec<Event>, std::collections::HashSet<SpanId>)>> = Arc::default();
        ctx.on("*", move |event| {
            let exporter = Arc::clone(&exporter);
            let state = Arc::clone(&state);
            async move {
                let batch = {
                    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                    let finished = event.topic == "session.turn.finished";
                    guard.0.push((*event).clone());
                    if !finished {
                        return;
                    }
                    let all = spans(&guard.0);
                    let root = span_id(ROOT);
                    let fresh: Vec<SpanData> = all
                        .into_iter()
                        .filter(|s| {
                            s.span_context.span_id() == root
                                || !guard.1.contains(&s.span_context.span_id())
                        })
                        .collect();
                    guard
                        .1
                        .extend(fresh.iter().map(|s| s.span_context.span_id()));
                    fresh
                };
                if let Err(error) = exporter.lock().await.export(batch).await {
                    tracing::warn!(%error, "OTLP export failed");
                }
            }
        })?;
        Ok(())
    }
}

/// Parses `{ "endpoint": ... }` plugin config.
pub fn endpoint_from_config(config: &Value) -> String {
    config["endpoint"]
        .as_str()
        .unwrap_or("http://localhost:4318")
        .to_owned()
}
