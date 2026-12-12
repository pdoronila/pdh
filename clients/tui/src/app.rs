//! TUI state. Keys become [`Action`]s (the main loop performs them against
//! the daemon); daemon events update [`Transcript`]s. No I/O here, so the
//! whole thing is testable without a terminal.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pdh_client::pdh_protocol::view::{Field, FieldKind};
use pdh_client::pdh_protocol::{self as proto, Event};
use pdh_client::sessions::{self, Label};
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
    Search {
        query: TextInput,
        hits: Vec<proto::SearchHit>,
        selected: usize,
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
    Rename {
        session: String,
        title: String,
    },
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
    /// The Settings pane: change one setting, then read the page again.
    SettingsChange(crate::native::SettingsAct),
    /// The Settings pane: read the page again.
    SettingsReload,
    /// The Daemon pane: stop the daemon; this TUI starts a new one.
    DaemonRestart,
    Submit {
        session: String,
        text: String,
        images: Vec<proto::Image>,
        /// While a turn runs: steer into it or queue (ADR 0021).
        when: Option<proto::When>,
    },
    /// Held messages for one session, in order: sent one at a time by one
    /// task (a `Submit` per message can be reordered by the daemon). The
    /// messages stay in [`App::pending_submits`] until the batch reports
    /// which were sent (`Outcome::BatchDone`/`BatchFailed`).
    SubmitHeld {
        session: String,
        /// The batch this action belongs to; its outcome is only accepted
        /// with the same id (a stale batch is dropped).
        batch_id: u64,
        messages: Vec<(String, Vec<proto::Image>, Option<proto::When>)>,
    },
    /// Opens the main session (`session.main`), creating it on first use.
    OpenMain,
    /// `/main new`: starts a fresh main session (`session.main.new`) and
    /// opens it.
    NewMain,
    /// `/settings`: shows a summary of the Settings page in the status line.
    ShowSettings,
    /// `/archive`: archives the session (ADR 0036).
    Archive(String),
    /// `/archived [query]`: lists archived sessions in the status line.
    ListArchived(String),
    /// `/unarchive <n|id>`: brings one back to the list.
    Unarchive(String),
    /// Takes a queued message back, or (`send`) sends it now.
    Unqueue {
        session: String,
        id: String,
        send: bool,
    },
    Approve {
        session: String,
        call_id: String,
        approved: bool,
        /// With `approved: false`: deny and stop the calling script.
        stop: bool,
    },
    Cancel(String),
    Attach(String),
    Create {
        profile: String,
        workspace: String,
    },
    Fork {
        session: String,
        turn: u64,
    },
    Close(String),
    Search(String),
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
    /// `/mode`, `/patch`, `/refresh`: `session.configure`.
    Configure {
        session: String,
        mode: Option<String>,
        toggle_patch: Option<String>,
        /// Codemax on or off (ADR 0025).
        codemax: Option<bool>,
        /// Code mode on or off (ADR 0030).
        code_mode: Option<bool>,
        refresh: bool,
    },
    /// `/agent <name>`.
    SwitchAgent {
        session: String,
        name: String,
    },
    /// `/models`, or `/model` without a model.
    ListModels(String),
    /// `/model <provider>[/<model>]`.
    SelectModel {
        session: String,
        provider: String,
        model: Option<String>,
    },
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
    /// `/unarchive <n|id>`: the n-th of the last `/archived`, or an id.
    Unarchive(String),
    /// `/pane <name>` (ADR 0044): in Rex, bring a PDH pane back (or
    /// forward): sidebar, chat, log, shell or a view.
    Pane(String),
}

/// One held message: text, images and when (steer/queue).
pub type HeldMessage = (String, Vec<proto::Image>, Option<proto::When>);

/// How long a session whose attach just failed waits before it may be
/// opened again, by consecutive failure count.
pub fn backoff_delay(failures: u32) -> Duration {
    match failures {
        1 => Duration::from_secs(5),
        2 => Duration::from_secs(10),
        3 => Duration::from_secs(20),
        4 => Duration::from_secs(40),
        _ => Duration::from_secs(60),
    }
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
        ("/unarchive", which) if !which.is_empty() => Some(Slash::Unarchive(which.to_owned())),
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

pub struct App {
    pub sessions: Vec<proto::SessionInfo>,
    pub transcripts: HashMap<String, Transcript>,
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
    /// The field of the selected form that Space changes (←/→ move it).
    pub panel_field: usize,
    /// The daemon's global host (ADR 0038), once `/settings` opened it:
    /// its Panels tab holds the Settings sections (ADR 0042). It takes no
    /// turns.
    pub global: Option<String>,
    /// Views to ask for whole (`ui.resync`): (session, plugin, view).
    pub resync: Vec<(String, String, String)>,
    pub log_filter: String,
    pub session_sel: usize,
    /// Approvals the user put off with Esc (shown again on next request).
    pub deferred: BTreeSet<String>,
    pub status: String,
    /// The last `/archived` answer (ADR 0036), for `/unarchive <n>`.
    pub archived: Vec<proto::ArchivedSession>,
    /// The current session's agent and last routed model (status bar).
    pub agent: BTreeMap<String, String>,
    pub model: BTreeMap<String, String>,
    /// Each session's mode (`ask`, `auto`, `plan`), from its settings events.
    pub mode: BTreeMap<String, String>,
    /// Sessions codemaxing (ADR 0025).
    pub codemax: BTreeMap<String, bool>,
    /// Sessions in code mode (ADR 0030).
    pub code_mode: BTreeMap<String, bool>,
    pub connected: bool,
    pub focused: bool,
    pub defaults: (String, String),
    /// Sessions whose turn ended while you were looking elsewhere, and
    /// how (`true` = failed). Cleared when you switch to them.
    pub unread: BTreeMap<String, bool>,
    /// What to do in a command's fork once it exists: (submit, insert).
    pub after_fork: Option<(Option<String>, Option<String>)>,
    /// Sessions being opened (read, then attached): a message sent to one
    /// waits in [`App::pending_submits`] until the attach answers.
    pub opening: BTreeSet<String>,
    /// Messages held for a session still opening or mid-batch: (session,
    /// text, images, when), sent in order once it is attached. These stay
    /// in the list for the whole batch; `attach_answered` only issues the
    /// first one.
    pub pending_submits: Vec<(String, String, Vec<proto::Image>, Option<proto::When>)>,
    /// Sessions with a `SubmitHeld` batch running right now (the gate).
    pub batch_in_flight: BTreeSet<String>,
    /// Session -> the `batch_id` of its current `SubmitHeld` batch.
    pub batch_id_for: BTreeMap<String, u64>,
    /// Session -> how many held messages its current batch carries (the
    /// first that many of its `pending_submits` entries).
    pub batch_len: BTreeMap<String, usize>,
    /// Batches let go by a reconnect while in flight, by batch id: their
    /// session and messages. Never sent again, not even in part: when the
    /// old task's result arrives, the messages from the one whose call
    /// failed onward may have been delivered, so they go back to the
    /// composer (current session) or are named (another session).
    pub orphan_batches: BTreeMap<u64, (String, Vec<HeldMessage>)>,
    /// Counter for batch ids.
    pub batch_seq: u64,
    /// Consecutive attach failures per session (backoff, see `backoff_delay`).
    pub attach_fails: BTreeMap<String, u32>,
    /// Session -> when it may be opened again (the failure's retry deadline).
    pub attach_retry_at: BTreeMap<String, Instant>,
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
    /// The Settings pane's last `settings.get` page, and its selected row.
    pub settings_page: Option<serde_json::Value>,
    pub settings_sel: usize,
    ctrl_c: Option<Instant>,
}

/// What a session is doing right now, from its live transcript.
pub use pdh_client::sessions::Activity;

impl App {
    pub fn new(profile: &str, workspace: &str) -> Self {
        Self {
            sessions: Vec::new(),
            transcripts: HashMap::new(),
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
            global: None,
            resync: Vec::new(),
            log_filter: String::new(),
            session_sel: 0,
            deferred: BTreeSet::new(),
            status: String::new(),
            archived: Vec::new(),
            agent: BTreeMap::new(),
            mode: BTreeMap::new(),
            codemax: BTreeMap::new(),
            code_mode: BTreeMap::new(),
            model: BTreeMap::new(),
            connected: false,
            focused: true,
            defaults: (profile.to_owned(), workspace.to_owned()),
            unread: BTreeMap::new(),
            after_fork: None,
            opening: BTreeSet::new(),
            pending_submits: Vec::new(),
            batch_in_flight: BTreeSet::new(),
            batch_id_for: BTreeMap::new(),
            batch_len: BTreeMap::new(),
            orphan_batches: BTreeMap::new(),
            batch_seq: 0,
            attach_fails: BTreeMap::new(),
            attach_retry_at: BTreeMap::new(),
            pane: None,
            pin: None,
            group: None,
            rex: false,
            announced: None,
            daemon_pane: crate::native::DaemonPane::default(),
            settings_page: None,
            settings_sel: 0,
            ctrl_c: None,
        }
    }

    /// What a command gets to know: the turns and the last answer.
    pub fn command_context(&self) -> serde_json::Value {
        let Some(t) = self.transcript() else {
            return serde_json::json!({});
        };
        let turns: Vec<_> = t
            .turns
            .iter()
            .filter(|t| t.number > 0)
            .map(|t| serde_json::json!({ "number": t.number, "user": t.user }))
            .collect();
        let last_answer = t
            .turns
            .iter()
            .rev()
            .flat_map(|t| t.items.iter().rev())
            .find_map(|i| match i {
                pdh_client::Item::Text { text, .. } if !text.is_empty() => Some(text.clone()),
                _ => None,
            });
        serde_json::json!({ "turns": turns, "last_answer": last_answer })
    }

    /// Carries out a command's result (docs/adr/0014): the actions to run.
    pub fn command_result(&mut self, result: &serde_json::Value) -> Vec<Action> {
        // A list of results is carried out in order.
        if let Some(list) = result.as_array() {
            return list.iter().flat_map(|r| self.command_result(r)).collect();
        }
        let Some(session) = self.current.clone() else {
            return Vec::new();
        };
        if let Some(text) = result["submit"].as_str() {
            // While a turn runs, a command's message waits its turn.
            let when = self
                .transcript()
                .is_some_and(Transcript::running)
                .then_some(proto::When::Queue);
            return self.submit(session, text.to_owned(), Vec::new(), when);
        }
        if let Some(text) = result["insert"].as_str() {
            self.composer = TextInput::new(text);
            self.focus = Focus::Composer;
            return Vec::new();
        }
        if let Some(note) = result["note"].as_str() {
            self.status = note
                .lines()
                .map(|l| {
                    l.trim_start_matches(['-', '*', ' '])
                        .replace(['*', '`'], "")
                })
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            return Vec::new();
        }
        let a = &result["action"];
        let text = |k: &str| a[k].as_str().map(str::to_owned);
        match a["kind"].as_str().unwrap_or_default() {
            "new" | "clear" => {
                let info = self.sessions.iter().find(|s| s.session_id == session);
                match info.and_then(|s| Some((s.profile.clone()?, s.workspace.clone()?))) {
                    Some((profile, workspace)) => vec![Action::Create {
                        profile: profile.display().to_string(),
                        workspace: workspace.display().to_string(),
                    }],
                    None => {
                        self.open_new_session();
                        Vec::new()
                    }
                }
            }
            "fork" => {
                self.after_fork = Some((text("submit"), text("insert")));
                vec![Action::Fork {
                    session,
                    turn: a["turn"].as_u64().unwrap_or(0),
                }]
            }
            "rename" => text("title")
                .map(|title| vec![Action::Rename { session, title }])
                .unwrap_or_default(),
            "agent" => vec![match text("name") {
                Some(name) => Action::SwitchAgent { session, name },
                None => Action::ListAgents(session),
            }],
            "model" => vec![match text("provider") {
                Some(provider) => Action::SelectModel {
                    session,
                    provider,
                    model: text("model"),
                },
                None => Action::ListModels(session),
            }],
            "cancel" => vec![Action::Cancel(session)],
            "copy" => text("text")
                .map(|t| vec![Action::Copy(t)])
                .unwrap_or_default(),
            "panel" => {
                self.tab = Tab::Panels;
                Vec::new()
            }
            // A task's session (ADR 0022).
            "open-session" => match text("session") {
                Some(id) => {
                    self.switch_to(&id);
                    self.tab = Tab::Transcript;
                    vec![Action::Attach(id)]
                }
                None => Vec::new(),
            },
            "mode" => {
                let current = self.mode.get(&session).map_or("ask", String::as_str);
                let mode = text("mode").unwrap_or_else(|| sessions::next_mode(current).to_owned());
                vec![Action::Configure {
                    session,
                    mode: Some(mode),
                    toggle_patch: None,
                    refresh: false,
                    codemax: None,
                    code_mode: None,
                }]
            }
            "patch" => text("name")
                .map(|name| {
                    vec![Action::Configure {
                        session,
                        mode: None,
                        toggle_patch: Some(name),
                        refresh: false,
                        codemax: None,
                        code_mode: None,
                    }]
                })
                .unwrap_or_default(),
            "refresh" => vec![Action::Configure {
                session,
                mode: None,
                toggle_patch: None,
                refresh: true,
                codemax: None,
                code_mode: None,
            }],
            // `/codemode` from commands-core (ADR 0030).
            "code_mode" => self.set_code_mode(session, a["on"].as_bool()),
            "open" => {
                self.status = format!("open {}", a["path"].as_str().unwrap_or("?"));
                Vec::new()
            }
            other => {
                self.status = format!("unknown command action {other:?}");
                Vec::new()
            }
        }
    }

    /// `/codemode [on|off]` (ADR 0030): code mode on or off for `session`;
    /// `None` switches it.
    fn set_code_mode(&mut self, session: String, on: Option<bool>) -> Vec<Action> {
        let on = on.unwrap_or_else(|| !self.code_mode.get(&session).copied().unwrap_or(false));
        self.status = if on {
            "code mode on: tool calls batch in code.run".into()
        } else {
            "code mode off".into()
        };
        vec![Action::Configure {
            session,
            mode: None,
            toggle_patch: None,
            codemax: None,
            code_mode: Some(on),
            refresh: false,
        }]
    }

    /// A message for `session`: sent now, or held while the session is
    /// still opening or its batch is running (sent by
    /// [`App::attach_answered`] / [`App::take_followup_batch`]).
    pub fn submit(
        &mut self,
        session: String,
        text: String,
        images: Vec<proto::Image>,
        when: Option<proto::When>,
    ) -> Vec<Action> {
        if self.global.as_deref() == Some(session.as_str()) {
            self.status = "the Settings host takes no turns: pick a session".into();
            return Vec::new();
        }
        if self.opening.contains(&session) || self.batch_in_flight.contains(&session) {
            self.pending_submits.push((session, text, images, when));
            self.status = "sending when the session is ready…".into();
            return Vec::new();
        }
        if self.pending_submits.iter().any(|(s, ..)| *s == session) {
            // Held messages left by a failed batch go out first, in order,
            // with this one behind them.
            self.pending_submits
                .push((session.clone(), text, images, when));
            return self.take_followup_batch(&session).into_iter().collect();
        }
        vec![Action::Submit {
            session,
            text,
            images,
            when,
        }]
    }

    /// `session` is being opened: messages to it wait for the attach.
    pub fn attach_started(&mut self, session: &str) {
        self.opening.insert(session.to_owned());
    }

    /// `session` is attached: the held messages for it stay in
    /// [`App::pending_submits`] and go out as one ordered `SubmitHeld`
    /// (sent one at a time); `vec![]` when none are held. A batch id is
    /// issued here; the batch's outcome is only accepted with that id.
    pub fn attach_answered(&mut self, session: &str) -> Vec<Action> {
        self.opening.remove(session);
        let held: Vec<_> = self
            .pending_submits
            .iter()
            .filter(|(s, ..)| s == session)
            .cloned()
            .collect();
        if held.is_empty() {
            return Vec::new();
        }
        self.batch_seq += 1;
        let batch_id = self.batch_seq;
        self.batch_in_flight.insert(session.to_owned());
        self.batch_id_for.insert(session.to_owned(), batch_id);
        self.batch_len.insert(session.to_owned(), held.len());
        vec![Action::SubmitHeld {
            session: session.to_owned(),
            batch_id,
            messages: held
                .into_iter()
                .map(|(_, text, images, when)| (text, images, when))
                .collect(),
        }]
    }

    /// `session`'s batch reported `sent` successful messages: removes the
    /// first `sent` held entries for `session` (in order, keeping the rest:
    /// post-batch typed messages and the other sessions') and drops the
    /// gate state.
    pub fn advance_batch(&mut self, session: &str, sent: usize) {
        let mut kept: Vec<_> = Vec::with_capacity(self.pending_submits.len());
        let mut removed = 0usize;
        for (s, text, images, when) in std::mem::take(&mut self.pending_submits) {
            if s == session && removed < sent {
                removed += 1;
                continue;
            }
            kept.push((s, text, images, when));
        }
        self.pending_submits = kept;
        self.batch_in_flight.remove(session);
        self.batch_id_for.remove(session);
        self.batch_len.remove(session);
    }

    /// The messages left for `session` after its batch made progress
    /// (post-batch typed ones), as the next ordered `SubmitHeld`; `None`
    /// when nothing is left.
    pub fn take_followup_batch(&mut self, session: &str) -> Option<Action> {
        let held: Vec<_> = self
            .pending_submits
            .iter()
            .filter(|(s, ..)| s == session)
            .cloned()
            .collect();
        if held.is_empty() {
            return None;
        }
        self.batch_seq += 1;
        let batch_id = self.batch_seq;
        self.batch_in_flight.insert(session.to_owned());
        self.batch_id_for.insert(session.to_owned(), batch_id);
        self.batch_len.insert(session.to_owned(), held.len());
        Some(Action::SubmitHeld {
            session: session.to_owned(),
            batch_id,
            messages: held
                .into_iter()
                .map(|(_, text, images, when)| (text, images, when))
                .collect(),
        })
    }

    /// `session`'s batch (`batch_id`) reported its result (`sent`
    /// successful): applies the outcome and returns whether it was the
    /// live batch. A stale or duplicate `batch_id` drops the result and
    /// returns `false`.
    pub fn batch_outcome(&mut self, session: &str, batch_id: u64, sent: usize) -> bool {
        if self.batch_id_for.get(session) != Some(&batch_id) {
            return false;
        }
        self.advance_batch(session, sent);
        true
    }

    /// The result of a batch a reconnect let go (`failed_after`: `Some(sent)`
    /// when it stopped at a failure after `sent` successful calls, `None`
    /// when all went out). The batch task stops at its first failed call,
    /// so only the message at index `sent` can have reached the daemon, and
    /// only when `maybe_delivered` (the connection was lost; a daemon
    /// refusal was not delivered); the ones after it were never sent. The
    /// current session gets them all back in the composer (to resend by
    /// hand); another session's possibly delivered one is named and let
    /// go, and the rest are held again.
    pub fn orphan_result(
        &mut self,
        batch_id: u64,
        failed_after: Option<usize>,
        maybe_delivered: bool,
    ) -> Option<String> {
        let (session, msgs) = self.orphan_batches.remove(&batch_id)?;
        let sent = failed_after?;
        let mut tail: Vec<_> = msgs.into_iter().skip(sent).collect();
        if tail.is_empty() {
            return None;
        }
        let plural = |n: usize| if n == 1 { "message" } else { "messages" };
        if self.current.as_deref() == Some(session.as_str()) {
            let n = tail.len();
            self.give_back_to_composer(tail);
            let note = if maybe_delivered {
                " (the first may have been delivered)"
            } else {
                ""
            };
            return Some(format!(
                "{n} {} not sent before the reconnect: returned to the composer{note}",
                plural(n)
            ));
        }
        let mut parts = Vec::new();
        if maybe_delivered {
            tail.remove(0);
            parts.push(format!(
                "1 message for {} may have been delivered before the reconnect: not sent again",
                short(&session)
            ));
        }
        if !tail.is_empty() {
            let n = tail.len();
            parts.push(format!(
                "{n} {} for {} not sent before the reconnect: held again",
                plural(n),
                short(&session)
            ));
            let held = tail
                .into_iter()
                .map(|(text, images, when)| (session.clone(), text, images, when));
            // Ahead of everything held for the session, but behind a batch
            // in flight (it runs from the front of the session's entries and
            // has already gone out): messages typed later stay behind them.
            let skip = if self.batch_in_flight.contains(&session) {
                self.batch_len.get(&session).copied().unwrap_or(0)
            } else {
                0
            };
            let at = self
                .pending_submits
                .iter()
                .enumerate()
                .filter(|(_, (s, ..))| *s == session)
                .map(|(i, _)| i)
                .nth(skip)
                .unwrap_or(self.pending_submits.len());
            let tail_entries = self.pending_submits.split_off(at);
            self.pending_submits.extend(held);
            self.pending_submits.extend(tail_entries);
        }
        Some(parts.join("; "))
    }

    /// Puts `msgs` into the composer, in order and ahead of what is typed
    /// there, with their images.
    fn give_back_to_composer(&mut self, msgs: Vec<HeldMessage>) {
        let mut texts: Vec<String> = msgs.iter().map(|(t, ..)| t.clone()).collect();
        if !self.composer.text().trim().is_empty() {
            texts.push(self.composer.text().to_owned());
        }
        self.composer = TextInput::new(&texts.join("\n"));
        for (_, images, _) in msgs {
            self.images.extend(images);
        }
        self.focus = Focus::Composer;
    }

    /// The `attach_failed` composer path, factored out so the reconnect
    /// notice can reuse it: holds for `current` go back into the composer.
    pub fn return_held_to_composer(&mut self, session: &str) -> usize {
        let (held, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending_submits)
            .into_iter()
            .partition(|(s, ..)| s == session);
        self.pending_submits = rest;
        let n = held.len();
        if n > 0 {
            self.give_back_to_composer(
                held.into_iter()
                    .map(|(_, text, images, when)| (text, images, when))
                    .collect(),
            );
        }
        n
    }

    /// Lets go of `session`'s first held message: after a live batch
    /// failed, the one whose call failed (it may have reached the daemon,
    /// so it is never sent again). Returns whether there was one.
    pub fn let_go_first_held(&mut self, session: &str) -> bool {
        match self.pending_submits.iter().position(|(s, ..)| s == session) {
            Some(i) => {
                self.pending_submits.remove(i);
                true
            }
            None => false,
        }
    }

    /// `session` could not be attached: nothing held for it is sent. The
    /// current session's messages go back into the composer; a background
    /// session's stay held for the next attach. A failed attach backs the
    /// session off for a while instead of re-opening it every tick.
    pub fn attach_failed(&mut self, session: &str, error: &str) {
        self.opening.remove(session);
        let failures = self.attach_fails.entry(session.to_owned()).or_default();
        *failures += 1;
        let delay = backoff_delay(*failures);
        self.attach_retry_at
            .insert(session.to_owned(), Instant::now() + delay);
        if self.current.as_deref() == Some(session) {
            self.return_held_to_composer(session);
            self.status = format!("attach failed: {error} (retrying in {}s)", delay.as_secs());
        } else if self.pending_submits.iter().any(|(s, ..)| s == session) {
            self.status = format!(
                "attach failed: {error}; the message to {} is not sent yet (retrying in {}s)",
                short(session),
                delay.as_secs()
            );
        }
    }

    /// `session` attached: clears its backoff.
    pub fn attach_succeeded(&mut self, session: &str) {
        self.attach_fails.remove(session);
        self.attach_retry_at.remove(session);
    }

    /// When `session` may be opened again (the deadline from a failure),
    /// or `None` if it is not backed off.
    pub fn gated_till(&self, session: &str, now: Instant) -> Option<Instant> {
        self.attach_retry_at
            .get(session)
            .copied()
            .filter(|deadline| now < *deadline)
    }

    /// A reconnect happened: everything the old connection was doing to
    /// open sessions is gone. Clears `opening`, the in-flight batch gates
    /// and any attach backoff — a failure from an attach in flight when
    /// the connection dropped must not delay reopening on the new
    /// connection (so every live session is opened again, and a held
    /// message the new connection does not reopen is a stopped session's). A
    /// batch in flight was handed to the old connection and may have been
    /// delivered (its task can still be sending), so its messages are let
    /// go rather than sent again; the return names them, one notice per
    /// session. Other held messages stay, and go out once their session is
    /// attached again ([`App::attach_answered`] /
    /// [`App::reopen_held_batches`]).
    pub fn clear_opening_state(&mut self) -> Vec<String> {
        self.opening.clear();
        self.attach_fails.clear();
        self.attach_retry_at.clear();
        let mut notices = Vec::new();
        let in_flight: Vec<(String, usize)> =
            std::mem::take(&mut self.batch_len).into_iter().collect();
        for (session, n) in in_flight {
            if let Some(id) = self.batch_id_for.get(&session).copied() {
                let msgs: Vec<_> = self
                    .pending_submits
                    .iter()
                    .filter(|(s, ..)| *s == session)
                    .take(n)
                    .map(|(_, text, images, when)| (text.clone(), images.clone(), *when))
                    .collect();
                self.orphan_batches.insert(id, (session.clone(), msgs));
            }
            self.advance_batch(&session, n);
            let what = if n == 1 { "message" } else { "messages" };
            notices.push(format!(
                "{n} {what} for {} may not have been sent (the connection dropped while sending)",
                short(&session)
            ));
        }
        self.batch_in_flight.clear();
        self.batch_id_for.clear();
        notices
    }

    /// After a reconnect: the current session's held messages that will
    /// not be sent go back into the composer; other sessions' are named.
    /// One notice per session (empty when nothing is held).
    pub fn reconnect_notices(
        &mut self,
        attached: &BTreeSet<String>,
        attaching: &BTreeSet<String>,
        now: Instant,
    ) -> Vec<String> {
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        let mut notices = Vec::new();
        for (session, count, reason) in self.held_not_reopening(attached, attaching, now) {
            if self.current.as_deref() == Some(session.as_str()) {
                let n = self.return_held_to_composer(&session);
                notices.push(format!(
                    "returned {n} held message{} to the composer",
                    plural(n)
                ));
            } else {
                notices.push(format!(
                    "not sent: {count} message{} for {} ({reason})",
                    plural(count),
                    short(&session)
                ));
            }
        }
        notices
    }

    /// Held messages for a session already attached and idle go out as a
    /// fresh ordered `SubmitHeld` batch each: no attach will answer for it,
    /// so nothing else would send them. Called when a late orphan result
    /// re-holds messages ([`App::orphan_result`]), which usually arrives
    /// after the session attached on the new connection.
    /// Sessions still opening or attaching are left to
    /// [`App::attach_answered`] (sending here too would send twice); a
    /// session with a batch in flight, backing off, stopped or missing from
    /// the list keeps its messages (the reconnect notice names those). The
    /// batch a reconnect let go is never among them: its messages left
    /// `pending_submits` in [`App::clear_opening_state`].
    pub fn reopen_held_batches(
        &mut self,
        attached: &BTreeSet<String>,
        attaching: &BTreeSet<String>,
        now: Instant,
    ) -> Vec<Action> {
        let mut ready: Vec<String> = Vec::new();
        for (session, ..) in &self.pending_submits {
            if ready.contains(session)
                || !attached.contains(session)
                || attaching.contains(session)
                || self.opening.contains(session)
                || self.batch_in_flight.contains(session)
                || self.gated_till(session, now).is_some()
                || self.is_stopped(session)
            {
                continue;
            }
            ready.push(session.clone());
        }
        ready
            .iter()
            .filter_map(|s| self.take_followup_batch(s))
            .collect()
    }

    /// Whether `session` is stopped or not in the session list.
    fn is_stopped(&self, session: &str) -> bool {
        self.sessions
            .iter()
            .find(|s| s.session_id == session)
            .is_none_or(|s| s.state == proto::SessionState::Stopped)
    }

    /// Messages held for a session that will not reopen right now:
    /// `(session, count, reason)`, distinct per session, where `reason` is
    /// `backing off` when the session is gated by a failure, else `stopped`
    /// (or missing from the session list). A reconnect clears the backoff
    /// and opens every live session again, so its notice only names
    /// stopped ones.
    pub fn held_not_reopening(
        &self,
        attached: &BTreeSet<String>,
        attaching: &BTreeSet<String>,
        now: Instant,
    ) -> Vec<(String, usize, &'static str)> {
        let mut out: Vec<(String, usize, &'static str)> = Vec::new();
        for (session, ..) in &self.pending_submits {
            if attached.contains(session)
                || attaching.contains(session)
                || self.opening.contains(session)
                || self.batch_in_flight.contains(session)
            {
                continue;
            }
            let reason = if self.gated_till(session, now).is_some() {
                "backing off"
            } else {
                "stopped"
            };
            if let Some(entry) = out.iter_mut().find(|(s, ..)| s == session) {
                entry.1 += 1;
            } else {
                out.push((session.clone(), 1, reason));
            }
        }
        out
    }

    /// After a command's fork exists: resend or prefill.
    pub fn forked(&mut self, id: &str) -> Vec<Action> {
        match self.after_fork.take() {
            Some((Some(text), _)) => self.submit(id.to_owned(), text, Vec::new(), None),
            Some((None, Some(text))) => {
                self.composer = TextInput::new(&text);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    pub fn transcript(&self) -> Option<&Transcript> {
        self.transcripts.get(self.current.as_deref()?)
    }

    /// The views the Panels tab (or a view pane) draws: every view of the
    /// current session, or only the pane's.
    pub fn shown_views(
        &self,
    ) -> Option<std::borrow::Cow<'_, BTreeMap<(String, String), proto::view::Node>>> {
        let t = self.transcript()?;
        match &self.pane {
            Some(Pane::View { id, .. }) => {
                let key = pdh_client::view_model::find_view(t.views.keys(), id)?;
                let node = t.views.get(&key)?.clone();
                Some(std::borrow::Cow::Owned(BTreeMap::from([(key, node)])))
            }
            _ => Some(std::borrow::Cow::Borrowed(&t.views)),
        }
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

    /// Whether this pane shows no session at all (the daemon, Settings):
    /// it opens none and follows no group.
    pub fn session_less(&self) -> bool {
        matches!(self.pane, Some(Pane::Daemon | Pane::Settings))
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
        matches!(&self.pane, Some(Pane::View { global: true, .. }))
    }

    /// The session `--session` names: an exact id, else the one id that
    /// starts or ends with it.
    pub fn pinned(&self) -> Option<String> {
        let pin = self.pin.as_deref()?;
        let ids = self.sessions.iter().map(|s| s.session_id.as_str());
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
            .transcripts
            .get(session)
            .is_none_or(|t| t.would_apply(event));
        let before = if current && would_apply {
            self.pick_at(self.pick)
        } else {
            None
        };
        let t = self.transcripts.entry(session.to_owned()).or_default();
        let applied = t.apply(event);
        // A patch that didn't fit: its view is asked for whole (ADR 0042).
        for (plugin, view) in t.take_stale_views() {
            self.resync.push((session.to_owned(), plugin, view));
        }
        if !applied {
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
        match sessions::label(event) {
            Some(Label::Agent(a)) => {
                self.agent.insert(session.to_owned(), a);
            }
            Some(Label::Model(m)) => {
                self.model.insert(session.to_owned(), m);
            }
            Some(Label::Settings(st)) => {
                self.agent.insert(session.to_owned(), st.agent);
                self.mode.insert(session.to_owned(), st.mode);
                self.codemax.insert(session.to_owned(), st.codemax);
                self.code_mode.insert(session.to_owned(), st.code_mode);
            }
            None => {}
        }
        let current = self.current.as_deref() == Some(session);
        let watching = self.focused && current;
        let title = self.title_of(session);
        let ended = sessions::turn_ended(event);
        if let Some(failed) = ended
            && !current
        {
            self.unread.insert(session.to_owned(), failed);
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
        pdh_client::sessions::descends_from(&self.sessions, session, ancestor)
    }

    fn is_subagent_of_current(&self, session: &str) -> bool {
        self.current
            .as_deref()
            .is_some_and(|c| self.descends_from(session, c))
    }

    /// What `session` is doing: from its live transcript when attached,
    /// else from the daemon's session list.
    pub fn activity(&self, session: &str) -> Activity {
        pdh_client::sessions::activity(&self.sessions, &self.transcripts, session)
    }

    /// The current session's subagents (any depth) that are still working.
    pub fn busy_subagents(&self) -> Vec<String> {
        let Some(cur) = self.current.as_deref() else {
            return Vec::new();
        };
        pdh_client::sessions::busy_subagents(&self.sessions, &self.transcripts, cur)
            .into_iter()
            .map(|s| self.title_of(&s.session_id))
            .collect()
    }

    pub fn title_of(&self, session: &str) -> String {
        pdh_client::sessions::title_of(&self.sessions, session)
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
        pdh_client::sessions::approval_in(
            &self.sessions,
            &self.transcripts,
            current,
            &self.deferred,
        )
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
                Pane::View { .. } => return self.panels_key(key),
                Pane::Log => return self.log_key(key),
                Pane::Daemon => return self.daemon_key(key),
                Pane::Settings => return self.settings_key(key),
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
                    return vec![Action::Approve {
                        session,
                        call_id: approval.call_id,
                        approved: true,
                        stop: false,
                    }];
                }
                KeyCode::Char('n') | KeyCode::Char('N') => {
                    return vec![Action::Approve {
                        session,
                        call_id: approval.call_id,
                        approved: false,
                        stop: false,
                    }];
                }
                // Deny and stop: only for a call a script made.
                KeyCode::Char('s') | KeyCode::Char('S') if approval.parent.is_some() => {
                    return vec![Action::Approve {
                        session,
                        call_id: approval.call_id,
                        approved: false,
                        stop: true,
                    }];
                }
                KeyCode::Esc => {
                    self.deferred.insert(approval.call_id);
                    return Vec::new();
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Char('n') if ctrl => {
                self.open_new_session();
                return Vec::new();
            }
            KeyCode::Char('f') if ctrl => {
                self.modal = Some(Modal::Search {
                    query: TextInput::default(),
                    hits: Vec::new(),
                    selected: 0,
                });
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
                vec![Action::Cancel(id.clone())]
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
        self.modal = Some(Modal::NewSession {
            profile: TextInput::new(&self.defaults.0),
            workspace: TextInput::new(&self.defaults.1),
            field: 0,
        });
    }

    fn composer_key(&mut self, key: KeyEvent) -> Vec<Action> {
        match key.code {
            KeyCode::Enter if !key.modifiers.contains(KeyModifiers::ALT) => {
                if self.composer.text().trim().is_empty() && self.images.is_empty() {
                    return Vec::new();
                }
                // `/pane` needs no session.
                if let Some(Slash::Pane(what)) = parse_slash(self.composer.text()) {
                    self.composer.take();
                    return self.open_pane(&what);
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
                            return vec![Action::Unqueue {
                                session,
                                id: id.clone(),
                                send,
                            }];
                        }
                        Slash::Tasks => {
                            self.tab = Tab::Panels;
                            self.focus = Focus::Main;
                            return Vec::new();
                        }
                        Slash::Main => {
                            self.status = "opening the main session…".into();
                            return vec![Action::OpenMain];
                        }
                        Slash::MainNew => {
                            self.status = "starting a fresh main session…".into();
                            return vec![Action::NewMain];
                        }
                        Slash::Settings => {
                            self.status = "reading settings…".into();
                            return vec![Action::ShowSettings];
                        }
                        Slash::Codemax(on) => {
                            let on = on.unwrap_or_else(|| {
                                !self.codemax.get(&session).copied().unwrap_or(false)
                            });
                            self.status = if on {
                                "codemax on: plan mode on the plan model".into()
                            } else {
                                "codemax off".into()
                            };
                            return vec![Action::Configure {
                                session,
                                mode: None,
                                toggle_patch: None,
                                codemax: Some(on),
                                code_mode: None,
                                refresh: false,
                            }];
                        }
                        Slash::CodeMode(on) => return self.set_code_mode(session, on),
                        Slash::Archive => {
                            self.status = "archiving…".into();
                            return vec![Action::Archive(session)];
                        }
                        Slash::Archived(query) => {
                            self.status = "reading the archive…".into();
                            return vec![Action::ListArchived(query)];
                        }
                        Slash::Unarchive(which) => {
                            return match self.archived_id(&which) {
                                Some(id) => vec![Action::Unarchive(id)],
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
                        Slash::Agent(name) => Action::SwitchAgent { session, name },
                        Slash::Models => Action::ListModels(session),
                        Slash::Model(provider, model) => Action::SelectModel {
                            session,
                            provider,
                            model,
                        },
                    }];
                }
                if let Some((name, args)) = parse_command(self.composer.text()) {
                    self.composer.take();
                    let context = self.command_context();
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
                let when = self
                    .transcript()
                    .is_some_and(Transcript::running)
                    .then_some(proto::When::Steer);
                self.scroll = 0;
                let text = self.composer.take();
                let images = std::mem::take(&mut self.images);
                self.submit(session, text, images, when)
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
                let when = self
                    .transcript()
                    .is_some_and(Transcript::running)
                    .then_some(proto::When::Queue);
                let text = self.composer.take();
                let images = std::mem::take(&mut self.images);
                self.submit(session, text, images, when)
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

    fn sessions_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let n = self.sessions.len();
        match key.code {
            KeyCode::Down | KeyCode::Char('j') if n > 0 => {
                self.session_sel = (self.session_sel + 1).min(n - 1);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.session_sel = self.session_sel.saturating_sub(1)
            }
            KeyCode::Enter => {
                if let Some(s) = self.sessions.get(self.session_sel) {
                    let id = s.session_id.clone();
                    self.switch_to(&id);
                    self.focus = Focus::Composer;
                    return vec![Action::Attach(id)];
                }
            }
            KeyCode::Char('n') => self.open_new_session(),
            KeyCode::Char('x') => {
                if let Some(s) = self.sessions.get(self.session_sel) {
                    return vec![Action::Close(s.session_id.clone())];
                }
            }
            KeyCode::Char('/') => {
                self.modal = Some(Modal::Search {
                    query: TextInput::default(),
                    hits: Vec::new(),
                    selected: 0,
                })
            }
            _ => {}
        }
        Vec::new()
    }

    /// `/pane <what>`: the pane, in Rex. A shell opens in the session's
    /// workspace.
    fn open_pane(&mut self, what: &str) -> Vec<Action> {
        match crate::rex::PaneSpec::parse(what) {
            Ok(spec) => {
                let cwd = self.current.as_deref().and_then(|id| {
                    self.sessions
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

    /// The Settings pane: ↑↓ pick a row, Enter or Space changes it, r reads
    /// the page again.
    fn settings_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let rows = self
            .settings_page
            .as_ref()
            .map(crate::native::settings_rows)
            .unwrap_or_default();
        match key.code {
            KeyCode::Down | KeyCode::Char('j') if !rows.is_empty() => {
                self.settings_sel = (self.settings_sel + 1).min(rows.len() - 1);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.settings_sel = self.settings_sel.saturating_sub(1);
            }
            KeyCode::PageDown => {
                self.settings_sel = (self.settings_sel + 10).min(rows.len().saturating_sub(1));
            }
            KeyCode::PageUp => self.settings_sel = self.settings_sel.saturating_sub(10),
            KeyCode::Char('r') => {
                self.status = "reading Settings…".into();
                return vec![Action::SettingsReload];
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let Some(row) = rows.get(self.settings_sel) else {
                    return Vec::new();
                };
                match &row.act {
                    None => {
                        self.status = row
                            .note
                            .clone()
                            .unwrap_or_else(|| format!("{} is changed in the GUI", row.label));
                    }
                    Some(crate::native::SettingsAct::Pane(what)) => return self.open_pane(what),
                    Some(act) => return vec![Action::SettingsChange(act.clone())],
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// Makes `id` the current session (resetting per-session view state).
    pub fn switch_to(&mut self, id: &str) {
        self.unread.remove(id);
        if self.current.as_deref() != Some(id) {
            self.current = Some(id.to_owned());
            self.pick = 0;
            self.scroll = 0;
            self.plugins.clear();
            self.plugin_sel = 0;
            self.log_sel = 0;
        }
        if let Some(i) = self.sessions.iter().position(|s| s.session_id == id) {
            self.session_sel = i;
        }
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
                    return vec![Action::Fork {
                        session,
                        turn: turn as u64,
                    }];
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
        let actions = self
            .shown_views()
            .map(|v| pdh_client::view_model::actions_local(&v, Some(&self.panel_local)))
            .unwrap_or_default();
        let form = actions
            .get(self.panel_sel)
            .filter(|a| !a.fields.is_empty())
            .cloned();
        match key.code {
            // Hidden actions (a closed `details`, another tab) are skipped.
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab if !actions.is_empty() => {
                if let Some(i) = (self.panel_sel + 1..actions.len()).find(|&i| !actions[i].hidden) {
                    self.panel_sel = i;
                    self.panel_field = 0;
                }
                self.panel_tooltip(&actions);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(i) = (0..self.panel_sel.min(actions.len()))
                    .rev()
                    .find(|&i| !actions[i].hidden)
                {
                    self.panel_sel = i;
                    self.panel_field = 0;
                }
                self.panel_tooltip(&actions);
            }
            // A form's fields (ADR 0042): ←/→ pick one, Space changes a
            // toggle or select; a live form submits as it changes.
            KeyCode::Left | KeyCode::Right | KeyCode::Char('h') | KeyCode::Char('l')
                if form.is_some() =>
            {
                let n = form.as_ref().map_or(1, |a| a.fields.len()).max(1);
                self.panel_field = match key.code {
                    KeyCode::Left | KeyCode::Char('h') => (self.panel_field + n - 1) % n,
                    _ => (self.panel_field + 1) % n,
                };
                if let Some(a) = &form {
                    self.describe_field(a);
                }
            }
            KeyCode::Char(' ')
                if form.as_ref().is_some_and(|a| {
                    a.fields
                        .get(self.panel_field)
                        .is_some_and(|f| matches!(f.kind, FieldKind::Toggle | FieldKind::Select))
                }) =>
            {
                if let Some(a) = form {
                    return self.change_field(a);
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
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
        let key = f.key(&format!("{}/{}", a.plugin, a.view));
        self.panel_values
            .get(&key)
            .cloned()
            .unwrap_or_else(|| f.value.clone())
    }

    /// Names the form's chosen field on the status line.
    fn describe_field(&mut self, a: &pdh_client::view_model::Action) {
        if let Some(f) = a.fields.get(self.panel_field) {
            let label = if f.label.is_empty() {
                &f.name
            } else {
                &f.label
            };
            let value = self.field_value(a, f);
            self.status = match f.kind {
                FieldKind::Toggle => format!(
                    "{label}: {} (Space switches, ←/→ fields)",
                    if f.typed(&value) == serde_json::Value::Bool(true) {
                        "on"
                    } else {
                        "off"
                    }
                ),
                FieldKind::Select => format!("{label}: {value} (Space: next, ←/→ fields)"),
                _ => format!("{label}: {value} (edit it in the GUI; Enter submits)"),
            };
        }
    }

    /// Space on a toggle or select: the next value; a live form
    /// (`submit_on: "change"`) is submitted with it.
    fn change_field(&mut self, a: pdh_client::view_model::Action) -> Vec<Action> {
        let Some(f) = a.fields.get(self.panel_field).cloned() else {
            return Vec::new();
        };
        if !a.enabled() {
            self.status = format!("{} is disabled", a.label);
            return Vec::new();
        }
        let value = self.field_value(&a, &f);
        let next = match f.kind {
            FieldKind::Toggle => {
                if f.typed(&value) == serde_json::Value::Bool(true) {
                    "false".to_owned()
                } else {
                    "true".to_owned()
                }
            }
            _ => {
                let at = f.options.iter().position(|o| o.value == value);
                let i = at.map_or(0, |i| (i + 1) % f.options.len().max(1));
                f.options
                    .get(i)
                    .map_or_else(|| value.clone(), |o| o.value.clone())
            }
        };
        let key = f.key(&format!("{}/{}", a.plugin, a.view));
        self.panel_values.insert(key, next);
        self.describe_field(&a);
        if a.live {
            return self.run_panel_action(a);
        }
        Vec::new()
    }

    /// Shows the selected action's tooltip on the status line.
    fn panel_tooltip(&mut self, actions: &[pdh_client::view_model::Action]) {
        if let Some(a) = actions.get(self.panel_sel)
            && !a.tooltip.is_empty()
        {
            self.status = a.tooltip.clone();
        }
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
                let view = format!("{}/{}", a.plugin, a.view);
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
                self.switch_to(&id);
                self.tab = Tab::Transcript;
                out.push(Action::Attach(id));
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
            "file" if self.rex && !open.path.is_empty() => out.push(Action::RexEdit {
                path: open.path.clone(),
                line: open.line,
            }),
            "url" => match open.safe_url() {
                Some(url) => {
                    self.status = format!("{url} (copied)");
                    out.push(Action::Copy(url.to_owned()));
                }
                None => self.status = "not an http(s) link".into(),
            },
            // The TUI has no editor: it shows the path and copies it.
            "file" => {
                let at = match open.line {
                    Some(l) => format!("{}:{l}", open.path),
                    None => open.path.clone(),
                };
                self.status = format!("{at} (copied)");
                out.push(Action::Copy(at));
            }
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
                    let action = Action::Create {
                        profile: profile.text().trim().to_owned(),
                        workspace: workspace.text().trim().to_owned(),
                    };
                    self.defaults = (profile.text().to_owned(), workspace.text().to_owned());
                    self.modal = None;
                    return vec![action];
                }
                _ => {
                    let input = if *field == 0 { profile } else { workspace };
                    input.handle(key, false);
                }
            },
            Modal::Search {
                query,
                hits,
                selected,
            } => match key.code {
                KeyCode::Enter => {
                    // A typed query runs; Enter again on a hit jumps to it.
                    if let Some(hit) = hits.get(*selected).filter(|_| query.is_empty()) {
                        let id = hit.session_id.clone();
                        self.modal = None;
                        self.switch_to(&id);
                        return vec![Action::Attach(id)];
                    }
                    let q = query.take();
                    return vec![Action::Search(q)];
                }
                KeyCode::Down if !hits.is_empty() => {
                    *selected = (*selected + 1).min(hits.len() - 1)
                }
                KeyCode::Up => *selected = selected.saturating_sub(1),
                KeyCode::Right if query.is_empty() => {
                    if let Some(hit) = hits.get(*selected) {
                        let id = hit.session_id.clone();
                        self.modal = None;
                        self.switch_to(&id);
                        return vec![Action::Attach(id)];
                    }
                }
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
            Some(Modal::Search { query, .. }) => query.insert_str(text),
            Some(Modal::LoadPlugin { input } | Modal::LogFilter { input }) => {
                input.insert_str(text)
            }
            _ => self.composer.insert_str(text),
        }
        None
    }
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

pub use pdh_client::sessions::{depth, nest};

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
        if let Ok(n) = which.parse::<usize>() {
            return n
                .checked_sub(1)
                .and_then(|i| self.archived.get(i))
                .map(|a| a.info.session_id.clone());
        }
        self.archived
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

pub fn settings_summary(page: &serde_json::Value) -> String {
    let list = |k: &str| page[k].as_array().cloned().unwrap_or_default();
    let clis: Vec<String> = list("clis")
        .iter()
        .map(|c| {
            let state = match (c["installed"].as_bool(), c["logged_in"].as_bool()) {
                (Some(false), _) => "not installed",
                (_, Some(true)) => "logged in",
                (_, Some(false)) => "NOT logged in",
                _ => "installed",
            };
            format!("{} {state}", c["name"].as_str().unwrap_or("?"))
        })
        .collect();
    let keys = list("providers")
        .iter()
        .filter(|p| p["stored"] == true)
        .count();
    let off: Vec<String> = list("plugins")
        .iter()
        .filter(|p| p["enabled"] == false)
        .filter_map(|p| p["slot"].as_str().map(str::to_owned))
        .collect();
    let ticked = list("models").len();
    let cm = &page["codemax"];
    let stages_off: Vec<&str> = ["plan_first", "switch_on_approval", "handback", "review"]
        .into_iter()
        .filter(|k| cm[*k] == false)
        .collect();
    let stats = &page["codemax_stats"];
    let handed: u64 = stats["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["with_handback"].as_u64())
        .sum();
    let mut extra = String::new();
    if !stages_off.is_empty() {
        extra.push_str(&format!(" · codemax stages off: {}", stages_off.join(", ")));
    }
    if let Some(turns) = stats["turns"].as_u64().filter(|t| *t > 0) {
        extra.push_str(&format!(
            " · handed back {handed} of {turns} turns (pdh codemax stats)"
        ));
    }
    format!(
        "{} · {keys} provider key(s) saved · plugins off: {} · models shown: {} · codemax {} → {}{}{extra} · edit in the GUI (Cmd-,)",
        clis.join(", "),
        if off.is_empty() {
            "none".into()
        } else {
            off.join(", ")
        },
        if ticked == 0 {
            "all".into()
        } else {
            ticked.to_string()
        },
        cm["plan"].as_str().unwrap_or("?"),
        cm["implement"].as_str().unwrap_or("?"),
        if cm["on_by_default"] == true {
            " (on by default)"
        } else {
            ""
        }
    )
}
