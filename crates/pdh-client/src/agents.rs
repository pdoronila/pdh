//! The Agents list (ADR 0023): every session doing work right now, wherever
//! it came from (a session you opened, an `agent.run` subagent, the main
//! session's delegation), with what it is doing, plus the ones that
//! finished in the last [`RECENT`]. Shared by the GUI and the TUI.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use pdh_protocol::SessionInfo;

use crate::Transcript;
use crate::sessions::{Activity, activity, title_of};

/// How long a finished agent stays listed.
pub const RECENT: Duration = Duration::minutes(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Working,
    /// Waiting for you (an approval).
    Waiting,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentRow {
    pub session_id: String,
    pub title: String,
    /// What started it: the parent session's title, or "Main".
    pub from: Option<String>,
    pub state: State,
    /// What it is doing now (`thinking`, a tool, …); for a finished one,
    /// `None`.
    pub doing: Option<String>,
    /// Working: when its turn started. Finished: when it ended.
    pub since: Option<DateTime<Utc>>,
}

/// The rows, working ones first (those waiting for you on top), then the
/// recently finished, newest first.
pub fn agents(
    sessions: &[SessionInfo],
    transcripts: &HashMap<String, Transcript>,
    now: DateTime<Utc>,
) -> Vec<AgentRow> {
    let mut rows: Vec<AgentRow> = sessions
        .iter()
        .filter_map(|s| row(sessions, transcripts, s, now))
        .collect();
    let rank = |r: &AgentRow| match r.state {
        State::Waiting => 0,
        State::Working => 1,
        State::Failed | State::Done => 2,
    };
    rows.sort_by(|a, b| {
        rank(a).cmp(&rank(b)).then_with(|| match rank(a) {
            // Finished: newest first. Working: longest running first.
            2 => b.since.cmp(&a.since),
            _ => a.since.cmp(&b.since),
        })
    });
    rows
}

fn row(
    sessions: &[SessionInfo],
    transcripts: &HashMap<String, Transcript>,
    s: &SessionInfo,
    now: DateTime<Utc>,
) -> Option<AgentRow> {
    let id = s.session_id.as_str();
    let live = transcripts.get(id);
    let (state, since) = match activity(sessions, transcripts, id) {
        Activity::Running => (State::Working, None),
        Activity::Waiting => (State::Waiting, None),
        _ => {
            let ended = s
                .ended
                .as_deref()
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&Utc))?;
            if now - ended > RECENT {
                return None;
            }
            let state = match s.outcome.as_deref() {
                Some("failed") => State::Failed,
                Some("finished") => State::Done,
                _ => return None,
            };
            (state, Some(ended))
        }
    };
    let working = matches!(state, State::Working | State::Waiting);
    let since = if working {
        live.and_then(|t| t.turns.last()).map(|t| t.started)
    } else {
        since
    };
    let doing = if !working {
        None
    } else if state == State::Waiting {
        live.and_then(|t| t.pending.values().next())
            .map(|a| format!("waiting for you: {}", a.name))
            .or_else(|| s.doing.clone())
    } else {
        s.doing.clone().or_else(|| Some("working".into()))
    };
    let from = match (&s.parent, &s.delegated_by) {
        (Some(p), _) => Some(title_of(sessions, p)),
        (None, Some(d)) => Some(
            if sessions.iter().any(|x| {
                x.session_id == *d && matches!(x.role.as_deref(), Some("main" | "main-previous"))
            }) {
                "Main".to_owned()
            } else {
                title_of(sessions, d)
            },
        ),
        _ => None,
    };
    let title = if s.role.as_deref() == Some("main") {
        "Main".to_owned()
    } else {
        title_of(sessions, id)
    };
    Some(AgentRow {
        session_id: id.to_owned(),
        title,
        from,
        state,
        doing,
        since,
    })
}

/// "42s", "3m", "1h 5m", "2d 2h", "2w 3d", "2mo": how long ago `since` was.
/// Weeks start at 14 days, so "13d 5h" is followed by "2w 0d"; months
/// (30 days each) start at 60 days, so "8w 3d" is followed by "2mo".
pub fn age(since: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let s = (now - since).num_seconds().max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h {}m", s / 3600, (s % 3600) / 60),
        86400..1_209_600 => format!("{}d {}h", s / 86400, (s % 86400) / 3600),
        1_209_600..5_184_000 => format!("{}w {}d", s / 604_800, (s % 604_800) / 86400),
        _ => format!("{}mo", s / 2_592_000),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use pdh_protocol::SessionState;

    fn info(id: &str, state: SessionState) -> SessionInfo {
        SessionInfo {
            session_id: id.into(),
            title: Some(format!("{id} title")),
            profile: None,
            workspace: None,
            state,
            head: None,
            updated: None,
            turns: 1,
            forked_from: None,
            parent: None,
            doing: None,
            ended: None,
            outcome: None,
            role: None,
            delegated_by: None,
        }
    }

    #[test]
    fn working_waiting_and_recently_finished_agents_with_where_they_came_from() {
        let now = DateTime::parse_from_rfc3339("2026-11-22T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut main = info("m", SessionState::Idle);
        main.role = Some("main".into());
        let mut build = info("b", SessionState::Running);
        build.doing = Some("shell.exec".into());
        build.delegated_by = Some("m".into());
        let mut sub = info("s", SessionState::Waiting);
        sub.parent = Some("b".into());
        sub.doing = Some("waiting for you: edit.apply".into());
        let mut done = info("d", SessionState::Idle);
        done.ended = Some("2026-11-22T11:55:00Z".into());
        done.outcome = Some("finished".into());
        let mut failed = info("f", SessionState::Stopped);
        failed.ended = Some("2026-11-22T11:58:00Z".into());
        failed.outcome = Some("failed".into());
        let mut old = info("o", SessionState::Idle);
        old.ended = Some("2026-11-22T11:40:00Z".into());
        old.outcome = Some("finished".into());
        let idle = info("i", SessionState::Idle);
        let list = vec![main, build, sub, done, failed, old, idle];
        let rows = agents(&list, &HashMap::new(), now);
        let summary: Vec<(&str, State, Option<&str>, Option<&str>)> = rows
            .iter()
            .map(|r| {
                (
                    r.session_id.as_str(),
                    r.state,
                    r.from.as_deref(),
                    r.doing.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "s",
                    State::Waiting,
                    Some("b title"),
                    Some("waiting for you: edit.apply")
                ),
                ("b", State::Working, Some("Main"), Some("shell.exec")),
                ("f", State::Failed, None, None),
                ("d", State::Done, None, None),
            ],
            "older than 10 minutes and idle ones are left out"
        );
        assert_eq!(age(rows[3].since.unwrap(), now), "5m");
        assert_eq!(age(now - Duration::seconds(3_900), now), "1h 5m");
    }

    #[test]
    fn age_shows_days_past_a_day() {
        let now = DateTime::parse_from_rfc3339("2026-11-22T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let ago = |d: Duration| age(now - d, now);
        assert_eq!(ago(Duration::seconds(42)), "42s");
        assert_eq!(ago(Duration::minutes(65)), "1h 5m");
        assert_eq!(ago(Duration::hours(23) + Duration::minutes(59)), "23h 59m");
        assert_eq!(ago(Duration::hours(24)), "1d 0h");
        assert_eq!(ago(Duration::hours(50)), "2d 2h");
    }

    #[test]
    fn age_shows_weeks_from_fourteen_days() {
        let now = DateTime::parse_from_rfc3339("2026-11-22T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let ago = |d: Duration| age(now - d, now);
        assert_eq!(ago(Duration::days(13)), "13d 0h");
        assert_eq!(ago(Duration::days(14) - Duration::seconds(1)), "13d 23h");
        assert_eq!(ago(Duration::days(14)), "2w 0d");
        assert_eq!(ago(Duration::days(20)), "2w 6d");
    }

    #[test]
    fn age_shows_months_from_sixty_days() {
        let now = DateTime::parse_from_rfc3339("2026-11-22T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let ago = |d: Duration| age(now - d, now);
        assert_eq!(ago(Duration::days(60) - Duration::seconds(1)), "8w 3d");
        assert_eq!(ago(Duration::days(60)), "2mo");
        assert_eq!(ago(Duration::days(89)), "2mo");
        assert_eq!(ago(Duration::days(90)), "3mo");
        assert_eq!(ago(Duration::days(400)), "13mo");
    }
}
