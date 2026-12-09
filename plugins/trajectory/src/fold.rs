//! The trajectory fold: session events in, a view tree out. Plain Rust (no
//! host calls), so it is unit-tested on the host target.

use std::collections::{HashMap, VecDeque};

use serde_json::{Value, json};

/// The topics the fold reads (not `tool.call.output`: far too chatty).
pub const TOPICS: &[&str] = &[
    "session.started",
    "session.user",
    "context.injected",
    "model.request",
    "model.response",
    "session.assistant",
    "tool.call.requested",
    "tool.call.approval.requested",
    "tool.call.approval.resolved",
    "tool.call.started",
    "tool.call.finished",
    "subagent.started",
    "subagent.finished",
    "session.turn.finished",
    "session.turn.incomplete",
    "session.turn.failed",
    "session.turn.cancelled",
    "budget.exceeded",
    "codemax.escalated",
    "codemax.handoff",
    "codemax.delegated",
    "codemax.reviewed",
];

/// Rows and spans kept; older ones are dropped.
pub const MAX_ROWS: usize = 2000;
pub const MAX_SPANS: usize = 2000;
/// Rows and spans in one rendered tree (each render is logged).
const RENDER_ROWS: usize = 400;
const RENDER_SPANS: usize = 600;
const TEXT_CAP: usize = 200;
const DETAIL_CAP: usize = 4000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    System,
    User,
    Context,
    Assistant,
    Tool,
    Subagent,
    /// A codemax handback, delegation or review verdict (ADR 0029).
    Codemax,
    Error,
}

impl Kind {
    fn tag(self) -> &'static str {
        match self {
            Kind::System => "SYSTEM",
            Kind::User => "USER",
            Kind::Context => "CONTEXT",
            Kind::Assistant => "ASSISTANT",
            Kind::Tool => "TOOL",
            Kind::Subagent => "SUBAGENT",
            Kind::Codemax => "CODEMAX",
            Kind::Error => "ERROR",
        }
    }

    fn tone(self) -> &'static str {
        match self {
            Kind::System | Kind::Context => "context",
            Kind::User => "user",
            Kind::Assistant => "model",
            Kind::Tool => "tool",
            Kind::Subagent => "subagent",
            Kind::Codemax => "warn",
            Kind::Error => "error",
        }
    }
}

/// Which rows the list shows (`filter {show}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Show {
    #[default]
    All,
    /// USER, ASSISTANT, CODEMAX and ERROR rows.
    Turns,
    /// TOOL rows.
    Calls,
    /// SUBAGENT rows.
    Subcalls,
}

impl Show {
    const ALL: [(Show, &'static str, &'static str); 4] = [
        (Show::All, "all", "All"),
        (Show::Turns, "turns", "Turns"),
        (Show::Calls, "calls", "Calls"),
        (Show::Subcalls, "subcalls", "Subcalls"),
    ];

    fn keeps(self, kind: Kind) -> bool {
        match self {
            Show::All => true,
            Show::Turns => matches!(
                kind,
                Kind::User | Kind::Assistant | Kind::Codemax | Kind::Error
            ),
            Show::Calls => kind == Kind::Tool,
            Show::Subcalls => kind == Kind::Subagent,
        }
    }
}

#[derive(Debug, Clone)]
struct Row {
    kind: Kind,
    error: bool,
    text: String,
    detail: String,
    indent: u8,
    meta: String,
    turn: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    Input,
    Model,
    Tools,
}

#[derive(Debug, Clone)]
struct Span {
    lane: Lane,
    start: i64,
    end: Option<i64>,
    tone: &'static str,
    label: String,
}

/// A tool call seen so far, by call id.
#[derive(Debug, Default)]
struct Call {
    row: u64,
    span: Option<u64>,
    started: Option<i64>,
    name: String,
    input: String,
    approval: String,
    /// The `code.run` call whose script made this one (ADR 0030).
    parent: Option<String>,
    /// Calls this one's script made.
    nested: u64,
}

#[derive(Debug, Default)]
struct Sub {
    row: u64,
    span: Option<u64>,
    started: i64,
    task: String,
}

#[derive(Debug, Default)]
pub struct Fold {
    t0: Option<i64>,
    now: i64,
    rows: VecDeque<Row>,
    /// Id of `rows[0]`; ids stay stable as old rows are dropped.
    first_row: u64,
    spans: VecDeque<Span>,
    first_span: u64,
    dropped_spans: bool,
    turn: usize,
    /// The current turn's prompt sections: (plugin, section, tokens).
    sections: Vec<(String, String, u64)>,
    /// Sections injected before the first user message.
    pending: Vec<(String, String, u64)>,
    system_row: Option<u64>,
    input_span: Option<u64>,
    model_open: VecDeque<u64>,
    /// The last `model.response`: (latency ms, tokens in, tokens out).
    response: Option<(u64, u64, u64)>,
    calls: HashMap<String, Call>,
    subs: HashMap<String, Sub>,
    model_calls: u64,
    tool_calls: u64,
    /// The last codemax row, which a handoff's brief joins.
    codemax_row: Option<u64>,
    pub show: Show,
    pub collapse_context: bool,
}

impl Fold {
    /// Folds one event `{seq, ts, topic, source, payload}`; true if the
    /// view changed.
    pub fn apply(&mut self, e: &Value) -> bool {
        let Some(topic) = e["topic"].as_str() else {
            return false;
        };
        if !TOPICS.contains(&topic) {
            return false;
        }
        let ts = e["ts"]
            .as_str()
            .and_then(parse_ts)
            .unwrap_or(self.now.max(self.t0.unwrap_or(0)));
        if self.t0.is_none() {
            self.t0 = Some(ts);
        }
        self.now = self.now.max(ts);
        let p = &e["payload"];
        match topic {
            "session.user" => self.user(p, ts),
            "context.injected" => self.context(p),
            "model.request" => {
                self.model_calls += 1;
                if let Some(id) = self.input_span.take() {
                    self.close_span(id, ts);
                }
                let label = str_of(&p["model"]);
                let id = self.push_span(Lane::Model, ts, "model", label);
                self.model_open.push_back(id);
            }
            "model.response" => {
                let latency = p["latency_ms"].as_u64().unwrap_or(0);
                match self.model_open.pop_front() {
                    Some(id) => self.close_span(id, ts),
                    None => {
                        let id = self.push_span(
                            Lane::Model,
                            ts - latency as i64,
                            "model",
                            str_of(&p["model"]),
                        );
                        self.close_span(id, ts);
                    }
                }
                // A side call (extraction, compaction) is not the reply the
                // next assistant row reports.
                let side = p["purpose"]
                    .as_str()
                    .is_some_and(|x| !x.is_empty() && x != "turn");
                if !side {
                    let u = &p["usage"];
                    self.response = Some((
                        latency,
                        u["input_tokens"].as_u64().unwrap_or(0),
                        u["output_tokens"].as_u64().unwrap_or(0),
                    ));
                }
            }
            "session.assistant" => {
                let response = self.response.take();
                let text = str_of(&p["text"]);
                if !text.trim().is_empty() {
                    let meta = response
                        .map(|(ms, i, o)| {
                            format!("{} · {} in · {} out", duration(ms), tokens(i), tokens(o))
                        })
                        .unwrap_or_default();
                    self.push_row(Kind::Assistant, 0, &text, meta);
                }
            }
            "tool.call.requested" => self.tool_requested(p),
            "tool.call.approval.requested" => {
                let call = self.call(p);
                let reason = str_of(&p["reason"]);
                call.approval = if reason.is_empty() {
                    "approval requested".into()
                } else {
                    format!("approval requested: {reason}")
                };
            }
            "tool.call.approval.resolved" => {
                let approved = p["approved"].as_bool().unwrap_or(false);
                let call = self.call(p);
                let note = if approved { "approved" } else { "denied" };
                call.approval = if call.approval.is_empty() {
                    note.to_owned()
                } else {
                    format!("{} · {note}", call.approval)
                };
            }
            "tool.call.started" => {
                self.tool_calls += 1;
                let name = self.call(p).name.clone();
                let span = self.push_span(Lane::Tools, ts, "tool", name);
                let call = self.call(p);
                call.span = Some(span);
                call.started = Some(ts);
            }
            "tool.call.finished" => self.tool_finished(p, ts),
            "subagent.started" => self.sub_started(p, ts),
            "subagent.finished" => self.sub_finished(p, ts),
            "session.turn.finished" => {
                if let Some(id) = self.input_span.take() {
                    self.close_span(id, ts);
                }
            }
            "session.turn.incomplete" => {
                self.end_turn(ts);
                self.push_row(
                    Kind::Error,
                    0,
                    p["message"].as_str().unwrap_or("Turn incomplete"),
                    String::new(),
                );
            }
            "session.turn.failed" => {
                self.end_turn(ts);
                let error = str_of(&p["error"]);
                self.push_row(
                    Kind::Error,
                    0,
                    &format!("Turn failed: {error}"),
                    String::new(),
                );
            }
            "session.turn.cancelled" => {
                self.end_turn(ts);
                let turn = p["turn"].as_u64().unwrap_or(self.turn as u64);
                self.push_row(
                    Kind::Error,
                    0,
                    &format!("Turn {turn} cancelled"),
                    String::new(),
                );
            }
            "budget.exceeded" => {
                let scope = str_of(&p["scope"]);
                let text = format!(
                    "Budget exceeded{}\n{}",
                    if scope.is_empty() {
                        String::new()
                    } else {
                        format!(" ({scope})")
                    },
                    serde_json::to_string_pretty(p).unwrap_or_default()
                );
                self.push_row(Kind::Error, 0, &text, String::new());
            }
            "codemax.escalated" => {
                let signal = str_of(&p["signal"]);
                let text = format!(
                    "Handed to the plan model · {signal}\n{}",
                    serde_json::to_string_pretty(&p["evidence"]).unwrap_or_default()
                );
                let step = p["step"].as_u64().unwrap_or(0);
                self.codemax_row =
                    Some(self.push_row(Kind::Codemax, 0, &text, format!("step {step}")));
                self.mark(ts, format!("handback: {signal}"));
            }
            // The planner's brief: the handback row's detail.
            "codemax.handoff" if p["to"] == "plan" => {
                let brief = cap(&str_of(&p["brief"]), DETAIL_CAP);
                if let Some(row) = self.codemax_row.and_then(|id| self.row_mut(id)) {
                    row.detail = format!(
                        "{}\n\nBrief to {}:\n{brief}",
                        row.detail,
                        str_of(&p["model"])
                    );
                }
            }
            "codemax.delegated" => {
                let text = format!(
                    "Handed back to the implement model\n{}",
                    str_of(&p["instructions"])
                );
                self.codemax_row = Some(self.push_row(Kind::Codemax, 0, &text, String::new()));
                self.mark(ts, "delegated".into());
            }
            "codemax.reviewed" => {
                let verdict = p["verdict"].as_str().unwrap_or("no verdict").to_owned();
                let findings = p["findings"].as_array().cloned().unwrap_or_default();
                let mut text = format!(
                    "Review {} of {} · {verdict}",
                    p["round"].as_u64().unwrap_or(1),
                    p["of"].as_u64().unwrap_or(1)
                );
                for f in &findings {
                    text.push_str(&format!("\n{}", one_line(&f.to_string(), TEXT_CAP)));
                }
                let meta = match findings.len() {
                    0 => String::new(),
                    1 => "1 finding".into(),
                    n => format!("{n} findings"),
                };
                let row = self.push_row(Kind::Codemax, 0, &text, meta);
                if verdict == "block"
                    && let Some(r) = self.row_mut(row)
                {
                    r.error = true;
                }
                self.mark(ts, format!("review: {verdict}"));
            }
            _ => {}
        }
        true
    }

    /// A codemax moment on the model lane: a short span at `ts`.
    fn mark(&mut self, ts: i64, label: String) {
        let id = self.push_span(Lane::Model, ts, "warn", label);
        self.close_span(id, ts + 1);
    }

    /// Runs a toolbar command.
    pub fn command(&mut self, name: &str, args: &Value) -> Result<(), String> {
        match name {
            "filter" => {
                let show = args["show"].as_str().unwrap_or("all");
                self.show = Show::ALL
                    .iter()
                    .find(|(_, key, _)| *key == show)
                    .map(|(s, _, _)| *s)
                    .ok_or_else(|| format!("unknown filter {show}"))?;
                Ok(())
            }
            "collapse_context" => {
                self.collapse_context = args["on"].as_bool().unwrap_or(!self.collapse_context);
                Ok(())
            }
            other => Err(format!("unknown command {other}")),
        }
    }

    fn user(&mut self, p: &Value, ts: i64) {
        self.end_turn(ts);
        self.turn += 1;
        let text = str_of(&p["text"]);
        self.push_row(Kind::User, 0, &text, String::new());
        let label = format!("Turn {}", self.turn);
        self.input_span = Some(self.push_span(Lane::Input, ts, "user", label));
        self.sections = std::mem::take(&mut self.pending);
        self.system_row = None;
        if !self.sections.is_empty() {
            self.update_system();
        }
    }

    fn context(&mut self, p: &Value) {
        match p["kind"].as_str().unwrap_or("") {
            "prompt_section" => {
                let key = (str_of(&p["plugin"]), str_of(&p["section"]));
                let tokens = p["tokens"].as_u64().unwrap_or(0);
                let list = if self.turn == 0 {
                    &mut self.pending
                } else {
                    &mut self.sections
                };
                match list.iter_mut().find(|(a, b, _)| (a, b) == (&key.0, &key.1)) {
                    Some(s) => s.2 = tokens,
                    None => list.push((key.0, key.1, tokens)),
                }
                if self.turn > 0 {
                    self.update_system();
                }
            }
            // Tool results are the TOOL rows already.
            "tool_result" => {}
            kind => {
                let name = ["name", "section", "source", "plugin"]
                    .iter()
                    .map(|k| str_of(&p[*k]))
                    .find(|s| !s.is_empty())
                    .unwrap_or_default();
                let size = p["tokens"]
                    .as_u64()
                    .map(|t| format!("{} tokens", tokens(t)))
                    .or_else(|| p["bytes"].as_u64().map(bytes))
                    .unwrap_or_default();
                let kind = if kind.is_empty() { "context" } else { kind };
                let text = format!(
                    "{kind} · {name}\n{}",
                    serde_json::to_string_pretty(p).unwrap_or_default()
                );
                self.push_row(Kind::Context, 0, &text, size);
            }
        }
    }

    fn update_system(&mut self) {
        let total: u64 = self.sections.iter().map(|s| s.2).sum();
        let mut text = format!(
            "System prompt · {} sections · {} tokens",
            self.sections.len(),
            tokens(total)
        );
        for (plugin, section, t) in &self.sections {
            text.push_str(&format!("\n{plugin} / {section}: {t} tokens"));
        }
        match self.system_row {
            Some(id) => {
                if let Some(row) = self.row_mut(id) {
                    let (t, d) = split(&text);
                    row.text = t;
                    row.detail = d;
                }
            }
            None => self.system_row = Some(self.push_row(Kind::System, 0, &text, String::new())),
        }
    }

    /// The call `p.call_id` names, creating its TOOL row at first sight.
    fn call(&mut self, p: &Value) -> &mut Call {
        let id = str_of(&p["call_id"]);
        if !self.calls.contains_key(&id) {
            let name = str_of(&p["name"]);
            let input = if p["input"].is_null() {
                String::new()
            } else {
                one_line(&p["input"].to_string(), TEXT_CAP)
            };
            let row = self.push_row(Kind::Tool, 1, &format!("{name} {input}"), String::new());
            // Bound the map with the rows: forget calls whose row is gone.
            if self.calls.len() >= MAX_ROWS {
                let first = self.first_row;
                self.calls.retain(|_, c| c.row >= first);
            }
            self.calls.insert(
                id.clone(),
                Call {
                    row,
                    name,
                    input,
                    ..Call::default()
                },
            );
        }
        self.calls.entry(id).or_default()
    }

    /// A call a script made sits one deeper, under its `code.run` row,
    /// which counts it.
    fn tool_requested(&mut self, p: &Value) {
        let parent = p["parent"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let call = self.call(p);
        let row = call.row;
        let Some(parent) = parent else {
            return;
        };
        // A repeated request (a replay, an overlap) counts once.
        let first = call.parent.is_none();
        call.parent = Some(parent.clone());
        if let Some(r) = self.row_mut(row) {
            r.indent = 2;
        }
        if first && let Some(up) = self.calls.get_mut(&parent) {
            up.nested += 1;
        }
    }

    fn tool_finished(&mut self, p: &Value, ts: i64) {
        let call = self.call(p);
        let (row, span, started, nested) = (call.row, call.span.take(), call.started, call.nested);
        let status = p["status"].as_str().unwrap_or("ok").to_owned();
        let output = summarize(&p["output"]);
        let mut text = format!(
            "{} {} → {}",
            call.name,
            call.input,
            one_line(&output, TEXT_CAP)
        );
        if status != "ok" {
            text = format!(
                "{} {} → {status}: {}",
                call.name,
                call.input,
                one_line(&output, TEXT_CAP)
            );
        }
        let mut detail = format!("{}\ninput: {}\nstatus: {status}", call.name, call.input);
        if !call.approval.is_empty() {
            detail.push_str(&format!("\n{}", call.approval));
        }
        detail.push_str(&format!(
            "\n\n{}",
            cap(&full_output(&p["output"]), DETAIL_CAP)
        ));
        if let Some(id) = span {
            self.close_span(id, ts);
            if let Some(s) = self.span_mut(id).filter(|_| status != "ok") {
                s.tone = "error";
            }
        }
        let mut meta = started
            .map(|s| duration((ts - s).max(0) as u64))
            .unwrap_or_default();
        if nested > 0 {
            let calls = format!("{nested} call{}", if nested == 1 { "" } else { "s" });
            meta = if meta.is_empty() {
                calls
            } else {
                format!("{meta} · {calls}")
            };
        }
        if let Some(r) = self.row_mut(row) {
            r.text = one_line(&text, TEXT_CAP);
            r.detail = detail;
            r.meta = meta;
            r.error = status != "ok";
        }
    }

    fn sub_started(&mut self, p: &Value, ts: i64) {
        let key = sub_key(p);
        let task = str_of(&p["task"]);
        let row = self.push_row(Kind::Subagent, 2, &task, String::new());
        // The agent.run call's own span becomes the subagent's.
        let call_span = self.calls.get(&str_of(&p["call_id"])).and_then(|c| c.span);
        let span = match call_span {
            Some(id) => {
                if let Some(s) = self.span_mut(id) {
                    s.tone = "subagent";
                }
                None
            }
            None => Some(self.push_span(Lane::Tools, ts, "subagent", "subagent".into())),
        };
        if self.subs.len() >= MAX_ROWS {
            let first = self.first_row;
            self.subs.retain(|_, s| s.row >= first);
        }
        self.subs.insert(
            key,
            Sub {
                row,
                span,
                started: ts,
                task,
            },
        );
    }

    fn sub_finished(&mut self, p: &Value, ts: i64) {
        let Some(sub) = self.subs.remove(&sub_key(p)) else {
            return;
        };
        if let Some(id) = sub.span {
            self.close_span(id, ts);
        }
        let status = p["status"].as_str().unwrap_or("ok").to_owned();
        let summary = str_of(&p["summary"]);
        if let Some(r) = self.row_mut(sub.row) {
            r.meta = duration((ts - sub.started).max(0) as u64);
            r.error = status != "ok";
            r.detail = cap(
                &format!("{}\n\nstatus: {status}\n\n{summary}", sub.task),
                DETAIL_CAP,
            );
        }
    }

    /// Closes what the previous turn left open.
    fn end_turn(&mut self, ts: i64) {
        if let Some(id) = self.input_span.take() {
            self.close_span(id, ts);
        }
        while let Some(id) = self.model_open.pop_front() {
            self.close_span(id, ts);
        }
    }

    fn push_row(&mut self, kind: Kind, indent: u8, text: &str, meta: String) -> u64 {
        let (text, detail) = split(text);
        self.rows.push_back(Row {
            kind,
            error: false,
            text,
            detail,
            indent,
            meta,
            turn: self.turn,
        });
        if self.rows.len() > MAX_ROWS {
            self.rows.pop_front();
            self.first_row += 1;
        }
        self.first_row + self.rows.len() as u64 - 1
    }

    fn row_mut(&mut self, id: u64) -> Option<&mut Row> {
        let i = id.checked_sub(self.first_row)?;
        self.rows.get_mut(usize::try_from(i).ok()?)
    }

    fn push_span(&mut self, lane: Lane, start: i64, tone: &'static str, label: String) -> u64 {
        self.spans.push_back(Span {
            lane,
            start,
            end: None,
            tone,
            label,
        });
        if self.spans.len() > MAX_SPANS {
            self.spans.pop_front();
            self.first_span += 1;
            self.dropped_spans = true;
        }
        self.first_span + self.spans.len() as u64 - 1
    }

    fn span_mut(&mut self, id: u64) -> Option<&mut Span> {
        let i = id.checked_sub(self.first_span)?;
        self.spans.get_mut(usize::try_from(i).ok()?)
    }

    fn close_span(&mut self, id: u64, ts: i64) {
        if let Some(s) = self.span_mut(id) {
            s.end = Some(ts.max(s.start));
        }
    }

    pub fn render(&self) -> Value {
        // Every part has an id, rows by their number: the host sends a
        // render as a patch on the last (ADR 0042), mostly appended rows.
        let mut children = vec![self.toolbar()];
        let total = (self.now - self.t0.unwrap_or(self.now)).max(0) as u64;
        children.push(json!({
            "type": "text",
            "id": "summary",
            "text": format!(
                "{} turns · {} model calls · {} tool calls · {}",
                self.turn,
                self.model_calls,
                self.tool_calls,
                duration(total)
            ),
        }));
        children.push(self.timeline());
        // The steps scroll on their own under the fixed toolbar, summary
        // and timeline, following the newest (ADR 0033).
        let mut steps = Vec::new();
        let visible: Vec<(usize, &Row)> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| self.show.keeps(r.kind))
            .filter(|(_, r)| {
                !(self.collapse_context && matches!(r.kind, Kind::System | Kind::Context))
            })
            .collect();
        let skip = visible.len().saturating_sub(RENDER_ROWS);
        if skip > 0 || self.first_row > 0 {
            steps.push(json!({
                "type": "text",
                "id": "earlier",
                "text": format!("{} earlier rows not shown", skip as u64 + self.first_row),
            }));
        }
        if visible.is_empty() {
            steps.push(json!({ "type": "text", "id": "empty", "text": "No activity yet." }));
        }
        let mut last_turn = None;
        for (i, r) in visible.into_iter().skip(skip) {
            let marker = if r.turn > 0 && last_turn != Some(r.turn) {
                format!("Turn {}", r.turn)
            } else {
                String::new()
            };
            last_turn = Some(r.turn);
            steps.push(json!({
                "type": "entry",
                "id": format!("s{}", self.first_row + i as u64),
                "tag": r.kind.tag(),
                "tone": if r.error { "error" } else { r.kind.tone() },
                "text": r.text,
                "detail": r.detail,
                "indent": r.indent,
                "marker": marker,
                "meta": r.meta,
            }));
        }
        children
            .push(json!({ "type": "scroll", "id": "steps", "follow": "end", "children": steps }));
        json!({ "type": "panel", "title": "Trajectory", "children": children })
    }

    fn toolbar(&self) -> Value {
        let mut items: Vec<Value> = Show::ALL
            .iter()
            .map(|(show, key, label)| {
                json!({
                    "label": label,
                    "command": "filter",
                    "args": { "show": key },
                    "on": *show == self.show,
                })
            })
            .collect();
        items.push(json!({
            "label": "Collapse context",
            "command": "collapse_context",
            "args": { "on": !self.collapse_context },
            "on": self.collapse_context,
        }));
        json!({ "type": "toolbar", "id": "filters", "items": items })
    }

    fn timeline(&self) -> Value {
        let skip = self.spans.len().saturating_sub(RENDER_SPANS);
        let shown = self.spans.iter().skip(skip);
        // Relative to the first event, unless older spans are gone.
        let origin = if skip > 0 || self.dropped_spans {
            self.spans
                .iter()
                .skip(skip)
                .map(|s| s.start)
                .min()
                .unwrap_or(self.now)
        } else {
            self.t0.unwrap_or(self.now)
        };
        let rel = |t: i64| (t - origin).max(0) as u64;
        let mut lanes = [
            (Lane::Input, "Input", Vec::new()),
            (Lane::Model, "Model", Vec::new()),
            (Lane::Tools, "Tools", Vec::new()),
        ];
        for s in shown {
            if let Some(lane) = lanes.iter_mut().find(|l| l.0 == s.lane) {
                lane.2.push(json!({
                    "start_ms": rel(s.start),
                    "end_ms": rel(s.end.unwrap_or(self.now)),
                    "tone": s.tone,
                    "label": s.label,
                }));
            }
        }
        json!({
            "type": "timeline",
            "id": "timeline",
            "total_ms": rel(self.now).max(1),
            "lanes": lanes
                .into_iter()
                .map(|(_, label, spans)| json!({ "label": label, "spans": spans }))
                .collect::<Vec<_>>(),
        })
    }
}

fn sub_key(p: &Value) -> String {
    let id = str_of(&p["call_id"]);
    if id.is_empty() {
        str_of(&p["child"])
    } else {
        id
    }
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

/// First line (capped) as the row's text; the whole text as its detail
/// when that hides anything.
fn split(text: &str) -> (String, String) {
    let line = one_line(text, TEXT_CAP);
    let first = text.trim().lines().next().unwrap_or_default();
    let detail = if text.trim() != first || first.chars().count() > TEXT_CAP {
        cap(text.trim(), DETAIL_CAP)
    } else {
        String::new()
    };
    (line, detail)
}

/// The first non-empty line, at most `max` characters.
fn one_line(s: &str, max: usize) -> String {
    let line = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    if line.chars().count() > max {
        let mut out: String = line.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    } else {
        line.to_owned()
    }
}

fn cap(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        let mut out: String = s.chars().take(max).collect();
        out.push_str("\n…");
        out
    } else {
        s.to_owned()
    }
}

/// A tool output in one line: a string, a blob reference or JSON.
fn summarize(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Object(o) if o.contains_key("$blob") => {
            format!(
                "[{}]",
                o.get("bytes")
                    .and_then(Value::as_u64)
                    .map_or("blob".into(), bytes)
            )
        }
        other => other.to_string(),
    }
}

fn full_output(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

pub fn duration(ms: u64) -> String {
    match ms {
        0..1_000 => format!("{ms}ms"),
        1_000..60_000 => format!("{:.1}s", ms as f64 / 1_000.0),
        _ => format!("{}m {:02}s", ms / 60_000, (ms % 60_000) / 1_000),
    }
}

fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1_000.0),
        _ => format!("{:.2}M", n as f64 / 1_000_000.0),
    }
}

fn bytes(n: u64) -> String {
    match n {
        0..1_024 => format!("{n} B"),
        1_024..1_048_576 => format!("{:.1} KB", n as f64 / 1_024.0),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
    }
}

/// RFC 3339 (`2026-11-21T03:44:08.422325Z`, or with a `±HH:MM` offset) to
/// ms since the Unix epoch.
pub fn parse_ts(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> { s.get(r)?.parse().ok() };
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut i = 19;
    let mut ms = 0i64;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        let frac = s.get(start..i)?;
        let digits: String = frac.chars().chain("000".chars()).take(3).collect();
        ms = digits.parse().ok()?;
    }
    let offset = match b.get(i) {
        Some(b'Z') | Some(b'z') | None => 0,
        Some(sign @ (b'+' | b'-')) => {
            let oh = num(i + 1..i + 3)?;
            let om = num(i + 4..i + 6)?;
            let o = oh * 60 + om;
            if *sign == b'+' { o } else { -o }
        }
        _ => return None,
    };
    let days = days_from_civil(y, mo, d);
    Some((((days * 24 + h) * 60 + mi - offset) * 60 + sec) * 1_000 + ms)
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(seq: u64, ms: u64, topic: &str, payload: Value) -> Value {
        json!({
            "seq": seq,
            "ts": format!("2026-11-21T03:44:{:02}.{:03}Z", 8 + ms / 1000, ms % 1000),
            "topic": topic,
            "source": {"id": "test"},
            "payload": payload,
        })
    }

    fn session() -> Fold {
        let mut f = Fold::default();
        let events = [
            ev(
                1,
                0,
                "session.started",
                json!({"profile": "p", "workspace": "/w", "resumed": false}),
            ),
            ev(
                2,
                100,
                "session.user",
                json!({"session": "main", "text": "Fix the test\nplease"}),
            ),
            ev(
                3,
                110,
                "context.injected",
                json!({"kind": "prompt_section", "plugin": "pdh.prompt.base", "section": "persona", "tokens": 15}),
            ),
            ev(
                4,
                111,
                "context.injected",
                json!({"kind": "prompt_section", "plugin": "pdh.prompt.rules", "section": "rules", "tokens": 300}),
            ),
            ev(
                5,
                112,
                "context.injected",
                json!({"kind": "skill", "name": "pdh-self-hosting", "bytes": 4096}),
            ),
            ev(
                6,
                200,
                "model.request",
                json!({"model": "m1", "provider": "p", "messages": {"$blob": "x"}}),
            ),
            ev(
                7,
                2800,
                "model.response",
                json!({"latency_ms": 2600, "model": "m1", "usage": {"input_tokens": 14140, "output_tokens": 8}}),
            ),
            ev(
                8,
                2801,
                "session.assistant",
                json!({"session": "main", "step": 0, "text": "Reading it.", "tool_calls": [{"call_id": "c1", "name": "fs.read", "input": {"path": "a"}}]}),
            ),
            ev(
                9,
                2802,
                "tool.call.approval.requested",
                json!({"call_id": "c1", "name": "fs.read", "input": {"path": "a"}, "reason": "why"}),
            ),
            ev(
                10,
                2900,
                "tool.call.approval.resolved",
                json!({"call_id": "c1", "approved": true}),
            ),
            ev(
                11,
                2901,
                "tool.call.started",
                json!({"call_id": "c1", "name": "fs.read", "input": {"path": "a"}}),
            ),
            ev(
                12,
                3001,
                "tool.call.finished",
                json!({"call_id": "c1", "name": "fs.read", "status": "ok", "output": "line one\nline two"}),
            ),
            ev(
                13,
                3010,
                "tool.call.started",
                json!({"call_id": "c2", "name": "agent.run", "input": {"task": "t"}}),
            ),
            ev(
                14,
                3011,
                "subagent.started",
                json!({"child": "k", "call_id": "c2", "task": "Do the thing\nin detail"}),
            ),
            ev(
                15,
                5011,
                "subagent.finished",
                json!({"child": "k", "call_id": "c2", "status": "ok", "summary": "done"}),
            ),
            ev(
                16,
                5012,
                "tool.call.finished",
                json!({"call_id": "c2", "name": "agent.run", "status": "error", "output": {"$blob": "y", "bytes": 20000}}),
            ),
            ev(
                17,
                5100,
                "session.turn.finished",
                json!({"session": "main", "steps": 2}),
            ),
            ev(
                18,
                6000,
                "session.user",
                json!({"session": "main", "text": "Again"}),
            ),
            ev(
                19,
                6001,
                "session.turn.failed",
                json!({"turn": 2, "error": "no key"}),
            ),
        ];
        for e in &events {
            assert!(f.apply(e));
        }
        f
    }

    /// The step rows: the children of the `steps` scroll region (ADR 0033).
    fn steps(tree: &Value) -> Vec<Value> {
        let region = tree["children"]
            .as_array()
            .and_then(|c| c.iter().find(|c| c["type"] == "scroll"))
            .cloned()
            .unwrap_or_default();
        region["children"].as_array().cloned().unwrap_or_default()
    }

    fn entries(tree: &Value) -> Vec<(String, String, String, u64, String, String)> {
        steps(tree)
            .iter()
            .filter(|c| c["type"] == "entry")
            .map(|c| {
                (
                    c["tag"].as_str().unwrap_or("").to_owned(),
                    c["tone"].as_str().unwrap_or("").to_owned(),
                    c["text"].as_str().unwrap_or("").to_owned(),
                    c["indent"].as_u64().unwrap_or(0),
                    c["marker"].as_str().unwrap_or("").to_owned(),
                    c["meta"].as_str().unwrap_or("").to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn folds_a_session_into_rows() {
        let tree = session().render();
        let rows = entries(&tree);
        let tags: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(
            tags,
            [
                "USER",
                "SYSTEM",
                "CONTEXT",
                "ASSISTANT",
                "TOOL",
                "TOOL",
                "SUBAGENT",
                "USER",
                "ERROR"
            ]
        );
        assert_eq!(rows[0].2, "Fix the test");
        assert_eq!(rows[0].4, "Turn 1");
        assert_eq!(rows[1].2, "System prompt · 2 sections · 315 tokens");
        assert_eq!(rows[2].2, "skill · pdh-self-hosting");
        assert_eq!(rows[2].5, "4.0 KB");
        assert_eq!(rows[3].5, "2.6s · 14.1k in · 8 out");
        assert_eq!(rows[4].2, r#"fs.read {"path":"a"} → line one"#);
        assert_eq!((rows[4].3, rows[4].5.as_str()), (1, "100ms"));
        assert_eq!(rows[5].1, "error");
        assert!(rows[5].2.contains("error: [19.5 KB]"), "{}", rows[5].2);
        assert_eq!(
            (rows[6].2.as_str(), rows[6].3, rows[6].5.as_str()),
            ("Do the thing", 2, "2.0s")
        );
        assert_eq!(rows[7].4, "Turn 2");
        assert_eq!(rows[8].2, "Turn failed: no key");
        let detail = steps(&tree)
            .iter()
            .find(|c| c["tag"] == "TOOL")
            .map(|c| c["detail"].as_str().unwrap_or("").to_owned())
            .unwrap_or_default();
        assert!(
            detail.contains("approval requested: why · approved"),
            "{detail}"
        );
        assert!(detail.contains("line two"));
    }

    /// Toolbar, summary and timeline stay outside the scroll region; the
    /// rows (and the "earlier rows" note) are in `scroll {id: steps,
    /// follow: end}`, last.
    #[test]
    fn rows_scroll_under_a_fixed_header() {
        let tree = session().render();
        let kinds: Vec<&str> = tree["children"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["type"].as_str())
            .collect();
        assert_eq!(kinds, ["toolbar", "text", "timeline", "scroll"]);
        let region = &tree["children"][3];
        assert_eq!(
            (region["id"].as_str(), region["follow"].as_str()),
            (Some("steps"), Some("end"))
        );
        assert!(steps(&tree).iter().all(|c| c["type"] == "entry"));
        let empty = Fold::default().render();
        assert_eq!(steps(&empty)[0]["text"], "No activity yet.");
    }

    #[test]
    fn timeline_lanes_and_spans() {
        let tree = session().render();
        let tl = tree["children"]
            .as_array()
            .and_then(|c| c.iter().find(|c| c["type"] == "timeline"))
            .cloned()
            .unwrap_or_default();
        assert_eq!(tl["total_ms"], 6001);
        let lane = |i: usize| {
            tl["lanes"][i]["spans"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        };
        assert_eq!(tl["lanes"][0]["label"], "Input");
        let input = lane(0);
        assert_eq!(
            (input[0]["start_ms"].as_u64(), input[0]["end_ms"].as_u64()),
            (Some(100), Some(200))
        );
        // Turn 2's input closed by the failure.
        assert_eq!(input[1]["end_ms"], 6001);
        let model = lane(1);
        assert_eq!(
            (model[0]["start_ms"].as_u64(), model[0]["end_ms"].as_u64()),
            (Some(200), Some(2800))
        );
        assert_eq!(model[0]["label"], "m1");
        let tools = lane(2);
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["tone"], "tool");
        assert_eq!(
            (tools[0]["start_ms"].as_u64(), tools[0]["end_ms"].as_u64()),
            (Some(2901), Some(3001))
        );
        // The agent.run span became the subagent's (and failed).
        assert_eq!(tools[1]["tone"], "error");
    }

    #[test]
    fn filters_and_collapse() {
        let mut f = session();
        let tags =
            |f: &Fold| -> Vec<String> { entries(&f.render()).into_iter().map(|r| r.0).collect() };
        f.command("filter", &json!({"show": "turns"})).unwrap();
        assert_eq!(tags(&f), ["USER", "ASSISTANT", "USER", "ERROR"]);
        f.command("filter", &json!({"show": "calls"})).unwrap();
        assert_eq!(tags(&f), ["TOOL", "TOOL"]);
        // The first visible row of a turn carries its marker.
        assert_eq!(entries(&f.render())[0].4, "Turn 1");
        f.command("filter", &json!({"show": "subcalls"})).unwrap();
        assert_eq!(tags(&f), ["SUBAGENT"]);
        f.command("filter", &json!({"show": "all"})).unwrap();
        f.command("collapse_context", &Value::Null).unwrap();
        assert!(!tags(&f).iter().any(|t| t == "SYSTEM" || t == "CONTEXT"));
        let toolbar = f.render()["children"][0].clone();
        assert_eq!(toolbar["type"], "toolbar");
        assert_eq!(toolbar["items"][0]["on"], true);
        assert_eq!(toolbar["items"][4]["on"], true);
        f.command("collapse_context", &json!({"on": false}))
            .unwrap();
        assert!(!f.collapse_context);
        assert!(f.command("filter", &json!({"show": "nope"})).is_err());
        assert!(f.command("nope", &Value::Null).is_err());
    }

    #[test]
    fn ignores_other_topics() {
        let mut f = Fold::default();
        assert!(!f.apply(&ev(1, 0, "tool.call.output", json!({"chunk": "x"}))));
        assert!(!f.apply(&json!({"nope": 1})));
        assert_eq!(entries(&f.render()).len(), 0);
    }

    #[test]
    fn memory_is_bounded() {
        let mut f = Fold::default();
        for i in 0..(MAX_ROWS as u64 + 500) {
            let id = format!("c{i}");
            f.apply(&ev(
                2 * i,
                0,
                "tool.call.started",
                json!({"call_id": id, "name": "x"}),
            ));
            f.apply(&ev(
                2 * i + 1,
                1,
                "tool.call.finished",
                json!({"call_id": id, "name": "x", "status": "ok", "output": "y"}),
            ));
        }
        assert!(f.rows.len() <= MAX_ROWS);
        assert!(f.spans.len() <= MAX_SPANS);
        assert!(f.calls.len() <= MAX_ROWS + 1);
        let tree = f.render();
        assert!(entries(&tree).len() <= RENDER_ROWS);
        let spans: usize = tree["children"][2]["lanes"]
            .as_array()
            .map(|l| {
                l.iter()
                    .map(|l| l["spans"].as_array().map_or(0, Vec::len))
                    .sum()
            })
            .unwrap_or(0);
        assert!(spans <= RENDER_SPANS);
    }

    #[test]
    fn parses_rfc3339() {
        assert_eq!(parse_ts("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_ts("1970-01-01T00:00:01.5Z"), Some(1500));
        assert_eq!(
            parse_ts("2026-11-21T03:44:08.422325Z"),
            Some(1_795_232_648_422)
        );
        assert_eq!(
            parse_ts("2026-11-21T04:44:08.422+01:00"),
            Some(1_795_232_648_422)
        );
        assert_eq!(parse_ts("nope"), None);
        assert_eq!(duration(950), "950ms");
        assert_eq!(duration(65_000), "1m 05s");
    }

    /// The clients' golden tree is this fold's output.
    #[test]
    fn matches_the_golden_tree() {
        let golden: Value =
            serde_json::from_str(include_str!("../../../fixtures/views/trajectory.json")).unwrap();
        assert_eq!(
            session().render(),
            golden["tree"],
            "update fixtures/views/trajectory.json"
        );
    }

    #[test]
    fn nested_calls_sit_under_their_script() {
        let mut f = Fold::default();
        let script =
            "const a = await tools.fs.read({path: \"a\"});\nawait tools.shell.exec({cmd: \"ls\"});";
        let events = [
            ev(1, 0, "session.user", json!({ "text": "count it" })),
            ev(
                2,
                100,
                "tool.call.requested",
                json!({ "call_id": "run1", "name": "code.run", "input": { "script": script } }),
            ),
            ev(3, 200, "tool.call.started", json!({ "call_id": "run1" })),
            ev(
                4,
                300,
                "tool.call.requested",
                json!({ "call_id": "run1:1", "name": "fs.read", "input": { "path": "a" }, "parent": "run1" }),
            ),
            // A repeated request (a replay) must not count twice.
            ev(
                4,
                300,
                "tool.call.requested",
                json!({ "call_id": "run1:1", "name": "fs.read", "input": { "path": "a" }, "parent": "run1" }),
            ),
            ev(5, 400, "tool.call.started", json!({ "call_id": "run1:1" })),
            ev(
                6,
                500,
                "tool.call.finished",
                json!({ "call_id": "run1:1", "status": "ok", "output": "a" }),
            ),
            ev(
                7,
                600,
                "tool.call.requested",
                json!({ "call_id": "run1:2", "name": "shell.exec", "input": { "cmd": "ls" }, "parent": "run1" }),
            ),
            ev(
                8,
                700,
                "tool.call.approval.requested",
                json!({ "call_id": "run1:2", "name": "shell.exec", "input": { "cmd": "ls" }, "parent": "run1", "script": script }),
            ),
            ev(
                9,
                800,
                "tool.call.approval.resolved",
                json!({ "call_id": "run1:2", "approved": true }),
            ),
            ev(10, 900, "tool.call.started", json!({ "call_id": "run1:2" })),
            ev(
                11,
                1000,
                "tool.call.finished",
                json!({ "call_id": "run1:2", "status": "ok", "output": "x" }),
            ),
            ev(
                12,
                1200,
                "tool.call.finished",
                json!({ "call_id": "run1", "status": "ok", "output": { "value": 2 } }),
            ),
        ];
        for e in &events {
            f.apply(e);
        }
        let rows: Vec<_> = entries(&f.render())
            .into_iter()
            .filter(|r| r.0 == "TOOL")
            .collect();
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(rows[0].2.starts_with("code.run"), "{}", rows[0].2);
        assert_eq!((rows[0].3, rows[0].5.as_str()), (1, "1.0s · 2 calls"));
        assert!(rows[1].2.starts_with("fs.read"), "{}", rows[1].2);
        assert_eq!((rows[1].3, rows[1].5.as_str()), (2, "100ms"));
        assert!(rows[2].2.starts_with("shell.exec"), "{}", rows[2].2);
        assert_eq!(rows[2].3, 2);
        assert_eq!(f.calls["run1:2"].parent.as_deref(), Some("run1"));
        assert_eq!(f.calls["run1"].nested, 2);
    }

    #[test]
    fn codemax_handbacks_and_reviews_are_rows_and_marks() {
        let mut f = Fold::default();
        let events = [
            ev(1, 0, "session.user", json!({ "text": "fix it" })),
            ev(
                2,
                100,
                "codemax.escalated",
                json!({ "turn": 1, "signal": "repeat", "evidence": { "tool": "edit.replace", "times": 3 }, "step": 4 }),
            ),
            ev(
                3,
                110,
                "codemax.handoff",
                json!({ "turn": 1, "to": "plan", "model": "claude-plan/claude-opus-5-5", "brief": "The plan: X" }),
            ),
            ev(
                4,
                900,
                "codemax.delegated",
                json!({ "turn": 1, "instructions": "Change a" }),
            ),
            ev(
                5,
                1500,
                "codemax.reviewed",
                json!({ "turn": 2, "of": 2, "round": 1, "verdict": "block", "findings": [{ "file": "a.rs" }] }),
            ),
        ];
        for e in &events {
            f.apply(e);
        }
        let tree = f.render();
        let rows = entries(&tree);
        let codemax: Vec<_> = rows.iter().filter(|r| r.0 == "CODEMAX").collect();
        assert_eq!(codemax.len(), 3);
        assert_eq!(codemax[0].2, "Handed to the plan model · repeat");
        assert_eq!(
            (codemax[0].1.as_str(), codemax[0].5.as_str()),
            ("warn", "step 4")
        );
        assert_eq!(codemax[1].2, "Handed back to the implement model");
        assert_eq!(codemax[2].2, "Review 1 of 2 · block");
        assert_eq!(
            (codemax[2].1.as_str(), codemax[2].5.as_str()),
            ("error", "1 finding")
        );
        let detail = steps(&tree)
            .iter()
            .find(|c| c["tag"] == "CODEMAX")
            .map(|c| c["detail"].as_str().unwrap_or("").to_owned())
            .unwrap_or_default();
        assert!(
            detail.contains("\"times\": 3") && detail.contains("The plan: X"),
            "{detail}"
        );
        let labels = tree.to_string();
        assert!(labels.contains("handback: repeat") && labels.contains("review: block"));
        f.command("filter", &json!({ "show": "turns" })).unwrap();
        assert_eq!(
            entries(&f.render())
                .iter()
                .filter(|r| r.0 == "CODEMAX")
                .count(),
            3
        );
    }

    /// ADR 0042 phase C: rendered after each of 500 steps, the view sent
    /// as patches (the host's diff on the ids above) logs well under a
    /// fifth of the bytes of whole trees, and folding the patches gives
    /// the same tree.
    #[test]
    fn five_hundred_steps_log_a_fraction_as_patches() {
        use pdh_protocol::view::Node;
        use pdh_protocol::view_patch::{Emit, Patcher, apply};
        let mut f = Fold::default();
        let mut patcher = Patcher::default();
        let (mut full_bytes, mut sent_bytes) = (0usize, 0usize);
        let mut client: Option<Node> = None;
        let mut seq = 0u64;
        for i in 0..500u64 {
            let id = format!("c{i}");
            let t = i * 100;
            if i % 10 == 0 {
                f.apply(&ev(
                    4 * i,
                    t,
                    "model.request",
                    json!({"model": "m1", "provider": "p"}),
                ));
                f.apply(&ev(4 * i + 1, t + 50, "model.response",
                    json!({"latency_ms": 50, "model": "m1", "usage": {"input_tokens": 1000, "output_tokens": 8}})));
            }
            f.apply(&ev(
                4 * i + 2,
                t + 60,
                "tool.call.started",
                json!({"call_id": id, "name": "fs.read"}),
            ));
            f.apply(&ev(
                4 * i + 3,
                t + 90,
                "tool.call.finished",
                json!({"call_id": id, "name": "fs.read", "status": "ok", "output": "fn main() {}"}),
            ));
            let tree = f.render();
            let bytes = tree.to_string().len();
            full_bytes += bytes;
            let node = Node::parse(&tree);
            seq += 1;
            match patcher.next("pdh.trajectory", "trajectory", &node) {
                Emit::Same => continue,
                Emit::Full => {
                    sent_bytes += bytes;
                    patcher.sent("pdh.trajectory", "trajectory", node.clone(), seq, true);
                    client = Some(node.clone());
                }
                Emit::Patch { base, ops } => {
                    assert_eq!(base, seq - 1);
                    sent_bytes += serde_json::to_string(&ops).unwrap().len();
                    let c = client.as_mut().unwrap();
                    apply(c, &ops).unwrap();
                    patcher.sent("pdh.trajectory", "trajectory", node.clone(), seq, false);
                }
            }
            assert_eq!(client.as_ref(), Some(&node), "step {i}");
        }
        assert!(
            sent_bytes * 5 < full_bytes,
            "patches {sent_bytes} bytes vs whole trees {full_bytes}"
        );
    }
}
