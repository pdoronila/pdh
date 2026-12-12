//! The Program Status Protocol (OSC 7501, rev 0.4) for the TUI (ADR 0044):
//! what the sessions are doing, reported to the terminal, which may show
//! it (Rex does: tab headers and the session picker). Terminals that don't
//! know the sequence ignore it.
//!
//! The root record follows the session on screen; one child record
//! (`s/<short id>`) per other session that is working or waiting.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use base64::Engine;
use pdh_client::{Item, Transcript, TurnStatus};

use crate::app::{Activity, App};

/// `app=` on every record.
const APP: &str = "pdh";
/// The spec's limits on decoded text.
const MSG_MAX: usize = 2048;
const TITLE_MAX: usize = 192;
/// Terminals must keep at least 64 records; the root takes one.
const CHILDREN_MAX: usize = 63;
/// Reports go out at most this often (changes in between wait for the
/// next update).
const MIN_GAP: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Permission,
    Question,
    Auth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Working,
    Done,
    Blocked(Kind),
    Error,
}

/// One record: `id` `None` is the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub id: Option<String>,
    pub state: State,
    pub title: Option<String>,
    pub msg: Option<String>,
}

/// The OSC 7501 sequence that sets `r`.
pub fn report(r: &Record) -> String {
    let (state, kind) = match r.state {
        State::Idle => ("idle", None),
        State::Working => ("working", None),
        State::Done => ("done", None),
        State::Error => ("error", None),
        State::Blocked(k) => (
            "blocked",
            Some(match k {
                Kind::Permission => "permission",
                Kind::Question => "question",
                Kind::Auth => "auth",
            }),
        ),
    };
    let mut pairs = vec![format!("state={state}"), format!("app={APP}")];
    if let Some(id) = &r.id {
        pairs.push(format!("id={id}"));
    }
    if let Some(k) = kind {
        pairs.push(format!("kind={k}"));
    }
    if let Some(t) = r.title.as_deref().and_then(|t| text(t, TITLE_MAX)) {
        pairs.push(format!("title={t}"));
    }
    if let Some(m) = r.msg.as_deref().and_then(|m| text(m, MSG_MAX)) {
        pairs.push(format!("msg={m}"));
    }
    format!("\x1b]7501;{}\x1b\\", pairs.join(":"))
}

/// The sequence that removes record `id` and those beneath it; `None`
/// removes every record.
pub fn clear(id: Option<&str>) -> String {
    match id {
        Some(id) => format!("\x1b]7501;state=clear:id={id}\x1b\\"),
        None => "\x1b]7501;state=clear\x1b\\".to_owned(),
    }
}

/// Free text as the spec wants it: one line, no control characters, at
/// most `max` bytes (cut at a character boundary), base64. `None` when
/// nothing is left.
fn text(s: &str, max: usize) -> Option<String> {
    let clean: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let clean = clean.trim();
    if clean.is_empty() {
        return None;
    }
    let mut end = clean.len().min(max);
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    Some(base64::engine::general_purpose::STANDARD.encode(&clean[..end]))
}

/// An id segment: `[A-Za-z0-9_.+-]{1,32}`.
fn segment(s: &str) -> String {
    let seg: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-'))
        .take(32)
        .collect();
    if seg.is_empty() { "x".into() } else { seg }
}

/// What a waiting session waits for, and the line to show.
fn blocked(t: &Transcript) -> (Kind, String) {
    let Some(a) = t.pending.values().min_by_key(|a| a.seq) else {
        return (Kind::Permission, "waiting for you".into());
    };
    match a.name.as_str() {
        "loop.continue" => (Kind::Question, "Continue past the step limit?".into()),
        "plan.submit" => (Kind::Question, "Plan ready for review".into()),
        name => {
            let target = ["command", "path", "url", "script"]
                .iter()
                .find_map(|k| a.input[*k].as_str())
                .map(|s| format!(": {}", s.lines().next().unwrap_or_default()));
            (
                Kind::Permission,
                format!("{name}{}", target.unwrap_or_default()),
            )
        }
    }
}

/// Whether a turn failed for want of a key or a login (a provider's 401,
/// `claude -p` not logged in): the user has to act, as for `blocked`.
fn needs_auth(error: &str) -> bool {
    let e = error.to_lowercase();
    [
        "api key",
        "api_key",
        "unauthorized",
        "401",
        "not logged in",
        "auth login",
        "authentication",
    ]
    .iter()
    .any(|k| e.contains(k))
}

/// What a running turn is doing: the running call's tool, else thinking.
fn working(t: &Transcript) -> String {
    t.turns
        .last()
        .and_then(|turn| {
            turn.items.iter().rev().find_map(|i| match i {
                Item::Tool(c) if c.status.is_none() => Some(c.name.clone()),
                _ => None,
            })
        })
        .unwrap_or_else(|| "thinking".into())
}

/// The last turn's last line of text, for `done`.
fn last_line(t: &Transcript) -> Option<String> {
    t.turns.last()?.items.iter().rev().find_map(|i| match i {
        Item::Text { text, .. } => text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .map(str::to_owned),
        _ => None,
    })
}

/// The record for `session` (`id` set by the caller).
fn record_of(app: &App, session: &str) -> Record {
    let t = app.ctl.transcripts.get(session);
    let (state, msg) = match (app.activity(session), t) {
        (Activity::Waiting, Some(t)) => {
            let (kind, msg) = blocked(t);
            (State::Blocked(kind), Some(msg))
        }
        (Activity::Waiting, None) => (State::Blocked(Kind::Permission), None),
        (Activity::Running, t) => (State::Working, t.map(working)),
        (Activity::Failed, t) => {
            let error = t.and_then(|t| match &t.turns.last()?.status {
                TurnStatus::Failed(e) => Some(e.clone()),
                _ => None,
            });
            let state = if error.as_deref().is_some_and(needs_auth) {
                State::Blocked(Kind::Auth)
            } else {
                State::Error
            };
            (state, error)
        }
        (Activity::Idle | Activity::Stopped, _) => (State::Idle, None),
    };
    Record {
        id: None,
        state,
        title: Some(app.title_of(session)),
        msg,
    }
}

/// Which records a TUI reports (ADR 0044, decision 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// None (`--no-status`, view and log panes).
    Off,
    /// The session shown and the others busy: the whole TUI.
    All,
    /// The session shown: the chat pane.
    Root,
    /// The others busy: the sidebar pane.
    Children,
}

/// Every record `scope` reports now. `done` turns an idle root into `done`
/// (its turn finished while the terminal was not focused).
pub fn records(app: &App, done: bool, scope: Scope) -> Vec<Record> {
    let mut out = Vec::new();
    let current = app.current.as_deref();
    let (root, children) = match scope {
        Scope::Off => return out,
        Scope::All => (true, true),
        Scope::Root => (true, false),
        Scope::Children => (false, true),
    };
    match current {
        _ if !root => {}
        Some(cur) => {
            let mut root = record_of(app, cur);
            if done && root.state == State::Idle {
                root.state = State::Done;
                root.msg = app.ctl.transcripts.get(cur).and_then(last_line);
            }
            out.push(root);
        }
        None => out.push(Record {
            id: None,
            state: State::Idle,
            title: None,
            msg: None,
        }),
    }
    for s in app.ctl.sessions.iter().filter(|_| children) {
        let id = s.session_id.as_str();
        // The sidebar's children cover every session, the shown one too.
        if (root && Some(id) == current) || Some(id) == app.global.as_deref() {
            continue;
        }
        if !matches!(app.activity(id), Activity::Running | Activity::Waiting) {
            continue;
        }
        let mut r = record_of(app, id);
        r.id = Some(format!("s/{}", segment(&pdh_client::sessions::short(id))));
        out.push(r);
        if out.len() > CHILDREN_MAX {
            break;
        }
    }
    out
}

/// Sends records as they change.
pub struct Reporter {
    scope: Scope,
    sent: BTreeMap<Option<String>, Record>,
    last: Option<Instant>,
    /// The session the root followed, and whether its turn was running.
    root: Option<(String, bool)>,
    done: bool,
}

impl Reporter {
    pub fn new(scope: Scope) -> Self {
        Self {
            scope,
            sent: BTreeMap::new(),
            last: None,
            root: None,
            done: false,
        }
    }

    /// The bytes to write now, if anything changed (and the last report
    /// is at least `MIN_GAP` old).
    pub fn update(&mut self, app: &App, now: Instant) -> Option<String> {
        if self.scope == Scope::Off {
            return None;
        }
        self.track_done(app);
        if self.last.is_some_and(|t| now.duration_since(t) < MIN_GAP) {
            return None;
        }
        let want: BTreeMap<Option<String>, Record> = records(app, self.done, self.scope)
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect();
        let mut out = String::new();
        for id in self.sent.keys() {
            if let Some(id) = id
                && !want.contains_key(&Some(id.clone()))
            {
                out.push_str(&clear(Some(id)));
            }
        }
        for (id, r) in &want {
            if self.sent.get(id) != Some(r) {
                out.push_str(&report(r));
            }
        }
        if out.is_empty() {
            return None;
        }
        self.sent = want;
        self.last = Some(now);
        Some(out)
    }

    /// The bytes that remove every record (on exit).
    pub fn finish(&mut self) -> Option<String> {
        if self.scope == Scope::Off || self.sent.is_empty() {
            return None;
        }
        self.sent.clear();
        Some(clear(None))
    }

    /// A turn that ends while the terminal is not focused leaves `done`
    /// until the terminal is focused or another session is shown.
    fn track_done(&mut self, app: &App) {
        let Some(cur) = app.current.clone() else {
            self.root = None;
            self.done = false;
            return;
        };
        let busy = matches!(app.activity(&cur), Activity::Running | Activity::Waiting);
        match &self.root {
            Some((id, was_busy)) if *id == cur => {
                if *was_busy && !busy && !app.focused {
                    self.done = true;
                }
            }
            _ => self.done = false,
        }
        if app.focused || busy {
            self.done = false;
        }
        self.root = Some((cur, busy));
    }
}

// ---- OSC 7577: the Program Resume Protocol ---------------------------

/// The OSC 7577 sequence that tells the terminal how to start this program
/// again: `argv` (the program first, an absolute path), `cwd`, signed with
/// the terminal's `OSC7577_TOKEN`. `time` is seconds since the epoch.
pub fn resume(argv: &[String], cwd: &str, pid: u32, time: u64, token: &str) -> String {
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
    let argv: Vec<String> = argv.iter().map(|a| b64(a)).collect();
    signed(
        &format!(
            "pid={pid}:time={time}:argv={}:cwd={}",
            argv.join(","),
            b64(cwd)
        ),
        token,
    )
}

/// The OSC 7577 sequence that removes this program's record.
pub fn resume_clear(pid: u32, time: u64, token: &str) -> String {
    signed(&format!("pid={pid}:time={time}:clear=1"), token)
}

/// `body:mac=<sha256(body + ":" + token)>` in an OSC 7577.
fn signed(body: &str, token: &str) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(body.as_bytes());
    h.update(b":");
    h.update(token.as_bytes());
    let mac: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("\x1b]7577;{body}:mac={mac}\x1b\\")
}

/// Whether an argument can be reported: no control characters.
pub fn reportable(arg: &str) -> bool {
    !arg.chars().any(char::is_control)
}

/// A title for the terminal (OSC 2), one clean line.
pub fn title(text: &str) -> String {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(120)
        .collect();
    format!("\x1b]2;{clean}\x1b\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_match_the_spec_examples() {
        // The spec's brew example: "Installing updates".
        let r = Record {
            id: None,
            state: State::Working,
            title: None,
            msg: Some("Installing updates".into()),
        };
        assert_eq!(
            report(&r),
            "\x1b]7501;state=working:app=pdh:msg=SW5zdGFsbGluZyB1cGRhdGVz\x1b\\"
        );
        let r = Record {
            id: Some("s/eu-west".into()),
            state: State::Blocked(Kind::Permission),
            title: Some("EU West".into()),
            msg: None,
        };
        assert_eq!(
            report(&r),
            "\x1b]7501;state=blocked:app=pdh:id=s/eu-west:kind=permission:title=RVUgV2VzdA==\x1b\\"
        );
        assert_eq!(clear(Some("s/a")), "\x1b]7501;state=clear:id=s/a\x1b\\");
        assert_eq!(clear(None), "\x1b]7501;state=clear\x1b\\");
    }

    #[test]
    fn text_is_one_clean_line_within_the_limit() {
        let decode = |s: String| {
            String::from_utf8(base64::engine::general_purpose::STANDARD.decode(s).unwrap()).unwrap()
        };
        assert_eq!(decode(text("a\nb\tc", 100).unwrap()), "a b c");
        assert_eq!(text(" \n ", 100), None);
        // Cut at a character boundary: "é" is two bytes.
        assert_eq!(decode(text("aé", 2).unwrap()), "a");
        let long = "x".repeat(5000);
        assert_eq!(decode(text(&long, MSG_MAX).unwrap()).len(), MSG_MAX);
    }

    #[test]
    fn key_and_login_failures_ask_for_auth() {
        assert!(needs_auth("anthropic: 401 Unauthorized"));
        assert!(needs_auth(
            "claude -p: Not logged in · run claude auth login"
        ));
        assert!(needs_auth("missing API key ANTHROPIC_API_KEY"));
        assert!(!needs_auth("shell.exec failed: exit 1"));
    }

    #[test]
    fn resume_reports_are_signed_as_the_spec_says() {
        // The spec's example: the mac of `pid=74877:time=1795543200:clear=1`
        // with the token `dummy-token-replace-me`.
        assert_eq!(
            resume_clear(74877, 1_795_543_200, "dummy-token-replace-me"),
            "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=\
             c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
        // The spec's argv: "nvim", "-S", "/home/user/.local/state/nvim/sessions/8f2c1d.vim".
        let r = resume(
            &[
                "nvim".into(),
                "-S".into(),
                "/home/user/.local/state/nvim/sessions/8f2c1d.vim".into(),
            ],
            "/w",
            1,
            2,
            "t",
        );
        assert!(
            r.contains(":argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:cwd=L3c=:mac="),
            "{r}"
        );
        assert!(!reportable("a\nb"));
        assert_eq!(title("a\nb"), "\x1b]2;a b\x1b\\");
    }

    #[test]
    fn segments_keep_only_allowed_characters() {
        assert_eq!(segment("ab:c/d e"), "abcde");
        assert_eq!(segment("::"), "x");
        assert_eq!(segment(&"a".repeat(40)).len(), 32);
    }
}
