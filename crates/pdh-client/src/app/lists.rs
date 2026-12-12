//! The session list and what a person does with it (ADR 0045 phase 3):
//! workspaces, the archive, deleting, the main session, approvals, search.
//!
//! - **The list is the daemon's.** [`Update::Sessions`] replaces it. A
//!   session being archived or deleted leaves it at once and stays away
//!   until the daemon answered, whatever a list asked for earlier says.
//! - **An archived session is read, never attached** (ADR 0036): it has a
//!   transcript, takes no messages, and is dropped when you look elsewhere.

use std::collections::BTreeSet;
use std::path::PathBuf;

use pdh_protocol::{
    ArchivedSession, Event, SearchHit, SessionInfo, SessionState, WorkspaceInfo, clean_path,
};

use super::{Controller, Effect, Request, Shell, Update, failed, status};
use crate::{Approval, Transcript, sessions};

/// Session lists between two readings of the workspaces (the clients poll
/// the list every 1.5 s: 30 s).
const WORKSPACES_EVERY: u32 = 20;

/// Session lists between two repeats of a search that isn't complete (5 s).
const SEARCH_EVERY: u32 = 3;

/// The archived sessions as last asked for.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Archive {
    /// What was searched for; empty lists them all.
    pub query: String,
    pub list: Vec<ArchivedSession>,
    /// An answer came.
    pub loaded: bool,
    /// The archived session on screen, read-only.
    pub reading: Option<String>,
}

/// A search over every session, archived ones too.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Search {
    pub query: String,
    /// No answer yet.
    pub running: bool,
    pub found: Vec<Found>,
    /// Sessions the daemon still indexes: the search is repeated until
    /// there are none, and finds more.
    pub pending: usize,
    /// Session lists since the last answer, and a repeat on its way.
    lists: u32,
    asked: bool,
}

/// A session a search found, by its title or folder or by what was said.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub session: String,
    pub title: String,
    /// Its workspace's name, or the folder's.
    pub folder: Option<String>,
    pub updated: Option<String>,
    pub archived: bool,
    /// Where it matched, best first; none when only its title did.
    pub hits: Vec<SearchHit>,
}

impl Search {
    /// What to say under the query; `keys` is how to choose and open.
    pub fn hint(&self, keys: &str) -> String {
        if self.running {
            return "searching…".into();
        }
        let more = match self.pending {
            0 => String::new(),
            n => format!(" · still reading {n} older sessions, more may show up"),
        };
        match self.found.len() {
            0 if self.pending > 0 => format!("nothing found yet{more}"),
            0 => format!("nothing found for “{}”", self.query),
            1 => format!("1 session · {keys}{more}"),
            n => format!("{n} sessions · {keys}{more}"),
        }
    }
}

/// When to read the workspaces again.
#[derive(Debug, Default)]
pub(super) struct WorkspacePoll {
    /// Session lists since the last reading.
    lists: u32,
    /// Asked, not answered.
    asked: bool,
    /// Folders with sessions that no workspace covers, when last read.
    unmatched: BTreeSet<PathBuf>,
}

impl Controller {
    pub(super) fn session(&self, id: &str) -> Option<&SessionInfo> {
        self.sessions.iter().find(|s| s.session_id == id)
    }

    /// A session's title, an archived one's too, or its short id.
    pub fn title(&self, id: &str) -> String {
        let archived = || {
            let mut list = self.archive.list.iter();
            list.find(|a| a.info.session_id == id)?.info.title.clone()
        };
        let found = || {
            let mut list = self.search.found.iter();
            Some(list.find(|f| f.session == id)?.title.clone())
        };
        self.session(id)
            .and_then(|s| s.title.clone())
            .or_else(archived)
            .or_else(found)
            .unwrap_or_else(|| sessions::short(id))
    }

    /// The main session (ADR 0023), once the list has it.
    pub fn main_id(&self) -> Option<&str> {
        sessions::main_of(&self.sessions).map(|s| s.session_id.as_str())
    }

    /// The approval to show and the session asking it: `current`'s, then
    /// its subagents'. One put off ([`super::Intent::Defer`]) is skipped.
    pub fn approval<'a>(&'a self, current: &'a str) -> Option<(&'a str, &'a Approval)> {
        sessions::approval_in(&self.sessions, &self.transcripts, current, &self.deferred)
    }

    // ---- the lists -------------------------------------------------------

    pub(super) fn listed(&mut self, mut list: Vec<SessionInfo>) -> Vec<Effect> {
        list.retain(|s| !self.leaving.contains_key(&s.session_id));
        self.sessions = sessions::nest(list);
        self.workspace_poll.lists += 1;
        let mut out = self.search_again();
        // A session in a folder nobody heard of: the workspaces changed.
        let unmatched = self.unmatched();
        let due = self.workspace_poll.lists >= WORKSPACES_EVERY
            || !unmatched.is_subset(&self.workspace_poll.unmatched);
        if due && !self.workspace_poll.asked {
            out.extend(self.ask_workspaces());
        }
        out
    }

    pub(super) fn ask_workspaces(&mut self) -> Vec<Effect> {
        self.workspace_poll.asked = true;
        self.workspace_poll.lists = 0;
        vec![Effect::Daemon(Request::Workspaces)]
    }

    pub(super) fn workspaces_listed(&mut self, list: Option<Vec<WorkspaceInfo>>) {
        if let Some(list) = list {
            self.workspaces = list;
        }
        self.workspace_poll.asked = false;
        self.workspace_poll.unmatched = self.unmatched();
    }

    /// The folders of top-level sessions that no workspace covers.
    fn unmatched(&self) -> BTreeSet<PathBuf> {
        let known: BTreeSet<PathBuf> = self
            .workspaces
            .iter()
            .map(|w| clean_path(&w.path))
            .collect();
        self.sessions
            .iter()
            .filter(|s| s.parent.is_none())
            .filter(|s| !matches!(s.role.as_deref(), Some("main" | "global")))
            .filter_map(|s| s.workspace.as_deref())
            .map(clean_path)
            .filter(|p| p.is_absolute() && !known.contains(p))
            .collect()
    }

    // ---- leaving the list ------------------------------------------------

    /// Archives or deletes `id` with its subagents: off the list now, on
    /// the daemon next.
    pub(super) fn leave(&mut self, id: &str, delete: bool) -> Vec<Effect> {
        if !self.up() {
            return failed("Not connected: nothing changed.".into());
        }
        if self.main_id() == Some(id) {
            return failed(
                "The main session stays. `/main new` starts a fresh one and archives it.".into(),
            );
        }
        let gone: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| {
                s.session_id == id || sessions::descends_from(&self.sessions, &s.session_id, id)
            })
            .map(|s| s.session_id.clone())
            .collect();
        self.sessions.retain(|s| !gone.contains(&s.session_id));
        for session in &gone {
            self.unread.remove(session);
            if delete {
                self.forget(session);
            } else {
                self.detached(session);
            }
        }
        self.leaving
            .extend(gone.iter().map(|s| (s.clone(), id.to_owned())));
        let roots = || self.sessions.iter().filter(|s| s.parent.is_none());
        let next = roots()
            .find(|s| s.state != SessionState::Stopped)
            .or_else(|| roots().next())
            .map(|s| s.session_id.clone());
        vec![
            Effect::Daemon(if delete {
                Request::Delete(id.to_owned())
            } else {
                Request::Archive(id.to_owned())
            }),
            status(if delete {
                "deleting…"
            } else {
                "archiving…"
            }),
            Effect::Shell(Shell::Gone {
                sessions: gone,
                next,
                deleted: delete,
            }),
        ]
    }

    /// The daemon answered for `id`: its lists say how it is from here on.
    pub(super) fn left(&mut self, id: &str) {
        self.leaving.retain(|_, with| with != id);
    }

    // ---- the archive -----------------------------------------------------

    pub(super) fn list_archive(&mut self, query: String) -> Vec<Effect> {
        self.archive.query.clone_from(&query);
        vec![Effect::Daemon(Request::Archived(query))]
    }

    /// Another query was asked meanwhile: its answer is on the way.
    pub(super) fn archive_listed(&mut self, query: &str, list: Vec<ArchivedSession>) {
        if query == self.archive.query {
            self.archive.list = list;
            self.archive.loaded = true;
        }
    }

    pub(super) fn archived_read(&mut self, session: String, events: &[Event]) -> Vec<Effect> {
        self.stop_reading(&session);
        self.transcripts
            .insert(session.clone(), Transcript::from_events(events));
        self.archive.reading = Some(session.clone());
        vec![
            Effect::Shell(Shell::SwitchTo(session)),
            status("archived: read-only"),
        ]
    }

    /// `session` is on screen now: an archived one read before it goes.
    pub(super) fn stop_reading(&mut self, session: &str) {
        if self
            .archive
            .reading
            .as_deref()
            .is_some_and(|r| r != session)
            && let Some(read) = self.archive.reading.take()
        {
            self.transcripts.remove(&read);
        }
    }

    pub(super) fn unarchived(&mut self, session: String) -> Vec<Effect> {
        self.archive.list.retain(|a| a.info.session_id != session);
        for found in &mut self.search.found {
            found.archived &= found.session != session;
        }
        let mut out = vec![status("session restored")];
        if self.archive.reading.as_deref() == Some(session.as_str()) {
            // What was read ends at the log's head: attaching goes on
            // from there.
            self.archive.reading = None;
            out.insert(0, Effect::Shell(Shell::SwitchTo(session)));
        }
        out
    }

    // ---- search ----------------------------------------------------------

    pub(super) fn start_search(&mut self, query: String) -> Vec<Effect> {
        let query = query.trim().to_owned();
        if query.is_empty() {
            self.search = Search::default();
            return Vec::new();
        }
        // Enter again while it runs doesn't start another.
        if self.search.running && self.search.query == query {
            return Vec::new();
        }
        self.search = Search {
            query: query.clone(),
            running: true,
            ..Search::default()
        };
        vec![Effect::Daemon(Request::Search(query))]
    }

    /// Repeats a search whose sessions were not all indexed yet.
    fn search_again(&mut self) -> Vec<Effect> {
        let s = &mut self.search;
        if s.pending == 0 || s.running || s.asked {
            return Vec::new();
        }
        s.lists += 1;
        if s.lists < SEARCH_EVERY {
            return Vec::new();
        }
        s.asked = true;
        vec![Effect::Daemon(Request::Search(s.query.clone()))]
    }

    /// One row per session: those named like the query first, then by how
    /// well what was said matches.
    pub(super) fn found(
        &mut self,
        query: &str,
        hits: Vec<SearchHit>,
        archived: &[ArchivedSession],
        pending: usize,
    ) {
        let again = self.search.asked;
        if query != self.search.query || !(self.search.running || again) {
            return;
        }
        self.search.running = false;
        self.search.asked = false;
        self.search.lists = 0;
        self.search.pending = pending;
        let needle = query.to_lowercase();
        let folder = |s: &SessionInfo| {
            let path = clean_path(s.workspace.as_deref()?);
            self.workspaces
                .iter()
                .find(|w| clean_path(&w.path) == path)
                .map(|w| w.name.clone())
                .or_else(|| Some(path.file_name()?.to_string_lossy().into_owned()))
        };
        let mut rows: Vec<(usize, Found)> = self
            .sessions
            .iter()
            .map(|s| (s, false))
            .chain(archived.iter().map(|a| (&a.info, true)))
            .filter_map(|(s, archived)| {
                let mine: Vec<SearchHit> = hits
                    .iter()
                    .filter(|h| h.session_id == s.session_id)
                    .cloned()
                    .collect();
                let folder = folder(s);
                let named = [&s.title, &folder]
                    .into_iter()
                    .flatten()
                    .any(|t| t.to_lowercase().contains(&needle))
                    || s.session_id.contains(&needle);
                let best = hits.iter().position(|h| h.session_id == s.session_id);
                let rank = match (named, best) {
                    (true, _) => 0,
                    (false, Some(i)) => i + 1,
                    (false, None) => return None,
                };
                let title = s
                    .title
                    .clone()
                    .unwrap_or_else(|| sessions::short(&s.session_id));
                Some((
                    rank,
                    Found {
                        session: s.session_id.clone(),
                        title,
                        folder,
                        updated: s.updated.clone(),
                        archived,
                        hits: mine,
                    },
                ))
            })
            .collect();
        // A repeat adds below what is there: the chosen row stays put.
        let shown = |f: &Found| {
            let before = &self.search.found;
            let at = before.iter().position(|b| b.session == f.session);
            at.unwrap_or(before.len())
        };
        rows.sort_by_key(|(rank, f)| (shown(f), *rank));
        self.search.found = rows.into_iter().map(|(_, f)| f).collect();
    }

    /// Opens a session, an archived one read-only.
    pub(super) fn show(&mut self, session: String) -> Vec<Effect> {
        if self.session(&session).is_some() {
            return vec![Effect::Shell(Shell::SwitchTo(session))];
        }
        vec![
            status("reading the archived session…"),
            Effect::Daemon(Request::ReadArchived(session)),
        ]
    }

    /// Why `current` takes no messages, if it is only read.
    pub(super) fn read_only(&self, session: &str) -> Option<Effect> {
        (self.archive.reading.as_deref() == Some(session))
            .then(|| status("this session is archived: restore it to continue"))
    }

    // ---- the main session ------------------------------------------------

    pub(super) fn open_main(&mut self, profile: Option<PathBuf>) -> Vec<Effect> {
        match self.main_id() {
            Some(id) => vec![Effect::Shell(Shell::SwitchTo(id.to_owned()))],
            None => vec![
                status("starting the main session…"),
                Effect::Daemon(Request::Main(profile)),
            ],
        }
    }

    pub(super) fn main_opened(&mut self, session: String, previous: Option<&str>) -> Vec<Effect> {
        vec![
            Effect::Shell(Shell::SwitchTo(session)),
            status(match previous {
                Some(old) => format!("fresh main session; {} is archived", sessions::short(old)),
                None => "main session".into(),
            }),
        ]
    }

    // ---- workspaces --------------------------------------------------------

    /// Takes a folder off the list; its sessions stay, under Other.
    pub(super) fn remove_workspace(&mut self, path: PathBuf) -> Vec<Effect> {
        if !self.up() {
            return failed("Not connected: nothing changed.".into());
        }
        self.workspaces.retain(|w| w.path != path);
        vec![Effect::Daemon(Request::RemoveWorkspace(path))]
    }

    /// A name of only spaces is no new name.
    pub(super) fn rename(&self, title: String, ask: impl FnOnce(String) -> Request) -> Vec<Effect> {
        let title = title.trim();
        if title.is_empty() {
            return vec![status("not renamed: no name given")];
        }
        vec![Effect::Daemon(ask(title.to_owned()))]
    }

    pub(super) fn list_effects(&mut self, update: Update) -> Vec<Effect> {
        match update {
            Update::Sessions(list) => self.listed(list),
            Update::Workspaces(list) => {
                self.workspaces_listed(list);
                Vec::new()
            }
            Update::Left(id) => {
                self.left(&id);
                Vec::new()
            }
            Update::Archived { query, list } => {
                self.archive_listed(&query, list);
                Vec::new()
            }
            Update::ArchivedRead { session, events } => self.archived_read(session, &events),
            Update::Unarchived(session) => self.unarchived(session),
            Update::Found {
                query,
                hits,
                archived,
                pending,
            } => {
                self.found(&query, hits, &archived, pending);
                Vec::new()
            }
            Update::SearchFailed(why) => {
                // A repeat that failed is tried again; nobody asked for it.
                if std::mem::take(&mut self.search.asked) {
                    self.search.lists = 0;
                    return Vec::new();
                }
                self.search.running = false;
                failed(why)
            }
            Update::Main { session, previous } => self.main_opened(session, previous.as_deref()),
            _ => Vec::new(),
        }
    }
}
