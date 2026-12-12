//! What both clients do when the user acts or the daemon answers (ADR 0045):
//! a state machine with no I/O and no toolkit. A client hands it an
//! [`Intent`] or an [`Update`] and carries out the [`Effect`]s, in order.
//!
//! It holds the sessions and workspaces, each session's transcript, agent,
//! model and settings, which sessions are open, and what is on its way to
//! them. What a client keeps itself (the session on screen, the composer)
//! calls take as [`Now`].
//!
//! [`Request::run`] carries out what it asks of the daemon.

mod links;
mod lists;
mod request;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::Instant;

use pdh_protocol::{ArchivedSession, Event, Image, SearchHit, SessionInfo, When, WorkspaceInfo};
use serde_json::{Value, json};

pub use links::Call;
pub use lists::{Archive, Found, Search};
pub use request::{Change, Set};

use crate::sessions::{self, Label, SessionSettings};
use crate::{Item, Transcript};

/// What the client still owns and the controller reads.
#[derive(Debug, Clone, Copy)]
pub struct Now<'a> {
    /// The session on screen.
    pub current: Option<&'a str>,
    /// The composer's text.
    pub composer: &'a str,
    pub at: Instant,
}

/// What the user meant, whatever key or button it was.
#[derive(Debug, Clone, PartialEq)]
pub enum Intent {
    /// The next mode: ask → auto → plan.
    CycleMode,
    /// Codemax on or off; `None` switches it (ADR 0025).
    Codemax(Option<bool>),
    /// Code mode on or off; `None` switches it (ADR 0030).
    CodeMode(Option<bool>),
    /// Looks at a session: it opens now, ahead of the others.
    Open(String),
    /// A message. `when` counts only while a turn runs there.
    Submit {
        session: String,
        text: String,
        images: Vec<Image>,
        when: When,
    },
    /// Takes a queued message back, or (`send`) sends it now.
    Unqueue {
        session: String,
        id: String,
        send: bool,
    },
    /// Answers an approval; `stop` (with a deny) also ends the script that
    /// made the call.
    Approve {
        session: String,
        call_id: String,
        approved: bool,
        stop: bool,
    },
    /// Puts an approval off: it isn't shown until asked again.
    Defer(String),
    /// A new title for a session.
    Rename {
        session: String,
        title: String,
    },
    /// Unloads a session; it stays in the list.
    Stop(String),
    /// Off the list with its subagents, kept on disk (ADR 0036). The client
    /// asked the person first for [`Intent::Delete`], which has no way back.
    Archive(String),
    Delete(String),
    /// The archived sessions matching a query, all for an empty one.
    ListArchive(String),
    /// Brings an archived session back to the list.
    Restore(String),
    /// Opens a session, an archived one read-only.
    Show(String),
    /// Searches every session, archived ones too; an empty query clears.
    Search(String),
    /// The main session (ADR 0023), started on first use with `profile`
    /// (the daemon's `main` without one).
    OpenMain {
        profile: Option<PathBuf>,
    },
    /// A fresh main session; the old one is archived.
    NewMain {
        profile: Option<PathBuf>,
    },
    /// Remembers a folder (ADR 0039); named after it without a `name`.
    AddWorkspace {
        path: PathBuf,
        name: Option<String>,
    },
    RenameWorkspace {
        path: PathBuf,
        name: String,
    },
    /// Forgets a folder; its sessions stay.
    RemoveWorkspace(PathBuf),
}

/// What the daemon answered.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// What a command asks the client to do: `{submit}`, `{insert}`,
    /// `{note}`, `{action}` or a list of those (ADR 0014).
    CommandResult(Value),
    /// What a view's button answered: nothing, or a command result.
    ButtonAnswer {
        command: String,
        result: Value,
    },
    /// A new connection.
    Connected,
    Disconnected,
    /// A [`Call::Read`] answered. The client folds `events` into
    /// [`Controller::transcripts`] before it hands this on.
    Read {
        conn: u64,
        session: String,
        events: Option<Vec<Event>>,
    },
    Attached {
        conn: u64,
        session: String,
        result: Result<(), String>,
    },
    /// The daemon took a message.
    Delivered(u64),
    /// It refused one: nothing of it arrived.
    Refused {
        id: u64,
        why: String,
    },
    /// The connection went before the answer: it may have arrived.
    Unanswered(u64),
    /// The message was never asked of the daemon.
    NeverLeft(u64),
    /// `session.list`. Call [`Controller::open_live`] after it.
    Sessions(Vec<SessionInfo>),
    /// `workspace.list`; `None` when it failed (an older daemon).
    Workspaces(Option<Vec<WorkspaceInfo>>),
    /// The daemon answered a [`Request::Archive`] or [`Request::Delete`],
    /// yes or no.
    Left(String),
    Archived {
        query: String,
        list: Vec<ArchivedSession>,
    },
    /// An archived session's log.
    ArchivedRead {
        session: String,
        events: Vec<Event>,
    },
    /// Listed again.
    Unarchived(String),
    Found {
        query: String,
        hits: Vec<SearchHit>,
        /// Every archived session, for their titles.
        archived: Vec<ArchivedSession>,
        /// Sessions whose words are not searched yet (the daemon is
        /// indexing them).
        pending: usize,
    },
    SearchFailed(String),
    /// The main session; `previous` when it replaced one.
    Main {
        session: String,
        previous: Option<String>,
    },
    /// Something didn't work, and a person must see it.
    Failed(String),
    /// A [`Request::Create`] made this session (in the client's list by now).
    Created(String),
    CreateFailed(String),
    /// A word about how something went.
    Said(String),
    /// A [`Request::Fork`] made this session (in the client's list by now).
    Forked(String),
    ForkFailed(String),
    /// A session's settings as read (`session.settings`), not changed.
    Settings {
        session: String,
        settings: Value,
    },
    /// As `session.configure` answers them: changed.
    Configured {
        session: String,
        settings: Value,
    },
    ConfigureFailed(String),
    /// A [`Change::ModeSubmit`] went through: `text` is a turn now.
    Submitted {
        session: String,
        text: String,
    },
    /// It didn't; `why` says so, and whether it may have arrived anyway.
    NotSubmitted {
        session: String,
        text: String,
        why: String,
    },
}

/// One thing to do, for the daemon or for the client.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    Daemon(Request),
    Shell(Shell),
}

/// A daemon request.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Create(NewSession),
    /// Answered with [`Update::Forked`] or [`Update::ForkFailed`].
    Fork {
        session: String,
        turn: u64,
    },
    Rename {
        session: String,
        title: String,
    },
    SetAgent {
        session: String,
        name: String,
    },
    SetModel {
        session: String,
        provider: String,
        model: Option<String>,
    },
    Cancel(String),
    Unqueue {
        session: String,
        id: String,
        send: bool,
    },
    Approve {
        session: String,
        call_id: String,
        approved: bool,
        stop: bool,
    },
    Stop(String),
    /// Answered with [`Update::Left`] and the list as it is then.
    Archive(String),
    Delete(String),
    Unarchive(String),
    /// The archived sessions matching a query.
    Archived(String),
    ReadArchived(String),
    Search(String),
    Main(Option<PathBuf>),
    NewMain(Option<PathBuf>),
    /// Reads the workspaces; so do the three below when they are done.
    Workspaces,
    AddWorkspace {
        path: PathBuf,
        name: Option<String>,
    },
    RenameWorkspace {
        path: PathBuf,
        name: String,
    },
    RemoveWorkspace(PathBuf),
    /// Reads a session's settings.
    Settings(String),
    Change(Change),
    /// A key for the keychain (`None` removes it); its Debug hides it.
    Credential(pdh_protocol::SettingsCredential),
    Call(Call),
}

/// A session to start.
#[derive(Debug, Clone, PartialEq)]
pub struct NewSession {
    pub profile: PathBuf,
    pub workspace: PathBuf,
    pub agent: Option<String>,
    pub title: Option<String>,
    pub patches: Vec<PathBuf>,
    /// `None` takes Settings' default (so does `code_mode`).
    pub codemax: Option<bool>,
    pub code_mode: Option<bool>,
}

/// What only the client can do. Clients match this without a `_` arm, so a
/// new one doesn't build until both handle it.
#[derive(Debug, Clone, PartialEq)]
pub enum Shell {
    /// Sends `text` to `session` as the composer would, but as it is: a
    /// leading `/` is no command. `when` counts only while a turn runs
    /// there. The composer keeps its text; images attached in an empty one
    /// were meant for the command, and go too.
    Submit {
        session: String,
        text: String,
        when: When,
    },
    /// `text` went out as a turn of `session` without the composer: show
    /// the end of the chat, remember it as a prompt.
    Sent {
        session: String,
        text: String,
    },
    SetComposer(String),
    /// Messages that were not sent: ahead of what the composer holds, with
    /// their images.
    GiveBack {
        text: String,
        images: Vec<Image>,
    },
    /// `session` is open now, or could not be opened.
    Settled {
        session: String,
        opened: bool,
    },
    /// These sessions left the list: drop what is kept of them (drafts only
    /// when `deleted`), and if one is on screen open `next` instead.
    Gone {
        sessions: Vec<String>,
        next: Option<String>,
        deleted: bool,
    },
    /// A word in the status line.
    Status(String),
    /// Something a person must see; markdown.
    Note(String),
    Copy(String),
    /// Opens a file in the user's editor.
    OpenFile(String),
    SwitchTo(String),
    /// Asks for a profile and a workspace.
    NewSession,
    PickAgent {
        session: String,
    },
    PickModel {
        session: String,
    },
    /// Shows the panels (or hides them, where they sit beside the chat).
    Panels,
}

/// What became of an event ([`Controller::event`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Folded {
    /// The transcript did not have it yet.
    pub new: bool,
    /// Views that missed a patch, as (plugin, view): ask for them whole
    /// (`ui.resync`).
    pub stale: Vec<(String, String)>,
}

/// What to do in a command's fork once it exists.
#[derive(Debug)]
struct AfterFork {
    submit: Option<String>,
    insert: Option<String>,
}

/// A [`Change::ModeSubmit`] on its way.
#[derive(Debug)]
struct Sending {
    session: String,
    /// What the composer held before the text took its place.
    draft: String,
}

#[derive(Debug)]
pub struct Controller {
    /// The client's binary (`pdh-gui`), named when it is too old.
    binary: &'static str,
    /// Each session's transcript, as far as it was read.
    pub transcripts: HashMap<String, Transcript>,
    /// As the daemon lists them, subagents after their parents.
    pub sessions: Vec<SessionInfo>,
    pub workspaces: Vec<WorkspaceInfo>,
    /// Sessions whose turn ended unseen, and whether it failed; until you
    /// open them.
    pub unread: BTreeMap<String, bool>,
    pub archive: Archive,
    pub search: Search,
    /// Approvals put off.
    deferred: BTreeSet<String>,
    /// Sessions on their way out, and the one they leave with.
    leaving: HashMap<String, String>,
    workspace_poll: lists::WorkspacePoll,
    links: links::Links,
    settings: HashMap<String, SessionSettings>,
    agent: HashMap<String, String>,
    model: HashMap<String, String>,
    after_fork: Option<AfterFork>,
    sending: Vec<Sending>,
}

fn status(s: impl Into<String>) -> Effect {
    Effect::Shell(Shell::Status(s.into()))
}

/// A failure: in the status line, and where it stays until read.
fn failed(why: String) -> Vec<Effect> {
    vec![
        status(why.lines().next().unwrap_or_default()),
        Effect::Shell(Shell::Note(why)),
    ]
}

fn change(c: Change) -> Effect {
    Effect::Daemon(Request::Change(c))
}

/// The mode a `{action: {kind: "mode", mode}}` result asks for.
fn mode_action(result: &Value) -> Option<&str> {
    let action = result.get("action")?;
    (action["kind"] == "mode")
        .then(|| action["mode"].as_str())
        .flatten()
}

/// An answer that asks for nothing (`null`, `{}`, `[]`, a flag).
fn asks_for_nothing(v: &Value) -> bool {
    match v {
        Value::Object(o) => o.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::String(_) => false,
        Value::Null | Value::Bool(_) | Value::Number(_) => true,
    }
}

/// A JSON value cut short for a message.
fn short(v: &Value) -> String {
    let s = v.to_string();
    match s.char_indices().nth(80) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s,
    }
}

impl Controller {
    /// `binary`: the client's, e.g. `pdh-gui`.
    pub fn new(binary: &'static str) -> Self {
        Self {
            binary,
            transcripts: HashMap::new(),
            sessions: Vec::new(),
            workspaces: Vec::new(),
            unread: BTreeMap::new(),
            archive: Archive::default(),
            search: Search::default(),
            deferred: BTreeSet::new(),
            leaving: HashMap::new(),
            workspace_poll: lists::WorkspacePoll::default(),
            links: links::Links::default(),
            settings: HashMap::new(),
            agent: HashMap::new(),
            model: HashMap::new(),
            after_fork: None,
            sending: Vec::new(),
        }
    }

    /// The session's settings, once heard of.
    pub fn settings(&self, session: &str) -> Option<&SessionSettings> {
        self.settings.get(session)
    }

    /// The session's mode: `ask` until its settings say.
    pub fn mode(&self, session: &str) -> &str {
        self.settings(session).map_or("ask", |s| s.mode.as_str())
    }

    pub fn codemax(&self, session: &str) -> bool {
        self.settings(session).is_some_and(|s| s.codemax)
    }

    pub fn code_mode(&self, session: &str) -> bool {
        self.settings(session).is_some_and(|s| s.code_mode)
    }

    pub fn agent(&self, session: &str) -> Option<&str> {
        self.agent.get(session).map(String::as_str)
    }

    /// The model last routed to, `provider/model`.
    pub fn model(&self, session: &str) -> Option<&str> {
        self.model.get(session).map(String::as_str)
    }

    /// Drops what is known of a deleted session.
    pub fn forget(&mut self, session: &str) {
        self.forget_link(session);
        self.transcripts.remove(session);
        self.settings.remove(session);
        self.agent.remove(session);
        self.model.remove(session);
        self.unread.remove(session);
        self.sending.retain(|s| s.session != session);
    }

    /// Folds a session event into its transcript and what else it says.
    /// `watched`: the person sees the session, so a turn that ends leaves
    /// no unread mark.
    pub fn event(&mut self, session: &str, event: &Event, watched: bool) -> Folded {
        let t = self.transcripts.entry(session.to_owned()).or_default();
        let new = t.apply(event);
        let stale = t.take_stale_views();
        if new {
            self.label(session, event);
            if let Some(failed) = sessions::turn_ended(event)
                && !watched
            {
                self.unread.insert(session.to_owned(), failed);
            }
        }
        Folded { new, stale }
    }

    fn label(&mut self, session: &str, event: &Event) {
        match sessions::label(event) {
            Some(Label::Agent(a)) => {
                self.agent.insert(session.to_owned(), a);
            }
            Some(Label::Model(m)) => {
                self.model.insert(session.to_owned(), m);
            }
            Some(Label::Settings(s)) => self.set_settings(session, s),
            None => {}
        }
    }

    fn set_settings(&mut self, session: &str, s: SessionSettings) {
        self.agent.insert(session.to_owned(), s.agent.clone());
        self.settings.insert(session.to_owned(), s);
    }

    /// What a command gets to know: the turns, the last answer, the agent
    /// and the model.
    pub fn command_context(&self, session: &str) -> Value {
        let Some(t) = self.transcripts.get(session) else {
            return json!({});
        };
        let turns: Vec<Value> = t
            .turns
            .iter()
            .filter(|t| t.number > 0)
            .map(|t| json!({ "number": t.number, "user": t.user }))
            .collect();
        let last_answer = t
            .turns
            .iter()
            .rev()
            .flat_map(|t| t.items.iter().rev())
            .find_map(|i| match i {
                Item::Text { text, .. } if !text.is_empty() => Some(text.clone()),
                _ => None,
            });
        json!({
            "session": session,
            "turns": turns,
            "last_answer": last_answer,
            "agent": self.agent(session),
            "model": self.model(session),
        })
    }

    /// The user did something.
    pub fn intent(&mut self, intent: Intent, now: &Now<'_>) -> Vec<Effect> {
        let ask = |request| vec![Effect::Daemon(request)];
        let here = now.current.ok_or_else(|| vec![status("no session yet")]);
        match intent {
            Intent::Open(session) => self.look_at(&session),
            Intent::Submit {
                session,
                text,
                images,
                when,
            } => self.submit(session, text, images, when),
            Intent::Unqueue { session, id, send } => ask(Request::Unqueue { session, id, send }),
            Intent::Approve {
                session,
                call_id,
                approved,
                stop,
            } => ask(Request::Approve {
                session,
                call_id,
                approved,
                stop: stop && !approved,
            }),
            Intent::Defer(call_id) => {
                self.deferred.insert(call_id);
                Vec::new()
            }
            Intent::Rename { session, title } => {
                self.rename(title, |title| Request::Rename { session, title })
            }
            Intent::Stop(session) => {
                self.detached(&session);
                ask(Request::Stop(session))
            }
            Intent::Archive(session) => self.leave(&session, false),
            Intent::Delete(session) => self.leave(&session, true),
            Intent::ListArchive(query) => self.list_archive(query),
            Intent::Restore(session) => ask(Request::Unarchive(session)),
            Intent::Show(session) => self.show(session),
            Intent::Search(query) => self.start_search(query),
            Intent::OpenMain { profile } => self.open_main(profile),
            Intent::NewMain { profile } => vec![
                status("starting a fresh main session…"),
                Effect::Daemon(Request::NewMain(profile)),
            ],
            Intent::AddWorkspace { path, name } => ask(Request::AddWorkspace { path, name }),
            Intent::RenameWorkspace { path, name } => {
                self.rename(name, |name| Request::RenameWorkspace { path, name })
            }
            Intent::RemoveWorkspace(path) => self.remove_workspace(path),
            Intent::CycleMode => here.map_or_else(|e| e, |session| self.cycle_mode(session)),
            Intent::Codemax(on) => {
                let session = match here {
                    Ok(session) => session,
                    Err(e) => return e,
                };
                let on = on.unwrap_or(!self.codemax(session));
                vec![
                    status(if on {
                        "codemax on: plan mode on the plan model"
                    } else {
                        "codemax off"
                    }),
                    change(Change::configure(session, Set::Codemax(on))),
                ]
            }
            Intent::CodeMode(on) => {
                let session = match here {
                    Ok(session) => session,
                    Err(e) => return e,
                };
                let on = on.unwrap_or(!self.code_mode(session));
                vec![
                    status(if on {
                        "code mode on: tool calls batch in code.run"
                    } else {
                        "code mode off"
                    }),
                    change(Change::configure(session, Set::CodeMode(on))),
                ]
            }
        }
    }

    fn cycle_mode(&self, session: &str) -> Vec<Effect> {
        let next = sessions::next_mode(self.mode(session)).to_owned();
        let set = change(Change::configure(session, Set::Mode(next.clone())));
        // Ask and auto are for every session (open ones switch when idle,
        // new ones start in it, ADR 0027); plan is this session's alone.
        if next == "plan" {
            return vec![status("mode → plan"), set];
        }
        vec![
            status(format!("mode → {next} for every session")),
            change(Change::DefaultMode(next)),
            set,
        ]
    }

    /// The daemon answered.
    pub fn update(&mut self, update: Update, now: &Now<'_>) -> Vec<Effect> {
        match update {
            Update::CommandResult(result) => {
                let mut out = Vec::new();
                self.results(result, &mut now.current.map(str::to_owned), now, &mut out);
                out
            }
            Update::ButtonAnswer { command, result } => {
                if sessions::is_command_result(&result) {
                    self.update(Update::CommandResult(result), now)
                } else if asks_for_nothing(&result) {
                    Vec::new()
                } else {
                    failed(format!(
                        "`{}` doesn't understand what the `{command}` button answered (`{}`). {}",
                        self.binary,
                        short(&result),
                        self.stale()
                    ))
                }
            }
            Update::Connected => {
                self.connected();
                self.ask_workspaces()
            }
            Update::Disconnected => {
                self.disconnected();
                Vec::new()
            }
            Update::Read { conn, session, .. } => self.read_done(conn, &session),
            Update::Attached {
                conn,
                session,
                result,
            } => self.attach_done(conn, &session, result, now),
            Update::Delivered(id) => self.delivered(id),
            Update::Refused { id, why } => self.refused(id, &why, now),
            Update::Unanswered(id) => self.unanswered(id, now),
            Update::NeverLeft(id) => self.never_left(id),
            Update::Created(id) => {
                // Brand new: nothing to read before attaching it.
                self.transcripts.entry(id.clone()).or_default();
                let mut out = vec![
                    Effect::Shell(Shell::SwitchTo(id)),
                    status("session started"),
                ];
                // The daemon may have added its folder as a workspace.
                out.extend(self.ask_workspaces());
                out
            }
            Update::CreateFailed(why) => failed(format!("The session could not start: {why}")),
            Update::Said(s) => vec![status(s)],
            Update::Failed(why) => failed(why),
            list @ (Update::Sessions(_)
            | Update::Workspaces(_)
            | Update::Left(_)
            | Update::Archived { .. }
            | Update::ArchivedRead { .. }
            | Update::Unarchived(_)
            | Update::Found { .. }
            | Update::SearchFailed(_)
            | Update::Main { .. }) => self.list_effects(list),
            Update::Forked(id) => {
                let mut out = vec![Effect::Shell(Shell::SwitchTo(id.clone())), status("forked")];
                match self.after_fork.take() {
                    Some(AfterFork {
                        submit: Some(text), ..
                    }) => out.push(Effect::Shell(Shell::Submit {
                        session: id,
                        text,
                        when: When::Queue,
                    })),
                    Some(AfterFork {
                        insert: Some(text), ..
                    }) => out.push(Effect::Shell(Shell::SetComposer(text))),
                    _ => {}
                }
                out
            }
            Update::ForkFailed(why) => {
                // Its message must not go to some later fork.
                let kept = self.after_fork.take().and_then(|f| f.submit.or(f.insert));
                let mut out = Vec::new();
                if let Some(text) = kept
                    && now.composer.trim().is_empty()
                {
                    out.push(Effect::Shell(Shell::SetComposer(text)));
                }
                out.extend(failed(format!("The fork failed: {why}")));
                out
            }
            Update::Settings { session, settings } => {
                self.set_settings(&session, SessionSettings::from_json(&settings));
                Vec::new()
            }
            Update::Configured { session, settings } => {
                let s = SessionSettings::from_json(&settings);
                let word = format!("mode {} · {} patch(es)", s.mode, s.patches.len());
                self.set_settings(&session, s);
                vec![status(word)]
            }
            Update::ConfigureFailed(why) => failed(why),
            Update::Submitted { session, text } => {
                let draft = self.sent(&session);
                let mut out = Vec::new();
                if now.composer.trim() == text.trim() {
                    out.push(Effect::Shell(Shell::SetComposer(draft)));
                }
                out.push(Effect::Shell(Shell::Sent { session, text }));
                out
            }
            Update::NotSubmitted { session, text, why } => {
                let draft = self.sent(&session);
                let mut out = Vec::new();
                // The text stays; what it displaced comes back under it.
                if !draft.is_empty() && now.composer.trim() == text.trim() {
                    out.push(Effect::Shell(Shell::SetComposer(format!(
                        "{text}\n\n{draft}"
                    ))));
                }
                out.extend(failed(why));
                out
            }
        }
    }

    /// The mode-then-send of `session` is over: the draft it displaced.
    fn sent(&mut self, session: &str) -> String {
        self.sending
            .iter()
            .position(|s| s.session == session)
            .map(|i| self.sending.remove(i).draft)
            .unwrap_or_default()
    }

    /// Said when the client gets something it can't carry out.
    fn stale(&self) -> String {
        format!(
            "{0} may be older than the daemon: rebuild it (`cargo build -p {0}`) and restart.",
            self.binary
        )
    }

    /// Carries out a result, a list in order. `at` is the session the next
    /// item acts on: an `open-session` moves it.
    fn results(
        &mut self,
        result: Value,
        at: &mut Option<String>,
        now: &Now<'_>,
        out: &mut Vec<Effect>,
    ) {
        if let Value::Array(list) = result {
            let mut items = list.into_iter().peekable();
            while let Some(r) = items.next() {
                // "This mode, then send this" is one step (ADR 0019): the
                // text must not go out when the mode didn't change.
                let text = items.peek().and_then(|n| n["submit"].as_str());
                if let (Some(mode), Some(text)) = (mode_action(&r), text) {
                    let (mode, text) = (mode.to_owned(), text.to_owned());
                    items.next();
                    self.mode_submit(mode, text, at.as_deref(), now, out);
                    continue;
                }
                self.results(r, at, now, out);
            }
            return;
        }
        if let Some(text) = result["submit"].as_str() {
            match at {
                Some(session) => out.push(Effect::Shell(Shell::Submit {
                    session: session.clone(),
                    text: text.to_owned(),
                    // While a turn runs, a command's message waits its turn.
                    when: When::Queue,
                })),
                None => no_session(text, out),
            }
        } else if let Some(text) = result["insert"].as_str() {
            out.push(Effect::Shell(Shell::SetComposer(text.to_owned())));
        } else if let Some(note) = result["note"].as_str() {
            out.push(Effect::Shell(Shell::Note(note.to_owned())));
        } else if let Some(action) = result.get("action") {
            self.action(action, at, now, out);
        }
    }

    /// Sets the mode, then sends `text`. The text waits in the composer
    /// until the daemon took it, so a failure loses nothing.
    fn mode_submit(
        &mut self,
        mode: String,
        text: String,
        at: Option<&str>,
        now: &Now<'_>,
        out: &mut Vec<Effect>,
    ) {
        let Some(session) = at else {
            return no_session(&text, out);
        };
        // Asked twice, or again after a failure: the composer holds the
        // text itself, with the draft of the first time under it.
        let composer = now.composer.trim();
        let draft = composer.strip_prefix(text.trim()).unwrap_or(composer);
        if !self.sending.iter().any(|s| s.session == session) {
            self.sending.push(Sending {
                session: session.to_owned(),
                draft: draft.trim().to_owned(),
            });
        }
        out.push(Effect::Shell(Shell::SetComposer(text.clone())));
        out.push(status(format!("mode → {mode}, sending…")));
        out.push(change(Change::ModeSubmit {
            session: session.to_owned(),
            mode,
            text,
        }));
    }

    /// `{action: {kind, …}}`: what a person could do in the client.
    fn action(&mut self, a: &Value, at: &mut Option<String>, now: &Now<'_>, out: &mut Vec<Effect>) {
        let text = |k: &str| a[k].as_str().map(str::to_owned);
        let kind = a["kind"].as_str().unwrap_or_default();
        // A task's session (ADR 0022), also from the Tasks page with no
        // session open (ADR 0038).
        if kind == "open-session" {
            if let Some(id) = text("session") {
                *at = Some(id.clone());
                out.push(Effect::Shell(Shell::SwitchTo(id)));
            }
            return;
        }
        let Some(session) = at.clone() else {
            out.push(status("no session yet"));
            return;
        };
        let here = Now {
            current: Some(&session),
            ..*now
        };
        match kind {
            "new" | "clear" => {
                // Same workspace, profile, agent and modes as this one.
                let info = self.session(&session);
                let Some((profile, workspace)) =
                    info.and_then(|s| Some((s.profile.clone()?, s.workspace.clone()?)))
                else {
                    out.push(status("this session's profile is unknown: pick one"));
                    out.push(Effect::Shell(Shell::NewSession));
                    return;
                };
                let settings = self.settings(&session);
                out.push(status("starting a new session…"));
                out.push(Effect::Daemon(Request::Create(NewSession {
                    profile,
                    workspace,
                    agent: self.agent(&session).map(str::to_owned),
                    title: text("title"),
                    patches: Vec::new(),
                    codemax: settings.map(|s| s.codemax),
                    code_mode: settings.map(|s| s.code_mode),
                })));
            }
            "fork" => {
                let turn = a["turn"].as_u64().unwrap_or(0);
                self.after_fork = Some(AfterFork {
                    submit: text("submit"),
                    insert: text("insert"),
                });
                out.push(status(format!("forking at turn {turn}…")));
                out.push(Effect::Daemon(Request::Fork { session, turn }));
            }
            "rename" => {
                if let Some(title) = text("title") {
                    out.push(Effect::Daemon(Request::Rename { session, title }));
                }
            }
            "agent" => out.push(match text("name") {
                Some(name) => Effect::Daemon(Request::SetAgent { session, name }),
                None => Effect::Shell(Shell::PickAgent { session }),
            }),
            "model" => out.push(match text("provider") {
                Some(provider) => Effect::Daemon(Request::SetModel {
                    session,
                    provider,
                    model: text("model"),
                }),
                None => Effect::Shell(Shell::PickModel { session }),
            }),
            "cancel" => {
                if self
                    .transcripts
                    .get(&session)
                    .is_some_and(Transcript::running)
                {
                    out.push(status("stopping…"));
                    out.push(Effect::Daemon(Request::Cancel(session)));
                } else {
                    out.push(status("no turn running"));
                }
            }
            "copy" => {
                if let Some(t) = text("text") {
                    out.push(Effect::Shell(Shell::Copy(t)));
                }
            }
            "panel" => out.push(Effect::Shell(Shell::Panels)),
            "mode" => match text("mode") {
                Some(mode) => out.push(change(Change::configure(&session, Set::Mode(mode)))),
                None => out.extend(self.intent(Intent::CycleMode, &here)),
            },
            "patch" => match text("name") {
                Some(name) => out.push(change(Change::configure(&session, Set::Patch(name)))),
                // Agents pick their patches (ADR 0034): no picker.
                None => out.push(Effect::Shell(Shell::Note(
                    "Agents pick their own patches now (`patches = [...]` in the agent). \
                     `/patch <name>` still switches one for this session."
                        .into(),
                ))),
            },
            "refresh" => out.push(change(Change::configure(&session, Set::Refresh))),
            "code_mode" => out.extend(self.intent(Intent::CodeMode(a["on"].as_bool()), &here)),
            "open" => {
                if let Some(path) = text("path") {
                    out.push(Effect::Shell(Shell::OpenFile(path)));
                }
            }
            other => out.extend(failed(format!(
                "`{}` doesn't understand the `{other}` action. {}",
                self.binary,
                self.stale()
            ))),
        }
    }
}

/// A message with no session to go to: kept in the composer.
fn no_session(text: &str, out: &mut Vec<Effect>) {
    out.push(Effect::Shell(Shell::SetComposer(text.to_owned())));
    out.push(status("no session yet: start one (your message is kept)"));
}

#[cfg(test)]
mod links_tests;
#[cfg(test)]
mod lists_tests;
#[cfg(test)]
mod tests;
