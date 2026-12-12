//! Which sessions are open on this connection, and the messages on their
//! way to them (ADR 0045 phase 2).
//!
//! - **Opening** a session is a read of its log, then an attach that goes
//!   on from the read's end (ADR 0040). The one you look at opens at once;
//!   the others a few at a time.
//! - **One message per session is in flight.** The next goes out when the
//!   daemon answered, so they arrive in the order they were typed.
//! - **A message is sent twice only if it surely did not arrive**: the
//!   daemon refused it, or the request never left. When the connection goes
//!   before the answer nobody knows, and a person decides.
//! - **A connection has a number.** Answers to an older one's opens are
//!   dropped. A message's answer counts whenever it comes: until then
//!   nothing else goes to that session.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use pdh_protocol::{Image, SessionInfo, SessionState, When};

use super::{Controller, Effect, Now, Request, Shell, failed, status};
use crate::{Transcript, sessions};

/// Sessions opened at a time in the background.
const OPENS: usize = 4;

/// A request tied to one connection.
#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    /// The session's compact log, without resuming it.
    Read { conn: u64, session: String },
    /// Attaches, going on from `from_seq`.
    Attach {
        conn: u64,
        session: String,
        profile: Option<PathBuf>,
        from_seq: u64,
    },
    Submit {
        conn: u64,
        id: u64,
        session: String,
        text: String,
        images: Vec<Image>,
        when: When,
    },
}

/// Which sessions a client wants open ([`Controller::open_live`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct Scope<'a> {
    /// Every live session, for notifications; else only the current one.
    pub all: bool,
    /// A session that is only read (an archived one).
    pub skip: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    Reading,
    Attaching,
    Attached,
}

#[derive(Debug, Clone, Copy)]
struct Failure {
    count: u32,
    retry_at: Instant,
}

#[derive(Debug, Clone)]
struct Message {
    id: u64,
    session: String,
    text: String,
    images: Vec<Image>,
    when: When,
    /// Asked of the daemon, not answered yet.
    sending: bool,
    /// It had to wait for the session: "sent" is worth a word.
    waited: bool,
}

#[derive(Debug, Default)]
pub(super) struct Links {
    /// Counts connections; 0 before the first.
    conn: u64,
    up: bool,
    /// The session list came on this connection.
    listed: bool,
    open: HashMap<String, Link>,
    failures: HashMap<String, Failure>,
    /// Sessions to open in the background.
    queue: VecDeque<String>,
    /// In the order typed, over all sessions.
    outbox: Vec<Message>,
    next_id: u64,
    /// How many recent sessions to read ahead, once per connection.
    read_ahead: usize,
    ahead_done: bool,
    ahead: VecDeque<String>,
    reading_ahead: Option<String>,
}

impl Links {
    /// Nothing is open any more. Messages stay.
    fn reset(&mut self, up: bool) {
        self.up = up;
        self.listed = false;
        self.open.clear();
        self.failures.clear();
        self.queue.clear();
        self.ahead.clear();
        self.ahead_done = false;
        self.reading_ahead = None;
    }

    fn held(&self, session: &str) -> usize {
        self.outbox
            .iter()
            .filter(|m| m.session == session && !m.sending)
            .count()
    }

    /// Takes every message of `session` that is not in flight.
    fn take_held(&mut self, session: &str) -> Vec<Message> {
        let (held, rest) = std::mem::take(&mut self.outbox)
            .into_iter()
            .partition(|m| m.session == session && !m.sending);
        self.outbox = rest;
        held
    }

    fn take(&mut self, id: u64) -> Option<Message> {
        let i = self.outbox.iter().position(|m| m.id == id)?;
        Some(self.outbox.remove(i))
    }
}

/// How long a session whose attach failed waits for the next try.
pub(super) fn backoff(failures: u32) -> Duration {
    Duration::from_secs(match failures {
        0 | 1 => 5,
        2 => 10,
        3 => 20,
        4 => 40,
        _ => 60,
    })
}

/// "1 message", "3 messages".
fn count(n: usize) -> String {
    format!("{n} message{}", if n == 1 { "" } else { "s" })
}

/// Messages back to the composer, the oldest first.
fn give_back(messages: Vec<Message>) -> Option<Effect> {
    if messages.is_empty() {
        return None;
    }
    let mut texts = Vec::new();
    let mut images = Vec::new();
    for m in messages {
        if !m.text.trim().is_empty() {
            texts.push(m.text);
        }
        images.extend(m.images);
    }
    Some(Effect::Shell(Shell::GiveBack {
        text: texts.join("\n\n"),
        images,
    }))
}

fn quoted(messages: &[Message]) -> String {
    messages
        .iter()
        .map(|m| {
            let images = match m.images.len() {
                0 => String::new(),
                n => format!(" (with {n} image(s))"),
            };
            format!("> {}{images}", m.text.trim().replace('\n', "\n> "))
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

impl Controller {
    /// This connection's number, as [`Call`]s carry it.
    pub fn conn(&self) -> u64 {
        self.links.conn
    }

    /// Reads the `n` most recent sessions ahead (never attaching them) once
    /// the current one is open, so switching to them draws at once.
    pub fn set_read_ahead(&mut self, n: usize) {
        self.links.read_ahead = n;
    }

    /// Whether `session` is attached on this connection.
    pub fn attached(&self, session: &str) -> bool {
        self.links.open.get(session) == Some(&Link::Attached)
    }

    /// Whether `session` is on its way to being attached.
    pub fn opening(&self, session: &str) -> bool {
        self.links
            .open
            .get(session)
            .is_some_and(|l| *l != Link::Attached)
    }

    /// Messages of `session` not answered yet, in flight or held.
    pub fn unsent(&self, session: &str) -> Vec<&str> {
        self.links
            .outbox
            .iter()
            .filter(|m| m.session == session)
            .map(|m| m.text.as_str())
            .collect()
    }

    /// The daemon dropped this client from `session` (stopped, archived).
    pub fn detached(&mut self, session: &str) {
        self.links.open.remove(session);
    }

    pub(super) fn forget_link(&mut self, session: &str) {
        self.links.open.remove(session);
        self.links.failures.remove(session);
        self.links.queue.retain(|s| s != session);
        self.links.ahead.retain(|s| s != session);
        self.links
            .outbox
            .retain(|m| m.session != session || m.sending);
    }

    pub(super) fn connected(&mut self) {
        self.links.conn += 1;
        self.links.reset(true);
    }

    pub(super) fn disconnected(&mut self) {
        self.links.reset(false);
    }

    /// Opens what `scope` wants and is not open: call it with each session
    /// list the daemon answers.
    pub fn open_live(&mut self, scope: Scope<'_>, now: &Now<'_>) -> Vec<Effect> {
        let mut out = Vec::new();
        if !self.links.up {
            return out;
        }
        self.links.listed = true;
        out.extend(self.undeliverable(now));
        let due = |l: &Links, id: &str| {
            scope.skip != Some(id)
                && !l.open.contains_key(id)
                && l.failures.get(id).is_none_or(|f| f.retry_at <= now.at)
        };
        if let Some(current) = now.current
            && due(&self.links, current)
        {
            self.open(current, now, &mut out);
        }
        for s in now.sessions {
            let id = &s.session_id;
            // A message waiting for a stopped session resumes it.
            let wanted = scope.all && s.state != SessionState::Stopped || self.links.held(id) > 0;
            if wanted && due(&self.links, id) && !self.links.queue.contains(id) {
                self.links.queue.push_back(id.clone());
            }
        }
        self.open_queued(now, &mut out);
        self.start_read_ahead(now, &mut out);
        out
    }

    /// Messages for sessions that are no more: back to the person.
    fn undeliverable(&mut self, now: &Now<'_>) -> Vec<Effect> {
        let gone: Vec<String> = self
            .links
            .outbox
            .iter()
            .filter(|m| !m.sending && !self.links.open.contains_key(&m.session))
            .filter(|m| now.sessions.iter().all(|s| s.session_id != m.session))
            .map(|m| m.session.clone())
            .collect();
        let mut out = Vec::new();
        for session in gone {
            let held = self.links.take_held(&session);
            if held.is_empty() {
                continue;
            }
            if now.current == Some(&session) {
                out.extend(give_back(held));
                out.push(status("the session is gone: your message is back"));
            } else {
                out.extend(failed(format!(
                    "{} not sent: session {} is gone.\n\n{}",
                    count(held.len()),
                    sessions::short(&session),
                    quoted(&held)
                )));
            }
        }
        out
    }

    /// You look at `session`: open it now, whatever failed before.
    pub(super) fn look_at(&mut self, session: &str, now: &Now<'_>) -> Vec<Effect> {
        let mut out = Vec::new();
        self.links.failures.remove(session);
        match self.links.open.get(session) {
            // Messages a refusal left behind get another try.
            Some(Link::Attached) => self.send_next(session, &mut out),
            Some(_) => {}
            None => self.open(session, now, &mut out),
        }
        out
    }

    fn open(&mut self, session: &str, now: &Now<'_>, out: &mut Vec<Effect>) {
        if !self.links.up || self.links.open.contains_key(session) {
            return;
        }
        self.links.queue.retain(|s| s != session);
        if self.transcripts.contains_key(session) {
            return self.attach(session, now.sessions, out);
        }
        // Nothing to show yet: read the log first, so the chat draws before
        // the attach's replay.
        self.links.open.insert(session.to_owned(), Link::Reading);
        if self.links.reading_ahead.as_deref() != Some(session) {
            out.push(self.call(Call::Read {
                conn: self.links.conn,
                session: session.to_owned(),
            }));
        }
    }

    fn call(&self, call: Call) -> Effect {
        Effect::Daemon(Request::Call(call))
    }

    fn attach(&mut self, session: &str, list: &[SessionInfo], out: &mut Vec<Effect>) {
        self.links.open.insert(session.to_owned(), Link::Attaching);
        out.push(
            self.call(Call::Attach {
                conn: self.links.conn,
                session: session.to_owned(),
                profile: list
                    .iter()
                    .find(|s| s.session_id == session)
                    .and_then(|s| s.profile.clone()),
                from_seq: self
                    .transcripts
                    .get(session)
                    .map_or(0, Transcript::next_seq),
            }),
        );
    }

    /// Starts background opens up to [`OPENS`] at a time.
    fn open_queued(&mut self, now: &Now<'_>, out: &mut Vec<Effect>) {
        loop {
            let opening = self
                .links
                .open
                .iter()
                .filter(|(s, l)| **l != Link::Attached && now.current != Some(s.as_str()))
                .count();
            if opening >= OPENS {
                return;
            }
            let Some(next) = self.links.queue.pop_front() else {
                return;
            };
            self.open(&next, now, out);
        }
    }

    /// A [`Call::Read`] answered and the client folded it (a failed one
    /// folded nothing: the attach starts from the beginning).
    pub(super) fn read_done(&mut self, conn: u64, session: &str, now: &Now<'_>) -> Vec<Effect> {
        let mut out = Vec::new();
        if conn != self.links.conn || !self.links.up {
            return out;
        }
        if self.links.reading_ahead.as_deref() == Some(session) {
            self.links.reading_ahead = None;
        }
        if self.links.open.get(session) == Some(&Link::Reading) {
            self.attach(session, now.sessions, &mut out);
        }
        self.next_read_ahead(&mut out);
        out
    }

    pub(super) fn attach_done(
        &mut self,
        conn: u64,
        session: &str,
        result: Result<(), String>,
        now: &Now<'_>,
    ) -> Vec<Effect> {
        let mut out = Vec::new();
        if conn != self.links.conn || self.links.open.get(session) != Some(&Link::Attaching) {
            return out;
        }
        let opened = result.is_ok();
        match result {
            Ok(()) => {
                self.links.open.insert(session.to_owned(), Link::Attached);
                self.links.failures.remove(session);
                // As they are now: a replay that starts late misses the
                // event that set them.
                out.push(Effect::Daemon(Request::Settings(session.to_owned())));
                self.send_next(session, &mut out);
            }
            Err(why) => {
                self.links.open.remove(session);
                self.attach_failed(session, &why, now, &mut out);
            }
        }
        out.push(Effect::Shell(Shell::Settled {
            session: session.to_owned(),
            opened,
        }));
        self.open_queued(now, &mut out);
        if now.current == Some(session) {
            self.start_read_ahead(now, &mut out);
        }
        out
    }

    /// Nothing held for `session` is sent. The messages of the one on
    /// screen go back to the composer; another's wait for the next try.
    fn attach_failed(&mut self, session: &str, why: &str, now: &Now<'_>, out: &mut Vec<Effect>) {
        let failures = self.links.failures.get(session).map_or(0, |f| f.count) + 1;
        let delay = backoff(failures);
        self.links.failures.insert(
            session.to_owned(),
            Failure {
                count: failures,
                retry_at: now.at + delay,
            },
        );
        let retry = format!("trying again in {} s", delay.as_secs());
        if now.current == Some(session) {
            let why = format!("Couldn't open the session: {why} ({retry})");
            out.extend(give_back(self.links.take_held(session)));
            // The banner once; a retry that fails too is for the status line.
            if failures == 1 {
                out.extend(failed(why));
            } else {
                out.push(status(why));
            }
            return;
        }
        let name = sessions::short(session);
        out.push(status(match self.links.held(session) {
            0 => format!("couldn't open {name}: {why} ({retry})"),
            n => format!("{} for {name} not sent yet: {why} ({retry})", count(n)),
        }));
    }

    /// A message for `session`: now, or as soon as it can go.
    pub(super) fn submit(
        &mut self,
        session: String,
        text: String,
        images: Vec<Image>,
        when: When,
        now: &Now<'_>,
    ) -> Vec<Effect> {
        let mut out = Vec::new();
        let ready = self.attached(&session);
        self.links.next_id += 1;
        self.links.outbox.push(Message {
            id: self.links.next_id,
            session: session.clone(),
            text,
            images,
            when,
            sending: false,
            waited: !ready,
        });
        if ready {
            self.send_next(&session, &mut out);
            return out;
        }
        out.push(status(if self.links.up {
            "sending when the session is ready…"
        } else {
            "not connected: sending when the daemon is back…"
        }));
        out.extend(self.look_at(&session, now));
        out
    }

    /// Sends `session`'s oldest message, unless one is in flight.
    fn send_next(&mut self, session: &str, out: &mut Vec<Effect>) {
        if !self.attached(session) {
            return;
        }
        let Some(m) = self.links.outbox.iter_mut().find(|m| m.session == session) else {
            return;
        };
        if m.sending {
            return;
        }
        m.sending = true;
        let m = m.clone();
        out.push(self.call(Call::Submit {
            conn: self.links.conn,
            id: m.id,
            session: m.session,
            text: m.text,
            images: m.images,
            when: m.when,
        }));
    }

    pub(super) fn delivered(&mut self, id: u64) -> Vec<Effect> {
        let mut out = Vec::new();
        if let Some(m) = self.links.take(id) {
            if m.waited {
                out.push(status("sent"));
            }
            self.send_next(&m.session, &mut out);
        }
        out
    }

    /// The daemon said no: it has nothing of the message.
    pub(super) fn refused(&mut self, id: u64, why: &str, now: &Now<'_>) -> Vec<Effect> {
        let mut out = Vec::new();
        let Some(m) = self.links.outbox.iter_mut().find(|m| m.id == id) else {
            return out;
        };
        m.sending = false;
        let session = m.session.clone();
        if now.current == Some(&session) {
            out.extend(give_back(self.links.take_held(&session)));
            out.extend(failed(format!("Your message was not sent: {why}")));
            return out;
        }
        // Held, in its place: it goes before the next message to that
        // session, or when you look at it.
        out.extend(failed(format!(
            "{} for {} not sent: {why}. Open that session to try again.",
            count(self.links.held(&session)),
            sessions::short(&session)
        )));
        out
    }

    /// The connection went before the answer: it may have arrived, so it is
    /// never sent again by itself.
    pub(super) fn unanswered(&mut self, id: u64, now: &Now<'_>) -> Vec<Effect> {
        let mut out = Vec::new();
        let Some(m) = self.links.take(id) else {
            return out;
        };
        let session = m.session.clone();
        if now.current == Some(&session) {
            // With what was typed after it, so the order stays yours.
            let mut back = vec![m];
            back.extend(self.links.take_held(&session));
            let more = match back.len() {
                1 => "it",
                _ => "the first of these messages",
            };
            out.extend(give_back(back));
            out.extend(failed(format!(
                "The connection was lost while sending: {more} may have arrived. Look at the \
                 chat before sending again."
            )));
            return out;
        }
        out.extend(failed(format!(
            "The connection was lost while sending to {}: this message may have arrived, and \
             is not sent again.\n\n{}",
            sessions::short(&session),
            quoted(&[m])
        )));
        self.send_next(&session, &mut out);
        out
    }

    /// The request never left: as if it had not been tried.
    pub(super) fn never_left(&mut self, id: u64) -> Vec<Effect> {
        let mut out = Vec::new();
        if let Some(m) = self.links.outbox.iter_mut().find(|m| m.id == id) {
            m.sending = false;
            m.waited = true;
            let session = m.session.clone();
            self.send_next(&session, &mut out);
        }
        out
    }

    /// Once per connection, when the list is here and the current session
    /// (if any) is open or failed to.
    fn start_read_ahead(&mut self, now: &Now<'_>, out: &mut Vec<Effect>) {
        let l = &mut self.links;
        let busy = now
            .current
            .and_then(|c| l.open.get(c))
            .is_some_and(|l| *l != Link::Attached);
        if l.ahead_done || !l.listed || busy || l.read_ahead == 0 {
            return;
        }
        l.ahead_done = true;
        let mut recent: Vec<&SessionInfo> = now
            .sessions
            .iter()
            .filter(|s| s.parent.is_none())
            .filter(|s| !matches!(s.role.as_deref(), Some("main" | "global" | "main-previous")))
            .filter(|s| now.current != Some(s.session_id.as_str()))
            .filter(|s| !self.transcripts.contains_key(&s.session_id))
            .collect();
        recent.sort_by(|a, b| b.updated.cmp(&a.updated));
        l.ahead = recent
            .into_iter()
            .take(l.read_ahead)
            .map(|s| s.session_id.clone())
            .collect();
        self.next_read_ahead(out);
    }

    /// The next read ahead still worth doing, one at a time.
    fn next_read_ahead(&mut self, out: &mut Vec<Effect>) {
        while self.links.reading_ahead.is_none() {
            let Some(id) = self.links.ahead.pop_front() else {
                return;
            };
            if self.transcripts.contains_key(&id) || self.links.open.contains_key(&id) {
                continue;
            }
            out.push(self.call(Call::Read {
                conn: self.links.conn,
                session: id.clone(),
            }));
            self.links.reading_ahead = Some(id);
        }
    }
}
