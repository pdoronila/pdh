//! What clients derive from the session list and the live transcripts:
//! activity, the subagent tree, which approval to show, titles, the agent
//! and model a session is on, and when to notify. Shared so the TUI and the
//! native client behave the same.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use pdh_protocol::{Event, SessionInfo, SessionState, WorkspaceInfo};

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

/// The sidebar's groups (ADR 0039): each workspace with its sessions, in
/// the workspaces' order (listed even when empty), then a `None` group
/// ("Other") for sessions in no workspace, left out when empty. Sessions
/// keep their order in `sessions` (pass it nested); a subagent session
/// goes where its top-level ancestor goes.
pub fn by_workspace(
    sessions: &[SessionInfo],
    workspaces: &[WorkspaceInfo],
) -> Vec<(Option<WorkspaceInfo>, Vec<SessionInfo>)> {
    let normal = |p: &std::path::Path| pdh_protocol::clean_path(p);
    let paths: Vec<std::path::PathBuf> = workspaces.iter().map(|w| normal(&w.path)).collect();
    let root = |s: &SessionInfo| -> SessionInfo {
        let mut at = s;
        for _ in 0..8 {
            match at
                .parent
                .as_deref()
                .and_then(|p| sessions.iter().find(|x| x.session_id == p))
            {
                Some(parent) => at = parent,
                None => break,
            }
        }
        at.clone()
    };
    let mut groups: Vec<Vec<SessionInfo>> = vec![Vec::new(); workspaces.len()];
    let mut other = Vec::new();
    for s in sessions {
        let at = root(s)
            .workspace
            .and_then(|w| paths.iter().position(|p| *p == normal(&w)));
        match at {
            Some(i) => groups[i].push(s.clone()),
            None => other.push(s.clone()),
        }
    }
    let mut out: Vec<(Option<WorkspaceInfo>, Vec<SessionInfo>)> =
        workspaces.iter().cloned().map(Some).zip(groups).collect();
    if !other.is_empty() {
        out.push((None, other));
    }
    out
}

/// The main session (ADR 0023).
pub fn main_of(sessions: &[SessionInfo]) -> Option<&SessionInfo> {
    sessions.iter().find(|s| s.role.as_deref() == Some("main"))
}

/// A row of the session list, as both clients show it.
#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    /// ◆ Main, on top; `None` until it was started once.
    Main(Option<SessionInfo>),
    /// A workspace's heading; `None` is Other (sessions in no workspace).
    Workspace {
        workspace: Option<WorkspaceInfo>,
        /// The rows under it when it is open.
        rows: usize,
        folded: bool,
    },
    Session {
        info: SessionInfo,
        depth: usize,
        /// Subagents (any depth) it can unfold, and whether it did.
        subagents: usize,
        open: bool,
    },
}

/// What a [`Row`] is of, however the list moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKey {
    Main,
    /// The folder; `None` is Other.
    Workspace(Option<PathBuf>),
    Session(String),
}

impl Row {
    pub fn key(&self) -> RowKey {
        match self {
            Row::Main(_) => RowKey::Main,
            Row::Workspace { workspace, .. } => {
                RowKey::Workspace(workspace.as_ref().map(|w| w.path.clone()))
            }
            Row::Session { info, .. } => RowKey::Session(info.session_id.clone()),
        }
    }
}

/// What is folded in the session list. Sessions hide their subagents until
/// opened; workspaces show theirs until collapsed (Other is the empty path).
#[derive(Debug, Clone, Copy)]
pub struct Folds<'a> {
    pub open_sessions: &'a BTreeSet<String>,
    pub collapsed: &'a BTreeSet<PathBuf>,
}

/// The session list (ADR 0039): Main, then each workspace with its sessions
/// and their unfolded subagents. `sessions` is [`nest`]ed.
pub fn rows(sessions: &[SessionInfo], workspaces: &[WorkspaceInfo], folds: Folds<'_>) -> Vec<Row> {
    let main = main_of(sessions);
    let by_id: HashMap<&str, &SessionInfo> = sessions
        .iter()
        .map(|s| (s.session_id.as_str(), s))
        .collect();
    // The listed sessions above `s`, the nearest first.
    let above = |s: &SessionInfo| {
        let mut ids = Vec::new();
        let mut at = s.parent.as_deref().and_then(|p| by_id.get(p));
        while let Some(p) = at.filter(|_| ids.len() < 8) {
            ids.push(p.session_id.as_str());
            at = p.parent.as_deref().and_then(|p| by_id.get(p));
        }
        ids
    };
    let mut below: HashMap<&str, usize> = HashMap::new();
    let mut depths: HashMap<&str, usize> = HashMap::new();
    let mut listed = Vec::new();
    for s in sessions {
        let parents = above(s);
        for p in &parents {
            *below.entry(p).or_default() += 1;
        }
        depths.insert(&s.session_id, parents.len());
        let shown = parents.iter().all(|p| folds.open_sessions.contains(*p));
        if shown && main.is_none_or(|m| m.session_id != s.session_id) {
            listed.push(s.clone());
        }
    }
    let mut out = vec![Row::Main(main.cloned())];
    for (workspace, group) in by_workspace(&listed, workspaces) {
        let key = workspace.as_ref().map(|w| w.path.clone());
        let folded = folds.collapsed.contains(&key.unwrap_or_default());
        out.push(Row::Workspace {
            workspace,
            rows: group.len(),
            folded,
        });
        if folded {
            continue;
        }
        out.extend(group.into_iter().map(|info| {
            let id = info.session_id.as_str();
            Row::Session {
                depth: depths.get(id).copied().unwrap_or(0),
                subagents: below.get(id).copied().unwrap_or(0),
                open: folds.open_sessions.contains(id),
                info,
            }
        }));
    }
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, ws: &str, parent: Option<&str>) -> SessionInfo {
        serde_json::from_value(serde_json::json!({
            "session_id": id,
            "workspace": ws,
            "state": "stopped",
            "turns": 0,
            "parent": parent,
        }))
        .unwrap()
    }

    fn workspace(name: &str, path: &str) -> WorkspaceInfo {
        WorkspaceInfo {
            name: name.into(),
            path: path.into(),
            added: String::new(),
            sessions: 0,
            active: 0,
        }
    }

    fn ids(group: &[SessionInfo]) -> Vec<&str> {
        group.iter().map(|s| s.session_id.as_str()).collect()
    }

    #[test]
    fn by_workspace_groups_in_workspace_order_and_keeps_nesting() {
        let sessions = nest(vec![
            session("a", "/p/app", None),
            session("b", "/p/lib/", None),
            // A subagent in its own worktree stays with its parent.
            session("a1", "/wt/sub", Some("a")),
            session("c", "/p/app", None),
        ]);
        let ws = [workspace("lib", "/p/lib"), workspace("app", "/p/app")];
        let groups = by_workspace(&sessions, &ws);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0.as_ref().map(|w| w.name.as_str()), Some("lib"));
        assert_eq!(ids(&groups[0].1), ["b"]);
        assert_eq!(ids(&groups[1].1), ["a", "a1", "c"]);
    }

    #[test]
    fn by_workspace_lists_empty_workspaces_and_trailing_other() {
        let sessions = vec![
            session("x", "/elsewhere", None),
            session("x1", "/p/app", Some("x")),
        ];
        let ws = [workspace("app", "/p/app"), workspace("empty", "/p/empty")];
        let groups = by_workspace(&sessions, &ws);
        assert_eq!(groups.len(), 3);
        assert!(groups[0].1.is_empty());
        assert!(groups[1].1.is_empty());
        assert!(groups[2].0.is_none());
        assert_eq!(ids(&groups[2].1), ["x", "x1"]);
    }

    #[test]
    fn by_workspace_matches_trailing_slash_dot_and_dotdot_paths() {
        let sessions = vec![
            session("a", "/p/app/", None),
            session("b", "/p/./app", None),
            session("c", "/p/x/../app", None),
        ];
        let groups = by_workspace(&sessions, &[workspace("app", "/p/app//")]);
        assert_eq!(groups.len(), 1);
        assert_eq!(ids(&groups[0].1), ["a", "b", "c"]);
    }

    #[test]
    fn by_workspace_omits_other_when_empty() {
        let sessions = vec![session("a", "/p/app", None)];
        let groups = by_workspace(&sessions, &[workspace("app", "/p/app")]);
        assert_eq!(groups.len(), 1);
        assert!(by_workspace(&[], &[]).is_empty());
    }
}
