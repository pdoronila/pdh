//! The window: header (agent and model pickers), a collapsible
//! sidebar of sessions, the transcript, approvals, the composer, and UI
//! plugin panels drawn from the same view trees as the TUI.
//!
//! Drawing is split by area ([`crate::sidebar`], [`crate::transcript`],
//! [`crate::panels`], [`crate::dialog`]); session logic comes from
//! `pdh_client` so the TUI behaves the same.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, Application, Bounds, Context, Entity, ExternalPaths, FocusHandle, Focusable,
    Hsla, KeyBinding, KeyDownEvent, MouseButton, MouseMoveEvent, ScrollHandle, SharedString,
    Subscription, Window, WindowBounds, WindowOptions, actions, div, prelude::*, px, size,
};
use pdh_client::pdh_protocol::{self as proto};
use pdh_client::sessions::{self, Label};
use pdh_client::view_model::Action;
use pdh_client::{Endpoint, Transcript, attach};
use tokio::sync::mpsc;

use crate::bridge::{self, Cmd, Update};
use crate::commands::PopoverKey;
use crate::dialog::NewSession;
use crate::input::{InputEvent, TextInput};
use crate::patches;
use crate::persist::GuiState;
use crate::theme;

actions!(
    pdh_gui,
    [
        NewSessionAction,
        ToggleSidebar,
        TogglePanels,
        Escape,
        FocusComposer,
        PrevSession,
        NextSession,
    ]
);

const ROOT: &str = "Root";

/// The `pdh-gui` next to the daemon's executable, if it is not this one:
/// after `pdh upgrade` the daemon runs from `$PDH_HOME/builds/<commit>/`,
/// where the build's clients are kept too.
pub fn newer_gui(daemon: &Path, me: &Path) -> Option<PathBuf> {
    let gui = daemon.with_file_name("pdh-gui");
    let canon = |p: &Path| std::fs::canonicalize(p).ok();
    (gui.is_file() && canon(&gui) != canon(me)).then_some(gui)
}

/// Command-line options. `--preview` is for screenshots of a build
/// (`ui.screenshot`): it remembers nothing (gui.json is read, never
/// written) and sends no notifications.
#[derive(Debug, Default, PartialEq)]
pub struct Options {
    pub preview: bool,
    pub session: Option<String>,
    pub size: Option<(f32, f32)>,
}

impl Options {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut o = Self::default();
        let mut args = args.into_iter();
        while let Some(a) = args.next() {
            match a.as_str() {
                "--preview" => o.preview = true,
                "--session" => o.session = Some(args.next().ok_or("--session needs an id")?),
                "--size" => {
                    let v = args.next().ok_or("--size needs WIDTHxHEIGHT")?;
                    let (w, h) = v
                        .split_once('x')
                        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
                        .filter(|&(w, h): &(f32, f32)| w >= 400. && h >= 300.)
                        .ok_or_else(|| {
                            format!("--size {v}: expected WIDTHxHEIGHT, at least 400x300")
                        })?;
                    o.size = Some((w, h));
                }
                other => return Err(format!("unknown option {other}")),
            }
        }
        Ok(o)
    }
}

pub fn run() {
    let options = match Options::parse(std::env::args().skip(1)) {
        Ok(o) => o,
        Err(e) => {
            eprintln!(
                "pdh-gui: {e}\nusage: pdh-gui [--preview] [--session <id|new>] [--size WIDTHxHEIGHT]"
            );
            std::process::exit(2);
        }
    };
    let home = std::env::var_os("PDH_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".pdh")))
        .unwrap_or_else(|| PathBuf::from(".pdh"));
    let mut endpoint = Endpoint::new(home.clone(), "pdh-gui");
    endpoint.pdh_bin = std::env::var_os("PDH_BIN").map(PathBuf::from).or_else(|| {
        std::env::current_exe()
            .ok()
            .map(|e| e.with_file_name("pdh"))
            .filter(|p| p.is_file())
    });
    let (cmds, updates) = bridge::start(endpoint);
    Application::new().run(move |cx: &mut App| {
        bind_keys(cx);
        let (w, h) = options.size.unwrap_or((1320., 860.));
        let bounds = Bounds::centered(None, size(px(w), px(h)), cx);
        let (preview, session) = (options.preview, options.session.clone());
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |window, cx| {
                cx.new(|cx| {
                    let mut root = Root::new(home, cmds, updates, !preview, window, cx);
                    root.persist = !preview;
                    root.open_initial(session, window, cx);
                    root
                })
            },
        );
        if let Err(e) = opened {
            eprintln!("could not open a window: {e}");
            cx.quit();
            return;
        }
        cx.on_window_closed(|cx| cx.quit()).detach();
        cx.activate(true);
    });
}

pub fn bind_keys(cx: &mut App) {
    crate::input::bind_keys(cx);
    let c = Some(ROOT);
    cx.bind_keys([
        KeyBinding::new("cmd-n", NewSessionAction, c),
        KeyBinding::new("cmd-b", ToggleSidebar, c),
        KeyBinding::new("cmd-alt-b", TogglePanels, c),
        KeyBinding::new("escape", Escape, c),
        KeyBinding::new("cmd-l", FocusComposer, c),
        KeyBinding::new("cmd-[", PrevSession, c),
        KeyBinding::new("cmd-]", NextSession, c),
    ]);
}

/// Which edge of a side panel is being dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Sidebar,
    Panels,
}

/// The header dropdown that is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picker {
    Agent,
    Model,
}

pub struct Root {
    pub(crate) home: PathBuf,
    cmds: mpsc::UnboundedSender<Cmd>,
    /// Nested (subagents under parents), newest first otherwise.
    pub(crate) sessions: Vec<proto::SessionInfo>,
    pub(crate) transcripts: HashMap<String, Transcript>,
    attached: HashSet<String>,
    pub(crate) current: Option<String>,
    pub(crate) status: String,
    pub(crate) connected: bool,
    /// Expanded tool calls and thinking rows.
    pub(crate) expanded: BTreeSet<String>,
    pub(crate) agent: HashMap<String, String>,
    pub(crate) model: HashMap<String, String>,
    /// Sessions with news since you last looked: true if a turn failed.
    pub(crate) unread: HashMap<String, bool>,
    pub(crate) ui: GuiState,
    pub(crate) composer: Entity<TextInput>,
    pub(crate) images: Vec<proto::Image>,
    history: Vec<String>,
    history_pos: Option<usize>,
    draft: String,
    /// Text and images typed before a session existed, sent once it does.
    held: Option<(String, Vec<proto::Image>)>,
    pub(crate) dialog: Option<NewSession>,
    pub(crate) picker: Option<Picker>,
    pub(crate) renaming: Option<(String, Entity<TextInput>, Subscription)>,
    pub(crate) hovered_row: Option<String>,
    pub(crate) scroll: ScrollHandle,
    /// Keep the transcript scrolled to the newest output.
    pub(crate) follow: bool,
    pub(crate) drag: Option<Edge>,
    pub(crate) profiles: Vec<proto::ProfileInfo>,
    /// Patches the New session dialog offers (`patches::discover`).
    pub(crate) patches: Vec<patches::PatchInfo>,
    pub(crate) agents: Vec<proto::AgentInfo>,
    pub(crate) models: Vec<String>,
    /// The chosen tab of each panel region.
    pub(crate) panel_tabs: HashMap<pdh_client::Region, (String, String)>,
    /// The current session's commands (`commands_for` names the session
    /// they belong to).
    pub(crate) commands: Vec<proto::CommandInfo>,
    pub(crate) commands_for: Option<String>,
    pub(crate) completions: Vec<proto::Completion>,
    pub(crate) completion_query: Option<String>,
    pub(crate) popover_sel: usize,
    /// The composer text the popover was closed for (Esc).
    pub(crate) popover_closed: Option<String>,
    /// A command's note, shown above the composer.
    pub(crate) note: Option<String>,
    /// What to do in a fork once it exists: (submit, insert).
    pub(crate) after_fork: Option<(Option<String>, Option<String>)>,
    focused: bool,
    /// Desktop notifications (off in tests).
    notify: bool,
    /// Writes gui.json (off in `--preview`).
    persist: bool,
    /// `(new pdh-gui, daemon's pdh)`: the daemon was upgraded to a build
    /// whose GUI is not this one.
    pub(crate) new_build: Option<(PathBuf, PathBuf)>,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for Root {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Root {
    pub(crate) fn new(
        home: PathBuf,
        cmds: mpsc::UnboundedSender<Cmd>,
        mut updates: mpsc::UnboundedReceiver<Update>,
        notify: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.spawn(async move |this, cx| {
            while let Some(update) = updates.recv().await {
                let alive = this.update(cx, |this, cx| {
                    this.apply(update, cx);
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        let composer = cx.new(|cx| {
            TextInput::new(
                "Message PDH · Enter send · Shift-Enter newline · Up recalls · Cmd-N new session",
                true,
                cx,
            )
        });
        let mut subscriptions = vec![cx.subscribe(&composer, |this, _, e: &InputEvent, cx| {
            this.on_composer(e, cx);
        })];
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            this.focused = window.is_window_active();
            if this.focused
                && let Some(c) = this.current.clone()
            {
                this.unread.remove(&c);
            }
            cx.notify();
        }));
        let focus = cx.focus_handle();
        composer.read(cx).focus_handle(cx).focus(window);
        let mut ui = GuiState::load(&home);
        ui.clamp();
        Self {
            home,
            cmds,
            sessions: Vec::new(),
            transcripts: HashMap::new(),
            attached: HashSet::new(),
            current: None,
            status: "connecting to the daemon…".into(),
            connected: false,
            expanded: BTreeSet::new(),
            agent: HashMap::new(),
            model: HashMap::new(),
            unread: HashMap::new(),
            ui,
            composer,
            images: Vec::new(),
            history: Vec::new(),
            history_pos: None,
            draft: String::new(),
            held: None,
            dialog: None,
            picker: None,
            renaming: None,
            hovered_row: None,
            scroll: ScrollHandle::new(),
            follow: true,
            drag: None,
            profiles: Vec::new(),
            patches: Vec::new(),
            agents: Vec::new(),
            models: Vec::new(),
            panel_tabs: HashMap::new(),
            commands: Vec::new(),
            commands_for: None,
            completions: Vec::new(),
            completion_query: None,
            popover_sel: 0,
            popover_closed: None,
            note: None,
            after_fork: None,
            focused: true,
            notify,
            persist: true,
            new_build: None,
            focus,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn send(&self, cmd: Cmd) {
        let _ = self.cmds.send(cmd);
    }

    pub(crate) fn transcript(&self) -> Option<&Transcript> {
        self.transcripts.get(self.current.as_deref()?)
    }

    pub(crate) fn running(&self) -> bool {
        self.transcript().is_some_and(Transcript::running)
    }

    pub(crate) fn info(&self, id: &str) -> Option<&proto::SessionInfo> {
        self.sessions.iter().find(|s| s.session_id == id)
    }

    /// Starts the upgraded build's GUI and quits this one; sessions and
    /// layout carry over (gui.json, the daemon).
    fn restart_into(&mut self, gui: &Path, daemon: &Path, cx: &mut Context<Self>) {
        self.save_ui();
        match std::process::Command::new(gui)
            .env("PDH_BIN", daemon)
            .spawn()
        {
            Ok(_) => cx.quit(),
            Err(e) => self.status = format!("could not start {}: {e}", gui.display()),
        }
    }

    pub(crate) fn save_ui(&self) {
        if self.persist {
            self.ui.save(&self.home);
        }
    }

    // ---- daemon updates --------------------------------------------------

    pub fn apply(&mut self, update: Update, cx: &mut Context<Self>) {
        match update {
            Update::Connected(version) => {
                self.connected = true;
                self.status = format!("connected to daemon {version}");
            }
            Update::DaemonBinary(daemon) => {
                self.new_build = std::env::current_exe()
                    .ok()
                    .and_then(|me| newer_gui(&daemon, &me))
                    .filter(|_| self.persist)
                    .map(|gui| (gui, daemon));
            }
            Update::Disconnected(why) => {
                self.connected = false;
                self.attached.clear();
                self.status = why;
            }
            Update::Sessions(list) => {
                self.sessions = sessions::nest(list);
                if self.current.is_none() {
                    let last = self.ui.last_session.clone();
                    self.current = last.filter(|l| self.info(l).is_some()).or_else(|| {
                        self.sessions
                            .iter()
                            .find(|s| s.parent.is_none())
                            .map(|s| s.session_id.clone())
                    });
                }
                self.attach_live();
            }
            Update::Event(session, event) => self.on_event(session, &event, cx),
            Update::Created(id) => {
                self.status = "session started".into();
                self.switch_to(&id, cx);
                if let Some((text, images)) = self.held.take() {
                    self.submit_now(id, text, images, cx);
                }
            }
            Update::Status(s) => self.status = s,
            Update::Profiles(list) => {
                self.patches = patches::discover(&patches::dirs(&self.home, &list));
                if let Some(d) = self.dialog.as_mut() {
                    d.profiles_loaded(&list, &self.ui);
                    d.patches_loaded(&self.patches);
                }
                self.profiles = list;
            }
            Update::Agents(list) => self.agents = list,
            Update::Models(list) => self.models = list,
            Update::Commands { session, list } => {
                self.commands = list;
                self.commands_for = Some(session);
            }
            Update::Completions { query, list } => {
                self.completions = list;
                self.completion_query = Some(query);
            }
            Update::CommandResult(result) => self.command_result(result, cx),
            Update::Forked(id) => {
                self.status = "forked".into();
                self.switch_to(&id, cx);
                match self.after_fork.take() {
                    Some((Some(text), _)) => self.submit_now(id, text, Vec::new(), cx),
                    Some((None, Some(text))) => {
                        self.composer.update(cx, |c, cx| c.set_text(&text, cx));
                    }
                    _ => {}
                }
            }
        }
    }

    /// Attaches the current session, its subagents, and every live session
    /// (for notifications), each from where its transcript left off.
    fn attach_live(&mut self) {
        let wanted: Vec<(String, Option<PathBuf>)> = self
            .sessions
            .iter()
            .filter(|s| {
                s.state != proto::SessionState::Stopped
                    || self.current.as_deref() == Some(&s.session_id)
            })
            .map(|s| (s.session_id.clone(), s.profile.clone()))
            .collect();
        for (id, profile) in wanted {
            self.attach(&id, profile);
        }
    }

    fn attach(&mut self, id: &str, profile: Option<PathBuf>) {
        if !self.attached.insert(id.to_owned()) {
            return;
        }
        let from_seq = self.transcripts.get(id).map_or(0, Transcript::next_seq);
        self.send(Cmd::Attach {
            session: id.to_owned(),
            profile,
            from_seq,
        });
    }

    fn on_event(&mut self, session: String, event: &proto::Event, cx: &mut Context<Self>) {
        let applied = self
            .transcripts
            .entry(session.clone())
            .or_default()
            .apply(event);
        if !applied {
            return;
        }
        match sessions::label(event) {
            Some(Label::Agent(a)) => {
                self.agent.insert(session.clone(), a);
            }
            Some(Label::Model(m)) => {
                self.model.insert(session.clone(), m);
            }
            None => {}
        }
        let current = self.current.as_deref() == Some(session.as_str());
        if current && self.follow {
            self.scroll.scroll_to_bottom();
        }
        let watching = self.focused && current;
        if let Some(failed) = sessions::turn_ended(event)
            && !watching
        {
            self.unread.insert(session.clone(), failed);
        }
        let title = sessions::title_of(&self.sessions, &session);
        if self.notify
            && let Some(text) = sessions::notification(event, &title, watching)
        {
            notify(text);
        }
        let _ = cx;
    }

    // ---- sessions ----------------------------------------------------------

    pub(crate) fn switch_to(&mut self, id: &str, cx: &mut Context<Self>) {
        self.current = Some(id.to_owned());
        self.unread.remove(id);
        self.ui.last_session = Some(id.to_owned());
        self.save_ui();
        self.follow = true;
        self.scroll.scroll_to_bottom();
        self.picker = None;
        let profile = self.info(id).and_then(|s| s.profile.clone());
        self.attach(id, profile);
        cx.notify();
    }

    fn step_session(&mut self, delta: isize, cx: &mut Context<Self>) {
        let roots: Vec<String> = self.sessions.iter().map(|s| s.session_id.clone()).collect();
        if roots.is_empty() {
            return;
        }
        let at = self
            .current
            .as_ref()
            .and_then(|c| roots.iter().position(|r| r == c))
            .unwrap_or(0) as isize;
        let next = (at + delta).rem_euclid(roots.len() as isize) as usize;
        let id = roots[next].clone();
        self.switch_to(&id, cx);
    }

    /// What `--session` asks for at startup: `new` opens the New session
    /// dialog; any other id becomes the session to attach.
    pub(crate) fn open_initial(
        &mut self,
        session: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match session {
            Some(s) if s == "new" => self.open_new_session(window, cx),
            Some(s) => self.ui.last_session = Some(s),
            None => {}
        }
    }

    pub(crate) fn open_new_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.is_none() {
            let workspace = self
                .ui
                .recent_workspaces
                .first()
                .cloned()
                .or_else(|| std::env::current_dir().ok());
            self.patches = patches::discover(&patches::dirs(&self.home, &self.profiles));
            let dialog =
                NewSession::new(workspace.as_deref(), &self.ui, &self.profiles, window, cx);
            self.send(Cmd::ListProfiles { workspace });
            self.send(Cmd::ListAgents { session: None });
            self.dialog = Some(dialog);
        }
        cx.notify();
    }

    /// Starts the session the dialog describes; the composer's text goes
    /// once it is up.
    pub(crate) fn start_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.dialog.as_ref() else {
            return;
        };
        let Some(create) = d.create(cx) else {
            self.status = "pick a profile and an existing workspace folder".into();
            cx.notify();
            return;
        };
        if let Cmd::Create {
            profile,
            workspace,
            agent,
            ..
        } = &create
        {
            self.ui.used_workspace(workspace);
            self.ui.last_profile = Some(profile.clone());
            self.ui.last_agent = agent.clone();
            self.save_ui();
        }
        let text = self.composer.read(cx).text().trim().to_owned();
        if !text.is_empty() || !self.images.is_empty() {
            self.held = Some((text, std::mem::take(&mut self.images)));
            self.composer.update(cx, |c, cx| c.set_text("", cx));
        }
        self.send(create);
        self.dialog = None;
        self.status = "starting the session…".into();
        self.focus_composer(window, cx);
    }

    // ---- composer ----------------------------------------------------------

    fn on_composer(&mut self, e: &InputEvent, cx: &mut Context<Self>) {
        match e {
            InputEvent::Submit => {
                if !self.popover_step(PopoverKey::Accept, cx) {
                    self.submit(cx);
                }
            }
            InputEvent::Changed => {
                // Editing a recalled prompt makes it a new draft.
                let text = self.composer.read(cx).text().to_owned();
                if self
                    .history_pos
                    .is_some_and(|i| self.history.get(i) != Some(&text))
                {
                    self.history_pos = None;
                }
                self.composer_changed(&text);
            }
            InputEvent::HistoryPrev => {
                if !self.popover_step(PopoverKey::Up, cx) {
                    self.recall(true, cx);
                }
            }
            InputEvent::HistoryNext => {
                if !self.popover_step(PopoverKey::Down, cx) {
                    self.recall(false, cx);
                }
            }
            InputEvent::PasteImage(image) => match media_type(image.format) {
                Some(mt) => self.add_image(attach::image(mt, &image.bytes)),
                None => self.status = "that image format can't be attached".into(),
            },
        }
        cx.notify();
    }

    pub(crate) fn add_image(&mut self, image: Result<proto::Image, attach::AttachError>) {
        match image {
            Ok(img) => {
                self.status = format!("attached image ({} KB)", img.data.len() * 3 / 4 / 1024);
                self.images.push(img);
            }
            Err(e) => self.status = e.to_string(),
        }
    }

    fn recall(&mut self, older: bool, cx: &mut Context<Self>) {
        if self.history.is_empty() {
            return;
        }
        let composer_text = self.composer.read(cx).text().to_owned();
        if self.history_pos.is_none() && !composer_text.is_empty() && older {
            // Only recall from an empty composer or while already recalling.
            return;
        }
        let next = match (self.history_pos, older) {
            (None, true) => {
                self.draft = composer_text;
                Some(self.history.len() - 1)
            }
            (None, false) => return,
            (Some(0), true) => Some(0),
            (Some(i), true) => Some(i - 1),
            (Some(i), false) if i + 1 < self.history.len() => Some(i + 1),
            (Some(_), false) => None,
        };
        let text = match next {
            Some(i) => self.history[i].clone(),
            None => std::mem::take(&mut self.draft),
        };
        self.history_pos = next;
        self.composer.update(cx, |c, cx| c.set_text(&text, cx));
    }

    pub(crate) fn submit(&mut self, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).text().trim().to_owned();
        if text.is_empty() && self.images.is_empty() {
            return;
        }
        let Some(session) = self.current.clone() else {
            self.status = "no session yet: Cmd-N starts one (your message is kept)".into();
            return;
        };
        if let Some((name, args)) = crate::commands::parse(&text) {
            // Unknown until the list arrives: let the daemon decide.
            if self.knows(&name) || self.commands_for != self.current {
                self.composer.update(cx, |c, cx| c.set_text("", cx));
                self.run_command(name, args);
            } else {
                self.status = format!("no command /{name} (start with // to send it as text)");
            }
            return;
        }
        let text = match text.strip_prefix("//") {
            Some(rest) => format!("/{rest}"),
            None => text,
        };
        if self.running() {
            self.status = "a turn is running: Stop it first (Esc)".into();
            return;
        }
        let images = std::mem::take(&mut self.images);
        self.submit_now(session, text, images, cx);
        self.composer.update(cx, |c, cx| c.set_text("", cx));
        self.history_pos = None;
    }

    fn submit_now(
        &mut self,
        session: String,
        text: String,
        images: Vec<proto::Image>,
        cx: &mut Context<Self>,
    ) {
        if !text.is_empty() && self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        self.follow = true;
        self.scroll.scroll_to_bottom();
        self.send(Cmd::Submit {
            session,
            text,
            images,
        });
        cx.notify();
    }

    pub(crate) fn stop(&mut self) {
        if let Some(id) = self.current.clone()
            && self.running()
        {
            self.send(Cmd::Cancel(id));
            self.status = "stopping…".into();
        }
    }

    pub(crate) fn focus_composer(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.read(cx).focus_handle(cx).focus(window);
    }

    pub(crate) fn run_action(&mut self, action: &Action) {
        if let Some(session) = self.current.clone() {
            self.status = format!("{} → {}", action.label, action.command);
            self.send(Cmd::UiCommand {
                session,
                plugin: action.plugin.clone(),
                command: action.command.clone(),
                args: action.args.clone(),
            });
        }
    }

    /// The approval to show: the current session's, then its subagents'.
    pub(crate) fn approval(&self) -> Option<(String, pdh_client::Approval)> {
        let current = self.current.as_deref()?;
        sessions::approval_in(&self.sessions, &self.transcripts, current, &BTreeSet::new())
            .map(|(s, a)| (s.to_owned(), a.clone()))
    }

    pub(crate) fn answer(&mut self, approved: bool) {
        if let Some((session, a)) = self.approval() {
            self.send(Cmd::Approve {
                session,
                call_id: a.call_id,
                approved,
            });
        }
    }

    // ---- actions -------------------------------------------------------------

    fn on_new_session(
        &mut self,
        _: &NewSessionAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_new_session(window, cx);
    }

    fn on_toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.ui.sidebar_open = !self.ui.sidebar_open;
        self.save_ui();
        cx.notify();
    }

    fn on_toggle_panels(&mut self, _: &TogglePanels, _: &mut Window, cx: &mut Context<Self>) {
        self.ui.panels_open = !self.ui.panels_open;
        self.save_ui();
        cx.notify();
    }

    fn on_escape(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        if self.popover_step(PopoverKey::Close, cx) {
            cx.notify();
            return;
        }
        if self.dialog.take().is_some()
            || self.picker.take().is_some()
            || self.renaming.take().is_some()
        {
            self.focus_composer(window, cx);
        } else if self.running() {
            self.stop();
        } else if !self.images.is_empty() {
            self.images.clear();
            self.status = "images removed".into();
        }
        cx.notify();
    }

    fn on_focus_composer(
        &mut self,
        _: &FocusComposer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_composer(window, cx);
    }

    fn on_prev(&mut self, _: &PrevSession, _: &mut Window, cx: &mut Context<Self>) {
        self.step_session(-1, cx);
    }

    fn on_next(&mut self, _: &NextSession, _: &mut Window, cx: &mut Context<Self>) {
        self.step_session(1, cx);
    }

    /// Y / N answer the approval when the composer is empty.
    fn on_key_capture(&mut self, e: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let k = &e.keystroke;
        if self.dialog.is_none() && self.renaming.is_none() && self.popover_keys(k, cx) {
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.dialog.is_some()
            || self.renaming.is_some()
            || k.modifiers.platform
            || k.modifiers.control
            || k.modifiers.alt
            || !self.composer.read(cx).is_empty()
            || self.approval().is_none()
        {
            return;
        }
        match k.key.as_str() {
            "y" => self.answer(true),
            "n" => self.answer(false),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn on_drop(&mut self, paths: &ExternalPaths, cx: &mut Context<Self>) {
        let mut mentioned = Vec::new();
        for path in paths.paths() {
            if attach::is_image_path(path) {
                self.add_image(attach::image_file(path));
            } else {
                mentioned.push(path.display().to_string());
            }
        }
        if !mentioned.is_empty() {
            let text = format!("{} ", mentioned.join(" "));
            self.composer.update(cx, |c, cx| c.insert(&text, cx));
        }
        cx.notify();
    }

    fn on_drag_move(&mut self, e: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edge) = self.drag else {
            return;
        };
        if !e.dragging() {
            self.drag = None;
            self.save_ui();
            return;
        }
        let x: f32 = e.position.x.into();
        match edge {
            Edge::Sidebar => self.ui.sidebar_width = x,
            Edge::Panels => {
                let width: f32 = window.viewport_size().width.into();
                self.ui.panels_width = width - x;
            }
        }
        self.ui.clamp();
        cx.notify();
    }
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Back at the bottom after scrolling up: follow again.
        if !self.follow && at_bottom(&self.scroll) {
            self.follow = true;
        }
        let views = self.transcript().map(|t| t.views.len()).unwrap_or(0);
        let panels =
            self.ui.panels_open && !self.region_views(pdh_client::Region::Right).is_empty();
        div()
            .id("root")
            .key_context(ROOT)
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::bg())
            .text_color(theme::fg())
            .text_sm()
            .on_action(cx.listener(Self::on_new_session))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_action(cx.listener(Self::on_toggle_panels))
            .on_action(cx.listener(Self::on_escape))
            .on_action(cx.listener(Self::on_focus_composer))
            .on_action(cx.listener(Self::on_prev))
            .on_action(cx.listener(Self::on_next))
            .capture_key_down(cx.listener(Self::on_key_capture))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| this.on_drop(paths, cx)))
            .on_mouse_move(cx.listener(Self::on_drag_move))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    if this.drag.take().is_some() {
                        this.save_ui();
                    }
                }),
            )
            .child(self.header(views, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(self.ui.sidebar_open, |d| {
                        d.child(self.sidebar(cx)).child(drag_handle(
                            "drag-sidebar",
                            Edge::Sidebar,
                            cx,
                        ))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(self.transcript_view(cx))
                            .children(self.bottom_view(cx))
                            .children(self.approval_bar(cx))
                            .children(self.note_view(cx))
                            .children(self.popover_view(cx))
                            .child(self.composer_view(cx)),
                    )
                    .when(panels, |d| {
                        d.child(drag_handle("drag-panels", Edge::Panels, cx))
                            .child(self.panels_view(cx))
                    }),
            )
            .children(self.picker_view(cx))
            .children(self.dialog_view(window, cx))
    }
}

impl Root {
    fn header(&self, views: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.current.clone();
        let agent = current.as_deref().and_then(|c| self.agent.get(c)).cloned();
        let model = current.as_deref().and_then(|c| self.model.get(c)).cloned();
        div()
            .h(px(40.))
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .border_b_1()
            .border_color(theme::border())
            .bg(theme::surface())
            .child(
                icon_button("toggle-sidebar", "☰", "Sidebar (Cmd-B)").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.ui.sidebar_open = !this.ui.sidebar_open;
                        this.save_ui();
                        cx.notify();
                    },
                )),
            )
            .when(current.is_some(), |d| {
                d.child(
                    chip(
                        "agent-chip",
                        &format!("agent: {}", agent.as_deref().unwrap_or("default")),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.picker = (this.picker != Some(Picker::Agent)).then_some(Picker::Agent);
                        this.send(Cmd::ListAgents {
                            session: this.current.clone(),
                        });
                        cx.notify();
                    })),
                )
                .child(
                    chip(
                        "model-chip",
                        &format!("model: {}", model.as_deref().unwrap_or("—")),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.picker = (this.picker != Some(Picker::Model)).then_some(Picker::Model);
                        if let Some(session) = this.current.clone() {
                            this.send(Cmd::ListModels { session });
                        }
                        cx.notify();
                    })),
                )
            })
            .child(div().flex_1())
            .when_some(self.new_build.clone(), |d, (gui, daemon)| {
                d.child(
                    button("restart-new-build", "New build · Restart", theme::accent()).on_click(
                        cx.listener(move |this, _, _, cx| this.restart_into(&gui, &daemon, cx)),
                    ),
                )
            })
            .children(self.status_items(cx))
            .child(
                div()
                    .text_xs()
                    .truncate()
                    .max_w(px(420.))
                    .text_color(if self.connected {
                        theme::dim()
                    } else {
                        theme::red()
                    })
                    .child(self.status.clone()),
            )
            .child(
                button("new-session", "+ New", theme::accent())
                    .on_click(cx.listener(|this, _, window, cx| this.open_new_session(window, cx))),
            )
            .when(views > 0, |d| {
                d.child(
                    icon_button("toggle-panels", "▤", "Panels (Cmd-Alt-B)").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.ui.panels_open = !this.ui.panels_open;
                            this.save_ui();
                            cx.notify();
                        },
                    )),
                )
            })
    }

    fn picker_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let picker = self.picker?;
        let session = self.current.clone()?;
        let (title, items): (&str, Vec<(String, String)>) = match picker {
            Picker::Agent => (
                "Switch agent",
                self.agents
                    .iter()
                    .map(|a| (a.name.clone(), a.description.clone()))
                    .collect(),
            ),
            Picker::Model => (
                "Switch model",
                self.models
                    .iter()
                    .map(|m| (m.clone(), String::new()))
                    .collect(),
            ),
        };
        let mut list = div()
            .id("picker")
            .absolute()
            .top(px(44.))
            .left(px(if self.ui.sidebar_open {
                self.ui.sidebar_width + 120.
            } else {
                160.
            }))
            .w(px(360.))
            .max_h(px(420.))
            .overflow_y_scroll()
            .p_2()
            .rounded_md()
            .bg(theme::raised())
            .border_1()
            .border_color(theme::border())
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_xs().text_color(theme::dim()).px_2().child(title));
        if items.is_empty() {
            list = list.child(div().px_2().text_color(theme::dim()).child("loading…"));
        }
        for (i, (name, description)) in items.into_iter().enumerate() {
            let s = session.clone();
            let n = name.clone();
            list = list.child(
                div()
                    .id(SharedString::from(format!("pick-{i}")))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|st| st.bg(theme::surface()))
                    .child(name)
                    .when(!description.is_empty(), |d| {
                        d.child(div().text_xs().text_color(theme::dim()).child(description))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match picker {
                            Picker::Agent => this.send(Cmd::SetAgent {
                                session: s.clone(),
                                name: n.clone(),
                            }),
                            Picker::Model => {
                                let (provider, model) = match n.split_once('/') {
                                    Some((p, m)) => (p.to_owned(), Some(m.to_owned())),
                                    None => (n.clone(), None),
                                };
                                this.send(Cmd::SetModel {
                                    session: s.clone(),
                                    provider,
                                    model,
                                });
                            }
                        }
                        this.status = format!("switching to {n}");
                        this.picker = None;
                        cx.notify();
                    })),
            );
        }
        Some(list.into_any_element())
    }

    fn approval_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (session, a) = self.approval()?;
        let from_subagent = self.current.as_deref() != Some(session.as_str());
        let input = serde_json::to_string(&a.input).unwrap_or_default();
        let input: String = input.chars().take(400).collect();
        Some(
            div()
                .mx_3()
                .mb_2()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(if a.guarded {
                    theme::red()
                } else {
                    theme::yellow()
                })
                .bg(theme::surface())
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(div().text_color(theme::yellow()).child("Approve"))
                        .child(div().text_color(theme::purple()).child(a.name.clone()))
                        .when(from_subagent, |d| {
                            d.child(div().text_color(theme::dim()).child(format!(
                                "in subagent {}",
                                sessions::title_of(&self.sessions, &session)
                            )))
                        })
                        .when(a.guarded, |d| {
                            d.child(
                                div()
                                    .text_color(theme::red())
                                    .child("guarded: a human must decide"),
                            )
                        }),
                )
                .child(
                    div()
                        .font_family("Menlo")
                        .text_xs()
                        .text_color(theme::dim())
                        .child(input),
                )
                .children(a.reason.clone().map(|r| {
                    div()
                        .text_xs()
                        .text_color(theme::dim())
                        .child(format!("policy: {r}"))
                }))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(button("approve", "Approve (Y)", theme::green()).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.answer(true);
                                cx.notify();
                            }),
                        ))
                        .child(
                            button("deny", "Deny (N)", theme::red()).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.answer(false);
                                    cx.notify();
                                },
                            )),
                        ),
                )
                .into_any_element(),
        )
    }

    fn composer_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.running();
        div()
            .m_3()
            .mt_1()
            .p_3()
            .rounded_lg()
            .bg(theme::surface())
            .border_1()
            .border_color(theme::border())
            .flex()
            .flex_col()
            .gap_2()
            .when(!self.images.is_empty(), |d| {
                d.child(
                    div()
                        .flex()
                        .gap_2()
                        .children(self.images.iter().enumerate().map(|(i, img)| {
                            div()
                                .id(SharedString::from(format!("image-{i}")))
                                .px_2()
                                .rounded_md()
                                .bg(theme::raised())
                                .text_xs()
                                .cursor_pointer()
                                .child(format!(
                                    "🖼 {} · {} KB  ✕",
                                    img.media_type.trim_start_matches("image/"),
                                    img.data.len() * 3 / 4 / 1024
                                ))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if i < this.images.len() {
                                        this.images.remove(i);
                                    }
                                    cx.notify();
                                }))
                        })),
                )
            })
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap_2()
                    .child(
                        div()
                            .id("composer-scroll")
                            .flex_1()
                            .min_w_0()
                            .max_h(px(240.))
                            .overflow_y_scroll()
                            .child(self.composer.clone()),
                    )
                    .child(if running {
                        button("stop", "■ Stop", theme::red()).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.stop();
                                cx.notify();
                            },
                        ))
                    } else {
                        button("send", "Send ↵", theme::accent())
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx)))
                    }),
            )
    }
}

/// Whether the transcript is scrolled to (or within a few pixels of) the
/// end.
fn at_bottom(scroll: &ScrollHandle) -> bool {
    let max: f32 = scroll.max_offset().height.into();
    let y: f32 = scroll.offset().y.into();
    -y >= max - 24.
}

fn drag_handle(id: &str, edge: Edge, cx: &mut Context<Root>) -> impl IntoElement {
    div()
        .id(SharedString::from(id.to_owned()))
        .w(px(5.))
        .h_full()
        .flex_none()
        .cursor_col_resize()
        .hover(|s| s.bg(theme::border()))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                this.drag = Some(edge);
                cx.stop_propagation();
            }),
        )
}

/// macOS notification, off the UI thread.
fn notify(text: String) {
    std::thread::spawn(move || {
        notification_app();
        let _ = notify_rust::Notification::new()
            .summary("PDH")
            .body(&text)
            .show();
    });
}

/// Names the app notifications come from, once. Without it, notify-rust
/// looks up a placeholder app name with AppleScript on the first
/// notification, and macOS opens a modal "Where is use_default?" picker.
fn notification_app() {
    #[cfg(target_os = "macos")]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let app = std::env::var("PDH_NOTIFY_APP").unwrap_or_else(|_| "com.apple.Finder".into());
            let _ = notify_rust::set_application(&app);
        });
    }
}

fn media_type(format: gpui::ImageFormat) -> Option<&'static str> {
    match format {
        gpui::ImageFormat::Png => Some("image/png"),
        gpui::ImageFormat::Jpeg => Some("image/jpeg"),
        gpui::ImageFormat::Webp => Some("image/webp"),
        gpui::ImageFormat::Gif => Some("image/gif"),
        _ => None,
    }
}

pub fn button(id: &str, label: &str, color: Hsla) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(id.to_owned()))
        .flex_none()
        .px_3()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(color)
        .text_color(color)
        .cursor_pointer()
        .hover(|s| s.bg(theme::raised()))
        .child(label.to_owned())
}

pub fn icon_button(id: &str, label: &str, _hint: &str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(id.to_owned()))
        .flex_none()
        .px_2()
        .py_1()
        .rounded_md()
        .text_color(theme::dim())
        .cursor_pointer()
        .hover(|s| s.bg(theme::raised()).text_color(theme::fg()))
        .child(label.to_owned())
}

pub fn chip(id: &str, label: &str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(id.to_owned()))
        .flex_none()
        .px_2()
        .py_1()
        .rounded_md()
        .bg(theme::raised())
        .text_xs()
        .cursor_pointer()
        .hover(|s| s.bg(theme::border()))
        .child(format!("{label} ▾"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use gpui::{TestAppContext, VisualTestContext};
    use pdh_client::pdh_protocol::Event;
    use serde_json::json;

    use super::*;

    #[test]
    fn a_daemon_from_another_build_offers_its_gui() {
        let dir = tempfile_dir();
        let (old, new) = (dir.join("old"), dir.join("new"));
        for d in [&old, &new] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("pdh"), "").unwrap();
        }
        std::fs::write(old.join("pdh-gui"), "").unwrap();
        // Same build: nothing to offer.
        assert_eq!(newer_gui(&old.join("pdh"), &old.join("pdh-gui")), None);
        // Upgraded daemon without kept clients: nothing either.
        assert_eq!(newer_gui(&new.join("pdh"), &old.join("pdh-gui")), None);
        std::fs::write(new.join("pdh-gui"), "").unwrap();
        assert_eq!(
            newer_gui(&new.join("pdh"), &old.join("pdh-gui")),
            Some(new.join("pdh-gui"))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn tempfile_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("pdh-gui-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn options_parse_preview_session_and_size() {
        let args = |a: &str| a.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(
            Options::parse(args("--preview --session abc --size 1200x800")).unwrap(),
            Options {
                preview: true,
                session: Some("abc".into()),
                size: Some((1200., 800.))
            }
        );
        assert_eq!(Options::parse(args("")).unwrap(), Options::default());
        assert!(Options::parse(args("--size 10x10")).is_err());
        assert!(Options::parse(args("--bogus")).is_err());
    }

    struct Harness {
        root: Entity<Root>,
        cmds: mpsc::UnboundedReceiver<Cmd>,
        home: PathBuf,
    }

    impl Harness {
        fn sent(&mut self) -> Vec<Cmd> {
            let mut out = Vec::new();
            while let Ok(c) = self.cmds.try_recv() {
                out.push(c);
            }
            out
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    fn open(cx: &mut TestAppContext) -> (Harness, &mut VisualTestContext) {
        cx.update(bind_keys);
        let home = std::env::temp_dir().join(format!(
            "pdh-gui-test-{}-{}",
            std::process::id(),
            pdh_client::pdh_protocol::SessionRef::from(format!(
                "{:?}",
                std::thread::current().id()
            ))
            .replace(['(', ')'], "")
        ));
        std::fs::create_dir_all(&home).unwrap();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_up_tx, up_rx) = mpsc::unbounded_channel();
        let h = home.clone();
        let (root, vcx) =
            cx.add_window_view(move |window, cx| Root::new(h, cmd_tx, up_rx, false, window, cx));
        (
            Harness {
                root,
                cmds: cmd_rx,
                home,
            },
            vcx,
        )
    }

    fn fixture() -> Vec<Event> {
        std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/sessions/phase3-mock/session.jsonl"),
        )
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
    }

    fn event(seq: u64, topic: &str, payload: serde_json::Value) -> Box<Event> {
        let mut e = fixture().remove(0);
        e.seq = seq;
        e.topic = topic.into();
        e.payload = payload;
        Box::new(e)
    }

    fn session(id: &str) -> proto::SessionInfo {
        proto::SessionInfo {
            session_id: id.into(),
            title: Some("Fix the failing test".into()),
            profile: None,
            workspace: Some("/tmp/sample-repo".into()),
            state: proto::SessionState::Idle,
            head: None,
            updated: None,
            turns: 1,
            forked_from: None,
            parent: None,
        }
    }

    /// A running turn in session `s`: `n` user message and nothing else.
    fn running(root: &Entity<Root>, cx: &mut VisualTestContext) {
        root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.apply(
                Update::Event(
                    "s".into(),
                    event(1, "session.user", json!({ "text": "go" })),
                ),
                cx,
            );
        });
    }

    fn paint(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn session_new_opens_the_new_session_dialog(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let before = h.root.read_with(cx, |r, _| r.ui.last_session.clone());
        h.root.update_in(cx, |root, window, cx| {
            root.open_initial(Some("new".into()), window, cx)
        });
        assert!(h.root.read_with(cx, |r, _| r.dialog.is_some()));
        assert_eq!(
            h.root.read_with(cx, |r, _| r.ui.last_session.clone()),
            before,
            "no session named `new` is attached"
        );
        assert!(
            h.sent()
                .iter()
                .any(|c| matches!(c, Cmd::ListProfiles { .. }))
        );
    }

    #[gpui::test]
    fn session_id_still_selects_that_session(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        h.root.update_in(cx, |root, window, cx| {
            root.open_initial(Some("abc".into()), window, cx)
        });
        assert!(h.root.read_with(cx, |r, _| r.dialog.is_none()));
        assert_eq!(
            h.root.read_with(cx, |r, _| r.ui.last_session.clone()),
            Some("abc".into())
        );
    }

    #[gpui::test]
    fn the_sidebar_collapses_and_the_choice_is_saved(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        assert!(h.root.read_with(cx, |r, _| r.ui.sidebar_open));
        cx.simulate_keystrokes("cmd-b");
        assert!(!h.root.read_with(cx, |r, _| r.ui.sidebar_open));
        assert!(!GuiState::load(&h.home).sidebar_open, "saved to gui.json");
        paint(cx);
        cx.simulate_keystrokes("cmd-b");
        assert!(h.root.read_with(cx, |r, _| r.ui.sidebar_open));
    }

    #[gpui::test]
    fn a_new_session_starts_and_then_gets_the_message_typed_before_it(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        cx.simulate_input("hello there");
        cx.simulate_keystrokes("enter");
        assert!(
            !h.sent().iter().any(|c| matches!(c, Cmd::Submit { .. })),
            "no session yet: nothing is sent"
        );
        cx.simulate_keystrokes("cmd-n");
        assert!(h.root.read_with(cx, |r, _| r.dialog.is_some()));
        let sent = h.sent();
        assert!(
            sent.iter().any(|c| matches!(c, Cmd::ListProfiles { .. })),
            "{sent:?}"
        );
        let workspace = h.home.clone();
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Profiles(vec![
                    proto::ProfileInfo {
                        name: "minimal".into(),
                        path: "/p/minimal.toml".into(),
                        description: "The smallest agent.".into(),
                    },
                    proto::ProfileInfo {
                        name: "coding".into(),
                        path: "/p/coding.toml".into(),
                        description: String::new(),
                    },
                ]),
                cx,
            );
            let d = root.dialog.as_ref().unwrap();
            assert_eq!(
                d.profile.as_deref(),
                Some(std::path::Path::new("/p/coding.toml"))
            );
            let text = workspace.display().to_string();
            d.workspace.update(cx, |i, cx| i.set_text(&text, cx));
        });
        paint(cx);
        // Enter in the workspace field starts it.
        cx.simulate_keystrokes("enter");
        let create = h
            .sent()
            .into_iter()
            .find(|c| matches!(c, Cmd::Create { .. }))
            .expect("session.create");
        assert_eq!(
            create,
            Cmd::Create {
                profile: "/p/coding.toml".into(),
                workspace: std::path::absolute(&workspace).unwrap(),
                agent: None,
                title: None,
                patches: Vec::new(),
            }
        );
        h.root.update(cx, |root, cx| {
            assert!(root.dialog.is_none());
            root.apply(Update::Created("new".into()), cx);
        });
        let sent = h.sent();
        assert!(sent.contains(&Cmd::Attach {
            session: "new".into(),
            profile: None,
            from_seq: 0
        }));
        assert!(
            sent.contains(&Cmd::Submit {
                session: "new".into(),
                text: "hello there".into(),
                images: Vec::new()
            }),
            "{sent:?}"
        );
        let state = GuiState::load(&h.home);
        assert_eq!(state.last_session.as_deref(), Some("new"));
        assert_eq!(
            state.recent_workspaces[0],
            std::path::absolute(&workspace).unwrap()
        );
    }

    /// A profiles folder in the harness home with `x.toml` and two patches;
    /// opens the dialog with it listed and the workspace set.
    fn dialog_with_patches(h: &Harness, cx: &mut VisualTestContext) -> PathBuf {
        let dir = h.home.join("repo/profiles");
        std::fs::create_dir_all(dir.join("patches")).unwrap();
        std::fs::write(dir.join("x.toml"), "# X\n").unwrap();
        std::fs::write(dir.join("patches/b.toml"), "# B patch\n").unwrap();
        std::fs::write(dir.join("patches/a.toml"), "# A patch\n").unwrap();
        cx.simulate_keystrokes("cmd-n");
        let workspace = h.home.clone();
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Profiles(vec![proto::ProfileInfo {
                    name: "x".into(),
                    path: dir.join("x.toml"),
                    description: String::new(),
                }]),
                cx,
            );
            let d = root.dialog.as_ref().unwrap();
            let text = workspace.display().to_string();
            d.workspace.update(cx, |i, cx| i.set_text(&text, cx));
        });
        paint(cx);
        dir.join("patches")
    }

    fn create_patches(h: &Harness, cx: &mut VisualTestContext) -> Vec<PathBuf> {
        match h
            .root
            .read_with(cx, |r, cx| r.dialog.as_ref().unwrap().create(cx))
        {
            Some(Cmd::Create { patches, .. }) => patches,
            other => panic!("{other:?}"),
        }
    }

    #[gpui::test]
    fn the_dialog_lists_patches_and_sends_them_in_display_order(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let dir = dialog_with_patches(&h, cx);
        let a = std::path::absolute(dir.join("a.toml")).unwrap();
        let b = std::path::absolute(dir.join("b.toml")).unwrap();
        let listed = h.root.read_with(cx, |r, _| r.patches.clone());
        let named: Vec<_> = listed
            .iter()
            .map(|p| (p.name.as_str(), p.summary.as_str(), p.path.clone()))
            .collect();
        assert_eq!(
            named,
            [("a", "A patch", a.clone()), ("b", "B patch", b.clone())]
        );
        let toggle = |path: &PathBuf, cx: &mut VisualTestContext| {
            h.root.update(cx, |root, cx| {
                let all = root.patches.clone();
                root.dialog.as_mut().unwrap().toggle_patch(path, &all);
                cx.notify();
            });
        };
        toggle(&b, cx);
        toggle(&a, cx);
        paint(cx);
        assert_eq!(create_patches(&h, cx), [a.clone(), b.clone()]);
        toggle(&a, cx);
        assert_eq!(create_patches(&h, cx), std::slice::from_ref(&b));
        // A reload without `b` drops it from the selection.
        std::fs::remove_file(&b).unwrap();
        h.root.update(cx, |root, cx| {
            let list = root.profiles.clone();
            root.apply(Update::Profiles(list), cx);
        });
        assert!(create_patches(&h, cx).is_empty());
        cx.simulate_keystrokes("enter");
        let create = h
            .sent()
            .into_iter()
            .find(|c| matches!(c, Cmd::Create { .. }))
            .expect("session.create");
        assert!(matches!(create, Cmd::Create { patches, .. } if patches.is_empty()));
    }

    #[gpui::test]
    fn without_toggles_create_has_no_patches(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        dialog_with_patches(&h, cx);
        assert_eq!(h.root.read_with(cx, |r, _| r.patches.len()), 2);
        cx.simulate_keystrokes("enter");
        let create = h
            .sent()
            .into_iter()
            .find(|c| matches!(c, Cmd::Create { .. }))
            .expect("session.create");
        assert!(
            matches!(&create, Cmd::Create { patches, .. } if patches.is_empty()),
            "{create:?}"
        );
    }

    #[gpui::test]
    fn escape_stops_a_running_turn_and_enter_waits_for_it(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        running(&h.root, cx);
        assert!(h.root.read_with(cx, |r, _| r.running()));
        h.sent();
        cx.simulate_input("next");
        cx.simulate_keystrokes("enter");
        assert!(!h.sent().iter().any(|c| matches!(c, Cmd::Submit { .. })));
        assert_eq!(
            h.root
                .read_with(cx, |r, cx| r.composer.read(cx).text().to_owned()),
            "next",
            "the text is kept"
        );
        cx.simulate_keystrokes("escape");
        assert_eq!(h.sent(), [Cmd::Cancel("s".into())]);
        paint(cx);
    }

    #[gpui::test]
    fn y_answers_the_approval_when_the_composer_is_empty(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        running(&h.root, cx);
        h.root.update(cx, |root, cx| {
            for (seq, topic) in [(2, "tool.call.requested"), (3, "tool.call.approval.requested")] {
                root.apply(
                    Update::Event(
                        "s".into(),
                        event(seq, topic, json!({ "call_id": "c1", "name": "shell.exec", "input": { "cmd": "cargo test" } })),
                    ),
                    cx,
                );
            }
        });
        paint(cx);
        h.sent();
        cx.simulate_keystrokes("y");
        assert_eq!(
            h.sent(),
            [Cmd::Approve {
                session: "s".into(),
                call_id: "c1".into(),
                approved: true
            }]
        );
        assert!(
            h.root.read_with(cx, |r, cx| r.composer.read(cx).is_empty()),
            "y was not typed"
        );
    }

    #[gpui::test]
    fn up_recalls_earlier_prompts(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
        });
        for text in ["first", "second"] {
            cx.simulate_input(text);
            cx.simulate_keystrokes("enter");
        }
        assert_eq!(
            h.sent()
                .into_iter()
                .filter(|c| matches!(c, Cmd::Submit { .. }))
                .count(),
            2
        );
        paint(cx);
        cx.simulate_keystrokes("up");
        let text = |cx: &mut VisualTestContext| {
            h.root
                .read_with(cx, |r, cx| r.composer.read(cx).text().to_owned())
        };
        assert_eq!(text(cx), "second");
        cx.simulate_keystrokes("up");
        assert_eq!(text(cx), "first");
        cx.simulate_keystrokes("down");
        assert_eq!(text(cx), "second");
    }

    /// The whole window paints a real session: markdown with a code block,
    /// tool calls, and the cost-panel view the TUI test renders too.
    #[gpui::test]
    fn a_session_with_markdown_and_the_cost_panel_paints(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let mut view = fixture().remove(0);
        view.seq = 1_000;
        view.topic = "ui.view.updated".into();
        view.payload = serde_json::from_str(
            &std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../fixtures/views/cost-panel.json"),
            )
            .unwrap(),
        )
        .unwrap();
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            for e in fixture() {
                root.apply(Update::Event("s".into(), Box::new(e)), cx);
            }
            root.apply(
                Update::Event(
                    "s".into(),
                    event(
                        999,
                        "model.chunk",
                        json!({ "text": "Done:\n\n```rust\nfn add() {}\n```\n- **one**\n- `two`" }),
                    ),
                ),
                cx,
            );
            root.apply(Update::Event("s".into(), Box::new(view)), cx);
            let t = root.transcript().unwrap();
            assert_eq!(
                pdh_client::view_model::actions(&t.views)[0].command,
                "reset"
            );
            // Expand every tool call so their bodies paint too.
            let ids: Vec<String> = t
                .turns
                .iter()
                .flat_map(|t| &t.items)
                .filter_map(|i| match i {
                    pdh_client::Item::Tool(c) => Some(c.call_id.clone()),
                    _ => None,
                })
                .collect();
            root.expanded.extend(ids);
        });
        paint(cx);
    }

    fn command(name: &str, args: &str) -> proto::CommandInfo {
        proto::CommandInfo {
            name: name.into(),
            aliases: Vec::new(),
            summary: format!("{name} summary"),
            args: args.into(),
            category: String::new(),
            plugin: "pdh.command.core".into(),
        }
    }

    #[gpui::test]
    fn slash_lists_plugin_commands_and_enter_runs_them(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
        });
        h.sent();
        cx.simulate_input("/re");
        assert!(
            h.sent().contains(&Cmd::ListCommands {
                session: "s".into()
            }),
            "the list is fetched on the first /"
        );
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Commands {
                    session: "s".into(),
                    list: vec![
                        command("retry", ""),
                        command("review", "[focus]"),
                        command("title", "<title>"),
                    ],
                },
                cx,
            );
        });
        paint(cx);
        let labels = h.root.read_with(cx, |r, cx| {
            r.choices(r.composer.read(cx).text())
                .into_iter()
                .map(|c| c.label)
                .collect::<Vec<_>>()
        });
        assert_eq!(labels, ["/retry", "/review [focus]"]);
        // Enter runs the selected command instead of sending a message.
        cx.simulate_keystrokes("enter");
        let sent = h.sent();
        assert!(
            matches!(&sent[..], [Cmd::RunCommand { name, args, .. }] if name == "retry" && args.is_empty()),
            "{sent:?}"
        );
        // A command with arguments: typed in full and sent with them.
        cx.simulate_input("/title Calc fix");
        cx.simulate_keystrokes("enter");
        let sent = h.sent();
        assert!(
            matches!(&sent[..], [Cmd::RunCommand { name, args, .. }] if name == "title" && args == "Calc fix"),
            "{sent:?}"
        );
        // Unknown commands are refused; // sends the text as a message.
        cx.simulate_input("/nope");
        cx.simulate_keystrokes("enter");
        assert!(h.sent().is_empty());
        h.root.update(cx, |root, cx| {
            root.composer.update(cx, |c, cx| c.set_text("//nope", cx))
        });
        cx.simulate_keystrokes("enter");
        assert_eq!(
            h.sent(),
            [Cmd::Submit {
                session: "s".into(),
                text: "/nope".into(),
                images: Vec::new()
            }]
        );
    }

    #[gpui::test]
    fn command_results_are_carried_out(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        running(&h.root, cx);
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Event("s".into(), event(2, "session.turn.finished", json!({}))),
                cx,
            );
            root.apply(Update::CommandResult(json!({ "note": "**Commands**" })), cx);
            assert_eq!(root.note.as_deref(), Some("**Commands**"));
            root.apply(
                Update::CommandResult(json!({ "submit": "Run git diff" })),
                cx,
            );
        });
        let sent = h.sent();
        assert!(
            sent.contains(&Cmd::Submit {
                session: "s".into(),
                text: "Run git diff".into(),
                images: Vec::new()
            }),
            "{sent:?}"
        );
        // /rewind: fork, then put the old message back in the composer.
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::CommandResult(
                    json!({ "action": { "kind": "fork", "turn": 0, "insert": "go" } }),
                ),
                cx,
            );
        });
        assert!(h.sent().contains(&Cmd::Fork {
            session: "s".into(),
            turn: 0
        }));
        h.root
            .update(cx, |root, cx| root.apply(Update::Forked("f".into()), cx));
        assert_eq!(
            h.root.read_with(cx, |r, _| r.current.clone()).as_deref(),
            Some("f")
        );
        assert_eq!(
            h.root
                .read_with(cx, |r, cx| r.composer.read(cx).text().to_owned()),
            "go"
        );
        paint(cx);
    }

    #[gpui::test]
    fn at_completes_file_names_from_plugins(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx)
        });
        h.sent();
        cx.simulate_input("look at @cal");
        let sent = h.sent();
        assert!(
            sent.contains(&Cmd::Complete {
                session: "s".into(),
                prefix: "@".into(),
                query: "cal".into()
            }),
            "{sent:?}"
        );
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Completions {
                    query: "cal".into(),
                    list: vec![
                        proto::Completion {
                            label: "calc.sh".into(),
                            detail: "calc.sh".into(),
                            insert: "@calc.sh ".into(),
                            plugin: String::new(),
                        },
                        proto::Completion {
                            label: "calc.md".into(),
                            detail: "docs/calc.md".into(),
                            insert: "@docs/calc.md ".into(),
                            plugin: String::new(),
                        },
                    ],
                },
                cx,
            );
        });
        paint(cx);
        cx.simulate_keystrokes("down enter");
        assert_eq!(
            h.root
                .read_with(cx, |r, cx| r.composer.read(cx).text().to_owned()),
            "look at @docs/calc.md "
        );
        assert!(
            !h.sent().iter().any(|c| matches!(c, Cmd::Submit { .. })),
            "Enter took the completion"
        );
    }

    #[gpui::test]
    fn views_go_to_their_regions(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let view = |seq: u64, plugin: &str, region: &str, title: &str| {
            event(
                seq,
                "ui.view.updated",
                json!({ "plugin": plugin, "view": "v", "region": region, "title": title,
                        "tree": { "type": "panel", "title": title, "children": [{ "type": "button", "label": "Go", "command": "go" }] } }),
            )
        };
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            for (seq, plugin, region, title) in [
                (1, "a.right", "right", "Changes"),
                (2, "b.right", "", "Cost"),
                (3, "c.bottom", "bottom", "Terminal"),
                (4, "d.status", "status", "Context"),
            ] {
                root.apply(
                    Update::Event("s".into(), view(seq, plugin, region, title)),
                    cx,
                );
            }
            let titles = |r| {
                root.region_views(r)
                    .into_iter()
                    .map(|v| v.2)
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                titles(pdh_client::Region::Right),
                ["Changes", "Cost"],
                "unknown regions go right"
            );
            assert_eq!(titles(pdh_client::Region::Bottom), ["Terminal"]);
            assert_eq!(titles(pdh_client::Region::Status), ["Context"]);
            root.panel_tabs
                .insert(pdh_client::Region::Right, ("b.right".into(), "v".into()));
        });
        paint(cx);
    }
}
