//! The transcript a UI shows, folded from session events.
//!
//! [`Transcript::apply`] takes events in seq order and ignores any it has
//! already seen, so feeding it a backlog and then a live stream (with
//! overlap) gives the same result as feeding it the whole log once.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use pdh_protocol::Event;
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Transcript {
    pub turns: Vec<Turn>,
    /// Approval requests not yet answered, by call id.
    pub pending: BTreeMap<String, Approval>,
    /// Plugin and profile activity: mounts, reloads, failures (seq, line).
    pub plugin_log: Vec<(u64, String)>,
    pub profile: Option<String>,
    pub workspace: Option<String>,
    /// Seq of the last event applied.
    pub last_seq: Option<u64>,
    pub forked_from: Option<String>,
    /// The latest tree of each UI plugin view, by (plugin, view).
    pub views: BTreeMap<(String, String), pdh_protocol::view::Node>,
    /// Where each view goes and its title, by (plugin, view).
    pub view_meta: BTreeMap<(String, String), ViewMeta>,
    /// The seq of the event each view's tree is from (ADR 0042: a
    /// `ui.view.patched` applies only on top of its `base`).
    pub view_seq: BTreeMap<(String, String), u64>,
    /// Views whose patch didn't apply: the client asks for them whole
    /// (`ui.resync`) and takes them from here.
    pub stale_views: BTreeSet<(String, String)>,
    /// Messages waiting for the next turn: (queue id, text), oldest first.
    pub queued: Vec<(String, String)>,
    /// Where each call sits: (turn index, item index, index among the
    /// item's children for a call nested under a `code.run`).
    calls: HashMap<String, (usize, usize, Option<usize>)>,
    /// Who drives the turn under codemax (ADR 0029), for the header chip.
    pub codemax: Driver,
    /// The model the last request went to, as `provider/model`.
    pub routed: Option<String>,
    /// When the session started (its session.started event), if seen.
    pub started: Option<DateTime<Utc>>,
    /// The session's checklist, as the last `todo.updated` left it.
    pub todos: Vec<TodoItem>,
}

/// One item of the session's checklist (plugins/todos).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TodoItem {
    pub content: String,
    /// What the item shows while it is in progress.
    pub active_form: String,
    pub status: TodoStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TodoStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
}

impl TodoItem {
    fn parse(v: &Value) -> Self {
        let content = v["content"].as_str().unwrap_or_default().to_owned();
        let active_form = v["active_form"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map_or_else(|| content.clone(), str::to_owned);
        let status = match v["status"].as_str().map(str::to_ascii_lowercase).as_deref() {
            Some("in_progress") => TodoStatus::InProgress,
            Some("completed") => TodoStatus::Completed,
            _ => TodoStatus::Pending,
        };
        Self {
            content,
            active_form,
            status,
        }
    }
}

/// Who drives a codemax turn: the mode's model, the plan model after a
/// handback, or the review model on a review turn (`model.selected
/// {by: codemax}`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Driver {
    #[default]
    Mode,
    TookOver(String),
    Reviewing(String),
}

/// Where a UI plugin view goes (its manifest's `[ui.views]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewMeta {
    pub region: Region,
    pub title: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Region {
    /// A tab in the side panel.
    #[default]
    Right,
    /// A pane under the transcript.
    Bottom,
    /// A compact item in the header.
    Status,
    /// A full-size alternative to the transcript (a tab beside "Chat").
    Main,
    /// Not about this session: a header button opens it beside the chat
    /// (the task list, ADR 0022).
    Global,
    /// In the prompt area, beside the model picker: a compact `gauge`
    /// (the context ring, ADR 0035).
    Prompt,
    /// A section of the Settings page (ADR 0042, decision 9): the global
    /// host's, drawn with no session open.
    Settings,
}

impl Region {
    /// Unknown or missing regions go on the right.
    pub fn parse(s: Option<&str>) -> Self {
        match s {
            Some("bottom") => Self::Bottom,
            Some("status") => Self::Status,
            Some("main") => Self::Main,
            Some("global") => Self::Global,
            Some("prompt") => Self::Prompt,
            Some("settings") => Self::Settings,
            _ => Self::Right,
        }
    }

    /// The wire name, as `parse` reads it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Right => "right",
            Self::Bottom => "bottom",
            Self::Status => "status",
            Self::Main => "main",
            Self::Global => "global",
            Self::Prompt => "prompt",
            Self::Settings => "settings",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    /// 1-based.
    pub number: usize,
    pub user: String,
    pub images: usize,
    pub items: Vec<Item>,
    pub status: TurnStatus,
    pub started: DateTime<Utc>,
    pub finished: Option<DateTime<Utc>>,
    /// Seq of the `session.user` event.
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnStatus {
    Running,
    Finished,
    Incomplete(String),
    Failed(String),
    Cancelled,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// Model output for one step; `streaming` until the step's
    /// `session.assistant` arrives.
    Text {
        text: String,
        thinking: String,
        streaming: bool,
        model: Option<String>,
    },
    Tool(Box<ToolCall>),
    Note(String),
    /// A message you sent while the turn ran (ADR 0021).
    Steer(String),
    /// A codemax divider (ADR 0029): a handback with its signal and
    /// evidence, a delegation, a review's verdict.
    Codemax(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub call_id: String,
    pub name: String,
    pub input: Value,
    pub requested: DateTime<Utc>,
    /// (`allow`/`deny`/`ask`, reason).
    pub policy: Option<(String, Option<String>)>,
    pub approval: Option<Approval>,
    pub started: Option<DateTime<Utc>>,
    /// Streamed output, concatenated.
    pub output: String,
    /// `ok`, `error`, `denied`, `cancelled`, `aborted_by_reload`; `None`
    /// while running.
    pub status: Option<String>,
    /// The result's output (ok) or message (otherwise).
    pub result: Value,
    pub finished: Option<DateTime<Utc>>,
    pub replayed: bool,
    /// Time in the call's `hook@1` hooks (before + after, ms), when any ran.
    pub hooks_ms: Option<i64>,
    /// The `code.run` call this one was made from (ADR 0030), if any.
    pub parent: Option<String>,
    /// The calls a `code.run` script made, in request order.
    pub children: Vec<ToolCall>,
}

impl ToolCall {
    pub fn duration_ms(&self) -> Option<i64> {
        let start = self.started.unwrap_or(self.requested);
        self.finished.map(|f| (f - start).num_milliseconds())
    }

    /// The shell command, for `shell.exec`-style tools; else compact input.
    pub fn summary(&self) -> String {
        ["cmd", "command", "path", "pattern", "url", "query"]
            .iter()
            .find_map(|k| self.input.get(*k).and_then(Value::as_str))
            .map(str::to_owned)
            .unwrap_or_else(|| self.input.to_string())
    }

    /// The script of a `code.run` call (or of any call with nested calls).
    pub fn script(&self) -> Option<&str> {
        if self.children.is_empty() && self.name != "code.run" {
            return None;
        }
        self.input.get("script").and_then(Value::as_str)
    }

    /// The script's first non-empty line.
    pub fn script_first_line(&self) -> Option<&str> {
        self.script().map(first_line)
    }

    /// "script · N calls", the collapsed summary of a script call.
    pub fn calls_label(&self) -> String {
        let n = self.children.len();
        format!("script · {n} call{}", if n == 1 { "" } else { "s" })
    }
}

/// The first non-empty line of `s`, trimmed.
pub fn first_line(s: &str) -> &str {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
}

#[derive(Debug, Clone, PartialEq)]
pub struct Approval {
    pub call_id: String,
    pub name: String,
    pub input: Value,
    pub reason: Option<String>,
    /// Seq of the request.
    pub seq: u64,
    /// `None` while waiting.
    pub approved: Option<bool>,
    /// Changes PDH itself (promote, rollback): only a person may approve.
    pub guarded: bool,
    /// The `code.run` call a nested call came from (ADR 0030).
    pub parent: Option<String>,
    /// That call's script, while it runs.
    pub script: Option<String>,
}

impl Approval {
    /// The script's first non-empty line, for "from script `…`".
    pub fn script_first_line(&self) -> Option<&str> {
        self.script.as_deref().map(first_line)
    }
}

/// A handback's evidence on one line: `key value` pairs by key (the same
/// order whether or not serde_json preserves it), strings and numbers only,
/// clipped.
fn evidence_line(evidence: &Value) -> String {
    let Some(o) = evidence.as_object() else {
        return evidence.as_str().map(|s| clip(s, 160)).unwrap_or_default();
    };
    let mut pairs: Vec<(&String, &Value)> = o.iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    let parts: Vec<String> = pairs
        .into_iter()
        .filter_map(|(k, v)| match v {
            Value::String(s) => Some(format!("{k} {}", s.lines().next().unwrap_or(""))),
            Value::Number(n) => Some(format!("{k} {n}")),
            Value::Bool(true) => Some(k.clone()),
            _ => None,
        })
        .collect();
    clip(&parts.join(", "), 160)
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

/// Marks a call and its nested calls cancelled if they are still open.
fn cancel_open(call: &mut ToolCall, ts: DateTime<Utc>) {
    if call.status.is_none() {
        call.status = Some("cancelled".into());
        call.finished = Some(ts);
    }
    for c in &mut call.children {
        cancel_open(c, ts);
    }
}

fn stop_streaming(turn: &mut Turn) {
    for item in &mut turn.items {
        if let Item::Text { streaming, .. } = item {
            *streaming = false;
        }
    }
}

impl Transcript {
    /// Views whose last patch didn't apply, now asked for whole (ADR
    /// 0042): the caller sends `ui.resync` for each.
    pub fn take_stale_views(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.stale_views).into_iter().collect()
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_events<'a>(events: impl IntoIterator<Item = &'a Event>) -> Self {
        let mut t = Self::new();
        for e in events {
            t.apply(e);
        }
        t
    }

    /// The seq to attach from to continue this transcript.
    pub fn next_seq(&self) -> u64 {
        self.last_seq.map_or(0, |s| s + 1)
    }

    pub fn running(&self) -> bool {
        self.turns
            .last()
            .is_some_and(|t| t.status == TurnStatus::Running)
    }

    /// Whether [`Transcript::apply`] would apply `event`: true unless it is
    /// a duplicate of an event already applied (`event.seq <= last_seq`).
    pub fn would_apply(&self, event: &Event) -> bool {
        self.last_seq.is_none_or(|l| event.seq > l)
    }

    /// Applies one event. Returns false if it was already applied.
    pub fn apply(&mut self, event: &Event) -> bool {
        if !self.would_apply(event) {
            return false;
        }
        self.last_seq = Some(event.seq);
        let p = &event.payload;
        let str_of = |v: &Value| v.as_str().map(str::to_owned);
        match event.topic.as_str() {
            "session.started" => {
                self.profile = str_of(&p["profile"]);
                self.workspace = str_of(&p["workspace"]);
                self.started.get_or_insert(event.ts);
            }
            "session.forked" => {
                self.forked_from = str_of(&p["of"]);
                self.plugin_log.push((
                    event.seq,
                    format!(
                        "forked from {} at turn {}",
                        p["of"].as_str().unwrap_or("?"),
                        p["turn"]
                    ),
                ));
            }
            "session.user" => {
                let number = self.turns.len() + 1;
                self.turns.push(Turn {
                    number,
                    user: str_of(&p["text"]).unwrap_or_default(),
                    images: p["images"].as_array().map_or(0, Vec::len),
                    items: Vec::new(),
                    status: TurnStatus::Running,
                    started: event.ts,
                    finished: None,
                    seq: event.seq,
                });
            }
            "model.request" => {
                let model = str_of(&p["model"]);
                self.items().push(Item::Text {
                    text: String::new(),
                    thinking: String::new(),
                    streaming: true,
                    model,
                });
            }
            "model.chunk" => {
                if let Some(Item::Text { text, thinking, .. }) = self.streaming_text() {
                    if let Some(t) = p["text"].as_str() {
                        text.push_str(t);
                    }
                    if let Some(t) = p["thinking"].as_str() {
                        thinking.push_str(t);
                    }
                }
            }
            "session.assistant" => {
                let final_text = str_of(&p["text"]).unwrap_or_default();
                match self.streaming_text() {
                    Some(Item::Text {
                        text, streaming, ..
                    }) => {
                        if !final_text.is_empty() {
                            *text = final_text;
                        }
                        *streaming = false;
                    }
                    _ if !final_text.is_empty() => self.items().push(Item::Text {
                        text: final_text,
                        thinking: String::new(),
                        streaming: false,
                        model: None,
                    }),
                    _ => {}
                }
                // Drop a step that produced no text (only tool calls).
                let items = self.items();
                if let Some(Item::Text { text, thinking, .. }) = items.last()
                    && text.is_empty()
                    && thinking.is_empty()
                {
                    items.pop();
                }
            }
            "tool.call.requested" => {
                let call = ToolCall {
                    call_id: str_of(&p["call_id"]).unwrap_or_default(),
                    name: str_of(&p["name"]).unwrap_or_default(),
                    input: p["input"].clone(),
                    requested: event.ts,
                    policy: None,
                    approval: None,
                    started: None,
                    output: String::new(),
                    status: None,
                    result: Value::Null,
                    finished: None,
                    replayed: false,
                    hooks_ms: None,
                    parent: str_of(&p["parent"]),
                    children: Vec::new(),
                };
                let id = call.call_id.clone();
                // A nested call goes under its (known, top-level) parent.
                let parent_at = call
                    .parent
                    .as_deref()
                    .and_then(|p| self.calls.get(p))
                    .filter(|at| at.2.is_none())
                    .copied();
                if let Some((t, i, _)) = parent_at
                    && let Some(Item::Tool(parent)) =
                        self.turns.get_mut(t).and_then(|turn| turn.items.get_mut(i))
                {
                    parent.children.push(call);
                    let at = (t, i, Some(parent.children.len() - 1));
                    self.calls.insert(id, at);
                    return true;
                }
                // A step's streaming text ends where its tool calls begin.
                if let Some(Item::Text { streaming, .. }) = self.streaming_text() {
                    *streaming = false;
                }
                let items = self.items();
                items.push(Item::Tool(Box::new(call)));
                let at = (
                    self.turns.len().saturating_sub(1),
                    self.items().len() - 1,
                    None,
                );
                self.calls.insert(id, at);
            }
            "tool.call.policy" => {
                if let Some(call) = self.call(&p["call_id"]) {
                    call.policy = Some((
                        str_of(&p["decision"]).unwrap_or_default(),
                        str_of(&p["reason"]),
                    ));
                }
            }
            "tool.call.approval.requested" => {
                let approval = Approval {
                    call_id: str_of(&p["call_id"]).unwrap_or_default(),
                    name: str_of(&p["name"]).unwrap_or_default(),
                    input: p["input"].clone(),
                    reason: str_of(&p["reason"]),
                    seq: event.seq,
                    approved: None,
                    guarded: p["guarded"] == true,
                    parent: str_of(&p["parent"]),
                    script: str_of(&p["script"]),
                };
                self.pending
                    .insert(approval.call_id.clone(), approval.clone());
                if let Some(call) = self.call(&p["call_id"]) {
                    call.approval = Some(approval);
                }
            }
            "tool.call.approval.resolved" => {
                let approved = p["approved"].as_bool().unwrap_or(false);
                if let Some(id) = p["call_id"].as_str() {
                    self.pending.remove(id);
                }
                if let Some(call) = self.call(&p["call_id"])
                    && let Some(a) = call.approval.as_mut()
                {
                    a.approved = Some(approved);
                }
            }
            "tool.call.started" => {
                if let Some(call) = self.call(&p["call_id"]) {
                    call.started = Some(event.ts);
                    call.replayed = p["replayed"] == true;
                }
            }
            "tool.call.output" => {
                if let Some(call) = self.call(&p["call_id"])
                    && let Some(text) = p["text"].as_str()
                {
                    call.output.push_str(text);
                    if !text.ends_with('\n') {
                        call.output.push('\n');
                    }
                }
            }
            "tool.call.finished" => {
                if let Some(id) = p["call_id"].as_str() {
                    self.pending.remove(id);
                }
                if let Some(call) = self.call(&p["call_id"]) {
                    call.status = str_of(&p["status"]);
                    call.result = match p.get("output") {
                        Some(o) if !o.is_null() => o.clone(),
                        _ => p["message"].clone(),
                    };
                    call.finished = Some(event.ts);
                    let hooks = &p["hooks_ms"];
                    let ms = hooks["before"].as_i64().unwrap_or(0)
                        + hooks["after"].as_i64().unwrap_or(0);
                    call.hooks_ms = (ms > 0).then_some(ms);
                }
            }
            "session.turn.finished" => {
                if let Some(turn) = self.turns.last_mut() {
                    stop_streaming(turn);
                    turn.status = match p["error"].as_str() {
                        Some(error) => TurnStatus::Failed(error.to_owned()),
                        None => TurnStatus::Finished,
                    };
                    turn.finished = Some(event.ts);
                }
            }
            "session.turn.incomplete" => {
                self.codemax = Driver::Mode;
                if let Some(turn) = self.turns.last_mut() {
                    stop_streaming(turn);
                    turn.status = TurnStatus::Incomplete(
                        str_of(&p["message"]).unwrap_or_else(|| "No final answer".into()),
                    );
                    turn.finished = Some(event.ts);
                }
            }
            "session.turn.failed" => {
                self.codemax = Driver::Mode;
                if let Some(turn) = self.turns.last_mut() {
                    stop_streaming(turn);
                    // A failed step that streamed nothing leaves no text.
                    turn.items.retain(|i| {
                        !matches!(i, Item::Text { text, thinking, .. } if text.is_empty() && thinking.is_empty())
                    });
                    let error = str_of(&p["error"]).unwrap_or_default();
                    turn.status = TurnStatus::Failed(error);
                    turn.finished = Some(event.ts);
                }
            }
            "session.steer" => {
                let text = str_of(&p["text"]).unwrap_or_default();
                self.items().push(Item::Steer(text));
            }
            "session.queued" => {
                if let (Some(id), Some(text)) = (str_of(&p["id"]), str_of(&p["text"])) {
                    self.queued.push((id, text));
                }
            }
            "session.unqueued" => {
                let id = p["id"].as_str().unwrap_or_default();
                self.queued.retain(|(q, _)| q != id);
            }
            "session.turn.cancelled" => {
                self.pending.clear();
                self.codemax = Driver::Mode;
                if let Some(turn) = self.turns.last_mut() {
                    turn.status = TurnStatus::Cancelled;
                    turn.finished = Some(event.ts);
                    for item in &mut turn.items {
                        match item {
                            Item::Tool(call) => cancel_open(call, event.ts),
                            Item::Text { streaming, .. } => *streaming = false,
                            _ => {}
                        }
                    }
                }
            }
            "model.routed" => {
                if let (Some(provider), Some(model)) = (p["provider"].as_str(), p["model"].as_str())
                {
                    self.routed = Some(format!("{provider}/{model}"));
                }
            }
            "model.selected" if p["by"] == "codemax" => {
                let model = match (p["provider"].as_str(), p["model"].as_str()) {
                    (Some(provider), Some(model)) => Some(format!("{provider}/{model}")),
                    _ => None,
                };
                self.codemax = match model {
                    None => Driver::Mode,
                    Some(m) if p["purpose"] == "review" => Driver::Reviewing(m),
                    Some(m) => Driver::TookOver(m),
                };
            }
            "codemax.escalated" => {
                let signal = p["signal"].as_str().unwrap_or("stuck");
                let evidence = evidence_line(&p["evidence"]);
                let mut line = format!("Handed to the plan model · {signal}");
                if !evidence.is_empty() {
                    line.push_str(": ");
                    line.push_str(&evidence);
                }
                self.items().push(Item::Codemax(line));
            }
            "codemax.delegated" => {
                let first = p["instructions"]
                    .as_str()
                    .and_then(|i| i.lines().find(|l| !l.trim().is_empty()))
                    .unwrap_or("");
                self.items().push(Item::Codemax(format!(
                    "Handed back to the implement model · {}",
                    clip(first.trim(), 160)
                )));
            }
            "codemax.reviewed" => {
                let verdict = p["verdict"].as_str().unwrap_or("no verdict");
                let findings = p["findings"].as_array().map_or(0, Vec::len);
                let mut line = format!(
                    "Review {} of {} · {verdict}",
                    p["round"].as_u64().unwrap_or(1),
                    p["of"].as_u64().unwrap_or(1)
                );
                if findings > 0 {
                    line.push_str(&format!(
                        " · {findings} finding{}",
                        if findings == 1 { "" } else { "s" }
                    ));
                }
                self.items().push(Item::Codemax(line));
            }
            "todo.updated" => {
                self.todos = p["todos"]
                    .as_array()
                    .map(|a| a.iter().map(TodoItem::parse).collect())
                    .unwrap_or_default();
            }
            "ui.view.updated" => {
                let key = (
                    str_of(&p["plugin"]).unwrap_or_default(),
                    str_of(&p["view"]).unwrap_or_default(),
                );
                self.view_meta.insert(
                    key.clone(),
                    ViewMeta {
                        region: Region::parse(p["region"].as_str()),
                        title: str_of(&p["title"]).unwrap_or_else(|| key.1.clone()),
                    },
                );
                self.view_seq.insert(key.clone(), event.seq);
                self.stale_views.remove(&key);
                self.views
                    .insert(key, pdh_protocol::view::Node::parse(&p["tree"]));
            }
            // A patch on the view's last tree (ADR 0042, decision 7). One
            // that doesn't fit (a missed base, an unknown id) leaves the
            // tree as it was and marks the view stale.
            "ui.view.patched" => {
                let key = (
                    str_of(&p["plugin"]).unwrap_or_default(),
                    str_of(&p["view"]).unwrap_or_default(),
                );
                let fits = self.view_seq.get(&key).copied() == p["base"].as_u64();
                let applied = fits
                    && match (
                        self.views.get(&key).cloned(),
                        pdh_protocol::view_patch::ops_of(p),
                    ) {
                        (Some(mut tree), Some(ops)) => {
                            let ok = pdh_protocol::view_patch::apply(&mut tree, &ops).is_ok();
                            if ok {
                                self.views.insert(key.clone(), tree);
                            }
                            ok
                        }
                        _ => false,
                    };
                if applied {
                    self.view_seq.insert(key, event.seq);
                } else {
                    self.stale_views.insert(key);
                }
            }
            "plugin.reloaded" => self.plugin_log.push((
                event.seq,
                format!(
                    "reloaded slot {}: {} → {} ({})",
                    p["slot"].as_str().unwrap_or("?"),
                    p["previous"].as_str().unwrap_or("?"),
                    p["plugin"].as_str().unwrap_or("?"),
                    p["state"].as_str().unwrap_or("?")
                ),
            )),
            "plugin.mounted"
            | "plugin.unmounted"
            | "plugin.failed"
            | "plugin.reload.failed"
            | "plugin.slot.removed"
            | "profile.changed"
            | "profile.reload.failed" => {
                let who = p["plugin"]
                    .as_str()
                    .or_else(|| p["id"].as_str())
                    .unwrap_or("");
                let mut line = format!("{} {who}", event.topic);
                if let Some(error) = p["error"].as_str() {
                    line.push_str(": ");
                    line.push_str(error);
                }
                if let Some(hash) = p["artifact_hash"].as_str() {
                    line.push_str(&format!(" [{}]", &hash[..hash.len().min(12)]));
                }
                self.plugin_log
                    .push((event.seq, line.trim_end().to_owned()));
            }
            _ => {}
        }
        true
    }

    /// The current turn's items (a turn 0 holds anything before the first
    /// user message).
    fn items(&mut self) -> &mut Vec<Item> {
        if self.turns.is_empty() {
            self.turns.push(Turn {
                number: 0,
                user: String::new(),
                images: 0,
                items: Vec::new(),
                status: TurnStatus::Finished,
                started: DateTime::<Utc>::MIN_UTC,
                finished: None,
                seq: 0,
            });
        }
        let last = self.turns.len() - 1;
        &mut self.turns[last].items
    }

    fn streaming_text(&mut self) -> Option<&mut Item> {
        self.items().iter_mut().rev().find(|i| {
            matches!(
                i,
                Item::Text {
                    streaming: true,
                    ..
                }
            )
        })
    }

    fn call(&mut self, call_id: &Value) -> Option<&mut ToolCall> {
        let (t, i, child) = *self.calls.get(call_id.as_str()?)?;
        match self.turns.get_mut(t)?.items.get_mut(i)? {
            Item::Tool(call) => match child {
                None => Some(call),
                Some(c) => call.children.get_mut(c),
            },
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use serde_json::json;

    /// A `todo.updated` event at `seq`, built from the sample session's first event.
    fn todo_event(seq: u64, todos: Value) -> Event {
        let text = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/sessions/phase3-mock/session.jsonl"),
        )
        .unwrap();
        let mut e: Event = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        e.seq = seq;
        e.topic = "todo.updated".into();
        e.payload = json!({ "todos": todos });
        e
    }

    /// ADR 0042: patches apply on their base; a client that missed one
    /// leaves the view as it was, marks it stale (to `ui.resync`), and the
    /// whole tree that follows makes it right again.
    #[test]
    fn a_missed_view_patch_marks_the_view_stale_until_a_whole_tree() {
        use pdh_protocol::view::Node;
        use pdh_protocol::view_patch::diff;
        let tree = |n: usize| {
            let rows: Vec<Value> = (0..n)
                .map(|i| json!({ "type": "entry", "id": format!("r{i}"), "tag": "T", "text": format!("row {i}") }))
                .collect();
            json!({ "type": "scroll", "id": "steps", "children": rows })
        };
        let ops = |a: usize, b: usize| {
            serde_json::to_value(diff(&Node::parse(&tree(a)), &Node::parse(&tree(b))).unwrap())
                .unwrap()
        };
        let ev = |seq: u64, topic: &str, extra: Value| {
            let mut e = todo_event(seq, json!([]));
            e.topic = topic.into();
            e.payload = json!({ "plugin": "p", "view": "v" });
            if let (Some(m), Value::Object(x)) = (e.payload.as_object_mut(), extra) {
                m.extend(x);
            }
            e
        };
        let key = ("p".to_owned(), "v".to_owned());
        let mut t = Transcript::default();
        t.apply(&ev(1, "ui.view.updated", json!({ "tree": tree(1) })));
        t.apply(&ev(
            2,
            "ui.view.patched",
            json!({ "base": 1, "ops": ops(1, 2) }),
        ));
        assert_eq!(t.views[&key], Node::parse(&tree(2)));
        assert!(t.take_stale_views().is_empty());
        // Seq 3 is lost; seq 4 patches on it and doesn't fit.
        t.apply(&ev(
            4,
            "ui.view.patched",
            json!({ "base": 3, "ops": ops(3, 4) }),
        ));
        assert_eq!(t.views[&key], Node::parse(&tree(2)), "left as it was");
        assert_eq!(t.take_stale_views(), vec![key.clone()]);
        // The resync's whole tree, then patches on it again.
        t.apply(&ev(5, "ui.view.updated", json!({ "tree": tree(4) })));
        t.apply(&ev(
            6,
            "ui.view.patched",
            json!({ "base": 5, "ops": ops(4, 6) }),
        ));
        assert_eq!(t.views[&key], Node::parse(&tree(6)));
        assert!(t.take_stale_views().is_empty());
    }

    #[test]
    fn todo_updated_folds_and_replaces_the_list() {
        let mut t = Transcript::default();
        t.apply(&todo_event(
            1,
            json!([
                { "content": "Read", "active_form": "Reading", "status": "completed" },
                { "content": "Test", "active_form": "Testing", "status": "in_progress" },
                { "content": "Commit", "status": "pending" },
            ]),
        ));
        assert_eq!(
            t.todos,
            [
                TodoItem {
                    content: "Read".into(),
                    active_form: "Reading".into(),
                    status: TodoStatus::Completed
                },
                TodoItem {
                    content: "Test".into(),
                    active_form: "Testing".into(),
                    status: TodoStatus::InProgress
                },
                TodoItem {
                    content: "Commit".into(),
                    active_form: "Commit".into(),
                    status: TodoStatus::Pending
                },
            ]
        );
        t.apply(&todo_event(
            2,
            json!([{ "content": "Only", "status": "completed" }]),
        ));
        assert_eq!(t.todos.len(), 1);
        assert_eq!(t.todos[0].content, "Only");
        assert_eq!(t.todos[0].status, TodoStatus::Completed);
    }

    #[test]
    fn would_apply_agrees_with_apply() {
        let mut t = Transcript::default();
        let e1 = todo_event(1, json!([]));
        let e2 = todo_event(2, json!([]));
        let e3 = todo_event(3, json!([]));
        // Nothing applied yet: any event applies.
        assert!(t.would_apply(&e1));
        // The applied event is a duplicate now; an older one is too.
        assert!(t.apply(&e1));
        assert!(!t.would_apply(&e1));
        let e0 = todo_event(0, json!([]));
        assert!(!t.would_apply(&e0));
        // A newer event applies, and `apply` agrees with the helper.
        assert!(t.would_apply(&e2));
        assert!(t.apply(&e2));
        assert!(t.apply(&e3));
        assert!(!t.would_apply(&e2), "e2 is now a duplicate");
        assert!(!t.would_apply(&e3), "e3 is now a duplicate");
        assert!(!t.apply(&e3), "apply agrees with would_apply");
        assert!(t.would_apply(&todo_event(4, json!([]))));
    }
}
