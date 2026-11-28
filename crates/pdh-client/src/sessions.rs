//! What clients derive from the session list and the live transcripts:
//! activity, the subagent tree, which approval to show, titles, the agent
//! and model a session is on, and when to notify. Shared so the TUI and the
//! native client behave the same.

use std::collections::{BTreeSet, HashMap, HashSet};

use pdh_protocol::{Event, SessionInfo, SessionState};

use crate::{Approval, Transcript, TurnStatus};

/// What a session is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Running,
    /// A turn is waiting on an approval.
    Waiting,
    Idle,
    Failed,
    Stopped,
}

/// What `session` is doing: from its live transcript when attached, else
/// from the daemon's session list.
pub fn activity(
    sessions: &[SessionInfo],
    transcripts: &HashMap<String, Transcript>,
    session: &str,
) -> Activity {
    if let Some(t) = transcripts.get(session)
        && let Some(turn) = t.turns.last()
    {
        return match turn.status {
            TurnStatus::Running if !t.pending.is_empty() => Activity::Waiting,
            TurnStatus::Running => Activity::Running,
            TurnStatus::Failed(_) => Activity::Failed,
            TurnStatus::Finished | TurnStatus::Cancelled | TurnStatus::Incomplete(_) => {
                Activity::Idle
            }
        };
    }
    match sessions
        .iter()
        .find(|s| s.session_id == session)
        .map(|s| s.state)
    {
        Some(SessionState::Running) => Activity::Running,
        Some(SessionState::Waiting) => Activity::Waiting,
        Some(SessionState::Idle) => Activity::Idle,
        _ => Activity::Stopped,
    }
}

/// Whether `session` is an `agent.run` child (at any depth) of `ancestor`.
pub fn descends_from(sessions: &[SessionInfo], session: &str, ancestor: &str) -> bool {
    let mut id = session;
    for _ in 0..8 {
        match sessions
            .iter()
            .find(|x| x.session_id == id)
            .and_then(|x| x.parent.as_deref())
        {
            Some(p) if p == ancestor => return true,
            Some(p) => id = p,
            None => return false,
        }
    }
    false
}

/// The approval to show and the session asking it: `current` first, then
/// its subagent sessions (any depth), whose turns it is waiting on.
/// Approvals in `deferred` (put off by the user) are skipped.
pub fn approval_in<'a>(
    sessions: &'a [SessionInfo],
    transcripts: &'a HashMap<String, Transcript>,
    current: &'a str,
    deferred: &BTreeSet<String>,
) -> Option<(&'a str, &'a Approval)> {
    std::iter::once(current)
        .chain(
            sessions
                .iter()
                .filter(|s| descends_from(sessions, &s.session_id, current))
                .map(|s| s.session_id.as_str()),
        )
        .find_map(|id| {
            let a = transcripts
                .get(id)?
                .pending
                .values()
                .find(|a| !deferred.contains(&a.call_id))?;
            Some((id, a))
        })
}

/// The subagent sessions of `current` (any depth) that are still working.
pub fn busy_subagents<'a>(
    sessions: &'a [SessionInfo],
    transcripts: &HashMap<String, Transcript>,
    current: &str,
) -> Vec<&'a SessionInfo> {
    sessions
        .iter()
        .filter(|s| descends_from(sessions, &s.session_id, current))
        .filter(|s| {
            matches!(
                activity(sessions, transcripts, &s.session_id),
                Activity::Running | Activity::Waiting
            )
        })
        .collect()
}

/// The last 8 characters of a session id.
pub fn short(id: &str) -> String {
    let n = id.chars().count();
    id.chars().skip(n.saturating_sub(8)).collect()
}

/// A session's title, or its short id.
pub fn title_of(sessions: &[SessionInfo], session: &str) -> String {
    sessions
        .iter()
        .find(|s| s.session_id == session)
        .and_then(|s| s.title.clone())
        .unwrap_or_else(|| short(session))
}

/// Orders sessions so each subagent session follows its parent (and its
/// siblings), keeping the given order otherwise.
pub fn nest(list: Vec<SessionInfo>) -> Vec<SessionInfo> {
    let ids: HashSet<String> = list.iter().map(|s| s.session_id.clone()).collect();
    let is_root = |s: &SessionInfo| s.parent.as_ref().is_none_or(|p| !ids.contains(p));
    let mut out = Vec::with_capacity(list.len());
    fn visit(
        id: &str,
        list: &[SessionInfo],
        out: &mut Vec<SessionInfo>,
        seen: &mut HashSet<String>,
    ) {
        for child in list.iter().filter(|c| c.parent.as_deref() == Some(id)) {
            if seen.insert(child.session_id.clone()) {
                out.push(child.clone());
                visit(&child.session_id, list, out, seen);
            }
        }
    }
    let mut seen = HashSet::new();
    for root in list.iter().filter(|s| is_root(s)) {
        if seen.insert(root.session_id.clone()) {
            out.push(root.clone());
            visit(&root.session_id, &list, &mut out, &mut seen);
        }
    }
    // Anything left (a parent cycle) goes last rather than vanishing.
    out.extend(list.into_iter().filter(|s| !seen.contains(&s.session_id)));
    out
}

/// How deep a session is nested under parents present in `list`.
/// How many subagent sessions (any depth) `id` has.
pub fn descendants(list: &[SessionInfo], id: &str) -> usize {
    list.iter()
        .filter(|s| descends_from(list, &s.session_id, id))
        .count()
}

/// Whether `s` sits under a parent (at any depth) that is folded: only the
/// sessions in `open` show their subagents.
pub fn folded_away(
    list: &[SessionInfo],
    s: &SessionInfo,
    open: &std::collections::BTreeSet<String>,
) -> bool {
    let mut parent = s.parent.clone();
    for _ in 0..8 {
        let Some(p) = parent else { return false };
        let Some(x) = list.iter().find(|x| x.session_id == p) else {
            return false;
        };
        if !open.contains(&p) {
            return true;
        }
        parent = x.parent.clone();
    }
    false
}

pub fn depth(list: &[SessionInfo], s: &SessionInfo) -> usize {
    let mut depth = 0;
    let mut parent = s.parent.clone();
    while let Some(p) = parent.filter(|_| depth < 8) {
        match list.iter().find(|x| x.session_id == p) {
            Some(x) => {
                depth += 1;
                parent = x.parent.clone();
            }
            None => break,
        }
    }
    depth
}

/// The agent or model an event says a session is now on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Label {
    Agent(String),
    /// `provider/model`.
    Model(String),
    /// The session's settings changed (`session.settings.changed`).
    Settings(SessionSettings),
}

/// What `session.settings.changed` says: mode (`ask`, `auto`, `plan`),
/// patch files and agent.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionSettings {
    pub mode: String,
    pub patches: Vec<String>,
    pub agent: String,
    /// Codemax (ADR 0025): plan on the plan model, implement on the
    /// implement model.
    pub codemax: bool,
    /// Code mode (ADR 0030): the agent batches tool calls in `code.run`.
    pub code_mode: bool,
}

impl SessionSettings {
    /// From settings JSON: a `session.settings.changed` payload, or what
    /// `session.configure` / `session.mode_submit` answer.
    pub fn from_json(p: &serde_json::Value) -> Self {
        Self {
            mode: p["mode"].as_str().unwrap_or("ask").to_owned(),
            patches: p["patches"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
            agent: p["agent"].as_str().unwrap_or("default").to_owned(),
            codemax: p["codemax"] == true,
            code_mode: p["code_mode"] == true,
        }
    }
}

/// Whether a command or UI button result asks the client for something
/// (`submit`, `insert`, `note`, `action`, or a list of those); other
/// results (a button's `{}`) are ignored.
pub fn is_command_result(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Array(list) => list.iter().any(is_command_result),
        serde_json::Value::Object(o) => ["submit", "insert", "note", "action"]
            .iter()
            .any(|k| o.contains_key(*k)),
        _ => false,
    }
}

/// The mode after `mode` when cycling (Shift-Tab): ask → auto → plan → ask.
pub fn next_mode(mode: &str) -> &'static str {
    match mode {
        "ask" => "auto",
        "auto" => "plan",
        _ => "ask",
    }
}

/// Reads [`Label`]s from `agent.switched`, `session.started`,
/// `model.routed` and `session.settings.changed`.
pub fn label(event: &Event) -> Option<Label> {
    let p = &event.payload;
    match event.topic.as_str() {
        "agent.switched" => p["to"].as_str().map(|a| Label::Agent(a.to_owned())),
        "session.started" => p["agent"].as_str().map(|a| Label::Agent(a.to_owned())),
        "session.settings.changed" => Some(Label::Settings(SessionSettings::from_json(p))),
        "model.routed" => Some(Label::Model(format!(
            "{}/{}",
            p["provider"].as_str().unwrap_or("?"),
            p["model"].as_str().unwrap_or("?")
        ))),
        _ => None,
    }
}

/// How a turn ended, from a `session.turn.*` event: `Some(failed)`.
pub fn turn_ended(event: &Event) -> Option<bool> {
    match event.topic.as_str() {
        "session.turn.finished" => Some(false),
        "session.turn.failed" | "session.turn.incomplete" => Some(true),
        _ => None,
    }
}

/// The desktop notification an event deserves, if the user is not
/// `watching` the session it happened in.
pub fn notification(event: &Event, title: &str, watching: bool) -> Option<String> {
    if watching {
        return None;
    }
    match event.topic.as_str() {
        "tool.call.approval.requested" => Some(format!(
            "{title}: approve {}?",
            event.payload["name"].as_str().unwrap_or("a tool")
        )),
        "session.turn.finished" => Some(format!("{title}: turn finished")),
        "session.turn.incomplete" => Some(format!("{title}: turn stopped without a final answer")),
        "session.turn.failed" => Some(format!("{title}: turn failed")),
        _ => None,
    }
}
