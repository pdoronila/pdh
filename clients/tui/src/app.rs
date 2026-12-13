//! TUI state. Keys become [`Action`]s (the main loop performs them against
//! the daemon); daemon events update [`Transcript`]s. No I/O here, so the
//! whole thing is testable without a terminal.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pdh_client::app::{self, Controller, Effect, Intent, NewSession, Now, Request, Shell};
use pdh_client::pdh_protocol::view::{Field, FieldKind};
use pdh_client::pdh_protocol::{self as proto, Event};
use pdh_client::sessions::{self, Folds, Row, RowKey};
use pdh_client::settings::{self, Section};
use pdh_client::{Transcript, Turn};

use crate::input::TextInput;

/// Steps a chat draws at first, and how many more each "show earlier" adds
/// (ADR 0036): laying out every step of a long session took most of a
/// frame, and the chat lays out again with each streamed event.
pub const WINDOW: usize = 80;

/// Which of `turns` to draw within `budget` steps (a turn's user message is
/// one step if its number is > 0, each item one), newest first: the first
/// turn drawn, how many of its items are not drawn, and how many steps are
/// not drawn at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Shown {
    /// Index into `turns` of the first drawn turn.
    pub first: usize,
    /// Items of that turn not drawn.
    pub skip: usize,
    /// Steps not drawn (earlier turns and this turn's skipped items).
    pub hidden: usize,
}

/// The window of `turns` within `budget` steps, newest first.
pub fn window(turns: &[Turn], budget: usize) -> Shown {
    let cost = |t: &Turn| usize::from(t.number > 0) + t.items.len();
    let total: usize = turns.iter().map(cost).sum();
    if total <= budget {
        return Shown::default();
    }
    let mut left = budget;
    for (i, turn) in turns.iter().enumerate().rev() {
        let c = cost(turn);
        if c > left {
            // This turn is cut: its message and its newest items (at least
            // one, so the newest turn always shows something).
            let msg = usize::from(turn.number > 0);
            let items = left
                .saturating_sub(msg)
                .max(usize::from(i + 1 == turns.len()));
            let skip = turn.items.len().saturating_sub(items);
            let drawn = budget - left + msg + (turn.items.len() - skip);
            return Shown {
                first: i,
                skip,
                hidden: total.saturating_sub(drawn),
            };
        }
        left -= c;
    }
    Shown::default()
}

/// Events kept per session for the Log tab.
const LOG_CAP: usize = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Transcript,
    Panels,
    Plugins,
    Log,
}

impl Tab {
    pub const ALL: [Tab; 4] = [Tab::Transcript, Tab::Panels, Tab::Plugins, Tab::Log];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Transcript => "Transcript",
            Tab::Panels => "Panels",
            Tab::Plugins => "Plugins",
            Tab::Log => "Log",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Sessions,
    Main,
    Composer,
}

/// `pdh tui --pane …` (ADR 0044): one thing full-screen instead of the
/// whole TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pane {
    /// One view: `id` as `view_model::find_view` reads it; `global`: the
    /// daemon's global host's (ADR 0038), not a session's.
    View { id: String, global: bool },
    /// The session's events (the Log tab).
    Log,
    /// Main, the sessions and the agents: picks the group's session.
    Sidebar,
    /// The session's transcript, approvals and composer.
    Chat,
    /// The daemon's health and details, and Restart (the GUI's connection
    /// light). Shows no session.
    Daemon,
    /// The Settings page (the GUI's Cmd-,). Shows no session.
    Settings,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Modal {
    NewSession {
        profile: TextInput,
        workspace: TextInput,
        field: usize,
    },
    /// Over every session; what it found is in `ctl.search`.
    Search {
        query: TextInput,
        selected: usize,
    },
    /// A folder to remember (ADR 0039).
    AddWorkspace {
        folder: TextInput,
        name: TextInput,
        field: usize,
    },
    /// A new name for a session or workspace.
    Rename {
        row: RowKey,
        input: TextInput,
    },
    /// y does it, any other key doesn't.
    Confirm {
        question: String,
        intent: Intent,
    },
    /// `slot source` where source is `wasm:<dir>`, `process:<dir>` or
    /// `native:<name>`.
    LoadPlugin {
        input: TextInput,
    },
    LogFilter {
        input: TextInput,
    },
    Help,
}

/// Something for the main loop to do.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// `/name args` through the session's `command@1` plugins.
    RunCommand {
        session: String,
        name: String,
        args: String,
        context: serde_json::Value,
    },
    /// A request `pdh_client::app` made or carries out (ADR 0045).
    Daemon(Request),
    Copy(String),
    /// In Rex (ADR 0044): the pane `spec` names focused, or opened beside
    /// this one (a view's `open`, `/pane`). `cwd`: a shell's folder.
    RexPane {
        spec: crate::rex::PaneSpec,
        cwd: Option<String>,
    },
    /// In a Rex pane: `$EDITOR` on `path` in a split beside this pane.
    RexEdit {
        path: String,
        line: Option<u64>,
    },
    /// In a Rex pane: `rex open` (the browser on the Rex app's computer).
    RexOpen(String),
    /// A CLI's sign-in in a Rex pane of its own.
    RexLogin(String),
    /// Settings: read again what isn't in settings.toml (logins, keys).
    SettingsReload,
    /// The Daemon pane: stop the daemon; this TUI starts a new one.
    DaemonRestart,
    /// `/settings`: shows the Settings page in the Panels tab.
    ShowSettings,
    /// From the dialog: the profile may be a name, the paths start with ~.
    Create(NewSession),
    RefreshPlugins(String),
    Reload {
        session: String,
        slot: String,
    },
    Unload {
        session: String,
        slot: String,
    },
    LoadPlugin {
        session: String,
        slot: String,
        source: proto::PluginSource,
    },
    EditConfig {
        session: String,
        slot: String,
        config: serde_json::Value,
    },
    UiCommand {
        session: String,
        plugin: String,
        command: String,
        args: serde_json::Value,
    },
    PasteImage,
    /// `/agents`, or `/agent` without a name.
    ListAgents(String),
    /// `/models`, or `/model` without a model.
    ListModels(String),
    Quit,
}

/// A composer slash command.
#[derive(Debug, PartialEq)]
pub enum Slash {
    Agents,
    Agent(String),
    Models,
    Model(String, Option<String>),
    /// `/queue`: the messages waiting for the next turn.
    Queue,
    /// `/unqueue <n>` takes the n-th back; `/send <n>` sends it now.
    Unqueue(usize, bool),
    /// `/tasks`: the Panels tab, where the task list is (ADR 0022).
    Tasks,
    /// `/main`: the main session (ADR 0023).
    Main,
    /// `/main new`: a fresh main session; the current one is archived
    /// (typing it is the confirmation).
    MainNew,
    /// `/settings`: a summary of the Settings page (ADR 0024).
    Settings,
    /// `/codemax [on|off]` (ADR 0025); no argument switches it.
    Codemax(Option<bool>),
    /// `/codemode [on|off]` (ADR 0030); no argument switches it.
    CodeMode(Option<bool>),
    /// `/archive` (ADR 0036): this session.
    Archive,
    /// `/archived [query]`.
    Archived(String),
    /// `/unarchive <n|id>`: the n-th of the last `/archived`, or an id; with
    /// neither the archived session on screen.
    Unarchive(String),
    /// `/pane <name>` (ADR 0044): in Rex, bring a PDH pane back (or
    /// forward): sidebar, chat, log, shell or a view.
    Pane(String),
}

/// `/agent planner`, `/model openrouter/deepseek/deepseek-v4-flash`, ...;
/// `None` for ordinary text (including unknown `/words`).
/// `/name args` (not `//...`) as (name, args).
pub fn parse_command(text: &str) -> Option<(String, String)> {
    let rest = text.trim().strip_prefix('/')?;
    if rest.is_empty() || rest.starts_with('/') {
        return None;
    }
    let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    Some((name.to_owned(), args.trim().to_owned()))
}

pub fn parse_slash(text: &str) -> Option<Slash> {
    let text = text.trim();
    let (cmd, arg) = text
        .split_once(char::is_whitespace)
        .map_or((text, ""), |(c, a)| (c, a.trim()));
    match (cmd, arg) {
        ("/agents", _) | ("/agent", "") => Some(Slash::Agents),
        ("/agent", name) => Some(Slash::Agent(name.to_owned())),
        ("/models", _) | ("/model", "") => Some(Slash::Models),
        ("/model", spec) => Some(match spec.split_once('/') {
            Some((p, m)) => Slash::Model(p.to_owned(), Some(m.to_owned())),
            None => Slash::Model(spec.to_owned(), None),
        }),
        ("/queue", "") => Some(Slash::Queue),
        ("/tasks", "") => Some(Slash::Tasks),
        ("/main", "") => Some(Slash::Main),
        ("/main", "new") => Some(Slash::MainNew),
        ("/settings", "") => Some(Slash::Settings),
        ("/codemax", "") => Some(Slash::Codemax(None)),
        ("/codemax", "on") => Some(Slash::Codemax(Some(true))),
        ("/codemax", "off") => Some(Slash::Codemax(Some(false))),
        ("/codemode", "") => Some(Slash::CodeMode(None)),
        ("/codemode", "on") => Some(Slash::CodeMode(Some(true))),
        ("/codemode", "off") => Some(Slash::CodeMode(Some(false))),
        ("/archive", "") => Some(Slash::Archive),
        ("/archived", q) => Some(Slash::Archived(q.to_owned())),
        ("/unarchive", which) => Some(Slash::Unarchive(which.to_owned())),
        ("/pane", what) => Some(Slash::Pane(what.to_owned())),
        ("/unqueue", n) => n.parse().ok().map(|n| Slash::Unqueue(n, false)),
        ("/send", n) => n.parse().ok().map(|n| Slash::Unqueue(n, true)),
        _ => None,
    }
}

/// Selectable rows of a transcript: a turn header, a tool call, or the
/// "show earlier" row above a cut transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    Turn(usize),
    Call(String),
    Earlier,
}

/// The status while the session on screen opens.
const OPENING: &str = "opening the session…";

pub struct App {
    pub logs: HashMap<String, VecDeque<Event>>,
    pub current: Option<String>,
    pub tab: Tab,
    pub focus: Focus,
    pub composer: TextInput,
    pub images: Vec<proto::Image>,
    pub modal: Option<Modal>,
    /// Tool calls shown expanded.
    pub expanded: BTreeSet<String>,
    /// Selected row in the transcript (index into [`App::picks`]).
    pub pick: usize,
    /// How many steps the transcript shows per session, from `WINDOW`
    /// (ADR 0036): grown by the "show earlier" row.
    pub shown_steps: HashMap<String, usize>,
    /// Lines scrolled up from the bottom (0 follows the tail).
    pub scroll: u16,
    pub plugins: Vec<proto::PluginInfo>,
    pub plugin_sel: usize,
    pub log_sel: usize,
    /// Selected action in the Panels tab (`view_model::actions` order).
    pub panel_sel: usize,
    /// An action waiting for its `confirm` answer (y/n).
    pub panel_confirm: Option<pdh_client::view_model::Action>,
    /// Open `details` and chosen tabs in the Panels tab (ADR 0042).
    pub panel_local: pdh_client::view_model::Local,
    /// Form values changed in the Panels tab, by `Field::key`, until the
    /// form is submitted.
    pub panel_values: HashMap<String, String>,
    /// The field of the selected form the keys act on; its submit button
    /// from the number of fields on.
    pub panel_field: usize,
    /// The text field being typed into (by `Field::key`), until Enter
    /// keeps it or Esc drops it.
    pub panel_edit: Option<(String, TextInput)>,
    /// The daemon's global host (ADR 0038), once `/settings` opened it:
    /// its Panels tab holds the Settings sections (ADR 0042). It takes no
    /// turns.
    pub global: Option<String>,
    /// The whole TUI shows Settings (`/settings`) while its Panels tab is
    /// on the global host; and the section chosen there or in the pane.
    pub in_settings: bool,
    pub section: Option<String>,
    /// Views to ask for whole (`ui.resync`): (session, plugin, view).
    pub resync: Vec<(String, String, String)>,
    pub log_filter: String,
    /// The chosen row of the session list.
    pub row: RowKey,
    /// Sessions whose subagents show in it, and workspaces folded away.
    pub open_sessions: BTreeSet<String>,
    pub collapsed: BTreeSet<PathBuf>,
    pub status: String,
    /// What both clients do alike (ADR 0045); it holds each session's
    /// transcript, agent, model and settings, and the messages on their way.
    pub ctl: Controller,
    pub connected: bool,
    pub focused: bool,
    pub defaults: (String, String),
    /// `--pane` (ADR 0044); `None` is the whole TUI.
    pub pane: Option<Pane>,
    /// `--session`: the session a pane shows (id or unique prefix/suffix),
    /// resolved against the session list.
    pub pin: Option<String>,
    /// `--group`: the client group a pane follows (ADR 0044, decision 3).
    pub group: Option<String>,
    /// A pane running in a Rex terminal: `open` actions go to Rex.
    pub rex: bool,
    /// The session the group last heard of (from joining, a
    /// `ui.group.selected`, or this pane's own `ui.group.select`): a
    /// different `current` is announced, this one is not.
    pub announced: Option<String>,
    /// The Daemon pane's last `daemon.info`.
    pub daemon_pane: crate::native::DaemonPane,
    ctrl_c: Option<Instant>,
}

/// What a session is doing right now, from its live transcript.
pub use pdh_client::sessions::Activity;

impl App {
    pub fn new(profile: &str, workspace: &str) -> Self {
        Self {
            logs: HashMap::new(),
            current: None,
            tab: Tab::Transcript,
            focus: Focus::Composer,
            composer: TextInput::default(),
            images: Vec::new(),
            modal: None,
            expanded: BTreeSet::new(),
            pick: 0,
            shown_steps: HashMap::new(),
            scroll: 0,
            plugins: Vec::new(),
            plugin_sel: 0,
            log_sel: 0,
            panel_sel: 0,
            panel_confirm: None,
            panel_local: Default::default(),
            panel_values: HashMap::new(),
            panel_field: 0,
            panel_edit: None,
            global: None,
            in_settings: false,
            section: None,
            resync: Vec::new(),
            log_filter: String::new(),
            row: RowKey::Main,
            open_sessions: BTreeSet::new(),
            collapsed: BTreeSet::new(),
            status: String::new(),
            ctl: Controller::new("pdh-tui"),
            connected: false,
            focused: true,
            defaults: (profile.to_owned(), workspace.to_owned()),
            pane: None,
            pin: None,
            group: None,
            rex: false,
            announced: None,
            daemon_pane: crate::native::DaemonPane::default(),
            ctrl_c: None,
        }
    }

    /// Hands `pdh_client::app` (ADR 0045) what it needs to know, and does
    /// what it decides.
    fn decide(&mut self, f: impl FnOnce(&mut Controller, &Now<'_>) -> Vec<Effect>) -> Vec<Action> {
        let effects = f(
            &mut self.ctl,
            &Now {
                current: self.current.as_deref(),
                composer: self.composer.text(),
                at: Instant::now(),
            },
        );
        effects
            .into_iter()
            .flat_map(|effect| match effect {
                Effect::Daemon(request) => vec![Action::Daemon(request)],
                Effect::Shell(shell) => self.shell(shell),
            })
            .collect()
    }

    /// The user did something.
    pub fn intent(&mut self, intent: Intent) -> Vec<Action> {
        self.decide(|ctl, now| ctl.intent(intent, now))
    }

    /// The daemon answered something.
    pub fn answered(&mut self, update: app::Update) -> Vec<Action> {
        // A read is folded here, where the log and the cursor are; one for
        // a session this TUI already has says nothing new.
        if let app::Update::Read {
            session,
            events: Some(events),
            ..
        } = &update
            && !self.ctl.transcripts.contains_key(session)
        {
            for event in events {
                self.apply(session, event);
            }
        }
        // Its events are the Log tab's too.
        if let app::Update::ArchivedRead { session, events } = &update {
            let log = events.iter().rev().take(LOG_CAP).rev().cloned();
            self.logs.insert(session.clone(), log.collect());
        }
        let listed = matches!(update, app::Update::Sessions(_));
        let archive = matches!(update, app::Update::Archived { .. });
        if matches!(update, app::Update::Created(_) | app::Update::Forked(_)) {
            self.focus = Focus::Composer;
        }
        let mut out = self.decide(|ctl, now| ctl.update(update, now));
        if listed {
            out.extend(self.listed());
        }
        if archive {
            self.status = archived_summary(&self.ctl.archive.list);
        }
        out
    }

    /// The session list came: opens what this TUI shows or watches.
    fn listed(&mut self) -> Vec<Action> {
        // The daemon's pane shows no session.
        if self.session_less() {
            return Vec::new();
        }
        // A pane keeps to its session: `--session`, the global host, or the
        // first live one once it has none.
        match (self.pinned(), &self.pin) {
            (Some(pinned), _) => {
                if self.current.as_deref() != Some(pinned.as_str()) {
                    self.switch_to(&pinned);
                }
            }
            (None, Some(pin)) => self.status = format!("no session {pin} (or more than one)"),
            (None, None) if self.current.is_none() && !self.pane_global() => {
                let live = |s: &&proto::SessionInfo| s.state != proto::SessionState::Stopped;
                let first = self.ctl.sessions.iter().find(live);
                if let Some(id) = first.map(|s| s.session_id.clone()) {
                    self.switch_to(&id);
                }
            }
            (None, None) => {}
        }
        self.open_live()
    }

    /// Opens the session on screen, and where every one shows, every live
    /// one (for notifications).
    pub fn open_live(&mut self) -> Vec<Action> {
        let all = self.attaches_all();
        self.decide(|ctl, now| ctl.open_live(all, now))
    }

    /// Shows `id`, opening it now.
    pub fn open(&mut self, id: &str) -> Vec<Action> {
        self.switch_to(id);
        self.status = if self.ctl.attached(id) {
            String::new()
        } else {
            OPENING.into()
        };
        let mut out = self.intent(Intent::Open(id.to_owned()));
        if self.tab == Tab::Plugins {
            out.push(Action::RefreshPlugins(id.to_owned()));
        }
        out
    }

    fn shell(&mut self, shell: Shell) -> Vec<Action> {
        match shell {
            Shell::Submit {
                session,
                text,
                when,
            } => {
                // What was attached for the command goes with its message.
                let images = if self.composer.text().trim().is_empty() {
                    std::mem::take(&mut self.images)
                } else {
                    Vec::new()
                };
                return self.submit(session, text, images, when);
            }
            Shell::Sent { session, .. } => {
                if self.current.as_deref() == Some(session.as_str()) {
                    self.scroll = 0;
                }
            }
            Shell::SetComposer(text) => {
                if !text.is_empty() {
                    self.focus = Focus::Composer;
                }
                self.composer = TextInput::new(&text);
            }
            Shell::GiveBack { text, mut images } => {
                let typed = self.composer.text().trim();
                let all = match (text.is_empty(), typed.is_empty()) {
                    (false, false) => format!("{text}\n\n{typed}"),
                    (true, _) => typed.to_owned(),
                    (_, true) => text,
                };
                self.composer = TextInput::new(&all);
                images.append(&mut self.images);
                self.images = images;
                self.focus = Focus::Composer;
            }
            Shell::Settled { session, .. } => {
                if self.current.as_deref() == Some(session.as_str()) && self.status == OPENING {
                    self.status.clear();
                }
            }
            Shell::Gone {
                sessions,
                next,
                deleted,
            } => {
                if deleted {
                    for gone in &sessions {
                        self.logs.remove(gone);
                        self.shown_steps.remove(gone);
                    }
                }
                if self.current.take_if(|c| sessions.contains(c)).is_some()
                    && let Some(next) = next
                {
                    let word = std::mem::take(&mut self.status);
                    let out = self.open(&next);
                    self.status = word;
                    return out;
                }
            }
            Shell::Status(s) => self.status = s,
            // The status line is all there is for it: markdown on one line.
            Shell::Note(note) => {
                self.status = note
                    .lines()
                    .map(|l| {
                        l.trim_start_matches(['-', '*', ' '])
                            .replace(['*', '`'], "")
                    })
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ");
            }
            Shell::Copy(text) => return vec![Action::Copy(text)],
            Shell::OpenFile(path) => return self.open_file(path, None),
            Shell::SwitchTo(id) => {
                self.tab = Tab::Transcript;
                return self.open(&id);
            }
            Shell::NewSession => self.open_new_session(),
            Shell::PickAgent { session } => return vec![Action::ListAgents(session)],
            Shell::PickModel { session } => return vec![Action::ListModels(session)],
            Shell::Panels => self.tab = Tab::Panels,
        }
        Vec::new()
    }

    /// A file: the editor beside this pane in Rex. Elsewhere the TUI has no
    /// editor, so it shows the path and copies it.
    fn open_file(&mut self, path: String, line: Option<u64>) -> Vec<Action> {
        if self.rex && !path.is_empty() {
            return vec![Action::RexEdit { path, line }];
        }
        let at = match line {
            Some(l) => format!("{path}:{l}"),
            None => path,
        };
        self.status = format!("{at} (copied)");
        vec![Action::Copy(at)]
    }

    /// A message for `session`; `when` counts only while a turn runs there.
    pub fn submit(
        &mut self,
        session: String,
        text: String,
        images: Vec<proto::Image>,
        when: proto::When,
    ) -> Vec<Action> {
        if self.global.as_deref() == Some(session.as_str()) {
            self.status = "the Settings host takes no turns: pick a session".into();
            return Vec::new();
        }
        self.intent(Intent::Submit {
            session,
            text,
            images,
            when,
        })
    }

    pub fn transcript(&self) -> Option<&Transcript> {
        self.ctl.transcripts.get(self.current.as_deref()?)
    }

    /// The views the Panels tab (or a view pane) draws: every view of the
    /// current session, or only the pane's.
    pub fn shown_views(
        &self,
    ) -> Option<std::borrow::Cow<'_, BTreeMap<(String, String), proto::view::Node>>> {
        let t = self.transcript()?;
        if self.settings_shown() {
            let (sections, at) = self.sections();
            let mut one = BTreeMap::new();
            if let Some(s) = sections.into_iter().nth(at) {
                let key = (s.plugin, s.view);
                let node = t.views.get(&key)?.clone();
                one.insert(key, node);
            }
            return Some(std::borrow::Cow::Owned(one));
        }
        match &self.pane {
            Some(Pane::View { id, .. }) => {
                let key = pdh_client::view_model::find_view(t.views.keys(), id)?;
                let node = t.views.get(&key)?.clone();
                Some(std::borrow::Cow::Owned(BTreeMap::from([(key, node)])))
            }
            _ => Some(std::borrow::Cow::Borrowed(&t.views)),
        }
    }

    /// Whether the panels are the Settings page: its pane, or `/settings`
    /// in the whole TUI.
    pub fn settings_shown(&self) -> bool {
        match self.pane {
            Some(Pane::Settings) => true,
            None => self.in_settings && self.current.is_some() && self.current == self.global,
            _ => false,
        }
    }

    /// The Settings sections and the one shown.
    pub fn sections(&self) -> (Vec<Section>, usize) {
        let host = self.global.as_ref();
        let all = settings::sections(host.and_then(|g| self.ctl.transcripts.get(g)));
        let at = settings::chosen(&all, self.section.as_deref());
        (all, at)
    }

    /// The Settings section `by` further on, around the ends.
    fn turn_section(&mut self, by: isize) -> Vec<Action> {
        let (all, at) = self.sections();
        let n = all.len() as isize;
        let next = (at as isize + by).rem_euclid(n.max(1)) as usize;
        self.section = all.get(next).map(Section::id);
        self.panel_sel = 0;
        self.panel_field = 0;
        self.status.clear();
        self.forget_keys();
        Vec::new()
    }

    /// Whether what shows is the global host's: PDH's own pages, which may
    /// take a key.
    pub fn on_global(&self) -> bool {
        self.global.is_some() && self.current == self.global
    }

    /// Drops what was typed into secret fields and not submitted.
    fn forget_keys(&mut self) {
        let Some(t) = self.transcript() else {
            return;
        };
        let secret: Vec<String> = pdh_client::view_model::actions(&t.views)
            .iter()
            .flat_map(|a| {
                let hidden = a.fields.iter().filter(|f| f.kind == FieldKind::Secret);
                hidden.map(|f| f.key(&view_key(a))).collect::<Vec<_>>()
            })
            .collect();
        self.panel_values.retain(|k, _| !secret.contains(k));
    }

    /// Shows Settings in the Panels tab: `host` is the global host.
    pub fn show_settings(&mut self, host: &str) -> Vec<Action> {
        self.global = Some(host.to_owned());
        let out = self.open(host);
        self.tab = Tab::Panels;
        self.focus = Focus::Main;
        self.in_settings = true;
        out
    }

    /// Whether this TUI opens every live session (the whole TUI and the
    /// sidebar, which show them all), or only its own.
    pub fn attaches_all(&self) -> bool {
        matches!(self.pane, None | Some(Pane::Sidebar))
    }

    /// Whether this TUI takes turns, answers approvals and cancels turns:
    /// the whole TUI and the chat pane.
    pub fn takes_turns(&self) -> bool {
        matches!(self.pane, None | Some(Pane::Chat))
    }

    /// Whether the group's choice moves this pane: not when `--session`
    /// pins it or it shows the global host.
    pub fn follows_group(&self) -> bool {
        self.group.is_some() && self.pin.is_none() && !self.pane_global() && !self.session_less()
    }

    /// Whether this pane shows no session at all (the daemon):
    /// it opens none and follows no group.
    pub fn session_less(&self) -> bool {
        matches!(self.pane, Some(Pane::Daemon))
    }

    /// The session to tell the group about, when this pane chose one it
    /// hasn't heard of: only the sidebar and the chat choose.
    pub fn to_announce(&self) -> Option<String> {
        if !self.follows_group() || !matches!(self.pane, Some(Pane::Sidebar | Pane::Chat)) {
            return None;
        }
        let cur = self.current.clone()?;
        (self.announced.as_deref() != Some(cur.as_str())).then_some(cur)
    }

    /// The group chose `session`.
    pub fn group_selected(&mut self, session: &str) {
        self.announced = Some(session.to_owned());
        if self.follows_group() {
            self.switch_to(session);
        }
    }

    /// Whether this is a pane of the global host's views.
    pub fn pane_global(&self) -> bool {
        matches!(
            &self.pane,
            Some(Pane::View { global: true, .. } | Pane::Settings)
        )
    }

    /// The session `--session` names: an exact id, else the one id that
    /// starts or ends with it.
    pub fn pinned(&self) -> Option<String> {
        let pin = self.pin.as_deref()?;
        let ids = self.ctl.sessions.iter().map(|s| s.session_id.as_str());
        if let Some(id) = ids.clone().find(|id| *id == pin) {
            return Some(id.to_owned());
        }
        let mut hits = ids.filter(|id| id.starts_with(pin) || id.ends_with(pin));
        match (hits.next(), hits.next()) {
            (Some(id), None) => Some(id.to_owned()),
            _ => None,
        }
    }

    /// Applies a daemon event. Returns a notification to raise, if any.
    pub fn apply(&mut self, session: &str, event: &Event) -> Option<String> {
        // Capture the identity of the selected row before the event shifts
        // the window; afterwards it is re-anchored (see `fix_selection`).
        // The transcript is the only thing that decides whether an event
        // applies (a duplicate sequence is ignored), so the cursor and the
        // row list are only touched when there is something to apply.
        let current = self.current.as_deref() == Some(session);
        let would_apply = self
            .ctl
            .transcripts
            .get(session)
            .is_none_or(|t| t.would_apply(event));
        let before = if current && would_apply {
            self.pick_at(self.pick)
        } else {
            None
        };
        let folded = self.ctl.event(session, event, current);
        // A patch that didn't fit: its view is asked for whole (ADR 0042).
        for (plugin, view) in folded.stale {
            self.resync.push((session.to_owned(), plugin, view));
        }
        if !folded.new {
            return None;
        }
        if let Some(before) = before {
            // The event applied and the cursor is re-anchored: the row list
            // is computed once here and reused by `fix_selection_with`.
            let picks = self.picks();
            self.fix_selection_with(&picks, before);
        }
        let log = self.logs.entry(session.to_owned()).or_default();
        log.push_back(event.clone());
        if log.len() > LOG_CAP {
            log.pop_front();
        }
        let current = self.current.as_deref() == Some(session);
        let watching = self.focused && current;
        let title = self.title_of(session);
        let ended = sessions::turn_ended(event);
        if let Some(failed) = ended
            && !current
        {
            let (mark, what) = if failed {
                ("✗", "failed")
            } else {
                ("✓", "finished")
            };
            let who = if self.is_subagent_of_current(session) {
                format!("subagent {title}")
            } else {
                title.clone()
            };
            self.status = format!("{mark} {who} {what}");
        }
        sessions::notification(event, &title, watching)
    }

    /// Whether `session` is an `agent.run` child (at any depth) of
    /// `ancestor`.
    pub fn descends_from(&self, session: &str, ancestor: &str) -> bool {
        pdh_client::sessions::descends_from(&self.ctl.sessions, session, ancestor)
    }

    fn is_subagent_of_current(&self, session: &str) -> bool {
        self.current
            .as_deref()
            .is_some_and(|c| self.descends_from(session, c))
    }

    /// What `session` is doing: from its live transcript when attached,
    /// else from the daemon's session list.
    pub fn activity(&self, session: &str) -> Activity {
        pdh_client::sessions::activity(&self.ctl.sessions, &self.ctl.transcripts, session)
    }

    /// The current session's subagents (any depth) that are still working.
    pub fn busy_subagents(&self) -> Vec<String> {
        let Some(cur) = self.current.as_deref() else {
            return Vec::new();
        };
        pdh_client::sessions::busy_subagents(&self.ctl.sessions, &self.ctl.transcripts, cur)
            .into_iter()
            .map(|s| self.title_of(&s.session_id))
            .collect()
    }

    pub fn title_of(&self, session: &str) -> String {
        self.ctl.title(session)
    }

    /// The approval to show: the oldest pending one in the current session
    /// that the user has not put off.
    pub fn approval(&self) -> Option<&pdh_client::Approval> {
        self.approval_in().map(|(_, a)| a)
    }

    /// The approval to show and the session asking it: the current session
    /// first, then its subagent sessions (`agent.run` children, at any
    /// depth), whose turns the current one is waiting on.
    pub fn approval_in(&self) -> Option<(&str, &pdh_client::Approval)> {
        let current = self.current.as_deref()?;
        self.ctl.approval(current)
    }

    /// A call, then (while it is expanded) the calls its script made.
    fn call_picks(&self, c: &pdh_client::ToolCall, out: &mut Vec<Pick>) {
        out.push(Pick::Call(c.call_id.clone()));
        if self.expanded.contains(&c.call_id) {
            for child in &c.children {
                self.call_picks(child, out);
            }
        }
    }

    /// Which of the current transcript's turns to draw: `first`, `skip`,
    /// `hidden` (ADR 0036).
    pub fn shown(&self) -> Shown {
        let Some(t) = self.transcript() else {
            return Shown::default();
        };
        let budget = self
            .current
            .as_deref()
            .and_then(|id| self.shown_steps.get(id))
            .copied()
            .unwrap_or(WINDOW);
        window(t.turns.as_slice(), budget)
    }

    /// Where the selected row sits in [`App::picks`], re-anchored after a
    /// streamed step shifted the window (a step can drop a call row off the
    /// top). The selected row stays selected when it is still drawn;
    /// otherwise the cursor falls to the header of the turn containing it
    /// (that turn's message is always drawn), or to the "show earlier" row
    /// when the whole turn is hidden. An empty window sets `pick` to 0.
    /// Only tests call it; `apply` passes its own row list.
    #[cfg(test)]
    pub fn fix_selection(&mut self, before: Pick) {
        let picks = self.picks();
        self.fix_selection_with(&picks, before);
    }

    /// Like `fix_selection`, but for a picks list
    /// already computed (the common case: [`apply`](Self::apply) holds one).
    fn fix_selection_with(&mut self, picks: &[Pick], before: Pick) {
        if let Some(pos) = picks.iter().position(|p| p == &before) {
            self.pick = pos;
            return;
        }
        let turn_idx = match &before {
            Pick::Turn(i) => Some(*i),
            Pick::Call(id) => self.turn_index_of_call(id),
            Pick::Earlier => None,
        };
        if let Some(i) = turn_idx
            && let Some(pos) = picks.iter().position(|p| p == &Pick::Turn(i))
        {
            self.pick = pos;
            return;
        }
        // The whole turn (and the call) is hidden: the only row left to
        // show progress is the "show earlier" row, so the cursor lands there.
        if let Some(pos) = picks.iter().position(|p| p == &Pick::Earlier) {
            self.pick = pos;
            return;
        }
        // No "show earlier" row left to land on: either the window is
        // empty (`pick` is set to 0) or it has no earlier steps (the
        // bottom row is the only one left).
        self.pick = if picks.is_empty() { 0 } else { picks.len() - 1 };
    }

    fn turn_index_of_call(&self, call_id: &str) -> Option<usize> {
        self.transcript()?.turns.iter().position(|t| {
            t.items.iter().any(|i| match i {
                pdh_client::Item::Tool(c) => {
                    c.call_id == call_id || c.children.iter().any(|k| k.call_id == call_id)
                }
                _ => false,
            })
        })
    }

    /// The row `index` within `c`'s rows as [`call_picks`](Self::call_picks)
    /// lays them out from `*at`, advancing `*at` past them when it is not
    /// there.
    fn call_pick_at(&self, c: &pdh_client::ToolCall, index: usize, at: &mut usize) -> Option<Pick> {
        if *at == index {
            return Some(Pick::Call(c.call_id.clone()));
        }
        *at += 1;
        if self.expanded.contains(&c.call_id) {
            for child in &c.children {
                if let Some(p) = self.call_pick_at(child, index, at) {
                    return Some(p);
                }
            }
        }
        None
    }

    /// The pick at `index` without building the whole list: cheap, only the
    /// window and the row it lands on are touched.
    pub(crate) fn pick_at(&self, index: usize) -> Option<Pick> {
        let t = self.transcript()?;
        let shown = self.shown();
        let hidden = usize::from(shown.hidden > 0);
        if shown.hidden > 0 && index == 0 {
            return Some(Pick::Earlier);
        }
        let mut i = hidden;
        for (n, turn) in t.turns.iter().enumerate().skip(shown.first) {
            if turn.number > 0 {
                if i == index {
                    return Some(Pick::Turn(n));
                }
                i += 1;
            }
            let start = if n == shown.first { shown.skip } else { 0 };
            for item in turn.items.iter().skip(start) {
                if let pdh_client::Item::Tool(c) = item
                    && let Some(p) = self.call_pick_at(c, index, &mut i)
                {
                    return Some(p);
                }
            }
        }
        None
    }

    pub fn picks(&self) -> Vec<Pick> {
        let mut out = Vec::new();
        let Some(t) = self.transcript() else {
            return out;
        };
        let shown = self.shown();
        if shown.hidden > 0 {
            out.push(Pick::Earlier);
        }
        let skip = shown.skip;
        for (i, turn) in t.turns.iter().enumerate().skip(shown.first) {
            if turn.number > 0 {
                out.push(Pick::Turn(i));
            }
            let start = if i == shown.first { skip } else { 0 };
            for item in turn.items.iter().skip(start) {
                if let pdh_client::Item::Tool(c) = item {
                    self.call_picks(c, &mut out);
                }
            }
        }
        out
    }

    pub fn log_events(&self) -> Vec<&Event> {
        let Some(id) = &self.current else {
            return Vec::new();
        };
        let globs: Vec<String> = self
            .log_filter
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        self.logs
            .get(id)
            .map(|l| {
                l.iter()
                    .filter(|e| proto::topic_matches(&globs, &e.topic))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Handles a key; returns what to do about it.
    pub fn on_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Global keys first.
        match key.code {
            KeyCode::Char('q') if ctrl => return vec![Action::Quit],
            KeyCode::Char('c') if ctrl => return self.ctrl_c(),
            _ => {}
        }
        if self.modal.is_some() {
            return self.modal_key(key);
        }
        if let Some(pane) = &self.pane {
            // Only the chat takes turns and answers approvals (ADR 0044).
            match pane {
                Pane::View { .. } | Pane::Settings => return self.panels_key(key),
                Pane::Log => return self.log_key(key),
                Pane::Daemon => return self.daemon_key(key),
                Pane::Sidebar => {
                    let out = self.sessions_key(key);
                    self.focus = Focus::Sessions;
                    return out;
                }
                Pane::Chat => {
                    // The transcript and the composer; no session list and
                    // no other tabs.
                    if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
                        self.focus = match self.focus {
                            Focus::Composer => Focus::Main,
                            _ => Focus::Composer,
                        };
                        return Vec::new();
                    }
                    if key.code == KeyCode::Char('t') && ctrl {
                        return Vec::new();
                    }
                }
            }
        }
        if let Some((session, approval)) =
            self.approval_in().map(|(s, a)| (s.to_owned(), a.clone()))
        {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    return self.intent(Intent::Approve {
                        session,
                        call_id: approval.call_id,
                        approved: true,
                        stop: false,
                    });
                }
                KeyCode::Char('n') | KeyCode::Char('N') => {
                    return self.intent(Intent::Approve {
                        session,
                        call_id: approval.call_id,
                        approved: false,
                        stop: false,
                    });
                }
                // Deny and stop: only for a call a script made.
                KeyCode::Char('s') | KeyCode::Char('S') if approval.parent.is_some() => {
                    return self.intent(Intent::Approve {
                        session,
                        call_id: approval.call_id,
                        approved: false,
                        stop: true,
                    });
                }
                KeyCode::Esc => {
                    return self.intent(Intent::Defer(approval.call_id));
                }
                _ => {}
            }
        }
        if self.panel_edit.is_some() && self.focus == Focus::Main && self.tab == Tab::Panels {
            return self.panels_key(key);
        }
        match key.code {
            KeyCode::Char('n') if ctrl => {
                self.open_new_session();
                return Vec::new();
            }
            KeyCode::Char('f') if ctrl => {
                self.open_search();
                return Vec::new();
            }
            KeyCode::Char('t') if ctrl => {
                self.next_tab();
                return self.on_tab_change();
            }
            KeyCode::Char('v') if ctrl && self.focus == Focus::Composer => {
                return vec![Action::PasteImage];
            }
            KeyCode::Tab => {
                self.focus = match self.focus {
                    Focus::Sessions => Focus::Main,
                    Focus::Main => Focus::Composer,
                    Focus::Composer => Focus::Sessions,
                };
                return Vec::new();
            }
            KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Sessions => Focus::Composer,
                    Focus::Main => Focus::Sessions,
                    Focus::Composer => Focus::Main,
                };
                return Vec::new();
            }
            KeyCode::F(1) => {
                self.modal = Some(Modal::Help);
                return Vec::new();
            }
            _ => {}
        }
        match self.focus {
            Focus::Composer => self.composer_key(key),
            Focus::Sessions => self.sessions_key(key),
            Focus::Main => match self.tab {
                Tab::Transcript => self.transcript_key(key),
                Tab::Panels => self.panels_key(key),
                Tab::Plugins => self.plugins_key(key),
                Tab::Log => self.log_key(key),
            },
        }
    }

    /// Ctrl-C: cancel a running turn; twice within a second quits.
    fn ctrl_c(&mut self) -> Vec<Action> {
        let now = Instant::now();
        if self
            .ctrl_c
            .is_some_and(|t| now.duration_since(t).as_millis() < 1000)
        {
            return vec![Action::Quit];
        }
        self.ctrl_c = Some(now);
        match (
            &self.current,
            self.transcript().is_some_and(Transcript::running),
        ) {
            // Only the chat (or the whole TUI) cancels: the turn is its.
            (Some(id), true) if self.takes_turns() => {
                self.status = "cancelling the turn (Ctrl-C again to quit)".into();
                vec![Action::Daemon(Request::Cancel(id.clone()))]
            }
            _ => {
                self.status = "press Ctrl-C again to quit".into();
                Vec::new()
            }
        }
    }

    fn next_tab(&mut self) {
        let i = Tab::ALL.iter().position(|t| *t == self.tab).unwrap_or(0);
        self.tab = Tab::ALL[(i + 1) % Tab::ALL.len()];
    }

    fn on_tab_change(&self) -> Vec<Action> {
        match (&self.current, self.tab) {
            (Some(id), Tab::Plugins) => vec![Action::RefreshPlugins(id.clone())],
            _ => Vec::new(),
        }
    }

    pub fn open_new_session(&mut self) {
        self.open_new_session_in(None);
    }

    /// The last search is still there.
    fn open_search(&mut self) {
        self.modal = Some(Modal::Search {
            query: TextInput::new(&self.ctl.search.query),
            selected: 0,
        });
    }

    fn open_new_session_in(&mut self, folder: Option<&Path>) {
        self.modal = Some(Modal::NewSession {
            profile: TextInput::new(&self.defaults.0),
            workspace: match folder {
                Some(f) => TextInput::new(&f.to_string_lossy()),
                None => TextInput::new(&self.defaults.1),
            },
            field: 0,
        });
    }

    fn composer_key(&mut self, key: KeyEvent) -> Vec<Action> {
        match key.code {
            KeyCode::Enter if !key.modifiers.contains(KeyModifiers::ALT) => {
                if self.composer.text().trim().is_empty() && self.images.is_empty() {
                    return Vec::new();
                }
                // These need no session.
                match parse_slash(self.composer.text()) {
                    Some(Slash::Pane(what)) => {
                        self.composer.take();
                        return self.open_pane(&what);
                    }
                    Some(Slash::Settings) => {
                        self.composer.take();
                        self.status = "reading settings…".into();
                        return vec![Action::ShowSettings];
                    }
                    _ => {}
                }
                let Some(session) = self.current.clone() else {
                    self.status = "no session: Ctrl-N to start one".into();
                    self.open_new_session();
                    return Vec::new();
                };
                if let Some(slash) = parse_slash(self.composer.text()) {
                    self.composer.take();
                    let queued = self
                        .transcript()
                        .map(|t| t.queued.clone())
                        .unwrap_or_default();
                    match slash {
                        Slash::Queue => {
                            self.status = if queued.is_empty() {
                                "nothing queued".into()
                            } else {
                                queued
                                    .iter()
                                    .enumerate()
                                    .map(|(i, (_, t))| format!("{}: {t}", i + 1))
                                    .collect::<Vec<_>>()
                                    .join(" · ")
                            };
                            return Vec::new();
                        }
                        Slash::Unqueue(n, send) => {
                            let Some((id, _)) = n.checked_sub(1).and_then(|i| queued.get(i)) else {
                                self.status = format!("no queued message {n} (/queue lists them)");
                                return Vec::new();
                            };
                            let id = id.clone();
                            return self.intent(Intent::Unqueue { session, id, send });
                        }
                        Slash::Tasks => {
                            self.tab = Tab::Panels;
                            self.focus = Focus::Main;
                            return Vec::new();
                        }
                        Slash::Main => {
                            return self.intent(Intent::OpenMain { profile: None });
                        }
                        Slash::MainNew => {
                            return self.intent(Intent::NewMain { profile: None });
                        }
                        Slash::Codemax(on) => return self.intent(Intent::Codemax(on)),
                        Slash::CodeMode(on) => return self.intent(Intent::CodeMode(on)),
                        Slash::Archive => {
                            return self.intent(Intent::Archive(session));
                        }
                        Slash::Archived(query) => {
                            self.status = "reading the archive…".into();
                            return self.intent(Intent::ListArchive(query));
                        }
                        Slash::Unarchive(which) => {
                            return match self.archived_id(&which) {
                                Some(id) => self.intent(Intent::Restore(id)),
                                None => {
                                    self.status = format!(
                                        "no archived session {which} (/archived lists them)"
                                    );
                                    Vec::new()
                                }
                            };
                        }
                        _ => {}
                    }
                    return vec![match slash {
                        Slash::Queue
                        | Slash::Unqueue(..)
                        | Slash::Tasks
                        | Slash::Main
                        | Slash::MainNew
                        | Slash::Settings
                        | Slash::Codemax(_)
                        | Slash::CodeMode(_)
                        | Slash::Archive
                        | Slash::Archived(_)
                        | Slash::Unarchive(_)
                        | Slash::Pane(_) => {
                            unreachable!("handled above")
                        }
                        Slash::Agents => Action::ListAgents(session),
                        Slash::Agent(name) => Action::Daemon(Request::SetAgent { session, name }),
                        Slash::Models => Action::ListModels(session),
                        Slash::Model(provider, model) => Action::Daemon(Request::SetModel {
                            session,
                            provider,
                            model,
                        }),
                    }];
                }
                if let Some((name, args)) = parse_command(self.composer.text()) {
                    self.composer.take();
                    let context = self.ctl.command_context(&session);
                    self.status = format!("/{name}");
                    return vec![Action::RunCommand {
                        session,
                        name,
                        args,
                        context,
                    }];
                }
                if let Some(rest) = self.composer.text().trim().strip_prefix("//") {
                    // `//text` sends `/text` as a message.
                    self.composer = TextInput::new(&format!("/{rest}"));
                }
                // While a turn runs, Enter steers into it (Ctrl-L queues).
                self.scroll = 0;
                let text = self.composer.take();
                let images = std::mem::take(&mut self.images);
                self.submit(session, text, images, proto::When::Steer)
            }
            // Ctrl-L ("later"): queue for the next turn (a plain send when
            // idle).
            KeyCode::Char('l')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !self.composer.text().trim().is_empty() =>
            {
                let Some(session) = self.current.clone() else {
                    return Vec::new();
                };
                let text = self.composer.take();
                let images = std::mem::take(&mut self.images);
                self.submit(session, text, images, proto::When::Queue)
            }
            KeyCode::Esc => {
                self.focus = Focus::Main;
                Vec::new()
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_add(10);
                Vec::new()
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_sub(10);
                Vec::new()
            }
            KeyCode::Backspace if self.composer.is_empty() && !self.images.is_empty() => {
                self.images.pop();
                Vec::new()
            }
            _ => {
                self.composer.handle(key, true);
                Vec::new()
            }
        }
    }

    /// The session list as it is drawn, and which row is chosen. A session
    /// folded away or gone gives its place to the one on screen.
    pub fn rows(&self) -> (Vec<Row>, usize) {
        let rows = sessions::rows(
            &self.ctl.sessions,
            &self.ctl.workspaces,
            Folds {
                open_sessions: &self.open_sessions,
                collapsed: &self.collapsed,
            },
        );
        let at = |key: &RowKey| rows.iter().position(|r| r.key() == *key);
        let current = || at(&RowKey::Session(self.current.clone()?));
        let row = at(&self.row).or_else(current).unwrap_or(0);
        (rows, row)
    }

    fn sessions_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let (rows, at) = self.rows();
        let Some(row) = rows.get(at) else {
            return Vec::new();
        };
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                self.row = rows[(at + 1).min(rows.len() - 1)].key();
            }
            KeyCode::Up | KeyCode::Char('k') => self.row = rows[at.saturating_sub(1)].key(),
            KeyCode::Enter => match row {
                Row::Main(_) => {
                    self.focus = Focus::Composer;
                    return self.intent(Intent::OpenMain { profile: None });
                }
                Row::Workspace { .. } => self.fold(row),
                Row::Session { info, .. } => {
                    self.focus = Focus::Composer;
                    return self.open(&info.session_id.clone());
                }
            },
            KeyCode::Char(' ') => self.fold(row),
            KeyCode::Char('n') => {
                let folder = match row {
                    Row::Main(_) => None,
                    Row::Workspace { workspace, .. } => workspace.as_ref().map(|w| w.path.clone()),
                    Row::Session { info, .. } => info.workspace.clone(),
                };
                self.open_new_session_in(folder.as_deref());
            }
            KeyCode::Char('w') => {
                self.modal = Some(Modal::AddWorkspace {
                    folder: TextInput::default(),
                    name: TextInput::default(),
                    field: 0,
                })
            }
            KeyCode::Char('r') => {
                let name = match row {
                    Row::Session { info, .. } => info.title.clone().unwrap_or_default(),
                    Row::Workspace {
                        workspace: Some(w), ..
                    } => w.name.clone(),
                    _ => return self.not_for(row),
                };
                self.modal = Some(Modal::Rename {
                    row: row.key(),
                    input: TextInput::new(&name),
                });
            }
            KeyCode::Char('d') => {
                let (question, intent) = match row {
                    Row::Session {
                        info, subagents, ..
                    } => {
                        let title = self.title_of(&info.session_id);
                        let with = match subagents {
                            0 => String::new(),
                            1 => " and its subagent".into(),
                            n => format!(" and its {n} subagents"),
                        };
                        (
                            format!("Delete \"{title}\"{with}? This can't be undone."),
                            Intent::Delete(info.session_id.clone()),
                        )
                    }
                    Row::Workspace {
                        workspace: Some(w), ..
                    } => (
                        format!("Remove the workspace {}? Its sessions stay.", w.name),
                        Intent::RemoveWorkspace(w.path.clone()),
                    ),
                    _ => return self.not_for(row),
                };
                self.modal = Some(Modal::Confirm { question, intent });
            }
            KeyCode::Char('a') => match row {
                Row::Session { info, .. } => {
                    return self.intent(Intent::Archive(info.session_id.clone()));
                }
                _ => return self.not_for(row),
            },
            KeyCode::Char('x') => match row {
                Row::Session { info, .. } | Row::Main(Some(info)) => {
                    return self.intent(Intent::Stop(info.session_id.clone()));
                }
                _ => return self.not_for(row),
            },
            KeyCode::Char('/') => self.open_search(),
            _ => {}
        }
        Vec::new()
    }

    /// Folds or unfolds a workspace, or a session's subagents.
    fn fold(&mut self, row: &Row) {
        match row {
            Row::Main(_) => {}
            Row::Workspace { workspace, .. } => {
                let key = workspace.as_ref().map(|w| w.path.clone());
                let key = key.unwrap_or_default();
                if !self.collapsed.remove(&key) {
                    self.collapsed.insert(key);
                }
            }
            Row::Session { info, .. } => {
                if !self.open_sessions.remove(&info.session_id) {
                    self.open_sessions.insert(info.session_id.clone());
                }
            }
        }
    }

    fn not_for(&mut self, row: &Row) -> Vec<Action> {
        self.status = match row {
            Row::Main(_) => "not for Main: /main new starts a fresh one",
            Row::Workspace {
                workspace: None, ..
            } => "Other is not a workspace: it holds sessions in no listed folder",
            _ => "only for a session",
        }
        .into();
        Vec::new()
    }

    /// `/pane <what>`: the pane, in Rex. A shell opens in the session's
    /// workspace.
    fn open_pane(&mut self, what: &str) -> Vec<Action> {
        match crate::rex::PaneSpec::parse(what) {
            Ok(spec) => {
                let cwd = self.current.as_deref().and_then(|id| {
                    self.ctl
                        .sessions
                        .iter()
                        .find(|s| s.session_id == id)
                        .and_then(|s| s.workspace.as_ref())
                        .map(|w| w.display().to_string())
                });
                vec![Action::RexPane { spec, cwd }]
            }
            Err(usage) => {
                self.status = usage;
                Vec::new()
            }
        }
    }

    /// The Daemon pane: R twice restarts the daemon.
    fn daemon_key(&mut self, key: KeyEvent) -> Vec<Action> {
        match key.code {
            KeyCode::Char('R') | KeyCode::Char('r') if self.daemon_pane.armed => {
                self.daemon_pane.armed = false;
                self.status = "restarting the daemon…".into();
                vec![Action::DaemonRestart]
            }
            KeyCode::Char('R') | KeyCode::Char('r') => {
                self.daemon_pane.armed = true;
                self.status =
                    "press R again to restart the daemon (running turns stop; sessions resume)"
                        .into();
                Vec::new()
            }
            _ => {
                if self.daemon_pane.armed {
                    self.daemon_pane.armed = false;
                    self.status = "not restarted".into();
                }
                Vec::new()
            }
        }
    }

    /// Makes `id` the current session (resetting per-session view state).
    pub fn switch_to(&mut self, id: &str) {
        self.ctl.unread.remove(id);
        if self.current.as_deref() != Some(id) {
            self.forget_keys();
            self.current = Some(id.to_owned());
            self.pick = 0;
            self.scroll = 0;
            self.plugins.clear();
            self.plugin_sel = 0;
            self.log_sel = 0;
            self.panel_sel = 0;
            self.panel_field = 0;
            self.panel_edit = None;
            self.in_settings = false;
        }
        self.row = match self.ctl.main_id() {
            Some(main) if main == id => RowKey::Main,
            _ => RowKey::Session(id.to_owned()),
        };
    }

    fn transcript_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let picks = self.picks();
        match key.code {
            KeyCode::Down | KeyCode::Char('j') if !picks.is_empty() => {
                self.pick = (self.pick + 1).min(picks.len() - 1);
            }
            KeyCode::Up | KeyCode::Char('k') => self.pick = self.pick.saturating_sub(1),
            KeyCode::Char('G') | KeyCode::End => {
                self.pick = picks.len().saturating_sub(1);
                self.scroll = 0;
            }
            KeyCode::Char('g') | KeyCode::Home => self.pick = 0,
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(10),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::Enter | KeyCode::Char(' ') => match picks.get(self.pick) {
                Some(Pick::Call(id)) => {
                    if !self.expanded.remove(id) {
                        self.expanded.insert(id.clone());
                    }
                }
                // "Show earlier" (ADR 0036): draw WINDOW more steps.
                Some(Pick::Earlier) => {
                    if let Some(id) = self.current.clone() {
                        let budget = self.shown_steps.get(&id).copied().unwrap_or(WINDOW);
                        self.shown_steps.insert(id, budget.saturating_add(WINDOW));
                    }
                }
                _ => {}
            },
            KeyCode::Char('f') => {
                let turn = match picks.get(self.pick) {
                    Some(Pick::Turn(i)) => self.transcript().map(|t| t.turns[*i].number),
                    Some(Pick::Call(id)) => self.turn_of_call(id),
                    Some(Pick::Earlier) | None => None,
                };
                if let (Some(turn), Some(session)) = (turn, self.current.clone()) {
                    return vec![Action::Daemon(Request::Fork {
                        session,
                        turn: turn as u64,
                    })];
                }
            }
            KeyCode::Char('i') | KeyCode::Esc => self.focus = Focus::Composer,
            _ => {}
        }
        Vec::new()
    }

    fn turn_of_call(&self, call_id: &str) -> Option<usize> {
        self.transcript()?
            .turns
            .iter()
            .find(|t| {
                t.items.iter().any(|i| {
                    matches!(i, pdh_client::Item::Tool(c)
                        if c.call_id == call_id || c.children.iter().any(|k| k.call_id == call_id))
                })
            })
            .map(|t| t.number)
    }

    fn panels_key(&mut self, key: KeyEvent) -> Vec<Action> {
        // A pending confirmation (ADR 0042): y runs it, anything else
        // cancels it.
        if let Some(a) = self.panel_confirm.take() {
            if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                return self.run_panel_action(a);
            }
            self.status = "cancelled".into();
            return Vec::new();
        }
        if self.settings_shown() && self.panel_edit.is_none() {
            let in_pane = self.pane.is_some();
            match key.code {
                KeyCode::Char(']') => return self.turn_section(1),
                KeyCode::Char('[') => return self.turn_section(-1),
                // In the whole TUI, Tab goes to the composer.
                KeyCode::Tab if in_pane => return self.turn_section(1),
                KeyCode::BackTab if in_pane => return self.turn_section(-1),
                KeyCode::Char('r') => {
                    self.status = "reading Settings…".into();
                    return vec![Action::SettingsReload];
                }
                _ => {}
            }
        }
        let actions = self
            .shown_views()
            .map(|v| pdh_client::view_model::actions_local(&v, Some(&self.panel_local)))
            .unwrap_or_default();
        let form = actions
            .get(self.panel_sel)
            .filter(|a| !a.fields.is_empty())
            .cloned();
        if let Some((editing, mut input)) = self.panel_edit.take() {
            let field = form.as_ref().and_then(|a| {
                let f = a.fields.get(self.panel_field)?;
                (f.key(&view_key(a)) == editing).then(|| (a.clone(), f.kind))
            });
            // The view changed under it: the field is gone.
            let Some((a, kind)) = field else {
                self.status = "that field is gone".into();
                return Vec::new();
            };
            match key.code {
                KeyCode::Esc => self.status = "not changed".into(),
                // Alt-Enter is a new line in a multiline field.
                KeyCode::Enter if !key.modifiers.contains(KeyModifiers::ALT) => {
                    self.panel_values.insert(editing, input.take());
                    let last = self.panel_field + 1 >= a.fields.len();
                    if a.live {
                        return self.run_panel_action(a);
                    }
                    // On to the next field, or Submit after the last.
                    self.panel_field += 1;
                    self.status = if last {
                        format!("Enter: {}", a.label)
                    } else {
                        String::new()
                    };
                }
                _ => {
                    input.handle(key, kind == FieldKind::Multiline);
                    self.panel_edit = Some((editing, input));
                }
            }
            return Vec::new();
        }
        // A form's stops: its fields, then its submit button (if drawn).
        let stops =
            |a: &pdh_client::view_model::Action| a.fields.len() + usize::from(a.has_submit());
        match key.code {
            // Through a form's fields, then on to the next action. Hidden
            // ones (a closed `details`, another tab) are skipped.
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab if !actions.is_empty() => {
                if let Some(a) = &form
                    && self.panel_field + 1 < stops(a)
                {
                    self.panel_field += 1;
                    self.describe_field(a);
                    return Vec::new();
                }
                if let Some(i) = (self.panel_sel + 1..actions.len()).find(|&i| !actions[i].hidden) {
                    self.panel_sel = i;
                    self.panel_field = 0;
                    self.describe_selected(&actions);
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(a) = &form
                    && self.panel_field > 0
                {
                    self.panel_field = self.panel_field.min(stops(a)) - 1;
                    self.describe_field(a);
                    return Vec::new();
                }
                if let Some(i) = (0..self.panel_sel.min(actions.len()))
                    .rev()
                    .find(|&i| !actions[i].hidden)
                {
                    self.panel_sel = i;
                    // Into a form from below: its last stop.
                    self.panel_field = stops(&actions[i]).saturating_sub(1);
                    self.describe_selected(&actions);
                }
            }
            // A form's fields (ADR 0042): Space or Enter changes a toggle or
            // a select (←/→ too) and types into the others; a live form
            // submits as it changes.
            KeyCode::Left | KeyCode::Right | KeyCode::Char('h') | KeyCode::Char('l') => {
                let back = matches!(key.code, KeyCode::Left | KeyCode::Char('h'));
                if let Some(a) = form
                    && a.fields.get(self.panel_field).is_some_and(|f| {
                        use FieldKind::{Number, Select, Toggle};
                        matches!(f.kind, Toggle | Select | Number)
                    })
                {
                    return self.change_field(a, back);
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(a) = &form
                    && self.panel_field < a.fields.len()
                {
                    return self.edit_field(a.clone());
                }
                if let Some(a) = actions.get(self.panel_sel) {
                    if !a.enabled() {
                        self.status = format!("{} is disabled", a.label);
                    } else if !a.confirm.is_empty() {
                        self.status = format!("{} (y/n)", a.confirm);
                        self.panel_confirm = Some(a.clone());
                    } else {
                        return self.run_panel_action(a.clone());
                    }
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// A form field's value in the Panels tab: changed here, else drawn.
    fn field_value(&self, a: &pdh_client::view_model::Action, f: &Field) -> String {
        self.panel_values
            .get(&f.key(&view_key(a)))
            .cloned()
            .unwrap_or_else(|| f.value.clone())
    }

    /// Says what the keys do on the form's chosen field.
    fn describe_field(&mut self, a: &pdh_client::view_model::Action) {
        let Some(f) = a.fields.get(self.panel_field) else {
            self.status = format!("Enter: {}", a.label);
            return;
        };
        let label = if f.label.is_empty() {
            &f.name
        } else {
            &f.label
        };
        self.status = match f.kind {
            FieldKind::Toggle => format!("{label}: Space switches it"),
            FieldKind::Select => format!("{label}: ←/→ or Space pick"),
            FieldKind::Number => format!("{label}: ←/→ change it, Enter types into it"),
            _ => format!("{label}: Enter types into it"),
        };
    }

    /// What the selection came to: a form's field, or a tooltip.
    fn describe_selected(&mut self, actions: &[pdh_client::view_model::Action]) {
        let Some(a) = actions.get(self.panel_sel) else {
            return;
        };
        if !a.fields.is_empty() {
            self.describe_field(a);
        } else if !a.tooltip.is_empty() {
            self.status = a.tooltip.clone();
        }
    }

    /// Space or Enter on a field: the next value, or typing into it.
    fn edit_field(&mut self, a: pdh_client::view_model::Action) -> Vec<Action> {
        let Some(f) = a.fields.get(self.panel_field).cloned() else {
            return Vec::new();
        };
        if matches!(f.kind, FieldKind::Toggle | FieldKind::Select) {
            return self.change_field(a, false);
        }
        if !f.credential.is_empty() && !self.on_global() {
            self.status = pdh_client::view_model::NOT_OWN.into();
            return Vec::new();
        }
        if !a.enabled() {
            self.status = format!("{} is disabled", a.label);
            return Vec::new();
        }
        let value = self.field_value(&a, &f);
        self.panel_edit = Some((f.key(&view_key(&a)), TextInput::new(&value)));
        self.status = if f.kind == FieldKind::Multiline {
            "Enter keeps it · Ctrl-J new line · Esc drops the change".into()
        } else {
            "Enter keeps it · Esc drops the change".into()
        };
        Vec::new()
    }

    /// The next value of a toggle or select (`back`: the one before); a
    /// live form (`submit_on: "change"`) is submitted with it.
    fn change_field(&mut self, a: pdh_client::view_model::Action, back: bool) -> Vec<Action> {
        let Some(f) = a.fields.get(self.panel_field).cloned() else {
            return Vec::new();
        };
        if !a.enabled() {
            self.status = format!("{} is disabled", a.label);
            return Vec::new();
        }
        let value = self.field_value(&a, &f);
        let next = match f.kind {
            FieldKind::Number => f.stepped(&value, !back),
            FieldKind::Toggle => {
                if f.typed(&value) == serde_json::Value::Bool(true) {
                    "false".to_owned()
                } else {
                    "true".to_owned()
                }
            }
            _ => {
                let n = f.options.len().max(1);
                let at = f.options.iter().position(|o| o.value == value);
                let i = match (at, back) {
                    (Some(i), true) => (i + n - 1) % n,
                    (Some(i), false) => (i + 1) % n,
                    (None, _) => 0,
                };
                f.options
                    .get(i)
                    .map_or_else(|| value.clone(), |o| o.value.clone())
            }
        };
        self.panel_values.insert(f.key(&view_key(&a)), next);
        if a.live {
            return self.run_panel_action(a);
        }
        Vec::new()
    }

    /// Runs a view action: its command (through `ui.command`), then what
    /// it asks the client to open (ADR 0042, decision 3).
    fn run_panel_action(&mut self, a: pdh_client::view_model::Action) -> Vec<Action> {
        if let Some(l) = &a.local {
            self.panel_local.apply(l);
            return Vec::new();
        }
        let Some(session) = self.current.clone() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if !a.command.is_empty() {
            // A form sends its values as changed here (then forgets them:
            // the plugin's next render draws what it kept).
            let args = if a.fields.is_empty() {
                a.args.clone()
            } else {
                let args =
                    pdh_client::view_model::form_args(&a.fields, |f| self.field_value(&a, f));
                // Keys go to the keychain, ahead of the form they were
                // typed in.
                let keys = pdh_client::view_model::form_keys(&a.fields, self.on_global(), |f| {
                    self.field_value(&a, f)
                });
                out.extend(
                    keys.into_iter()
                        .map(|k| Action::Daemon(Request::Credential(k))),
                );
                let view = view_key(&a);
                for f in &a.fields {
                    self.panel_values.remove(&f.key(&view));
                }
                args
            };
            if !a.live {
                self.status = format!("{} → {}", a.label, a.command);
            }
            out.push(Action::UiCommand {
                session,
                plugin: a.plugin.clone(),
                command: a.command.clone(),
                args,
            });
        }
        let Some(open) = a.open else {
            return out;
        };
        match open.kind.as_str() {
            "session" if !open.id.is_empty() => {
                let id = open.id.clone();
                self.tab = Tab::Transcript;
                out.extend(self.open(&id));
            }
            "view" if self.rex => {
                let id = self.transcript().map(|t| {
                    pdh_client::view_model::view_id(t.views.keys(), &open.plugin, &open.view)
                });
                // A view pane asked for its own view: it is here already.
                let key = (open.plugin.clone(), open.view.clone());
                let own = matches!(self.pane, Some(Pane::View { .. }))
                    && self.shown_views().is_some_and(|v| v.contains_key(&key));
                match id {
                    Some(id) if !own => out.push(Action::RexPane {
                        spec: crate::rex::PaneSpec::View {
                            id,
                            global: self.pane_global(),
                        },
                        cwd: None,
                    }),
                    _ => self.status = format!("{} · {}", open.plugin, open.view),
                }
            }
            "view" => {
                self.tab = Tab::Panels;
                if let Some(i) = self.shown_views().and_then(|v| {
                    pdh_client::view_model::actions(&v)
                        .iter()
                        .position(|x| x.plugin == open.plugin && x.view == open.view)
                }) {
                    self.panel_sel = i;
                }
                self.status = format!("{} · {}", open.plugin, open.view);
            }
            "insert" => {
                self.composer = TextInput::new(&open.text);
                self.focus = Focus::Composer;
                self.status = "inserted into the composer".into();
            }
            "copy" => out.push(Action::Copy(open.text.clone())),
            "url" if self.rex => match open.safe_url() {
                Some(url) => out.push(Action::RexOpen(url.to_owned())),
                None => self.status = "not an http(s) link".into(),
            },
            "url" => match open.safe_url() {
                Some(url) => {
                    self.status = format!("{url} (copied)");
                    out.push(Action::Copy(url.to_owned()));
                }
                None => self.status = "not an http(s) link".into(),
            },
            "login" => match settings::login_command(&open.id) {
                Some(cmd) if self.rex => out.push(Action::RexLogin(cmd.to_owned())),
                Some(cmd) => {
                    out.push(Action::Copy(cmd.to_owned()));
                    self.status = format!("copied `{cmd}`: run it in a shell, then Check again");
                }
                None => self.status = format!("no login for {}", open.id),
            },
            "file" => out.extend(self.open_file(open.path.clone(), open.line)),
            other => self.status = format!("can't open {other:?}"),
        }
        out
    }

    fn plugins_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let Some(session) = self.current.clone() else {
            return Vec::new();
        };
        let n = self.plugins.len();
        let slot = self
            .plugins
            .get(self.plugin_sel)
            .and_then(|p| p.slot.clone());
        match key.code {
            KeyCode::Down | KeyCode::Char('j') if n > 0 => {
                self.plugin_sel = (self.plugin_sel + 1).min(n - 1)
            }
            KeyCode::Up | KeyCode::Char('k') => self.plugin_sel = self.plugin_sel.saturating_sub(1),
            KeyCode::Char('r') => {
                if let Some(slot) = slot {
                    self.status = format!("reloading {slot}…");
                    return vec![Action::Reload { session, slot }];
                }
                self.status = "that plugin has no profile slot".into();
            }
            KeyCode::Char('u') => {
                if let Some(slot) = slot {
                    return vec![Action::Unload { session, slot }];
                }
            }
            KeyCode::Char('e') => {
                if let (Some(slot), Some(p)) = (slot, self.plugins.get(self.plugin_sel)) {
                    return vec![Action::EditConfig {
                        session,
                        slot,
                        config: p.config.clone(),
                    }];
                }
            }
            KeyCode::Char('l') => {
                self.modal = Some(Modal::LoadPlugin {
                    input: TextInput::default(),
                })
            }
            KeyCode::Char('g') => return vec![Action::RefreshPlugins(session)],
            _ => {}
        }
        Vec::new()
    }

    fn log_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let n = self.log_events().len();
        match key.code {
            KeyCode::Down | KeyCode::Char('j') if n > 0 => {
                self.log_sel = (self.log_sel + 1).min(n - 1)
            }
            KeyCode::Up | KeyCode::Char('k') => self.log_sel = self.log_sel.saturating_sub(1),
            KeyCode::Char('G') | KeyCode::End => self.log_sel = n.saturating_sub(1),
            KeyCode::Char('g') | KeyCode::Home => self.log_sel = 0,
            KeyCode::PageDown => self.log_sel = (self.log_sel + 20).min(n.saturating_sub(1)),
            KeyCode::PageUp => self.log_sel = self.log_sel.saturating_sub(20),
            KeyCode::Char('/') => {
                self.modal = Some(Modal::LogFilter {
                    input: TextInput::new(&self.log_filter),
                })
            }
            _ => {}
        }
        Vec::new()
    }

    fn modal_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let Some(modal) = self.modal.as_mut() else {
            return Vec::new();
        };
        if key.code == KeyCode::Esc {
            self.modal = None;
            return Vec::new();
        }
        match modal {
            Modal::Help => {
                self.modal = None;
            }
            Modal::NewSession {
                profile,
                workspace,
                field,
            } => match key.code {
                KeyCode::Tab | KeyCode::Down | KeyCode::Up | KeyCode::BackTab => {
                    *field = 1 - *field
                }
                KeyCode::Enter => {
                    let action = Action::Create(NewSession {
                        profile: profile.text().trim().into(),
                        workspace: workspace.text().trim().into(),
                        agent: None,
                        title: None,
                        patches: Vec::new(),
                        codemax: None,
                        code_mode: None,
                    });
                    self.defaults = (profile.text().to_owned(), workspace.text().to_owned());
                    self.modal = None;
                    return vec![action];
                }
                _ => {
                    let input = if *field == 0 { profile } else { workspace };
                    input.handle(key, false);
                }
            },
            Modal::Confirm { intent, .. } => {
                let intent = intent.clone();
                self.modal = None;
                if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                    return self.intent(intent);
                }
                self.status = "cancelled".into();
            }
            Modal::Rename { row, input } => match key.code {
                KeyCode::Enter => {
                    let title = input.take();
                    let intent = match row.clone() {
                        RowKey::Session(session) => Intent::Rename { session, title },
                        RowKey::Workspace(Some(path)) => {
                            Intent::RenameWorkspace { path, name: title }
                        }
                        RowKey::Main | RowKey::Workspace(None) => return Vec::new(),
                    };
                    self.modal = None;
                    return self.intent(intent);
                }
                _ => {
                    input.handle(key, false);
                }
            },
            Modal::AddWorkspace {
                folder,
                name,
                field,
            } => match key.code {
                KeyCode::Tab | KeyCode::Down | KeyCode::Up | KeyCode::BackTab => {
                    *field = 1 - *field
                }
                KeyCode::Enter => {
                    let path = PathBuf::from(crate::shellexpand(folder.text().trim()));
                    if !path.is_dir() {
                        self.status = format!("not a folder: {}", path.display());
                        return Vec::new();
                    }
                    let path = std::path::absolute(&path).unwrap_or(path);
                    let name = Some(name.text().trim().to_owned()).filter(|n| !n.is_empty());
                    self.modal = None;
                    return self.intent(Intent::AddWorkspace { path, name });
                }
                _ => {
                    let input = if *field == 0 { folder } else { name };
                    input.handle(key, false);
                }
            },
            Modal::Search { query, selected } => match key.code {
                // Searches for what is typed, or opens the chosen row once
                // that was searched for.
                KeyCode::Enter => {
                    let typed = query.text().trim().to_owned();
                    let found = &self.ctl.search.found;
                    if typed == self.ctl.search.query
                        && let Some(f) = found.get(*selected)
                    {
                        let id = f.session.clone();
                        self.modal = None;
                        self.focus = Focus::Composer;
                        return self.intent(Intent::Show(id));
                    }
                    *selected = 0;
                    return self.intent(Intent::Search(typed));
                }
                KeyCode::Down => {
                    let last = self.ctl.search.found.len().saturating_sub(1);
                    *selected = (*selected + 1).min(last)
                }
                KeyCode::Up => *selected = selected.saturating_sub(1),
                _ => {
                    query.handle(key, false);
                }
            },
            Modal::LoadPlugin { input } => match key.code {
                KeyCode::Enter => {
                    let text = input.text().trim().to_owned();
                    let Some(session) = self.current.clone() else {
                        self.modal = None;
                        return Vec::new();
                    };
                    match parse_load(&text) {
                        Some((slot, source)) => {
                            self.modal = None;
                            return vec![Action::LoadPlugin {
                                session,
                                slot,
                                source,
                            }];
                        }
                        None => {
                            self.status =
                                "expected: <slot> wasm:<dir> | process:<dir> | native:<name>".into()
                        }
                    }
                }
                _ => {
                    input.handle(key, false);
                }
            },
            Modal::LogFilter { input } => match key.code {
                KeyCode::Enter => {
                    self.log_filter = input.text().trim().to_owned();
                    self.log_sel = 0;
                    self.modal = None;
                }
                _ => {
                    input.handle(key, false);
                }
            },
        }
        Vec::new()
    }

    /// Text pasted into the composer: an image file path attaches the image.
    pub fn on_paste(&mut self, text: &str) -> Option<std::path::PathBuf> {
        let trimmed = text.trim().trim_matches('\'').trim_matches('"');
        let path = std::path::PathBuf::from(trimmed.replace("\\ ", " "));
        let is_image = pdh_client::attach::is_image_path(&path);
        if self.focus == Focus::Composer && is_image && path.is_file() {
            return Some(path);
        }
        if let (None, Some((_, input))) = (&self.modal, &mut self.panel_edit) {
            input.insert_str(text);
            return None;
        }
        match self.modal.as_mut() {
            Some(Modal::NewSession {
                profile,
                workspace,
                field,
            }) => {
                if *field == 0 {
                    profile.insert_str(text)
                } else {
                    workspace.insert_str(text)
                }
            }
            Some(Modal::AddWorkspace {
                folder,
                name,
                field,
            }) => {
                if *field == 0 {
                    folder.insert_str(text)
                } else {
                    name.insert_str(text)
                }
            }
            Some(Modal::Search { query, .. }) => query.insert_str(text),
            Some(Modal::Rename { input, .. }) => input.insert_str(text),
            Some(Modal::Confirm { .. }) => {}
            Some(Modal::LoadPlugin { input } | Modal::LogFilter { input }) => {
                input.insert_str(text)
            }
            _ => self.composer.insert_str(text),
        }
        None
    }
}

/// The view a form is in, for `Field::key`.
fn view_key(a: &pdh_client::view_model::Action) -> String {
    format!("{}/{}", a.plugin, a.view)
}

fn parse_load(text: &str) -> Option<(String, proto::PluginSource)> {
    let (slot, source) = text.split_once(char::is_whitespace)?;
    let source = source.trim();
    let source = if let Some(dir) = source.strip_prefix("wasm:") {
        proto::PluginSource::Wasm(dir.into())
    } else if let Some(dir) = source.strip_prefix("process:") {
        proto::PluginSource::Process(dir.into())
    } else {
        proto::PluginSource::Native(source.strip_prefix("native:")?.into())
    };
    Some((slot.to_owned(), source))
}

pub use pdh_client::sessions::short;

/// `/settings` in one line: each CLI's login, keys saved, plugins off. Full
/// editing is the GUI's Settings page (Cmd-,).
/// The codemax stage in the status line (ADR 0029 decision 8).
pub fn codemax_status(mode: &str, driver: &pdh_client::Driver) -> String {
    let short = |m: &str| m.rsplit('/').next().unwrap_or(m).to_owned();
    match driver {
        pdh_client::Driver::Reviewing(m) => format!("codemax · reviewing on {}", short(m)),
        pdh_client::Driver::TookOver(m) => format!("codemax · {} took over", short(m)),
        pdh_client::Driver::Mode if mode == "plan" => "codemax · planning".into(),
        pdh_client::Driver::Mode => "codemax · implementing".into(),
    }
}

impl App {
    /// `/unarchive <which>`: the n-th (from 1) of the last `/archived`, or
    /// a session id (a prefix of one listed is enough).
    pub fn archived_id(&self, which: &str) -> Option<String> {
        if which.is_empty() {
            return self.ctl.archive.reading.clone();
        }
        if let Ok(n) = which.parse::<usize>() {
            return n
                .checked_sub(1)
                .and_then(|i| self.ctl.archive.list.get(i))
                .map(|a| a.info.session_id.clone());
        }
        self.ctl
            .archive
            .list
            .iter()
            .map(|a| &a.info.session_id)
            .find(|id| id.starts_with(which))
            .cloned()
            .or_else(|| (which.len() == 36).then(|| which.to_owned()))
    }
}

/// `/archived`'s status line: numbered, newest activity first.
pub fn archived_summary(list: &[proto::ArchivedSession]) -> String {
    if list.is_empty() {
        return "nothing archived matches".into();
    }
    let rows: Vec<String> = list
        .iter()
        .take(9)
        .enumerate()
        .map(|(i, a)| {
            let title = a.info.title.as_deref().unwrap_or("(untitled)");
            let folder = a
                .info
                .workspace
                .as_ref()
                .and_then(|w| w.file_name())
                .map(|n| format!(" [{}]", n.to_string_lossy()))
                .unwrap_or_default();
            format!("{}: {title}{folder}", i + 1)
        })
        .collect();
    let more = list.len().saturating_sub(9);
    let more = if more > 0 {
        format!(" · +{more} more")
    } else {
        String::new()
    };
    format!("archived: {}{more} · /unarchive <n>", rows.join(" · "))
}
