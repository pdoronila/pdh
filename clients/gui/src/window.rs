//! The window: header (agent and model pickers), a collapsible
//! sidebar of sessions, the transcript, approvals, the composer, and UI
//! plugin panels drawn from the same view trees as the TUI.
//!
//! Drawing is split by area ([`crate::sidebar`], [`crate::transcript`],
//! [`crate::panels`], [`crate::dialog`]); session logic comes from
//! `pdh_client` so the TUI behaves the same.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use gpui::{
    AnyElement, App, AppContext as _, Application, Bounds, Context, Entity, ExternalPaths,
    FocusHandle, Focusable, Hsla, KeyBinding, KeyDownEvent, MouseButton, MouseMoveEvent,
    ScrollHandle, SharedString, Subscription, Window, WindowBounds, WindowOptions, actions, div,
    point, prelude::*, px, relative, size,
};
use pdh_client::pdh_protocol::{self as proto};

use crate::chat::{ChatPane, Tick};
use pdh_client::sessions::{self, Label};
use pdh_client::view_model::Action;
use pdh_client::{Endpoint, Transcript, attach};
use tokio::sync::mpsc;

use crate::bridge::{self, Cmd, Update};
use crate::commands::PopoverKey;
use crate::dialog::NewSession;
use crate::input::{InputEvent, TextInput};
use crate::persist::{BootCache, GuiState, Handoff};
use crate::snapshot;
use crate::terminal;
use crate::theme;
use crate::workspace_dialog::NewWorkspace;

actions!(
    pdh_gui,
    [
        NewSessionAction,
        ToggleSidebar,
        TogglePanels,
        ToggleTerminal,
        Escape,
        FocusComposer,
        PrevSession,
        NextSession,
        ShowChat,
        ShowMainView,
        OpenSettings,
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

/// An executable as it was when this GUI started: `cargo build` replaces
/// the file (new inode) and gives it a newer mtime.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExeStamp {
    pub mtime: Option<SystemTime>,
    pub inode: Option<u64>,
}

impl ExeStamp {
    pub fn of(path: &Path) -> Self {
        let meta = std::fs::metadata(path).ok();
        Self {
            mtime: meta.as_ref().and_then(|m| m.modified().ok()),
            inode: meta.as_ref().map(MetadataExt::ino),
        }
    }
}

/// Whether `path` was rebuilt since `at_start` was taken: it has a
/// different inode or a newer mtime. A missing file is not a rebuild.
pub fn rebuilt(path: &Path, at_start: &ExeStamp) -> bool {
    let now = ExeStamp::of(path);
    let other_inode = matches!((now.inode, at_start.inode), (Some(a), Some(b)) if a != b);
    let newer = matches!((now.mtime, at_start.mtime), (Some(a), Some(b)) if a > b);
    other_inode || newer
}

/// `(pdh-gui to start, daemon's pdh)` when there is a newer GUI: the
/// daemon's build has its own ([`newer_gui`]), or this one was rebuilt in
/// place (then it is `me` itself).
pub fn detect(daemon: Option<&Path>, me: &Path, at_start: &ExeStamp) -> Option<(PathBuf, PathBuf)> {
    let daemon = daemon?;
    if let Some(gui) = newer_gui(daemon, me) {
        return Some((gui, daemon.to_owned()));
    }
    rebuilt(me, at_start).then(|| (me.to_owned(), daemon.to_owned()))
}

/// How much later than this GUI the daemon may have been built before the
/// GUI counts as older (a workspace build writes them seconds apart).
const BUILD_SKEW: Duration = Duration::from_secs(60);

/// Whether the daemon's executable was modified more than [`BUILD_SKEW`]
/// after this GUI's (`me`, as it was at startup): the GUI may not know what
/// the daemon's plugins ask for. Unknown times are not older.
pub fn older_than_daemon(daemon: &Path, me: &ExeStamp) -> bool {
    match (ExeStamp::of(daemon).mtime, me.mtime) {
        (Some(daemon), Some(me)) => daemon.duration_since(me).is_ok_and(|d| d > BUILD_SKEW),
        _ => false,
    }
}

/// The note for a GUI built before its daemon.
/// A poll slower than this turns the connection light yellow.
pub const SLOW_MS: u64 = 1500;

/// The connection light's states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Ok,
    Warn,
    Down,
}

impl Health {
    pub fn color(self) -> gpui::Hsla {
        match self {
            Self::Ok => theme::green(),
            Self::Warn => theme::yellow(),
            Self::Down => theme::red(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "Connected to the daemon",
            Self::Warn => "Connected, but something is off",
            Self::Down => "Not connected to the daemon",
        }
    }
}

pub const OLDER_THAN_DAEMON: &str = "This pdh-gui was built before the daemon it's connected \
    to, so some buttons and commands may do nothing. Rebuild it (`cargo build -p pdh-gui`) \
    and restart; once it's rebuilt, **New build · Restart** appears.";

/// How often the GUI looks for a new build.
const BUILD_POLL: Duration = Duration::from_secs(3);
/// gui-cache.json is written at most this often.
const CACHE_SAVE_EVERY: Duration = Duration::from_secs(2);
/// Recent sessions read ahead once the current one opened.
const PREFETCH: usize = 3;
/// How long the composer must sit untouched before an auto restart.
const IDLE_BEFORE_RESTART: Duration = Duration::from_secs(2);

/// The handoff a starting GUI uses: none in `--preview`, which leaves the
/// file for the real window.
pub(crate) fn startup_handoff(home: &Path, preview: bool) -> Option<Handoff> {
    if preview { None } else { Handoff::take(home) }
}

/// A cached session list as a cold start shows it: every row stopped,
/// since nothing is known to run until the daemon says so.
pub(crate) fn cached_sessions(list: &[proto::SessionInfo]) -> Vec<proto::SessionInfo> {
    list.iter()
        .cloned()
        .map(|mut s| {
            s.state = proto::SessionState::Stopped;
            s.doing = None;
            s
        })
        .collect()
}

/// Whether `Cmd::FindGlobal` waits on connecting: when a session is about
/// to open, its attach goes first.
pub(crate) fn global_waits(current: Option<&str>, last_session: Option<&str>) -> bool {
    current.is_some() || last_session.is_some()
}

fn bounds_of(window: &Window) -> [f32; 4] {
    let b = window.bounds();
    [
        b.origin.x.into(),
        b.origin.y.into(),
        b.size.width.into(),
        b.size.height.into(),
    ]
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
        let preview = options.preview;
        let handoff = startup_handoff(&home, preview);
        let remembered = handoff
            .as_ref()
            .and_then(|h| h.bounds)
            .or(GuiState::load(&home).window_bounds)
            .filter(|&[_, _, w, h]| w >= 400. && h >= 300.);
        let bounds = match (options.size, remembered) {
            (None, Some([x, y, w, h])) => Bounds::new(point(px(x), px(y)), size(px(w), px(h))),
            (size_opt, _) => {
                let (w, h) = size_opt.unwrap_or((1320., 860.));
                Bounds::centered(None, size(px(w), px(h)), cx)
            }
        };
        let session = options.session.clone();
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |window, cx| {
                cx.new(|cx| {
                    let mut root = Root::new(home, cmds, updates, !preview, window, cx);
                    root.persist = !preview;
                    if preview {
                        root.auto_restart = false;
                    }
                    // The sidebar on the first frame, before the daemon
                    // answers (read in `--preview` too, never written).
                    if let Some(cache) = BootCache::load(&root.home) {
                        root.apply_boot_cache(cache);
                    }
                    // The chat it reopens, from its snapshot.
                    root.load_snapshot();
                    if let Some(h) = handoff {
                        root.restore(h, window, cx);
                    }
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
        KeyBinding::new("cmd-j", ToggleTerminal, c),
        KeyBinding::new("escape", Escape, c),
        KeyBinding::new("cmd-l", FocusComposer, c),
        KeyBinding::new("cmd-[", PrevSession, c),
        KeyBinding::new("cmd-]", NextSession, c),
        KeyBinding::new("cmd-1", ShowChat, c),
        KeyBinding::new("cmd-2", ShowMainView, c),
        KeyBinding::new("cmd-,", OpenSettings, c),
    ]);
}

/// Which edge of a side panel is being dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Sidebar,
    /// The side panel's left edge.
    Panels,
}

/// The prompt area's dropdown that is open.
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
    pub(crate) attached: HashSet<String>,
    /// Sessions whose `session.attach` failed: the session-list poll leaves
    /// them alone (no retry every 1.5 s); a click on one, or a reconnect,
    /// tries again.
    pub(crate) attach_failures: HashSet<String>,
    /// Sessions being read (`Cmd::Peek`) before their attach, with the
    /// profile the attach then grants.
    peeking: HashMap<String, Option<PathBuf>>,
    /// Sessions whose `Cmd::Attach` is sent and not yet answered.
    attaching: HashSet<String>,
    /// Recent sessions to read ahead (never attached) once the current
    /// one's attach answered, one at a time; `prefetching` is in flight.
    prefetch: std::collections::VecDeque<String>,
    prefetching: Option<String>,
    /// The read-ahead was queued (once per connection).
    prefetch_queued: bool,
    /// Messages sent while their session was still opening: (session,
    /// text, images), sent in order once its attach answers.
    held_attach: Vec<(String, String, Vec<proto::Image>)>,
    /// Each session's events as received (peeks, snapshots, then live),
    /// for the transcript snapshots; dropped above [`snapshot::CAP`].
    stores: HashMap<String, snapshot::Store>,
    /// Sessions viewed or read, most recent first: besides the current
    /// one, only the first [`snapshot::STORES`] keep a store.
    store_lru: Vec<String>,
    /// Sessions viewed, most recent first (at most [`snapshot::KEEP`]).
    viewed: Vec<String>,
    /// The session a snapshot opened at boot and where it ended, checked
    /// against the first live list.
    boot_snapshot: Option<(String, u64)>,
    pub(crate) current: Option<String>,
    /// The daemon's global host (ADR 0038): the task list and pipelines,
    /// in a transcript of its own. Never in the sidebar, never `current`.
    pub(crate) global: crate::tasks_page::GlobalHost,
    pub(crate) status: String,
    pub(crate) connected: bool,
    /// What `daemon.info` last said, the last poll's round trip (ms), and
    /// whether the connection light's popover is open.
    pub(crate) daemon_status: Option<proto::DaemonStatus>,
    pub(crate) latency: Option<u64>,
    pub(crate) daemon_open: bool,
    /// Expanded tool calls and thinking rows.
    pub(crate) expanded: BTreeSet<String>,
    /// Steps of each session's chat drawn, newest first (ADR 0036): older
    /// ones wait behind "Show earlier". Absent: [`crate::transcript::WINDOW`].
    pub(crate) shown_steps: HashMap<String, usize>,
    /// A view form's text fields, by `plugin/view/field`, kept across redraws.
    pub(crate) form_inputs: std::cell::RefCell<HashMap<String, Entity<crate::input::TextInput>>>,
    /// Toggle and select form fields' values (ADR 0042), by `Field::key`.
    pub(crate) form_values: std::cell::RefCell<HashMap<String, String>>,
    /// The view action armed by a first click on a `confirm` one.
    pub(crate) armed: Option<String>,
    /// Views' open `details`, chosen tabs and table sorts (ADR 0042).
    pub(crate) view_local: pdh_client::view_model::Local,
    pub(crate) agent: HashMap<String, String>,
    pub(crate) model: HashMap<String, String>,
    /// Each session's settings (mode, patches), from its events.
    pub(crate) settings: HashMap<String, sessions::SessionSettings>,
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
    /// The remembered workspaces (ADR 0039).
    pub(crate) workspaces: Vec<proto::WorkspaceInfo>,
    /// The New workspace dialog.
    pub(crate) ws_dialog: Option<NewWorkspace>,
    /// A workspace being renamed in the sidebar.
    pub(crate) renaming_ws: Option<(PathBuf, Entity<TextInput>, Subscription)>,
    /// The workspace whose X was clicked once: a second click removes it.
    pub(crate) confirm_remove_ws: Option<PathBuf>,
    pub(crate) hovered_ws: Option<PathBuf>,
    pub(crate) picker: Option<Picker>,
    pub(crate) renaming: Option<(String, Entity<TextInput>, Subscription)>,
    pub(crate) hovered_row: Option<String>,
    /// The session whose ✕ was clicked once: a second click deletes it.
    pub(crate) confirm_delete: Option<String>,
    /// ↻ on ◆ Main was clicked: "Start a fresh Main?" waits for an answer.
    pub(crate) confirm_new_main: bool,
    pub(crate) scroll: ScrollHandle,
    /// Keep the transcript scrolled to the newest output.
    pub(crate) follow: bool,
    pub(crate) drag: Option<Edge>,
    pub(crate) profiles: Vec<proto::ProfileInfo>,
    pub(crate) agents: Vec<proto::AgentInfo>,
    pub(crate) models: Vec<String>,
    /// The model list answered since the picker opened (empty then means
    /// none, not loading).
    pub(crate) models_loaded: bool,
    /// The chosen tab of each panel region.
    pub(crate) panel_tabs: HashMap<pdh_client::Region, (String, String)>,
    /// The `main` view shown instead of the transcript (`None`: Chat).
    pub(crate) main_tab: Option<(String, String)>,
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
    /// The lists gui-cache.json keeps for the next cold start, as the
    /// daemon last gave them.
    boot_cache: BootCache,
    /// `boot_cache` changed since it was last written; written at most
    /// every [`CACHE_SAVE_EVERY`].
    cache_dirty: bool,
    cache_saved: Option<Instant>,
    /// A session list came from the daemon (not the boot cache): only
    /// then are sessions opened and attached.
    pub(crate) live_list: bool,
    /// `Cmd::FindGlobal` waits for the current session's attach to answer,
    /// so the chat is not queued behind the global host.
    global_pending: bool,
    /// `(new pdh-gui, daemon's pdh)`: the daemon was upgraded to a build
    /// whose GUI is not this one, or this GUI was rebuilt in place.
    pub(crate) new_build: Option<(PathBuf, PathBuf)>,
    /// The daemon's executable (`Update::DaemonBinary`).
    pub(crate) daemon: Option<PathBuf>,
    /// This GUI's executable and how it was at startup.
    pub(crate) me: Option<(PathBuf, ExeStamp)>,
    /// Restart into a new build by itself when idle.
    pub(crate) auto_restart: bool,
    /// When the composer was last edited.
    pub(crate) last_edit: Option<Instant>,
    /// Composer text of the sessions not shown (the shown one's is in the
    /// composer).
    pub(crate) drafts: HashMap<String, String>,
    /// A scroll offset from a handoff, applied once the transcript is
    /// laid out.
    pub(crate) pending_scroll: Option<f32>,
    /// Each session's terminal tabs, as this window draws them.
    pub(crate) terminals: terminal::BySession,
    /// The terminal body; while it has focus, keys go to the shell.
    pub(crate) terminal_focus: FocusHandle,
    /// The `(cols, rows)` the terminal panel fits, from its last render.
    pub(crate) terminal_grid: Option<(u16, u16)>,
    /// `spend.summary` (ADR 0034), whether its popup is open, and the
    /// chart's range.
    pub(crate) spend: Option<Result<proto::SpendSummary, String>>,
    pub(crate) spend_open: bool,
    pub(crate) spend_range: crate::layout::SpendRange,
    /// A bar picked in the spend chart (its index in the range), or the current period.
    pub(crate) spend_pick: Option<usize>,
    /// The last status changes, newest first, and whether the footer's
    /// drawer shows them.
    pub(crate) status_log: std::collections::VecDeque<(String, chrono::DateTime<chrono::Local>)>,
    pub(crate) drawer_open: bool,
    /// Slides and pops (ADR 0034 decision 6).
    pub(crate) motions: crate::layout::Motions,
    /// The Settings page (ADR 0024).
    pub(crate) prefs: crate::settings::SettingsState,
    /// The Archive page and the archived session being read (ADR 0036).
    pub(crate) archive: crate::archive::ArchiveState,
    pub(crate) tasks: crate::tasks_page::TasksState,
    /// The Automations page (ADR 0041).
    pub(crate) automations: crate::automations_page::AutomationsState,
    /// Codemax's plan and implement models, short (from Settings).
    pub(crate) codemax_models: (String, String),
    pub(crate) focus: FocusHandle,
    /// The chat, drawn as a cached view (see `chat.rs`).
    pub(crate) chat: Entity<ChatPane>,
    /// Repaints for terminal output, which leave the chat alone.
    pub(crate) tick: Entity<Tick>,
    /// When the animation last laid the chat out (`animate`).
    anim_chat: Option<Instant>,
    /// Each running call's live-output box, by call id (`tool_view`).
    pub(crate) live_scroll: std::cell::RefCell<HashMap<String, ScrollHandle>>,
    /// Scroll regions of views (ADR 0033), by `session/plugin/view#id`.
    pub(crate) view_scroll: std::cell::RefCell<HashMap<String, crate::panels::ViewScroll>>,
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
                let alive = this.update(cx, |this, cx| this.receive(update, cx));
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
        subscriptions.push(cx.on_app_quit(|this, _| {
            this.save_cache(true);
            if this.persist {
                snapshot::write_all(&this.home, &this.snapshots());
            }
            async {}
        }));
        subscriptions.push(cx.observe_window_bounds(window, |this, window, _| {
            this.ui.window_bounds = Some(bounds_of(window));
        }));
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(BUILD_POLL).await;
                // Two stats: cheap, and off the render path.
                let alive = this.update_in(cx, |this, window, cx| this.check_new_build(window, cx));
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(crate::activity::ANIM_TICK)
                    .await;
                if this.update(cx, |this, cx| this.animate(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        let focus = cx.focus_handle();
        composer.read(cx).focus_handle(cx).focus(window);
        let mut ui = GuiState::load(&home);
        ui.clamp();
        let auto_restart =
            ui.auto_restart || std::env::var("PDH_GUI_AUTO_RESTART").is_ok_and(|v| v == "1");
        let me = std::env::current_exe().ok().map(|me| {
            let stamp = ExeStamp::of(&me);
            (me, stamp)
        });
        let motions = crate::layout::Motions::new(ui.sidebar_open, ui.panels_open);
        let root = cx.entity();
        let chat = cx.new(|cx| ChatPane::new(&root, cx));
        let tick = cx.new(|_| Tick);
        Self {
            chat,
            tick,
            anim_chat: None,
            live_scroll: Default::default(),
            view_scroll: Default::default(),
            home,
            cmds,
            sessions: Vec::new(),
            transcripts: HashMap::new(),
            attached: HashSet::new(),
            attach_failures: HashSet::new(),
            peeking: HashMap::new(),
            attaching: HashSet::new(),
            prefetch: Default::default(),
            prefetching: None,
            prefetch_queued: false,
            held_attach: Vec::new(),
            stores: HashMap::new(),
            store_lru: Vec::new(),
            viewed: Vec::new(),
            boot_snapshot: None,
            current: None,
            global: Default::default(),
            status: "connecting to the daemon…".into(),
            connected: false,
            daemon_status: None,
            latency: None,
            daemon_open: false,
            expanded: BTreeSet::new(),
            shown_steps: HashMap::new(),
            form_inputs: Default::default(),
            form_values: Default::default(),
            armed: None,
            view_local: Default::default(),
            agent: HashMap::new(),
            model: HashMap::new(),
            settings: HashMap::new(),
            unread: HashMap::new(),
            ui,
            composer,
            images: Vec::new(),
            history: Vec::new(),
            history_pos: None,
            draft: String::new(),
            held: None,
            dialog: None,
            workspaces: Vec::new(),
            ws_dialog: None,
            renaming_ws: None,
            confirm_remove_ws: None,
            hovered_ws: None,
            picker: None,
            renaming: None,
            hovered_row: None,
            confirm_delete: None,
            confirm_new_main: false,
            scroll: ScrollHandle::new(),
            follow: true,
            drag: None,
            profiles: Vec::new(),
            agents: Vec::new(),
            models: Vec::new(),
            models_loaded: false,
            panel_tabs: HashMap::new(),
            main_tab: None,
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
            boot_cache: BootCache::new(),
            cache_dirty: false,
            cache_saved: None,
            live_list: false,
            global_pending: false,
            new_build: None,
            daemon: None,
            me,
            auto_restart,
            last_edit: None,
            drafts: HashMap::new(),
            pending_scroll: None,
            terminals: HashMap::new(),
            terminal_focus: cx.focus_handle(),
            terminal_grid: None,
            spend: None,
            spend_open: false,
            spend_range: Default::default(),
            spend_pick: None,
            status_log: Default::default(),
            drawer_open: false,
            motions,
            prefs: Default::default(),
            archive: Default::default(),
            tasks: Default::default(),
            automations: Default::default(),
            codemax_models: ("Opus 5.5".into(), "Sonnet 5.5".into()),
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

    /// Repaints the spinners, dots and timers while something runs;
    /// nothing when idle. The open session's chat is laid out again at
    /// most every [`crate::activity::CHAT_ANIM`]; the rest repaints through
    /// `tick`, which leaves the cached chat alone.
    fn animate(&mut self, cx: &mut Context<Self>) {
        let busy = self.transcripts.values().any(Transcript::running)
            || self
                .sessions
                .iter()
                .any(|s| s.state == proto::SessionState::Running);
        if !busy {
            return;
        }
        let now = Instant::now();
        if self.running()
            && self
                .anim_chat
                .is_none_or(|t| now.saturating_duration_since(t) >= crate::activity::CHAT_ANIM)
        {
            self.anim_chat = Some(now);
            cx.notify();
        } else {
            self.tick.update(cx, |_, cx| cx.notify());
        }
    }

    pub(crate) fn info(&self, id: &str) -> Option<&proto::SessionInfo> {
        self.sessions.iter().find(|s| s.session_id == id)
    }

    /// Starts the new build's GUI and quits this one; sessions and layout
    /// carry over (gui.json, the daemon), and so do the window, drafts,
    /// scroll and an open dialog (gui-handoff.json). Not in `--preview`.
    pub(crate) fn restart_into(
        &mut self,
        gui: &Path,
        daemon: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.persist {
            self.status = "preview: restart disabled".into();
            cx.notify();
            return;
        }
        self.write_handoff(Some(bounds_of(window)), cx);
        match std::process::Command::new(gui)
            .env("PDH_BIN", daemon)
            .spawn()
        {
            Ok(_) => cx.quit(),
            Err(e) => {
                Handoff::discard(&self.home);
                self.status = format!("could not start {}: {e}", gui.display());
                cx.notify();
            }
        }
    }

    /// What the next GUI should pick up from this one.
    pub(crate) fn handoff(&self, bounds: Option<[f32; 4]>, cx: &App) -> Handoff {
        let mut drafts = self.drafts.clone();
        if let Some(c) = &self.current {
            let text = self.composer.read(cx).text();
            if !text.is_empty() {
                drafts.insert(c.clone(), text.to_owned());
            }
        }
        Handoff {
            bounds,
            drafts,
            scroll_y: self.scroll.offset().y.into(),
            follow: self.follow,
            dialog: self.dialog.as_ref().map(|d| d.snapshot(cx)),
            views: self
                .view_scroll
                .borrow()
                .iter()
                .map(|(k, s)| {
                    let scroll_y = s.pending.unwrap_or_else(|| s.handle.offset().y.into());
                    (
                        k.clone(),
                        crate::persist::ViewScrollState {
                            scroll_y,
                            follow: s.follow,
                        },
                    )
                })
                .collect(),
            view_local: self.view_local.clone(),
        }
    }

    /// Saves gui.json (with the window's bounds) and gui-handoff.json,
    /// unless in `--preview`.
    pub(crate) fn write_handoff(&mut self, bounds: Option<[f32; 4]>, cx: &App) {
        if !self.persist {
            return;
        }
        if bounds.is_some() {
            self.ui.window_bounds = bounds;
        }
        self.save_ui();
        self.save_cache(true);
        self.handoff(bounds, cx).save(&self.home);
    }

    /// Puts back what a previous GUI handed over.
    pub(crate) fn restore(&mut self, h: Handoff, window: &mut Window, cx: &mut Context<Self>) {
        self.drafts = h.drafts;
        self.view_local = h.view_local;
        self.follow = h.follow;
        *self.view_scroll.borrow_mut() = h
            .views
            .into_iter()
            .map(|(k, s)| (k, crate::panels::ViewScroll::restored(s)))
            .collect();
        self.pending_scroll = (!h.follow).then_some(h.scroll_y);
        let shown = self
            .current
            .clone()
            .or_else(|| self.ui.last_session.clone());
        if let Some(text) = shown.and_then(|s| self.drafts.remove(&s)) {
            self.composer.update(cx, |c, cx| c.set_text(&text, cx));
        }
        if let Some(state) = h.dialog {
            self.open_new_session(window, cx);
            if let Some(d) = self.dialog.as_mut() {
                d.restore(state, cx);
            }
        }
        cx.notify();
    }

    /// Looks for a new build now (the poll does every [`BUILD_POLL`]).
    pub(crate) fn check_new_build(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let found = self
            .me
            .as_ref()
            .and_then(|(me, stamp)| detect(self.daemon.as_deref(), me, stamp));
        if found != self.new_build {
            self.new_build = found;
            cx.notify();
        }
        if self.should_auto_restart(Instant::now(), cx)
            && let Some((gui, daemon)) = self.new_build.clone()
        {
            self.restart_into(&gui, &daemon, window, cx);
        }
    }

    /// Whether to restart into the new build by itself: opted in, not a
    /// preview, and nothing half done (no dialog, rename or picker open,
    /// the composer empty or untouched for [`IDLE_BEFORE_RESTART`]).
    pub(crate) fn should_auto_restart(&self, now: Instant, cx: &App) -> bool {
        let idle = self.composer.read(cx).is_empty()
            || self
                .last_edit
                .is_none_or(|t| now.saturating_duration_since(t) >= IDLE_BEFORE_RESTART);
        self.auto_restart
            && self.persist
            && self.new_build.is_some()
            && self.dialog.is_none()
            && self.ws_dialog.is_none()
            && self.renaming.is_none()
            && self.renaming_ws.is_none()
            && self.picker.is_none()
            && !self.prefs.open
            && idle
    }

    pub(crate) fn save_ui(&self) {
        if self.persist {
            self.ui.save(&self.home);
        }
    }

    /// Draws the sidebar from a cold start's cache before the daemon
    /// answers: every session shown stopped, and nothing opened or
    /// attached until a live list arrives.
    pub(crate) fn apply_boot_cache(&mut self, cache: BootCache) {
        if self.live_list {
            return;
        }
        self.sessions = sessions::nest(cached_sessions(&cache.sessions));
        self.workspaces = cache.workspaces.clone();
        self.agents = cache.agents.clone();
        self.profiles = cache.profiles.clone();
        self.boot_cache = cache;
    }

    /// Writes gui-cache.json if it changed, at most every
    /// [`CACHE_SAVE_EVERY`] unless `now`; never in `--preview`.
    fn save_cache(&mut self, now: bool) {
        if !self.persist || !self.cache_dirty {
            return;
        }
        if !now
            && self
                .cache_saved
                .is_some_and(|t| t.elapsed() < CACHE_SAVE_EVERY)
        {
            return;
        }
        self.boot_cache.save(&self.home);
        self.cache_dirty = false;
        self.cache_saved = Some(Instant::now());
    }

    /// `id` was viewed: first in [`Self::viewed`].
    fn viewed(&mut self, id: &str) {
        self.viewed.retain(|v| v != id);
        self.viewed.insert(0, id.to_owned());
        self.viewed.truncate(snapshot::KEEP);
        self.touch_store(id);
    }

    /// `id` was viewed or read: first in [`Self::store_lru`]. Stores of
    /// sessions neither current nor among the [`snapshot::STORES`] most
    /// recent are dropped (their transcripts stay).
    fn touch_store(&mut self, id: &str) {
        self.store_lru.retain(|v| v != id);
        self.store_lru.insert(0, id.to_owned());
        let current = self.current.as_deref();
        let keep: Vec<String> = self
            .store_lru
            .iter()
            .filter(|v| Some(v.as_str()) != current)
            .take(snapshot::STORES)
            .cloned()
            .chain(current.map(str::to_owned))
            .collect();
        self.store_lru.retain(|v| keep.contains(v));
        self.stores.retain(|k, _| keep.contains(k));
    }

    /// The snapshots to keep: the current session and those viewed last.
    pub(crate) fn snapshots(&self) -> Vec<snapshot::Snapshot> {
        let mut ids: Vec<&String> = self.current.iter().collect();
        for v in &self.viewed {
            if !ids.contains(&v) {
                ids.push(v);
            }
        }
        ids.into_iter()
            .filter(|id| self.archive.reading.as_deref() != Some(id.as_str()))
            .filter_map(|id| {
                let store = self.stores.get(id)?;
                let next = store.events.last()?.seq + 1;
                Some((id.clone(), next, store.events.clone()))
            })
            .take(snapshot::KEEP)
            .collect()
    }

    /// Writes the snapshots off the UI thread; never in `--preview`.
    fn save_snapshots(&self, cx: &mut Context<Self>) {
        if !self.persist {
            return;
        }
        let snaps = self.snapshots();
        let home = self.home.clone();
        cx.background_spawn(async move { snapshot::write_all(&home, &snaps) })
            .detach();
    }

    /// At boot: the last session's snapshot, if any, drawn before the
    /// daemon answers; its attach then goes on from where it ended.
    pub(crate) fn load_snapshot(&mut self) {
        let Some(id) = self.ui.last_session.clone() else {
            return;
        };
        let Some((next_seq, events)) = snapshot::load(&self.home, &id) else {
            return;
        };
        self.current = Some(id.clone());
        self.fold(&id, &events);
        self.viewed(&id);
        self.boot_snapshot = Some((id, next_seq));
    }

    /// The first live list: a snapshot of a session that is gone, or
    /// ahead of the session's log (it was rewound or recreated), is
    /// dropped; a stale one attaches from the start.
    fn check_boot_snapshot(&mut self, id: &str, next_seq: u64, list: &[proto::SessionInfo]) {
        let listed = list.iter().find(|s| s.session_id == id);
        let stale = match listed {
            None => true,
            Some(s) => s.head.is_some_and(|h| h + 1 < next_seq),
        };
        if !stale {
            return;
        }
        self.transcripts.remove(id);
        self.stores.remove(id);
        snapshot::remove(&self.home, id);
        if listed.is_none() {
            if self.current.as_deref() == Some(id) {
                self.current = None;
            }
        } else {
            // Nothing to read first: attach from the start.
            self.transcripts.insert(id.to_owned(), Transcript::new());
        }
    }

    // ---- daemon updates --------------------------------------------------

    /// Applies an update from the bridge and repaints. Only what can change
    /// the open chat notifies `Root` (which lays the chat out again, ~0.4 s
    /// for a long chat in a debug build); the rest repaints through `tick`:
    /// terminal output, events of other sessions, and the session-list poll
    /// (every 1.5 s) while the open session stays the same.
    pub(crate) fn receive(&mut self, update: Update, cx: &mut Context<Self>) {
        let current = self.current.clone();
        let chat_unchanged = match &update {
            // The global host's views draw outside the chat (the Tasks page,
            // the sidebar's count, the Pipelines tab): Root repaints.
            Update::Event(session, _) if self.global.is(session) => false,
            Update::Event(session, e) => {
                e.topic.starts_with("terminal.") || current.as_deref() != Some(session.as_str())
            }
            Update::Sessions(_)
            | Update::Latency(_)
            | Update::DaemonStatus(_)
            | Update::Spend(_) => true,
            _ => false,
        };
        self.apply(update, cx);
        self.log_status();
        if chat_unchanged && self.current == current {
            self.tick.update(cx, |_, cx| cx.notify());
        } else {
            cx.notify();
        }
    }

    pub fn apply(&mut self, update: Update, cx: &mut Context<Self>) {
        match update {
            Update::Connected(version) => {
                self.connected = true;
                self.status = format!("connected to daemon {version}");
                // The global views come from the daemon's host (ADR 0038),
                // after the chat that is about to open has attached.
                if global_waits(self.current.as_deref(), self.ui.last_session.as_deref()) {
                    self.global_pending = true;
                } else {
                    self.global_pending = false;
                    self.send(Cmd::FindGlobal);
                }
            }
            Update::DaemonBinary(daemon) => {
                self.new_build = self
                    .me
                    .as_ref()
                    .and_then(|(me, stamp)| detect(Some(&daemon), me, stamp));
                // No newer GUI to restart into, but this one predates the
                // daemon: say so, or its buttons fail without a word.
                if self.new_build.is_none()
                    && self
                        .me
                        .as_ref()
                        .is_some_and(|(_, stamp)| older_than_daemon(&daemon, stamp))
                {
                    self.note = Some(OLDER_THAN_DAEMON.into());
                }
                self.daemon = Some(daemon);
            }
            Update::DaemonStatus(status) => self.daemon_status = Some(status),
            Update::Latency(ms) => self.latency = Some(ms),
            Update::Spend(answer) => self.spend = Some(answer),
            Update::Disconnected(why) => {
                self.connected = false;
                self.attached.clear();
                self.attach_failures.clear();
                self.peeking.clear();
                self.attaching.clear();
                self.prefetch.clear();
                self.prefetching = None;
                self.prefetch_queued = false;
                self.global.attached = false;
                self.global.attaching = false;
                self.latency = None;
                self.daemon_status = None;
                self.status = why;
            }
            Update::Sessions(list) => {
                if let Some((id, next_seq)) = self.boot_snapshot.take() {
                    self.check_boot_snapshot(&id, next_seq, &list);
                }
                self.live_list = true;
                if self.boot_cache.sessions != list {
                    self.boot_cache.sessions = list.clone();
                    self.cache_dirty = true;
                }
                self.save_cache(false);
                self.sessions = sessions::nest(list);
                if self.current.is_none() {
                    let last = self.ui.last_session.clone();
                    self.current = last.filter(|l| self.info(l).is_some()).or_else(|| {
                        self.sessions
                            .iter()
                            .find(|s| s.parent.is_none())
                            .map(|s| s.session_id.clone())
                    });
                    self.ensure_terminal();
                }
                self.attach_live();
                // No attach of the current session to wait for (none, or
                // archived, or failed before): the global host now.
                if self.global_pending
                    && !self
                        .current
                        .as_ref()
                        .is_some_and(|c| self.attached.contains(c))
                {
                    self.send_pending_global();
                }
            }
            Update::Event(session, event) => self.on_event(session, &event, cx),
            Update::Archived { query, list } => self.archived_listed(query, list, cx),
            Update::ArchivedEvents { session, events } => self.show_archived(session, events, cx),
            Update::Peeked { session, events } => self.peeked(session, Some(events)),
            Update::PeekFailed { session } => self.peeked(session, None),
            Update::Unarchived(id) => self.unarchived(id, cx),
            Update::SettingsPage(page) => {
                let cm = &page["codemax"];
                let on = cm["on_by_default"] == true;
                if let (Some(plan), Some(implement)) =
                    (cm["plan"].as_str(), cm["implement"].as_str())
                {
                    // Approval that doesn't switch leaves the plan model on.
                    let implement = if cm["switch_on_approval"] == false {
                        plan
                    } else {
                        implement
                    };
                    self.codemax_models = (short_model(plan), short_model(implement));
                }
                if self.ui.codemax_default != on {
                    self.ui.codemax_default = on;
                    self.save_ui();
                }
                self.prefs.page = Some(page);
            }
            Update::SettingsResult(key, value) => {
                self.prefs.results.insert(key, value);
            }
            Update::Main(id) => {
                self.status = "main session".into();
                self.switch_to(&id, cx);
            }
            Update::Global(id) => self.global_found(id),
            Update::GlobalFailed(error) => self.global_not_found(error),
            Update::GlobalAttached { session, result } => self.global_attached(session, result),
            Update::Created(id) => {
                self.status = "session started".into();
                // Brand new: nothing to read before attaching it.
                self.transcripts.entry(id.clone()).or_default();
                self.switch_to(&id, cx);
                if let Some((text, images)) = self.held.take() {
                    self.submit_now(id, text, images, None, cx);
                }
            }
            Update::Status(s) => self.status = s,
            Update::Note(note) => self.note = Some(note),
            Update::Settings { session, settings } => {
                let st = sessions::SessionSettings::from_json(&settings);
                self.agent.insert(session.clone(), st.agent.clone());
                self.settings.insert(session, st);
            }
            Update::Submitted { session, text } => {
                // A mode-then-send went through: let go of its text.
                if self.current.as_deref() == Some(session.as_str()) {
                    if self.composer.read(cx).text().trim() == text.trim() {
                        self.composer.update(cx, |c, cx| c.set_text("", cx));
                        self.history_pos = None;
                    }
                    if self.history.last() != Some(&text) {
                        self.history.push(text);
                    }
                    self.follow = true;
                    self.scroll.scroll_to_bottom();
                }
            }
            Update::Workspaces(list) => {
                if self.boot_cache.workspaces != list {
                    self.boot_cache.workspaces = list.clone();
                    self.cache_dirty = true;
                }
                self.save_cache(false);
                self.workspaces = list;
            }
            Update::Profiles(list) => {
                if let Some(d) = self.dialog.as_mut() {
                    d.profiles_loaded(&list, &self.ui);
                }
                if self.boot_cache.profiles != list {
                    self.boot_cache.profiles = list.clone();
                    self.cache_dirty = true;
                }
                self.save_cache(false);
                self.profiles = list;
            }
            Update::Agents(list) => {
                if self.boot_cache.agents != list {
                    self.boot_cache.agents = list.clone();
                    self.cache_dirty = true;
                }
                self.save_cache(false);
                self.agents = list;
            }
            Update::Models(list) => {
                self.models = list;
                self.models_loaded = true;
            }
            Update::Commands { session, list } => {
                self.commands = list;
                self.commands_for = Some(session);
            }
            Update::Completions { query, list } => {
                self.completions = list;
                self.completion_query = Some(query);
            }
            Update::CommandResult(result) => self.command_result(result, cx),
            Update::AttachFailed { session, reason } => {
                self.attach_answered(&session);
                self.attach_failed(&session, reason);
                // Back in the composer, to send once it opens; held for
                // a session not on screen, they go with its next attach.
                if self.current.as_deref() == Some(session.as_str()) {
                    let held = self.take_held(&session);
                    if !held.is_empty() {
                        let mut texts: Vec<String> = Vec::new();
                        for (text, images) in held {
                            if !text.is_empty() {
                                texts.push(text);
                            }
                            self.images.extend(images);
                        }
                        let draft = self.composer.read(cx).text().trim().to_owned();
                        if !draft.is_empty() {
                            texts.push(draft);
                        }
                        let text = texts.join("\n\n");
                        self.composer.update(cx, |c, cx| c.set_text(&text, cx));
                    }
                }
            }
            Update::Attached(session) => {
                self.attach_answered(&session);
                let held = self.take_held(&session);
                if !held.is_empty() {
                    self.status = "sent".into();
                }
                for (text, images) in held {
                    self.submit_now(session.clone(), text, images, None, cx);
                }
            }
            u @ (Update::TerminalTabs { .. }
            | Update::TerminalOpened { .. }
            | Update::TerminalError { .. }
            | Update::TerminalNotRunning { .. }) => self.terminal_update(u),
            Update::Forked(id) => {
                self.status = "forked".into();
                self.switch_to(&id, cx);
                match self.after_fork.take() {
                    Some((Some(text), _)) => self.submit_now(id, text, Vec::new(), None, cx),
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
        // Cached rows (a cold start's sidebar) are never attached.
        if !self.live_list {
            return;
        }
        let wanted: Vec<(String, Option<PathBuf>)> = self
            .sessions
            .iter()
            .filter(|s| {
                s.state != proto::SessionState::Stopped
                    || self.current.as_deref() == Some(&s.session_id)
            })
            .filter(|s| !self.attach_failures.contains(&s.session_id))
            .map(|s| (s.session_id.clone(), s.profile.clone()))
            .collect();
        for (id, profile) in wanted {
            self.attach(&id, profile);
        }
    }

    fn attach(&mut self, id: &str, profile: Option<PathBuf>) {
        // An archived session is read, not attached (ADR 0036).
        if self.archive.reading.as_deref() == Some(id) {
            return;
        }
        if !self.attached.insert(id.to_owned()) {
            return;
        }
        // Nothing to show yet: read the log first, so the chat draws before
        // the attach's replay; the attach then goes on from its end.
        if !self.transcripts.contains_key(id) {
            if self.prefetching.as_deref() != Some(id) {
                self.send(Cmd::Peek(id.to_owned()));
            }
            self.peeking.insert(id.to_owned(), profile);
            return;
        }
        self.send_attach(id, profile);
    }

    fn send_attach(&mut self, id: &str, profile: Option<PathBuf>) {
        let from_seq = self.transcripts.get(id).map_or(0, Transcript::next_seq);
        self.attaching.insert(id.to_owned());
        self.send(Cmd::Attach {
            session: id.to_owned(),
            profile,
            from_seq,
        });
    }

    /// A `Cmd::Peek` answered: `events` folded (`None`: it failed), then
    /// the attach it stood in for, unless it was only a read-ahead.
    fn peeked(&mut self, session: String, events: Option<Vec<proto::Event>>) {
        if let Some(events) = events {
            self.fold(&session, &events);
        }
        if self.prefetching.as_deref() == Some(session.as_str()) {
            self.prefetching = None;
        }
        if let Some(profile) = self.peeking.remove(&session) {
            self.send_attach(&session, profile);
        }
        if self.prefetching.is_none() {
            self.next_prefetch();
        }
    }

    /// Folds a session's log (a peek, an archived read) into its
    /// transcript; events it already has are skipped.
    pub(crate) fn fold(&mut self, session: &str, events: &[proto::Event]) {
        let t = self.transcripts.entry(session.to_owned()).or_default();
        for e in events {
            t.apply(e);
        }
        let store = self.stores.entry(session.to_owned()).or_default();
        if !store.extend(events) {
            self.stores.remove(session);
        }
        self.touch_store(session);
        if self.current.as_deref() == Some(session) {
            crate::boot::mark(crate::boot::Mark::ChatPopulated);
            if self.follow {
                self.scroll.scroll_to_bottom();
            }
        }
    }

    /// The current session is still opening: a message waits for it.
    fn opening(&self, session: &str) -> bool {
        self.peeking.contains_key(session) || self.attaching.contains(session)
    }

    /// The messages held for `session`'s attach, oldest first.
    fn take_held(&mut self, session: &str) -> Vec<(String, Vec<proto::Image>)> {
        let (mine, rest) = std::mem::take(&mut self.held_attach)
            .into_iter()
            .partition(|(s, _, _)| s == session);
        self.held_attach = rest;
        mine.into_iter()
            .map(|(_, text, images)| (text, images))
            .collect()
    }

    /// Up to [`PREFETCH`] recent top-level sessions to read ahead (never
    /// attached), once per connection, after the current one opened.
    fn queue_prefetch(&mut self) {
        if self.prefetch_queued || !self.live_list {
            return;
        }
        self.prefetch_queued = true;
        let mut roots: Vec<&proto::SessionInfo> = self
            .sessions
            .iter()
            .filter(|s| s.parent.is_none())
            .filter(|s| !matches!(s.role.as_deref(), Some("main" | "global" | "main-previous")))
            .filter(|s| self.current.as_deref() != Some(s.session_id.as_str()))
            .filter(|s| self.archive.reading.as_deref() != Some(s.session_id.as_str()))
            .filter(|s| !self.transcripts.contains_key(&s.session_id))
            .collect();
        roots.sort_by(|a, b| b.updated.cmp(&a.updated));
        self.prefetch = roots
            .into_iter()
            .take(PREFETCH)
            .map(|s| s.session_id.clone())
            .collect();
        self.next_prefetch();
    }

    /// Sends the next read-ahead still worth reading.
    fn next_prefetch(&mut self) {
        while self.prefetching.is_none() {
            let Some(id) = self.prefetch.pop_front() else {
                return;
            };
            if self.transcripts.contains_key(&id) || self.attached.contains(&id) {
                continue;
            }
            self.send(Cmd::Peek(id.clone()));
            self.prefetching = Some(id);
        }
    }

    /// `session.attach` answered (either way) for `session`.
    fn attach_answered(&mut self, session: &str) {
        self.attaching.remove(session);
        if self.current.as_deref() == Some(session) {
            crate::boot::mark(crate::boot::Mark::AttachReply);
            self.send_pending_global();
            self.queue_prefetch();
        }
    }

    /// Sends the `Cmd::FindGlobal` held back on connecting, once.
    fn send_pending_global(&mut self) {
        if std::mem::take(&mut self.global_pending) {
            self.send(Cmd::FindGlobal);
        }
    }

    /// `session.attach` failed: forgotten and set aside, so the poll doesn't
    /// retry it but the next click (or a reconnect) does, and the reason
    /// shown where it is seen.
    fn attach_failed(&mut self, session: &str, reason: String) {
        self.attached.remove(session);
        self.peeking.remove(session);
        self.attach_failures.insert(session.to_owned());
        let note = format!("Couldn't open the session: {reason}");
        self.status = note.lines().next().unwrap_or_default().to_owned();
        self.note = Some(note);
    }

    fn on_event(&mut self, session: String, event: &proto::Event, cx: &mut Context<Self>) {
        // The global host's events stay in its own transcript.
        if self.global.is(&session) {
            self.global.transcript.apply(event);
            return;
        }
        let applied = self
            .transcripts
            .entry(session.clone())
            .or_default()
            .apply(event);
        if !applied {
            return;
        }
        match self.stores.get_mut(&session) {
            Some(store) => {
                if !store.extend(std::iter::once(event)) {
                    self.stores.remove(&session);
                }
            }
            // The current session without a store (created here, or its
            // store evicted): one starts only with the log's first event,
            // so a snapshot never misses its beginning.
            None if event.seq == 0 && self.current.as_deref() == Some(session.as_str()) => {
                let mut store = snapshot::Store::default();
                if store.extend(std::iter::once(event)) {
                    self.stores.insert(session.clone(), store);
                    self.touch_store(&session);
                }
            }
            None => {}
        }
        self.terminal_event(&session, event);
        match sessions::label(event) {
            Some(Label::Agent(a)) => {
                self.agent.insert(session.clone(), a);
            }
            Some(Label::Model(m)) => {
                self.model.insert(session.clone(), m);
            }
            Some(Label::Settings(st)) => {
                self.agent.insert(session.clone(), st.agent.clone());
                self.settings.insert(session.clone(), st);
            }
            None => {}
        }
        let current = self.current.as_deref() == Some(session.as_str());
        if current {
            crate::boot::mark(crate::boot::Mark::ChatPopulated);
        }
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
            && self.ui.notify
            && let Some(text) = sessions::notification(event, &title, watching)
        {
            notify(text);
        }
        let _ = cx;
    }

    // ---- sessions ----------------------------------------------------------

    pub(crate) fn switch_to(&mut self, id: &str, cx: &mut Context<Self>) {
        // The composer keeps a draft per session.
        if let Some(old) = self.current.clone().filter(|o| o != id) {
            // Live boxes belong to the session being left.
            self.live_scroll.borrow_mut().clear();
            let text = self.composer.read(cx).text().to_owned();
            if text.is_empty() {
                self.drafts.remove(&old);
            } else {
                self.drafts.insert(old, text);
            }
            let next = self.drafts.remove(id).unwrap_or_default();
            self.composer.update(cx, |c, cx| c.set_text(&next, cx));
        }
        self.pending_scroll = None;
        if self.archive.reading.as_deref().is_some_and(|r| r != id) {
            // Leaving an archived session: it was only read.
            if let Some(read) = self.archive.reading.take() {
                self.transcripts.remove(&read);
            }
        }
        self.archive.open = false;
        self.tasks.open = false;
        self.automations.open = false;
        let left = self.current.replace(id.to_owned());
        if let Some(left) = left.filter(|l| l != id) {
            self.viewed(&left);
            self.viewed(id);
            self.save_snapshots(cx);
        }
        self.unread.remove(id);
        self.ui.last_session = Some(id.to_owned());
        self.save_ui();
        self.follow = true;
        self.scroll.scroll_to_bottom();
        self.picker = None;
        let profile = self.info(id).and_then(|s| s.profile.clone());
        // An explicit switch retries a failed attach.
        self.attach_failures.remove(id);
        self.attach(id, profile);
        self.ensure_terminal();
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
        self.open_new_session_in(None, window, cx);
    }

    /// The New session dialog, on the folder when given (a workspace's +).
    pub(crate) fn open_new_session_in(
        &mut self,
        folder: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialog.is_none() {
            let workspace = folder
                .or_else(|| self.ui.recent_workspaces.first().cloned())
                .or_else(|| std::env::current_dir().ok());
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
            InputEvent::SubmitQueue => self.submit_as(proto::When::Queue, cx),
            InputEvent::Changed => {
                self.last_edit = Some(Instant::now());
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

    /// Enter: sends the composer's text; while a turn runs, into it.
    pub(crate) fn submit(&mut self, cx: &mut Context<Self>) {
        self.submit_as(proto::When::Steer, cx);
    }

    /// Sends the composer's text: a new turn, or while a turn runs, `when`
    /// (steer into it, or queue for the next).
    pub(crate) fn submit_as(&mut self, when: proto::When, cx: &mut Context<Self>) {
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
        let when = self.running().then_some(when);
        let images = std::mem::take(&mut self.images);
        if self.opening(&session) {
            self.held_attach.push((session, text, images));
            self.status = "sending when the session is ready…".into();
            self.composer.update(cx, |c, cx| c.set_text("", cx));
            self.history_pos = None;
            return;
        }
        self.submit_now(session, text, images, when, cx);
        self.composer.update(cx, |c, cx| c.set_text("", cx));
        self.history_pos = None;
    }

    fn submit_now(
        &mut self,
        session: String,
        text: String,
        images: Vec<proto::Image>,
        when: Option<proto::When>,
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
            when,
        });
        cx.notify();
    }

    /// The current session's mode (`ask` until its settings say).
    pub(crate) fn mode(&self) -> &str {
        self.current
            .as_deref()
            .and_then(|c| self.settings.get(c))
            .map_or("ask", |s| s.mode.as_str())
    }

    /// The connection light: green when the daemon answers promptly, yellow
    /// when something is off, red when disconnected; and why.
    pub(crate) fn health(&self) -> (Health, Vec<String>) {
        if !self.connected {
            let why = if self.status.is_empty() {
                "not connected".into()
            } else {
                self.status.clone()
            };
            return (Health::Down, vec![why]);
        }
        let mut off = Vec::new();
        if let Some(ms) = self.latency.filter(|ms| *ms > SLOW_MS) {
            off.push(format!("the daemon is slow to answer ({ms} ms)"));
        }
        match &self.daemon_status {
            None => off.push("waiting for the daemon's details".into()),
            Some(d) => {
                if d.upgrading {
                    off.push("the daemon is upgrading".into());
                }
                if d.protocol != proto::PROTOCOL_VERSION {
                    off.push(format!(
                        "protocol {} (this window speaks {})",
                        d.protocol,
                        proto::PROTOCOL_VERSION
                    ));
                }
            }
        }
        if self.new_build.is_some() {
            off.push("a new build is ready: restart into it".into());
        }
        if self.note.as_deref() == Some(OLDER_THAN_DAEMON) {
            off.push("this window is older than the daemon".into());
        }
        if off.is_empty() {
            (Health::Ok, Vec::new())
        } else {
            (Health::Warn, off)
        }
    }

    pub(crate) fn daemon_light(&self, cx: &mut Context<Self>) -> AnyElement {
        let (health, _) = self.health();
        div()
            .id("daemon-light")
            .debug_selector(|| "daemon-light".into())
            .flex_none()
            .p_1()
            .cursor_pointer()
            .child(
                div()
                    .w(px(10.))
                    .h(px(10.))
                    .rounded_full()
                    .bg(health.color()),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                this.daemon_open = !this.daemon_open;
                if this.daemon_open {
                    this.send(Cmd::DaemonInfo);
                }
                cx.notify();
            }))
            .into_any_element()
    }

    /// The connection light's popover: health, the daemon's details, and
    /// Restart (the daemon comes back by itself).
    pub(crate) fn daemon_view(&self, p: f32, cx: &mut Context<Self>) -> AnyElement {
        let (health, why) = self.health();
        let (opacity, scale, rise) = crate::motion::pop(p);
        let row = |k: &str, v: String| {
            div()
                .flex()
                .gap_2()
                .text_xs()
                .child(
                    div()
                        .w(px(90.))
                        .flex_none()
                        .text_color(theme::dim())
                        .child(k.to_owned()),
                )
                .child(div().flex_1().min_w_0().truncate().child(v))
        };
        let mut card = div()
            .id("daemon-popover")
            .debug_selector(|| "daemon-popover".into())
            .absolute()
            .bottom(px(crate::layout::FOOTER_H + 4. + rise))
            .right(px(8. + 360. * (1. - scale) / 2.))
            .w(px(360. * scale))
            .opacity(opacity)
            .p_3()
            .rounded_md()
            .bg(theme::raised())
            .border_1()
            .border_color(theme::border())
            .flex()
            .flex_col()
            .gap_1()
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(10.))
                            .h(px(10.))
                            .rounded_full()
                            .bg(health.color()),
                    )
                    .child(div().text_sm().child(health.label())),
            )
            .children(why.into_iter().map(|w| {
                div()
                    .text_xs()
                    .text_color(theme::dim())
                    .child(format!("· {w}"))
            }));
        if let Some(d) = &self.daemon_status {
            card = card
                .child(row("Version", d.version.clone()))
                .child(row("Protocol", d.protocol.to_string()))
                .child(row("Pid", d.pid.to_string()))
                .child(row("Started", d.started.clone()))
                .child(row("Sessions", format!("{} loaded", d.sessions)))
                .children(
                    d.binary
                        .as_ref()
                        .map(|b| row("Binary", b.display().to_string())),
                );
        }
        if let Some(ms) = self.latency {
            card = card.child(row("Answers in", format!("{ms} ms")));
        }
        card = card.child(row("This window", env!("CARGO_PKG_VERSION").to_owned()));
        card = card.child(
            div()
                .pt_2()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    button("daemon-restart", "⟳ Restart daemon", theme::accent())
                        .debug_selector(|| "daemon-restart".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.send(Cmd::RestartDaemon);
                            this.daemon_open = false;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::dim())
                        .child("Running turns stop; sessions resume in the new daemon, which starts by itself."),
                ),
        );
        card.into_any_element()
    }

    /// Whether the current session is codemaxing (ADR 0025).
    pub(crate) fn codemax_on(&self) -> bool {
        self.current
            .as_deref()
            .and_then(|c| self.settings.get(c))
            .is_some_and(|s| s.codemax)
    }

    /// The header chip (ADR 0029 decision 8): the stage and the model
    /// driving it.
    pub(crate) fn codemax_chip(&self) -> String {
        if !self.codemax_on() {
            return "codemax: off".into();
        }
        let driver = self
            .transcript()
            .map(|t| t.codemax.clone())
            .unwrap_or_default();
        codemax_chip(self.mode(), &driver, &self.codemax_models)
    }

    /// Turns codemax on (entering plan mode) or off for the current session.
    pub(crate) fn toggle_codemax(&mut self) {
        let Some(session) = self.current.clone() else {
            return;
        };
        let on = !self.codemax_on();
        self.status = if on {
            format!(
                "codemax on: plans on {}, implements on {}",
                self.codemax_models.0, self.codemax_models.1
            )
        } else {
            "codemax off".into()
        };
        self.send(Cmd::Configure {
            session,
            mode: None,
            toggle_patch: None,
            refresh: false,
            codemax: Some(on),
            code_mode: None,
        });
    }

    /// Whether the current session is in code mode (ADR 0030).
    pub(crate) fn code_mode_on(&self) -> bool {
        self.current
            .as_deref()
            .and_then(|c| self.settings.get(c))
            .is_some_and(|s| s.code_mode)
    }

    /// The header's Code mode chip.
    pub(crate) fn code_mode_chip(&self) -> &'static str {
        if self.code_mode_on() {
            "code mode: on"
        } else {
            "code mode: off"
        }
    }

    /// Turns code mode on or off for the current session (the header chip,
    /// `/codemode`); `None` switches it.
    pub(crate) fn set_code_mode(&mut self, on: Option<bool>) {
        let Some(session) = self.current.clone() else {
            return;
        };
        let on = on.unwrap_or(!self.code_mode_on());
        self.status = if on {
            "code mode on: tool calls batch in code.run".into()
        } else {
            "code mode off".into()
        };
        self.send(Cmd::Configure {
            session,
            mode: None,
            toggle_patch: None,
            refresh: false,
            codemax: None,
            code_mode: Some(on),
        });
    }

    /// Switches the current session to the next mode (Shift-Tab, the chip).
    pub(crate) fn cycle_mode(&mut self) {
        let Some(session) = self.current.clone() else {
            return;
        };
        let next = sessions::next_mode(self.mode()).to_owned();
        self.status = format!("mode → {next}");
        // Ask and auto are for every session (open ones switch when idle,
        // new ones start in it); plan is this session's alone.
        if next != "plan" {
            self.status = format!("mode → {next} for every session");
            self.send(Cmd::DefaultMode(next.clone()));
        }
        self.send(Cmd::Configure {
            session,
            mode: Some(next),
            toggle_patch: None,
            refresh: false,
            codemax: None,
            code_mode: None,
        });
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

    /// A view action: its command, then its client-side `open` (ADR 0042).
    pub(crate) fn run_view_action(&mut self, action: &Action, cx: &mut Context<Self>) {
        if !action.enabled() {
            return;
        }
        if let Some(l) = &action.local {
            self.view_local.apply(l);
            return;
        }
        self.run_action(action);
        let Some(open) = action.open.clone() else {
            return;
        };
        match open.kind.as_str() {
            "session" if !open.id.is_empty() => {
                self.switch_to(&open.id, cx);
            }
            "view" => {
                let key = format!("{}/{}", open.plugin, open.view);
                match self
                    .main_views()
                    .iter()
                    .position(|(p, v, _)| *p == open.plugin && *v == open.view)
                {
                    Some(i) => self.choose_main_tab(i + 1),
                    None => self.show_side_tab(&key),
                }
                self.status = format!("{} · {}", open.plugin, open.view);
            }
            "insert" => {
                let text = open.text.clone();
                self.composer.update(cx, |c, cx| c.set_text(&text, cx));
                self.status = "inserted into the composer".into();
            }
            "copy" => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(open.text.clone()));
                self.status = "copied".into();
            }
            "url" => match open.safe_url() {
                Some(url) => cx.open_url(url),
                None => self.status = "not an http(s) link".into(),
            },
            "file" => {
                let mut path = PathBuf::from(&open.path);
                if path.is_relative()
                    && let Some(ws) = self
                        .current
                        .as_ref()
                        .and_then(|id| self.sessions.iter().find(|s| s.session_id == *id))
                        .and_then(|s| s.workspace.clone())
                {
                    path = ws.join(path);
                }
                self.status = open.describe();
                // The test platform can't open files.
                #[cfg(not(test))]
                cx.open_with_system(&path);
                #[cfg(test)]
                let _ = path;
            }
            other => self.status = format!("can't open {other:?}"),
        }
    }

    pub(crate) fn run_action(&mut self, action: &Action) {
        if action.command.is_empty() {
            return;
        }
        // A global view's button goes to the global host (ADR 0038).
        let session = match &self.global.id {
            Some(id) if self.global.has_view(&action.plugin, &action.view) => Some(id.clone()),
            _ => self.current.clone(),
        };
        if let Some(session) = session {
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

    /// Answers the shown approval; `stop` (with a deny) also ends the
    /// script that made the call.
    pub(crate) fn answer(&mut self, approved: bool, stop: bool) {
        if let Some((session, a)) = self.approval() {
            self.send(Cmd::Approve {
                session,
                call_id: a.call_id,
                approved,
                stop: stop && !approved,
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

    fn on_show_chat(&mut self, _: &ShowChat, _: &mut Window, cx: &mut Context<Self>) {
        self.choose_main_tab(0);
        cx.notify();
    }

    fn on_show_main_view(&mut self, _: &ShowMainView, _: &mut Window, cx: &mut Context<Self>) {
        self.choose_main_tab(1);
        cx.notify();
    }

    fn on_toggle_panels(&mut self, _: &TogglePanels, _: &mut Window, cx: &mut Context<Self>) {
        self.ui.panels_open = !self.ui.panels_open;
        self.save_ui();
        cx.notify();
    }

    fn on_toggle_terminal(
        &mut self,
        _: &ToggleTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_terminal(window, cx);
    }

    fn on_escape(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        // Escape is the shell's while the terminal has focus.
        if self.terminal_focused(window) {
            self.terminal_type("\x1b".into());
            return;
        }
        if self.popover_step(PopoverKey::Close, cx) {
            cx.notify();
            return;
        }
        if self.daemon_open || self.spend_open || self.drawer_open {
            self.daemon_open = false;
            self.spend_open = false;
            self.drawer_open = false;
            cx.notify();
            return;
        }
        if self.prefs.open {
            self.close_settings(cx);
            self.focus_composer(window, cx);
        } else if self.archive.open {
            self.close_archive(cx);
            self.focus_composer(window, cx);
        } else if self.automations.open {
            self.close_automations(cx);
            self.focus_composer(window, cx);
        } else if self.tasks.open {
            self.close_tasks(cx);
            self.focus_composer(window, cx);
        } else if self.dialog.take().is_some()
            || self.ws_dialog.take().is_some()
            || self.renaming_ws.take().is_some()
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
    fn on_key_capture(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // The terminal gets every key while it has focus (popover, mode
        // and approval keys are the composer's).
        if self.terminal_focused(window) {
            return;
        }
        let k = &e.keystroke;
        // Keys typed on the Settings page are its fields', not shortcuts.
        if self.prefs.open {
            return;
        }
        if self.dialog.is_none()
            && self.ws_dialog.is_none()
            && self.renaming.is_none()
            && self.renaming_ws.is_none()
            && self.popover_keys(k, cx)
        {
            cx.stop_propagation();
            cx.notify();
            return;
        }
        // Shift-Tab cycles the session's mode: ask → auto → plan.
        if self.dialog.is_none()
            && self.ws_dialog.is_none()
            && self.renaming.is_none()
            && self.renaming_ws.is_none()
            && k.key == "tab"
            && k.modifiers.shift
            && !k.modifiers.platform
            && !k.modifiers.control
            && !k.modifiers.alt
        {
            self.cycle_mode();
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.dialog.is_some()
            || self.ws_dialog.is_some()
            || self.renaming.is_some()
            || self.renaming_ws.is_some()
            || k.modifiers.platform
            || k.modifiers.control
            || k.modifiers.alt
            || !self.composer.read(cx).is_empty()
            || self.approval().is_none()
        {
            return;
        }
        match k.key.as_str() {
            "y" => self.answer(true, false),
            "n" => self.answer(false, false),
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
        crate::boot::mark(crate::boot::Mark::FirstFrame);
        if !self.sessions.is_empty() {
            crate::boot::mark(crate::boot::Mark::SidebarPopulated);
        }
        // A handed-over scroll position, once there is enough transcript.
        if let Some(y) = self.pending_scroll
            && self.transcript().is_some()
        {
            let max: f32 = self.scroll.max_offset().height.into();
            if max >= -y {
                self.scroll.set_offset(point(px(0.), px(y)));
                self.pending_scroll = None;
            }
        }
        // Back at the bottom after scrolling up: follow again.
        if self.pending_scroll.is_none() && !self.follow && at_bottom(&self.scroll) {
            self.follow = true;
        }
        self.log_status();
        // Slides and pops follow the state; frames are asked for only while
        // something moves.
        let now = Instant::now();
        let side_shown = self.side_shown();
        let m = &mut self.motions;
        m.sidebar.sync(self.ui.sidebar_open, now);
        m.side.sync(side_shown, now);
        m.drawer.sync(self.drawer_open, now);
        m.spend.sync(self.spend_open, now);
        m.daemon.sync(self.daemon_open, now);
        m.picker.sync(self.picker.is_some(), now);
        m.dialog.sync(self.dialog.is_some(), now);
        if m.step(now) {
            window.request_animation_frame();
        }
        let m = self.motions;
        // A panel joins the row once open; while it moves it is an overlay,
        // so the chat isn't laid out on every frame.
        let sidebar_p = m.sidebar.progress(now);
        let sidebar = m.sidebar.visible(now).then(|| {
            let el = self.sidebar(cx).into_any_element();
            if m.sidebar.moving(now) {
                (
                    crate::layout::slide(el, self.ui.sidebar_width, sidebar_p, false),
                    false,
                )
            } else {
                (el, true)
            }
        });
        let side = m.side.visible(now).then(|| {
            let el = self.side_panel(window, cx);
            if m.side.moving(now) {
                let p = m.side.progress(now);
                (
                    crate::layout::slide(el, self.ui.panels_width, p, true),
                    false,
                )
            } else {
                (el, true)
            }
        });
        let (sidebar_row, sidebar_over) = match sidebar {
            Some((el, true)) => (Some(el), None),
            Some((el, false)) => (None, Some(el)),
            None => (None, None),
        };
        let (side_row, side_over) = match side {
            Some((el, true)) => (Some(el), None),
            Some((el, false)) => (None, Some(el)),
            None => (None, None),
        };
        let drawer = m
            .drawer
            .visible(now)
            .then(|| self.status_drawer(m.drawer.progress(now), cx));
        let spend = m
            .spend
            .visible(now)
            .then(|| self.spend_popup(m.spend.progress(now), cx));
        let daemon = m
            .daemon
            .visible(now)
            .then(|| self.daemon_view(m.daemon.progress(now), cx));
        let dialog = self.dialog_view(m.dialog.progress(now), window, cx);
        let ws_dialog = self.workspace_dialog_view(cx);
        div()
            .id("root")
            .key_context(ROOT)
            .track_focus(&self.focus)
            .relative()
            // Empty; notifying it repaints the window but not the chat.
            .child(self.tick.clone())
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::bg())
            .text_color(theme::fg())
            .text_sm()
            .on_action(cx.listener(Self::on_new_session))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_action(cx.listener(Self::on_toggle_panels))
            .on_action(cx.listener(Self::on_toggle_terminal))
            .on_action(cx.listener(Self::on_escape))
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
                if this.prefs.open {
                    this.close_settings(cx);
                } else {
                    this.open_settings(cx);
                }
            }))
            .on_action(cx.listener(Self::on_focus_composer))
            .on_action(cx.listener(Self::on_prev))
            .on_action(cx.listener(Self::on_next))
            .on_action(cx.listener(Self::on_show_chat))
            .on_action(cx.listener(Self::on_show_main_view))
            .capture_key_down(cx.listener(Self::on_key_capture))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| this.on_drop(paths, cx)))
            .on_mouse_move(cx.listener(Self::on_drag_move))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    // A click elsewhere closes the popups.
                    if this.spend_open || this.drawer_open || this.daemon_open {
                        this.spend_open = false;
                        this.drawer_open = false;
                        this.daemon_open = false;
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    if this.drag.take().is_some() {
                        this.save_ui();
                    }
                }),
            )
            .child(self.header(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .flex()
                    .when_some(sidebar_row, |d, s| {
                        d.child(s)
                            .child(drag_handle("drag-sidebar", Edge::Sidebar, cx))
                    })
                    .child(
                        div()
                            .id("session-area")
                            .debug_selector(|| "session-area".into())
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .children(self.main_tab_bar(cx))
                            .child(match self.main_chosen() {
                                Some((p, v)) => self.main_view(&p, &v, cx),
                                None if self.archive.open => self.archive_view(cx),
                                None if self.prefs.open => self.settings_view(cx),
                                None if self.automations.open => self.automations_view(cx),
                                None if self.tasks.open => self.tasks_view(cx),
                                None => ChatPane::element(&self.chat).into_any_element(),
                            })
                            .children(self.bottom_view(cx))
                            .children(self.approval_bar(cx))
                            .children(self.queue_view(cx))
                            .children(self.note_view(cx))
                            .children(self.popover_view(cx))
                            // The Settings, Archive and Tasks pages are not
                            // a session's, nor is an archived one: no prompt.
                            .when(self.pages_closed(), |d| match self.archived_bar(cx) {
                                Some(bar) => d.child(bar),
                                None => d
                                    .children(self.todo_strip(cx))
                                    .child(self.composer_view(cx)),
                            }),
                    )
                    .when_some(side_row, |d, s| {
                        d.child(drag_handle("drag-panels", Edge::Panels, cx))
                            .child(s)
                    })
                    .children(sidebar_over)
                    .children(side_over),
            )
            .child(self.footer(cx))
            .children(drawer)
            .children(spend)
            .children(daemon)
            .children(dialog)
            .children(ws_dialog)
    }
}

impl Root {
    /// The agent or model dropdown, opening upward from the prompt area's
    /// controls, `p` of the way in.
    fn picker_view(&self, p: f32, cx: &mut Context<Self>) -> Option<AnyElement> {
        let picker = self.picker?;
        let session = self.current.clone()?;
        // (what a click picks, what is shown, a line under it); an empty
        // pick is a heading.
        let mut empty = "loading…";
        let (title, items): (&str, Vec<(String, String, String)>) = match picker {
            Picker::Agent => {
                let on = self
                    .agent
                    .get(&session)
                    .cloned()
                    .unwrap_or_else(|| "default".into());
                let row = |a: &proto::AgentInfo| {
                    let mark = if a.name == on { "✓ " } else { "" };
                    (
                        a.name.clone(),
                        format!("{mark}{}", a.name),
                        a.description.clone(),
                    )
                };
                let mut items: Vec<(String, String, String)> =
                    self.agents.iter().filter(|a| a.builtin).map(row).collect();
                let yours: Vec<(String, String, String)> =
                    self.agents.iter().filter(|a| !a.builtin).map(row).collect();
                if !yours.is_empty() {
                    items.push((String::new(), "Your agents".into(), String::new()));
                    items.extend(yours);
                }
                ("Switch agent", items)
            }
            Picker::Model => {
                if self.models_loaded {
                    empty = "No models: tick some in Settings → Models";
                }
                let on = self.model.get(&session).cloned().unwrap_or_default();
                (
                    "Switch model",
                    self.models
                        .iter()
                        .map(|m| {
                            let mark = if *m == on { "✓ " } else { "" };
                            let provider = m.split_once('/').map_or(m.as_str(), |(p, _)| p);
                            (
                                m.clone(),
                                format!("{mark}{}", short_model(m)),
                                provider_title(provider).to_owned(),
                            )
                        })
                        .collect(),
                )
            }
        };
        let (opacity, scale, rise) = crate::motion::pop(p);
        // Above the prompt area: the agent picker at its left, the model
        // picker at its right, where their chips are.
        let inset = 360. * (1. - scale) / 2.;
        let mut list = div()
            .id("picker")
            .debug_selector(|| "picker".into())
            .absolute()
            .bottom(relative(1.))
            .mb(px(4. + rise))
            .map(|d| match picker {
                Picker::Model => d.right(px(inset)),
                Picker::Agent => d.left(px(inset)),
            })
            .w(px(360. * scale))
            .opacity(opacity)
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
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
            list = list.child(div().px_2().text_color(theme::dim()).child(empty));
        }
        for (i, (key, name, description)) in items.into_iter().enumerate() {
            if key.is_empty() {
                list = list.child(
                    div()
                        .px_2()
                        .pt_2()
                        .text_xs()
                        .text_color(theme::dim())
                        .border_t_1()
                        .border_color(theme::border())
                        .child(name),
                );
                continue;
            }
            let s = session.clone();
            let n = key.clone();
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
        // A call made by a code.run script (ADR 0030).
        let nested = a.parent.is_some();
        let script_key = format!("script-{}", a.call_id);
        let script_open = self.expanded.contains(&script_key);
        let from_script = a.script.as_deref().map(|script| {
            let first = a.script_first_line().unwrap_or_default().to_owned();
            let key = script_key.clone();
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            div()
                                .debug_selector(|| "approval-from-script".into())
                                .text_xs()
                                .text_color(theme::dim())
                                .child(format!("from script `{first}`")),
                        )
                        .child(
                            div()
                                .id("approval-script-toggle")
                                .debug_selector(|| "approval-script-toggle".into())
                                .cursor_pointer()
                                .text_xs()
                                .text_color(theme::accent())
                                .child(if script_open {
                                    "hide script"
                                } else {
                                    "show script"
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !this.expanded.remove(&key) {
                                        this.expanded.insert(key.clone());
                                    }
                                    cx.notify();
                                })),
                        ),
                )
                .when(script_open, |d| {
                    d.child(crate::markdown::code_block(
                        "js",
                        script,
                        &format!("approval-script-{}", a.call_id),
                    ))
                })
        });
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
                .children(from_script)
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
                                this.answer(true, false);
                                cx.notify();
                            }),
                        ))
                        .child(
                            button("deny", "Deny (N)", theme::red())
                                .debug_selector(|| "approval-deny".into())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.answer(false, false);
                                    cx.notify();
                                })),
                        )
                        .when(nested, |d| {
                            d.child(
                                button("deny-stop", "Deny and stop", theme::red())
                                    .debug_selector(|| "approval-deny-stop".into())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.answer(false, true);
                                        cx.notify();
                                    })),
                            )
                        }),
                )
                .into_any_element(),
        )
    }

    fn composer_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.running();
        div()
            .id("prompt-area")
            .debug_selector(|| "prompt-area".into())
            .relative()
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
                div().flex().items_end().gap_2().child(
                    div()
                        .id("composer-scroll")
                        .flex_1()
                        .min_w_0()
                        .max_h(px(240.))
                        .overflow_y_scroll()
                        .child(self.composer.clone()),
                ),
            )
            .child(self.prompt_controls(running, cx))
            .children(self.picker_view(self.motions.picker.progress(Instant::now()), cx))
    }

    /// Under the composer (ADR 0034): agent, mode, codemax and code mode on
    /// the left; the model, and Send or Stop, on the right.
    fn prompt_controls(&self, running: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.current.clone();
        let agent = current.as_deref().and_then(|c| self.agent.get(c)).cloned();
        let model = current.as_deref().and_then(|c| self.model.get(c)).cloned();
        div()
            .id("prompt-controls")
            .debug_selector(|| "prompt-controls".into())
            .flex()
            .items_center()
            .gap_2()
            .when(current.is_some(), |d| {
                d.child(
                    chip(
                        "agent-chip",
                        &format!("agent: {}", agent.as_deref().unwrap_or("default")),
                    )
                    .debug_selector(|| "agent-chip".into())
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.picker = (this.picker != Some(Picker::Agent)).then_some(Picker::Agent);
                        this.send(Cmd::ListAgents {
                            session: this.current.clone(),
                        });
                        cx.notify();
                    })),
                )
                .child(
                    chip("mode-chip", &format!("mode: {} ⇧⇥", self.mode()))
                        .debug_selector(|| "mode-chip".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cycle_mode();
                            cx.notify();
                        })),
                )
                .child(
                    chip("codemax-chip", &self.codemax_chip())
                        .debug_selector(|| "codemax-chip".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_codemax();
                            cx.notify();
                        })),
                )
                .child(
                    chip("code-mode-chip", self.code_mode_chip())
                        .debug_selector(|| "code-mode-chip".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_code_mode(None);
                            cx.notify();
                        })),
                )
            })
            .child(div().flex_1())
            .children(self.context_ring(cx))
            .when(current.is_some(), |d| {
                d.child(
                    chip(
                        "model-chip",
                        &format!(
                            "model: {}",
                            model.as_deref().map_or("—".into(), short_model)
                        ),
                    )
                    .debug_selector(|| "model-chip".into())
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.picker = (this.picker != Some(Picker::Model)).then_some(Picker::Model);
                        this.models_loaded = false;
                        if let Some(session) = this.current.clone() {
                            this.send(Cmd::ListModels { session });
                        }
                        cx.notify();
                    })),
                )
            })
            .child(if running {
                button("stop", "■ Stop", theme::red()).on_click(cx.listener(|this, _, _, cx| {
                    this.stop();
                    cx.notify();
                }))
            } else {
                button("send", "Send ↵", theme::accent())
                    .on_click(cx.listener(|this, _, _, cx| this.submit(cx)))
            })
    }
}

/// Whether the transcript is scrolled to (or within a few pixels of) the
/// end.
pub(crate) fn at_bottom(scroll: &ScrollHandle) -> bool {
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
            cx.listener(move |this, _: &gpui::MouseDownEvent, _, cx| {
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

/// A provider's name for people.
pub(crate) fn provider_title(provider: &str) -> &str {
    match provider {
        "claude-plan" => "Claude Code (your plan)",
        "commandcode" => "Command Code",
        "anthropic" => "Anthropic API",
        "local-anthropic" => "Local model (Anthropic Messages)",
        "ollama" => "Ollama",
        "lmstudio" => "LM Studio",
        other => other,
    }
}

/// A model id for a line of UI: `claude-plan/claude-opus-5-5` as
/// "Opus 5.5", others as their last part.
/// "Codemax · planning on Opus 5.5", "implementing on inkling", "Opus 5.5
/// took over", "reviewing on Opus 5.5". `models` is (plan, implement),
/// short.
pub(crate) fn codemax_chip(
    mode: &str,
    driver: &pdh_client::Driver,
    models: &(String, String),
) -> String {
    match driver {
        pdh_client::Driver::Reviewing(m) => format!("codemax · reviewing on {}", short_model(m)),
        pdh_client::Driver::TookOver(m) => format!("codemax · {} took over", short_model(m)),
        pdh_client::Driver::Mode if mode == "plan" => format!("codemax · planning on {}", models.0),
        pdh_client::Driver::Mode => format!("codemax · implementing on {}", models.1),
    }
}

pub(crate) fn short_model(id: &str) -> String {
    let id = id.trim();
    let name = id.rsplit('/').next().unwrap_or(id);
    if let Some(rest) = name.strip_prefix("claude-") {
        let mut parts = rest.splitn(2, '-');
        let family = parts.next().unwrap_or_default();
        let version = parts.next().unwrap_or_default().replace('-', ".");
        let mut c = family.chars();
        let family: String = c
            .next()
            .map(|f| f.to_uppercase().chain(c).collect())
            .unwrap_or_default();
        return format!("{family} {version}").trim().to_owned();
    }
    name.to_owned()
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

/// A view button in its tone (ADR 0007 addendum): `primary` is filled,
/// `danger` red, `quiet` borderless and dim, anything else neutral.
pub fn toned_button(id: &str, label: &str, tone: &str) -> gpui::Stateful<gpui::Div> {
    let el = div()
        .id(SharedString::from(id.to_owned()))
        .flex_none()
        .px_2p5()
        .py_0p5()
        .rounded_md()
        .text_sm()
        .cursor_pointer()
        .child(label.to_owned());
    match tone {
        "primary" => el
            .border_1()
            .border_color(theme::accent())
            .bg(theme::accent())
            .text_color(theme::bg())
            .font_weight(gpui::FontWeight::MEDIUM)
            .hover(|s| s.opacity(0.85)),
        "danger" => el
            .border_1()
            .border_color(theme::border())
            .text_color(theme::red())
            .hover(|s| s.border_color(theme::red()).bg(theme::raised())),
        "quiet" => el
            .border_1()
            .border_color(gpui::transparent_black())
            .text_color(theme::dim())
            .hover(|s| s.text_color(theme::fg()).bg(theme::raised())),
        _ => el
            .border_1()
            .border_color(theme::border())
            .text_color(theme::fg())
            .hover(|s| s.bg(theme::raised())),
    }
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

    use gpui::{Modifiers, TestAppContext, VisualTestContext};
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
        let (root, vcx) = cx.add_window_view(move |window, cx| {
            let mut root = Root::new(h, cmd_tx, up_rx, false, window, cx);
            // Transitions jump: a paint shows where they end.
            root.motions = root.motions.still();
            root
        });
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
            doing: None,
            ended: None,
            outcome: None,
            role: None,
            delegated_by: None,
        }
    }

    /// A running turn in session `s`: `n` user message and nothing else.
    fn running(root: &Entity<Root>, cx: &mut VisualTestContext) {
        root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            opened(root, "s", cx);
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

    /// The current session's peek and attach answered (with no events).
    fn opened(root: &mut Root, id: &str, cx: &mut Context<Root>) {
        root.apply(
            Update::Peeked {
                session: id.into(),
                events: Vec::new(),
            },
            cx,
        );
        root.apply(Update::Attached(id.into()), cx);
    }

    fn peeks(cmds: &[Cmd]) -> Vec<String> {
        cmds.iter()
            .filter_map(|c| match c {
                Cmd::Peek(session) => Some(session.clone()),
                _ => None,
            })
            .collect()
    }

    fn attaches(cmds: &[Cmd]) -> Vec<String> {
        cmds.iter()
            .filter_map(|c| match c {
                Cmd::Attach { session, .. } => Some(session.clone()),
                _ => None,
            })
            .collect()
    }

    /// A cold start draws the sidebar from gui-cache.json, all stopped,
    /// and attaches nothing until the daemon's own list arrives (which
    /// is then cached).
    #[gpui::test]
    fn a_boot_cache_draws_the_sidebar_without_attaching(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let mut cache = BootCache::new();
        let mut running = session("s");
        running.state = proto::SessionState::Running;
        cache.sessions = vec![running];
        h.root.update(cx, |root, cx| {
            root.ui.last_session = Some("s".into());
            root.apply_boot_cache(cache);
            root.apply(Update::Connected("t".into()), cx);
        });
        paint(cx);
        h.root.read_with(cx, |r, _| {
            assert_eq!(r.sessions.len(), 1, "sidebar before any session list");
            assert_eq!(r.sessions[0].state, proto::SessionState::Stopped);
            assert!(r.current.is_none(), "nothing opened from the cache");
            assert!(!r.live_list);
        });
        let sent = h.sent();
        assert!(
            attaches(&sent).is_empty(),
            "no attach from cached rows: {sent:?}"
        );
        assert!(
            BootCache::load(&h.home).is_none(),
            "an unchanged cache isn't written"
        );
        let idle = session("s");
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![idle.clone()]), cx);
        });
        assert_eq!(
            peeks(&h.sent()),
            vec!["s".to_owned()],
            "read, then attached"
        );
        let saved = BootCache::load(&h.home).expect("the changed live list is cached");
        assert_eq!(saved.sessions, vec![idle]);
    }

    /// With a session to open, the global host is found only once its
    /// attach answered (either way), and only once.
    #[gpui::test]
    fn find_global_waits_for_the_current_attach(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.ui.last_session = Some("s".into());
            root.apply(Update::Connected("t".into()), cx);
            root.apply(Update::Sessions(vec![session("s")]), cx);
        });
        let sent = h.sent();
        assert_eq!(peeks(&sent), vec!["s".to_owned()]);
        assert!(!sent.contains(&Cmd::FindGlobal), "waits for the attach");
        h.root
            .update(cx, |root, cx| root.apply(Update::Attached("s".into()), cx));
        assert_eq!(
            h.sent().iter().filter(|c| **c == Cmd::FindGlobal).count(),
            1
        );
        h.root.update(cx, |root, cx| {
            root.apply(Update::Attached("s".into()), cx);
            root.apply(Update::Sessions(vec![session("s")]), cx);
        });
        assert!(!h.sent().contains(&Cmd::FindGlobal), "sent once");
        // A reconnect: the attach fails this time, which also lets it go.
        h.root.update(cx, |root, cx| {
            root.apply(Update::Disconnected("lost".into()), cx);
            root.apply(Update::Connected("t".into()), cx);
            root.apply(Update::Sessions(vec![session("s")]), cx);
        });
        assert!(!h.sent().contains(&Cmd::FindGlobal));
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::AttachFailed {
                    session: "s".into(),
                    reason: "gone".into(),
                },
                cx,
            )
        });
        assert!(h.sent().contains(&Cmd::FindGlobal));
    }

    /// A session without a transcript is read (`Cmd::Peek`) before it is
    /// attached, and attached from where the read ended.
    #[gpui::test]
    fn attach_reads_the_log_first(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.ui.last_session = Some("s".into());
            root.apply(Update::Connected("t".into()), cx);
            root.apply(Update::Sessions(vec![session("s")]), cx);
        });
        let sent = h.sent();
        assert_eq!(peeks(&sent), vec!["s".to_owned()]);
        assert!(attaches(&sent).is_empty(), "{sent:?}");
        // The poll doesn't read or attach it twice meanwhile.
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx)
        });
        assert!(h.sent().is_empty());
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Peeked {
                    session: "s".into(),
                    events: vec![
                        *event(0, "session.user", json!({ "text": "go" })),
                        *event(1, "session.turn.finished", json!({})),
                    ],
                },
                cx,
            );
            assert_eq!(root.transcripts["s"].turns.len(), 1, "folded");
        });
        assert_eq!(
            h.sent(),
            [Cmd::Attach {
                session: "s".into(),
                profile: None,
                from_seq: 2,
            }]
        );
    }

    #[gpui::test]
    fn a_failed_peek_attaches_from_the_start(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.apply(
                Update::PeekFailed {
                    session: "s".into(),
                },
                cx,
            );
            assert!(root.note.is_none(), "no banner");
        });
        let sent = h.sent();
        assert!(sent.contains(&Cmd::Attach {
            session: "s".into(),
            profile: None,
            from_seq: 0,
        }));
    }

    /// A message sent while the session opens waits for its attach; a
    /// failed attach gives it back to the composer.
    #[gpui::test]
    fn a_submit_waits_for_the_attach(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
        });
        h.sent();
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        let submits = |sent: &[Cmd]| {
            sent.iter()
                .filter(|c| matches!(c, Cmd::Submit { .. }))
                .count()
        };
        assert_eq!(submits(&h.sent()), 0, "held while reading");
        h.root.update(cx, |root, cx| {
            assert_eq!(root.status, "sending when the session is ready…");
            root.apply(
                Update::Peeked {
                    session: "s".into(),
                    events: Vec::new(),
                },
                cx,
            );
        });
        assert_eq!(submits(&h.sent()), 0, "held while attaching");
        h.root
            .update(cx, |root, cx| root.apply(Update::Attached("s".into()), cx));
        assert!(h.sent().contains(&Cmd::Submit {
            session: "s".into(),
            text: "hello".into(),
            images: Vec::new(),
            when: None,
        }));
        // Again, and this time the attach fails.
        h.root.update(cx, |root, cx| {
            root.apply(Update::Disconnected("lost".into()), cx);
            root.apply(Update::Sessions(vec![session("s")]), cx);
        });
        cx.simulate_input("again");
        cx.simulate_keystrokes("enter");
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::AttachFailed {
                    session: "s".into(),
                    reason: "gone".into(),
                },
                cx,
            );
            assert_eq!(root.composer.read(cx).text(), "again", "given back");
        });
        assert_eq!(submits(&h.sent()), 0);
    }

    /// Two messages sent while the session opens both wait, go in order
    /// once it attaches, and come back together if the attach fails.
    #[gpui::test]
    fn two_submits_wait_for_the_attach_in_order(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
        });
        h.sent();
        cx.simulate_input("one");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("two");
        cx.simulate_keystrokes("enter");
        let texts = |sent: &[Cmd]| -> Vec<String> {
            sent.iter()
                .filter_map(|c| match c {
                    Cmd::Submit { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };
        assert!(texts(&h.sent()).is_empty(), "held while opening");
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Peeked {
                    session: "s".into(),
                    events: Vec::new(),
                },
                cx,
            );
            root.apply(Update::Attached("s".into()), cx);
        });
        assert_eq!(texts(&h.sent()), vec!["one".to_owned(), "two".to_owned()]);
        // Again, and this time the attach fails: both come back.
        h.root.update(cx, |root, cx| {
            root.apply(Update::Disconnected("lost".into()), cx);
            root.apply(Update::Sessions(vec![session("s")]), cx);
        });
        cx.simulate_input("three");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("four");
        cx.simulate_keystrokes("enter");
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::AttachFailed {
                    session: "s".into(),
                    reason: "gone".into(),
                },
                cx,
            );
            assert_eq!(root.composer.read(cx).text(), "three\n\nfour");
            assert!(root.held_attach.is_empty());
        });
        assert!(texts(&h.sent()).is_empty());
    }

    /// A session created here has no store: its live events from seq 0
    /// start one (so it gets a snapshot); a store never starts mid-log.
    #[gpui::test]
    fn live_events_from_the_start_make_a_store(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Created("new".into()), cx);
            assert!(!root.stores.contains_key("new"));
            for seq in 0..2 {
                root.apply(
                    Update::Event(
                        "new".into(),
                        event(seq, "session.user", json!({ "text": "go" })),
                    ),
                    cx,
                );
            }
            let snaps = root.snapshots();
            assert_eq!(snaps.len(), 1);
            assert_eq!((snaps[0].0.as_str(), snaps[0].1), ("new", 2));
            assert_eq!(snaps[0].2.len(), 2);
            // Evicted: later events don't start a store missing the start.
            root.stores.remove("new");
            root.apply(
                Update::Event(
                    "new".into(),
                    event(2, "session.user", json!({ "text": "more" })),
                ),
                cx,
            );
            assert!(!root.stores.contains_key("new"));
            assert!(root.snapshots().is_empty());
        });
    }

    /// Once the current session opened, the 3 most recent other top-level
    /// sessions are read ahead, one at a time, and never attached; opening
    /// one then attaches it from where the read ended.
    #[gpui::test]
    fn recent_sessions_are_read_ahead_without_attaching(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let stopped = |id: &str, updated: &str| {
            let mut s = session(id);
            s.state = proto::SessionState::Stopped;
            s.updated = Some(updated.into());
            s
        };
        let mut main = stopped("m", "2026-12-09");
        main.role = Some("main".into());
        let list = vec![
            session("s"),
            main,
            stopped("a", "2026-12-04"),
            stopped("b", "2026-12-03"),
            stopped("c", "2026-12-02"),
            stopped("d", "2026-12-01"),
        ];
        h.root.update(cx, |root, cx| {
            root.ui.last_session = Some("s".into());
            root.apply(Update::Sessions(list), cx);
        });
        assert_eq!(peeks(&h.sent()), vec!["s".to_owned()]);
        h.root.update(cx, |root, cx| opened(root, "s", cx));
        let mut read = Vec::new();
        for _ in 0..4 {
            let sent = h.sent();
            assert!(attaches(&sent).iter().all(|a| a == "s"), "{sent:?}");
            let p = peeks(&sent);
            if p.is_empty() {
                break;
            }
            assert_eq!(p.len(), 1, "one at a time: {sent:?}");
            read.extend(p.clone());
            h.root.update(cx, |root, cx| {
                root.apply(
                    Update::Peeked {
                        session: p[0].clone(),
                        events: vec![*event(0, "session.user", json!({ "text": "hi" }))],
                    },
                    cx,
                );
            });
        }
        assert_eq!(read, ["a", "b", "c"]);
        h.root.update(cx, |root, cx| root.switch_to("a", cx));
        let sent = h.sent();
        assert!(peeks(&sent).is_empty(), "{sent:?}");
        assert!(sent.contains(&Cmd::Attach {
            session: "a".into(),
            profile: None,
            from_seq: 1,
        }));
    }

    /// A snapshot of the last session draws its chat before the daemon
    /// answers, and its attach goes on from where it ended, with no read.
    #[gpui::test]
    fn a_snapshot_opens_the_chat_and_attaches_from_its_end(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let events = vec![
            *event(0, "session.user", json!({ "text": "go" })),
            *event(1, "session.turn.finished", json!({})),
        ];
        snapshot::write_all(&h.home, &[("s".into(), 2, events)]);
        h.root.update(cx, |root, cx| {
            root.ui.last_session = Some("s".into());
            root.load_snapshot();
            assert_eq!(root.current.as_deref(), Some("s"));
            assert_eq!(root.transcripts["s"].turns.len(), 1, "drawn at once");
            let mut listed = session("s");
            listed.head = Some(1);
            root.apply(Update::Sessions(vec![listed]), cx);
        });
        let sent = h.sent();
        assert!(peeks(&sent).is_empty(), "{sent:?}");
        assert!(sent.contains(&Cmd::Attach {
            session: "s".into(),
            profile: None,
            from_seq: 2,
        }));
        // Live events are kept too; leaving it writes its snapshot.
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Event(
                    "s".into(),
                    event(2, "session.user", json!({ "text": "more" })),
                ),
                cx,
            );
            assert_eq!(root.snapshots()[0].1, 3);
            root.switch_to("o", cx);
        });
        cx.run_until_parked();
        let (next, events) = snapshot::load(&h.home, "s").expect("written on leaving");
        assert_eq!((next, events.len()), (3, 3));
    }

    /// Only the current session and the [`snapshot::STORES`] most recently
    /// viewed or read keep their events in memory; transcripts all stay.
    #[gpui::test]
    fn stores_are_kept_for_the_current_and_six_recent_sessions(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let go = || vec![*event(0, "session.user", json!({ "text": "go" }))];
        h.root.update(cx, |root, cx| {
            root.current = Some("cur".into());
            root.fold("cur", &go());
            for i in 0..9 {
                root.fold(&format!("s{i}"), &go());
            }
            let mut kept: Vec<String> = root.stores.keys().cloned().collect();
            kept.sort();
            assert_eq!(kept, ["cur", "s3", "s4", "s5", "s6", "s7", "s8"]);
            assert_eq!(root.transcripts.len(), 10, "transcripts stay");
            // Viewing s4 makes it current; a new read then drops the
            // oldest one kept (s3), never the one left (cur).
            root.switch_to("s4", cx);
            root.fold("s9", &go());
            let mut kept: Vec<String> = root.stores.keys().cloned().collect();
            kept.sort();
            assert_eq!(kept, ["cur", "s4", "s5", "s6", "s7", "s8", "s9"]);
        });
    }

    /// A snapshot ahead of the session's log is dropped: attached from 0.
    #[gpui::test]
    fn a_stale_snapshot_is_dropped(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let events = vec![
            *event(0, "session.user", json!({ "text": "go" })),
            *event(1, "session.turn.finished", json!({})),
        ];
        snapshot::write_all(&h.home, &[("s".into(), 2, events)]);
        h.root.update(cx, |root, cx| {
            root.ui.last_session = Some("s".into());
            root.load_snapshot();
            let mut listed = session("s");
            listed.head = Some(0);
            root.apply(Update::Sessions(vec![listed]), cx);
            assert!(root.transcripts["s"].turns.is_empty(), "dropped");
        });
        let sent = h.sent();
        assert!(peeks(&sent).is_empty(), "{sent:?}");
        assert!(sent.contains(&Cmd::Attach {
            session: "s".into(),
            profile: None,
            from_seq: 0,
        }));
        assert_eq!(snapshot::load(&h.home, "s"), None, "file removed");
    }

    #[test]
    fn cached_rows_are_stopped_and_global_waits_only_for_a_session() {
        let mut s = session("s");
        s.state = proto::SessionState::Waiting;
        s.doing = Some("thinking".into());
        let rows = cached_sessions(&[s]);
        assert_eq!(rows[0].state, proto::SessionState::Stopped);
        assert_eq!(rows[0].doing, None);
        assert!(!global_waits(None, None));
        assert!(global_waits(Some("s"), None));
        assert!(global_waits(None, Some("s")));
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
        assert!(
            cx.debug_bounds("dialog-codemax").is_some(),
            "the Codemaxing checkbox"
        );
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
                codemax: Some(false),
                code_mode: None,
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
                images: Vec::new(),
                when: None,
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

    #[gpui::test]
    fn the_dialog_offers_no_patches_and_creates_without_them(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        dialog_with_patches(&h, cx);
        assert!(cx.debug_bounds("new-session-dialog").is_some());
        assert!(
            cx.debug_bounds("patch-0").is_none(),
            "agents pick patches (ADR 0034)"
        );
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
    fn enter_steers_cmd_enter_queues_and_escape_stops(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        running(&h.root, cx);
        assert!(h.root.read_with(cx, |r, _| r.running()));
        paint(cx);
        assert!(cx.debug_bounds("queue-hint").is_some(), "the hint shows");
        h.sent();
        cx.simulate_input("use b.rs");
        cx.simulate_keystrokes("enter");
        assert_eq!(
            h.sent(),
            [Cmd::Submit {
                session: "s".into(),
                text: "use b.rs".into(),
                images: Vec::new(),
                when: Some(proto::When::Steer),
            }]
        );
        assert_eq!(
            h.root
                .read_with(cx, |r, cx| r.composer.read(cx).text().to_owned()),
            "",
            "sent, so the composer empties"
        );
        cx.simulate_input("then the docs");
        cx.simulate_keystrokes("cmd-enter");
        assert_eq!(
            h.sent(),
            [Cmd::Submit {
                session: "s".into(),
                text: "then the docs".into(),
                images: Vec::new(),
                when: Some(proto::When::Queue),
            }]
        );
        // The daemon's events: the steer sits in the turn, the queued
        // message above the composer with Steer now and ✕.
        h.root.update(cx, |root, cx| {
            for (seq, topic, payload) in [
                (5, "session.steer", json!({ "text": "use b.rs" })),
                (
                    6,
                    "session.queued",
                    json!({ "id": "q1", "text": "then the docs" }),
                ),
            ] {
                root.apply(Update::Event("s".into(), event(seq, topic, payload)), cx);
            }
        });
        paint(cx);
        assert!(cx.debug_bounds("queued-0").is_some());
        let steer = cx.update(|_, cx| {
            h.root
                .read(cx)
                .transcript()
                .unwrap()
                .turns
                .last()
                .unwrap()
                .items
                .iter()
                .any(|i| matches!(i, pdh_client::Item::Steer(t) if t == "use b.rs"))
        });
        assert!(steer, "the steer is in the running turn");
        let now = cx.debug_bounds("queued-send-0").unwrap();
        cx.simulate_click(now.center(), Modifiers::none());
        let drop = cx.debug_bounds("queued-drop-0").unwrap();
        cx.simulate_click(drop.center(), Modifiers::none());
        assert_eq!(
            h.sent(),
            [
                Cmd::Unqueue {
                    session: "s".into(),
                    id: "q1".into(),
                    send: true
                },
                Cmd::Unqueue {
                    session: "s".into(),
                    id: "q1".into(),
                    send: false
                }
            ]
        );
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Event(
                    "s".into(),
                    event(
                        7,
                        "session.unqueued",
                        json!({ "id": "q1", "reason": "steered" }),
                    ),
                ),
                cx,
            );
        });
        let left = cx.update(|_, cx| h.root.read(cx).transcript().unwrap().queued.len());
        assert_eq!(left, 0, "unqueued goes");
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
                approved: true,
                stop: false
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
            opened(root, "s", cx);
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
                    pdh_client::Item::Tool(c) => Some(c),
                    _ => None,
                })
                .flat_map(|c| std::iter::once(&**c).chain(&c.children))
                .map(|c| c.call_id.clone())
                .collect();
            root.expanded.extend(ids);
        });
        paint(cx);
    }

    /// ADR 0035: the context ring sits in the prompt area, fills by the
    /// meter's value over max with its tone, says what it counts, and a
    /// click opens the plugin's Context tab.
    #[gpui::test]
    fn the_context_ring_fills_and_opens_the_context_tab(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let meter = |seq: u64, value: u64, tone: &str| {
            event(
                seq,
                "ui.view.updated",
                json!({ "plugin": "pdh.ui.context", "view": "meter", "region": "prompt",
                "title": "Context", "tree": { "type": "gauge", "value": value, "max": 160000, "tone": tone,
                    "label": format!("{}%", value * 100 / 160000), "detail": format!("{}k of 160k · compacts at 160k", value / 1000) } }),
            )
        };
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.switch_to("s", cx);
            root.apply(Update::Event("s".into(), event(1, "ui.view.updated", json!({
                "plugin": "pdh.ui.context", "view": "context", "region": "right", "title": "Context",
                "tree": { "type": "panel", "title": "Context", "children": [] } }))), cx);
        });
        paint(cx);
        assert!(
            h.root.read_with(cx, |r, _| r.context_gauge().is_none()),
            "no meter, no ring"
        );
        let ring =
            |cx: &mut VisualTestContext| h.root.read_with(cx, |r, _| r.context_gauge().unwrap());
        for (seq, value, tone) in [(2, 0, "ok"), (3, 80_000, "ok"), (4, 152_000, "error")] {
            h.root.update(cx, |root, cx| {
                root.apply(Update::Event("s".into(), meter(seq, value, tone)), cx)
            });
            paint(cx);
            let r = ring(cx);
            assert!((r.share - value as f32 / 160_000.).abs() < 1e-6, "{r:?}");
            assert_eq!(r.tone, tone);
        }
        let r = ring(cx);
        assert_eq!(r.title, "Context 95%");
        assert_eq!(r.detail, "152k of 160k · compacts at 160k");
        let ring_at = cx.debug_bounds("context-ring").expect("the ring is drawn");
        let controls = cx
            .debug_bounds("prompt-controls")
            .expect("the prompt controls");
        assert!(controls.contains(&ring_at.center()), "in the prompt area");
        let model = cx.debug_bounds("model-chip").expect("the model chip");
        assert!(ring_at.origin.x < model.origin.x, "beside the model picker");
        cx.simulate_click(ring_at.center(), Modifiers::none());
        paint(cx);
        assert_eq!(
            h.root
                .read_with(cx, |r, _| (r.side_shown(), r.side_chosen())),
            (true, Some("pdh.ui.context/context".into()))
        );
    }

    /// A `main` view with a scroll region (ADR 0033): the nodes before it
    /// stay put, the region follows new rows to the bottom, scrolling up
    /// stops following (and "↓ Latest" shows), and Latest or reaching the
    /// bottom resumes it.
    #[gpui::test]
    fn a_scroll_region_follows_new_rows_until_scrolled_up(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let tree = |rows: usize| {
            let entries: Vec<serde_json::Value> = (0..rows)
                .map(|i| json!({ "type": "entry", "tag": "TOOL", "text": format!("step {i}") }))
                .collect();
            json!({ "plugin": "p", "view": "v", "region": "main", "title": "Steps",
                    "tree": { "type": "panel", "title": "Steps", "children": [
                        { "type": "text", "text": "fixed header" },
                        { "type": "scroll", "id": "rows", "follow": "end", "children": entries },
                    ] } })
        };
        let mut seq = 100;
        let mut show = |h: &mut Harness, cx: &mut VisualTestContext, rows: usize| {
            seq += 1;
            h.root.update(cx, |root, cx| {
                root.apply(
                    Update::Event("s".into(), event(seq, "ui.view.updated", tree(rows))),
                    cx,
                );
            });
            paint(cx);
        };
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.switch_to("s", cx);
        });
        show(&mut h, cx, 80);
        h.root.update(cx, |root, _| root.choose_main_tab(1));
        paint(cx);
        let key = crate::panels::view_scroll_key("s", "p", "v", "rows");
        let state = |h: &Harness, cx: &mut VisualTestContext| {
            h.root.read_with(cx, |r, _| {
                let all = r.view_scroll.borrow();
                let s = all.get(&key).expect("the region's state");
                (
                    s.follow,
                    at_bottom(&s.handle),
                    f32::from(s.handle.max_offset().height),
                )
            })
        };
        let region = cx
            .debug_bounds("view-scroll-rows")
            .expect("the scroll region");
        let header = cx.debug_bounds("main-view").expect("the view");
        assert!(region.origin.y > header.origin.y, "the header is above it");
        paint(cx);
        let (follow, bottom, max) = state(&h, cx);
        assert!(
            follow && bottom && max > 0.,
            "following at the bottom: {follow} {bottom} {max}"
        );
        // New rows keep it at the bottom.
        show(&mut h, cx, 120);
        paint(cx);
        let (follow, bottom, _) = state(&h, cx);
        assert!(follow && bottom, "still following");
        // Scrolling up stops following; "↓ Latest" shows.
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: region.center(),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(400.))),
            ..Default::default()
        });
        paint(cx);
        let (follow, bottom, _) = state(&h, cx);
        assert!(!follow && !bottom, "stopped following");
        show(&mut h, cx, 130);
        paint(cx);
        assert!(!state(&h, cx).1, "new rows don't pull it down");
        let latest = cx.debug_bounds("view-latest").expect("↓ Latest");
        cx.simulate_click(latest.center(), Modifiers::none());
        paint(cx);
        paint(cx);
        let (follow, bottom, _) = state(&h, cx);
        assert!(follow && bottom, "Latest resumes following");
        // A view without a scroll node renders as before (one scroll).
        let mut plain = tree(3);
        plain["tree"]["children"] = json!([{ "type": "text", "text": "just text" }]);
        seq += 1;
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Event("s".into(), event(seq, "ui.view.updated", plain)),
                cx,
            );
        });
        paint(cx);
        assert!(cx.debug_bounds("main-view").is_some());
    }

    /// The trajectory golden tree (region `main`, ADR 0017): a tab bar
    /// appears over the centre column; clicking "Trajectory" replaces the
    /// transcript (the composer stays), a chip runs its command, a row
    /// expands, and "Chat" (or cmd-1) brings the transcript back.
    #[gpui::test]
    fn the_trajectory_tab_replaces_the_transcript(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let mut view = fixture().remove(0);
        view.seq = 1_000;
        view.topic = "ui.view.updated".into();
        view.payload = serde_json::from_str(
            &std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../fixtures/views/trajectory.json"),
            )
            .unwrap(),
        )
        .unwrap();
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            for e in fixture() {
                root.apply(Update::Event("s".into(), Box::new(e)), cx);
            }
        });
        paint(cx);
        // (GPUI keeps stale debug bounds across frames, so absence is
        // checked through state, presence through bounds.)
        assert!(
            cx.debug_bounds("main-tab-0").is_none(),
            "no bar without main views"
        );
        let transcript = cx.debug_bounds("transcript").expect("the transcript");
        h.root.update(cx, |root, cx| {
            root.apply(Update::Event("s".into(), Box::new(view)), cx);
            assert!(
                root.region_views(pdh_client::Region::Right).is_empty(),
                "a main view is not a side panel"
            );
        });
        paint(cx);
        assert_eq!(
            h.root.read_with(cx, |r, _| r.main_chosen()),
            None,
            "Chat is first"
        );
        assert!(cx.debug_bounds("main-view").is_none());
        let chat = cx.debug_bounds("main-tab-0").expect("the Chat tab");
        let tab = cx.debug_bounds("main-tab-1").expect("the Trajectory tab");
        assert!(tab.origin.x > chat.origin.x);
        let below_bar = cx.debug_bounds("transcript").unwrap();
        assert!(
            below_bar.origin.y > transcript.origin.y,
            "the bar sits above the transcript"
        );
        cx.simulate_click(tab.center(), Modifiers::none());
        paint(cx);
        assert_eq!(
            h.root.read_with(cx, |r, _| r.main_chosen()),
            Some(("pdh.ui.trajectory".into(), "trajectory".into()))
        );
        let main = cx.debug_bounds("main-view").expect("the trajectory");
        assert_eq!(main.origin, below_bar.origin, "in the transcript's place");
        // The steps scroll on their own under the fixed toolbar, summary
        // and timeline (ADR 0033).
        let steps = cx
            .debug_bounds("view-scroll-steps")
            .expect("the steps region");
        assert!(steps.origin.y > main.origin.y, "below the fixed header");
        assert!(
            h.root
                .read_with(cx, |r, cx| r.composer.read(cx).text().is_empty()),
            "the composer is still there"
        );
        // A toolbar chip runs the plugin's command.
        h.sent();
        h.root.update(cx, |root, _| {
            let t = root.transcript().unwrap();
            let calls = pdh_client::view_model::actions(&t.views)
                .into_iter()
                .find(|a| a.label == "Calls")
                .unwrap();
            root.run_action(&calls);
        });
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { command, args, .. }
                if command == "filter" && args["show"] == "calls")));
        // Rows with detail expand (client-local); painting them works.
        h.root.update(cx, |root, _| {
            root.expanded.insert(crate::panels::entry_key(
                "pdh.ui.trajectory/trajectory",
                "TOOL",
                r#"fs.read {"path":"a"} → line one"#,
            ));
        });
        paint(cx);
        cx.simulate_click(chat.center(), Modifiers::none());
        paint(cx);
        assert_eq!(
            h.root.read_with(cx, |r, _| r.main_chosen()),
            None,
            "Chat returns"
        );
        cx.simulate_keystrokes("cmd-2");
        paint(cx);
        assert!(
            h.root.read_with(cx, |r, _| r.main_chosen()).is_some(),
            "cmd-2"
        );
        cx.simulate_keystrokes("cmd-1");
        paint(cx);
        assert_eq!(h.root.read_with(cx, |r, _| r.main_chosen()), None, "cmd-1");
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
            opened(root, "s", cx);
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
                images: Vec::new(),
                when: None,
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
                images: Vec::new(),
                when: None,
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
    fn the_mode_follows_settings_events_cycles_and_plan_approval_is_ordered(
        cx: &mut TestAppContext,
    ) {
        let (mut h, cx) = open(cx);
        running(&h.root, cx);
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Event("s".into(), event(2, "session.turn.finished", json!({}))),
                cx,
            );
            assert_eq!(root.mode(), "ask");
            root.apply(
                Update::Event(
                    "s".into(),
                    event(
                        3,
                        "session.settings.changed",
                        json!({ "mode": "plan", "patches": ["/p/patches/rust-hooks.toml"], "agent": "default" }),
                    ),
                ),
                cx,
            );
            assert_eq!(root.mode(), "plan");
            assert_eq!(root.settings["s"].patches.len(), 1);
            // Shift-Tab / the chip: plan → ask.
            root.cycle_mode();
        });
        let configure = |mode: &str| Cmd::Configure {
            session: "s".into(),
            mode: Some(mode.into()),
            toggle_patch: None,
            refresh: false,
            codemax: None,
            code_mode: None,
        };
        assert!(h.sent().contains(&configure("ask")));
        // A plan's Approve: the mode and the plan as one step, nothing else.
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::CommandResult(json!([
                    { "action": { "kind": "mode", "mode": "auto" } },
                    { "submit": "The plan is approved." }
                ])),
                cx,
            );
        });
        assert_eq!(
            h.sent(),
            [Cmd::ModeSubmit {
                session: "s".into(),
                mode: "auto".into(),
                text: "The plan is approved.".into(),
            }]
        );
        // The text waits in the composer until the daemon took it.
        let composer = |h: &Harness, cx: &mut VisualTestContext| {
            h.root
                .read_with(cx, |r, cx| r.composer.read(cx).text().to_owned())
        };
        assert_eq!(composer(&h, cx), "The plan is approved.");
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Settings {
                    session: "s".into(),
                    settings: json!({ "mode": "auto", "patches": [], "agent": "default" }),
                },
                cx,
            );
            root.apply(
                Update::Submitted {
                    session: "s".into(),
                    text: "The plan is approved.".into(),
                },
                cx,
            );
            assert_eq!(root.mode(), "auto");
        });
        assert_eq!(composer(&h, cx), "");
        paint(cx);
    }

    #[gpui::test]
    fn a_failed_approval_shows_a_note_and_keeps_the_text(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        running(&h.root, cx);
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Event("s".into(), event(2, "session.turn.finished", json!({}))),
                cx,
            );
            root.apply(
                Update::CommandResult(json!([
                    { "action": { "kind": "mode", "mode": "auto" } },
                    { "submit": "go" }
                ])),
                cx,
            );
        });
        let sent = h.sent();
        let mode_submits = sent
            .iter()
            .filter(|c| matches!(c, Cmd::ModeSubmit { .. }))
            .count();
        assert_eq!(mode_submits, 1, "{sent:?}");
        assert!(!sent.iter().any(|c| matches!(c, Cmd::Submit { .. })));
        // What the bridge sends when session.mode_submit fails.
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Status("A turn is running: press Stop, then approve again.".into()),
                cx,
            );
            root.apply(
                Update::Note(
                    "A turn is running: press Stop, then approve again. Nothing was sent.".into(),
                ),
                cx,
            );
        });
        h.root.read_with(cx, |r, cx| {
            assert!(r.note.as_deref().unwrap().contains("press Stop"));
            assert!(r.status.contains("press Stop"));
            assert_eq!(r.composer.read(cx).text(), "go", "nothing is lost");
            assert_eq!(r.mode(), "ask", "the mode didn't change");
        });
        paint(cx);
    }

    #[gpui::test]
    fn slash_mode_configures_and_the_reply_sets_the_chip(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        running(&h.root, cx);
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Event("s".into(), event(2, "session.turn.finished", json!({}))),
                cx,
            );
            // `/mode auto`: what command.run answers.
            root.apply(
                Update::CommandResult(json!({ "action": { "kind": "mode", "mode": "auto" } })),
                cx,
            );
        });
        let sent = h.sent();
        assert!(
            sent.contains(&Cmd::Configure {
                session: "s".into(),
                mode: Some("auto".into()),
                toggle_patch: None,
                refresh: false,
                codemax: None,
                code_mode: None,
            }),
            "{sent:?}"
        );
        assert!(!sent.iter().any(|c| matches!(c, Cmd::ModeSubmit { .. })));
        // The reply, before any session.settings.changed arrives.
        h.root.update(cx, |root, cx| {
            assert_eq!(root.mode(), "ask");
            root.apply(
                Update::Settings {
                    session: "s".into(),
                    settings: json!({ "mode": "auto", "patches": [], "agent": "default", "source": null }),
                },
                cx,
            );
            assert_eq!(root.mode(), "auto");
        });
        paint(cx);
    }

    #[gpui::test]
    fn an_unknown_action_shows_a_note(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        running(&h.root, cx);
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::CommandResult(json!({ "action": { "kind": "teleport" } })),
                cx,
            );
            let note = root.note.clone().unwrap();
            assert!(note.contains("`teleport`"), "{note}");
            assert!(note.contains("cargo build -p pdh-gui"), "{note}");
        });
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

    // ---- restart as a hot reload ----------------------------------------

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("pdh-gui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// What `cargo build` does to the binary: a new file, a newer mtime.
    fn rebuild(path: &Path) {
        std::fs::remove_file(path).unwrap();
        std::fs::write(path, "new build").unwrap();
        let later = SystemTime::now() + Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(later)
            .unwrap();
    }

    #[test]
    fn a_rebuilt_exe_is_noticed() {
        let dir = scratch("rebuilt");
        let exe = dir.join("pdh-gui");
        std::fs::write(&exe, "old build").unwrap();
        let stamp = ExeStamp::of(&exe);
        assert!(stamp.inode.is_some() && stamp.mtime.is_some());
        assert!(!rebuilt(&exe, &stamp), "unchanged");
        // Only a newer mtime (touched in place).
        std::fs::File::options()
            .write(true)
            .open(&exe)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(30))
            .unwrap();
        assert!(rebuilt(&exe, &stamp));
        // Replaced: new inode and mtime.
        let stamp = ExeStamp::of(&exe);
        rebuild(&exe);
        assert!(rebuilt(&exe, &stamp));
        assert!(
            !rebuilt(&dir.join("missing"), &stamp),
            "gone is not rebuilt"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn set_mtime(path: &Path, at: SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    #[test]
    fn a_gui_older_than_its_daemon_is_noticed() {
        let dir = scratch("older");
        let (gui, pdh) = (dir.join("pdh-gui"), dir.join("pdh"));
        std::fs::write(&gui, "gui").unwrap();
        std::fs::write(&pdh, "pdh").unwrap();
        let built = SystemTime::now() - Duration::from_secs(3600);
        set_mtime(&gui, built);
        let me = ExeStamp::of(&gui);
        // Built together (seconds apart, either order): not older.
        set_mtime(&pdh, built + Duration::from_secs(20));
        assert!(!older_than_daemon(&pdh, &me));
        set_mtime(&pdh, built - Duration::from_secs(600));
        assert!(!older_than_daemon(&pdh, &me), "an older daemon is fine");
        // Only the daemon was rebuilt, later.
        set_mtime(&pdh, built + Duration::from_secs(600));
        assert!(older_than_daemon(&pdh, &me));
        assert!(!older_than_daemon(&dir.join("missing"), &me));
        assert!(!older_than_daemon(&pdh, &ExeStamp::default()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_gui_older_than_its_daemon_says_so(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let dir = scratch("older-note");
        let (gui, pdh) = (dir.join("pdh-gui"), dir.join("pdh"));
        std::fs::write(&gui, "gui").unwrap();
        std::fs::write(&pdh, "pdh").unwrap();
        let built = SystemTime::now() - Duration::from_secs(3600);
        set_mtime(&gui, built);
        set_mtime(&pdh, built + Duration::from_secs(600));
        h.root.update(cx, |r, cx| {
            r.me = Some((gui.clone(), ExeStamp::of(&gui)));
            r.apply(Update::DaemonBinary(pdh.clone()), cx);
            assert_eq!(r.new_build, None);
            assert_eq!(r.note.as_deref(), Some(OLDER_THAN_DAEMON));
        });
        paint(cx);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_gui_rebuilt_in_place_offers_a_restart(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let dir = scratch("in-place");
        let (gui, pdh) = (dir.join("pdh-gui"), dir.join("pdh"));
        std::fs::write(&gui, "old").unwrap();
        std::fs::write(&pdh, "").unwrap();
        h.root.update_in(cx, |r, window, cx| {
            r.me = Some((gui.clone(), ExeStamp::of(&gui)));
            r.apply(Update::DaemonBinary(pdh.clone()), cx);
            assert_eq!(r.new_build, None, "the daemon's GUI is this one");
            r.check_new_build(window, cx);
            assert_eq!(r.new_build, None);
        });
        rebuild(&gui);
        h.root
            .update_in(cx, |r, window, cx| r.check_new_build(window, cx));
        assert_eq!(
            h.root.read_with(cx, |r, _| r.new_build.clone()),
            Some((gui, pdh)),
            "restart into the same path"
        );
        paint(cx);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn a_handoff() -> Handoff {
        Handoff {
            bounds: Some([40., 50., 1100., 750.]),
            drafts: HashMap::from([
                ("s1".to_owned(), "draft one".to_owned()),
                ("s2".to_owned(), "draft two".to_owned()),
            ]),
            scroll_y: -120.,
            follow: false,
            dialog: Some(crate::persist::DialogState {
                workspace: "/tmp/ws".into(),
                title: "Restored".into(),
                profile: Some("/p/coding.toml".into()),
                agent: Some("planner".into()),
                patches: vec!["/p/a.toml".into()],
                codemax: true,
            }),
            views: HashMap::from([(
                "s1/p/v#rows".to_owned(),
                crate::persist::ViewScrollState {
                    scroll_y: -60.,
                    follow: false,
                },
            )]),
            view_local: pdh_client::view_model::Local {
                toggled: ["p/v#more".to_owned()].into(),
                tabs: HashMap::from([("p/v#tabs".to_owned(), 1)]),
                ..Default::default()
            },
        }
    }

    #[gpui::test]
    fn a_handoff_restores_drafts_scroll_and_the_dialog(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        h.root.update_in(cx, |r, window, cx| {
            r.ui.last_session = Some("s1".into());
            r.restore(a_handoff(), window, cx);
        });
        paint(cx);
        h.root.read_with(cx, |r, cx| {
            assert_eq!(r.composer.read(cx).text(), "draft one");
            assert_eq!(
                r.drafts,
                HashMap::from([("s2".to_owned(), "draft two".to_owned())])
            );
            assert!(!r.follow);
            assert!(r.view_local.is_open("p/v#more", false), "an open details");
            assert_eq!(r.view_local.tab("p/v#tabs", 0, 3), 1, "a chosen tab");
            assert_eq!(r.pending_scroll, Some(-120.), "applied once laid out");
            let d = r.dialog.as_ref().expect("dialog reopened");
            assert_eq!(d.workspace.read(cx).text(), "/tmp/ws");
            assert_eq!(d.title.read(cx).text(), "Restored");
            assert_eq!(d.profile, Some("/p/coding.toml".into()));
            assert_eq!(d.agent.as_deref(), Some("planner"));
            assert_eq!(d.patches, [PathBuf::from("/p/a.toml")]);
            let views = r.view_scroll.borrow();
            let rows = &views["s1/p/v#rows"];
            assert!(
                !rows.follow && rows.pending == Some(-60.),
                "a view region too"
            );
        });
        // And what this window would hand on is the same again.
        h.root.update(cx, |r, cx| {
            r.current = Some("s1".into());
            let mut again = r.handoff(Some([40., 50., 1100., 750.]), cx);
            again.scroll_y = -120.;
            assert_eq!(again, a_handoff());
        });
    }

    #[gpui::test]
    fn each_session_keeps_its_own_draft(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let text = |h: &Harness, cx: &mut VisualTestContext| {
            h.root
                .read_with(cx, |r, cx| r.composer.read(cx).text().to_owned())
        };
        h.root.update(cx, |r, cx| {
            r.apply(Update::Sessions(vec![session("s1"), session("s2")]), cx);
            r.switch_to("s1", cx);
            r.composer.update(cx, |c, cx| c.set_text("for one", cx));
            r.switch_to("s2", cx);
        });
        assert_eq!(text(&h, cx), "");
        h.root.update(cx, |r, cx| {
            r.composer.update(cx, |c, cx| c.set_text("for two", cx));
            r.switch_to("s1", cx);
        });
        assert_eq!(text(&h, cx), "for one");
        h.root.read_with(cx, |r, cx| {
            let handoff = r.handoff(None, cx);
            assert_eq!(handoff.drafts["s1"], "for one", "the live text goes too");
            assert_eq!(handoff.drafts["s2"], "for two");
        });
        h.root.update(cx, |r, cx| r.switch_to("s2", cx));
        assert_eq!(text(&h, cx), "for two");
    }

    #[gpui::test]
    fn restarting_writes_gui_json_and_the_handoff(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        h.root.update_in(cx, |r, window, cx| {
            r.write_handoff(Some(bounds_of(window)), cx);
        });
        assert!(GuiState::load(&h.home).window_bounds.is_some());
        let taken = startup_handoff(&h.home, false).expect("a handoff");
        assert!(taken.bounds.is_some());
        assert!(!Handoff::path(&h.home).exists(), "used once");
    }

    #[gpui::test]
    fn preview_writes_nothing_and_leaves_the_handoff(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        h.root.update_in(cx, |r, window, cx| {
            r.persist = false;
            r.save_ui();
            r.write_handoff(Some(bounds_of(window)), cx);
            r.restart_into(
                Path::new("/nonexistent/pdh-gui"),
                Path::new("/x"),
                window,
                cx,
            );
            assert_eq!(r.status, "preview: restart disabled");
        });
        assert!(!GuiState::path(&h.home).exists(), "no gui.json");
        assert!(!Handoff::path(&h.home).exists(), "no gui-handoff.json");
        // A real window's handoff survives a preview starting up.
        a_handoff().save(&h.home);
        let before = std::fs::read(Handoff::path(&h.home)).unwrap();
        assert_eq!(startup_handoff(&h.home, true), None);
        h.root.update_in(cx, |r, window, cx| {
            r.write_handoff(None, cx);
            r.check_new_build(window, cx);
        });
        assert_eq!(std::fs::read(Handoff::path(&h.home)).unwrap(), before);
    }

    #[gpui::test]
    fn auto_restart_waits_for_an_idle_window(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let build = Some((PathBuf::from("/nonexistent/pdh-gui"), PathBuf::from("/x")));
        h.root.update(cx, |r, cx| {
            r.new_build = build.clone();
            if std::env::var_os("PDH_GUI_AUTO_RESTART").is_none() {
                assert!(!r.should_auto_restart(Instant::now(), cx), "off by default");
            }
            r.auto_restart = true;
            assert!(r.should_auto_restart(Instant::now(), cx), "idle");
            r.composer.update(cx, |c, cx| c.set_text("typing", cx));
        });
        cx.run_until_parked();
        h.root.update_in(cx, |r, window, cx| {
            let now = Instant::now();
            assert!(!r.should_auto_restart(now, cx), "mid-edit");
            assert!(r.should_auto_restart(now + Duration::from_secs(3), cx));
            r.open_new_session(window, cx);
            assert!(
                !r.should_auto_restart(now + Duration::from_secs(3), cx),
                "dialog"
            );
            r.dialog = None;
            r.picker = Some(Picker::Agent);
            assert!(
                !r.should_auto_restart(now + Duration::from_secs(3), cx),
                "picker"
            );
            r.picker = None;
            r.persist = false;
            assert!(
                !r.should_auto_restart(now + Duration::from_secs(3), cx),
                "preview"
            );
            r.persist = true;
            r.new_build = None;
            assert!(
                !r.should_auto_restart(now + Duration::from_secs(3), cx),
                "no build"
            );
        });
    }

    /// Session `s`, current, with the terminal panel open and one tab
    /// that printed `text`.
    fn terminal_with(h: &Harness, cx: &mut VisualTestContext, text: &str) {
        h.root.update(cx, |root, cx| {
            root.ui.terminal_open = true;
            root.show_side_tab(crate::layout::TERMINAL_TAB);
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.apply(
                Update::Event(
                    "s".into(),
                    event(
                        1,
                        "terminal.opened",
                        json!({ "tab": "t1", "title": "zsh", "cols": 60, "rows": 10 }),
                    ),
                ),
                cx,
            );
            root.apply(
                Update::Event(
                    "s".into(),
                    event(
                        2,
                        "terminal.output",
                        json!({ "tab": "t1", "seq": 0, "data": format!("{text}\r\n$ ") }),
                    ),
                ),
                cx,
            );
        });
        paint(cx);
    }

    #[gpui::test]
    fn the_terminal_button_toggles_the_panel(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx)
        });
        paint(cx);
        assert!(!h.root.read_with(cx, |r, _| r.ui.terminal_open));
        let button = cx
            .debug_bounds("toggle-terminal")
            .expect("the terminal button in the header");
        h.sent();
        cx.simulate_click(button.center(), Modifiers::none());
        paint(cx);
        assert!(h.root.read_with(cx, |r, _| r.ui.terminal_open));
        assert!(cx.debug_bounds("terminal-panel").is_some());
        assert!(
            h.sent().contains(&Cmd::TerminalList {
                session: "s".into()
            }),
            "opening the panel asks for the session's tabs"
        );
        // Persisted.
        assert!(GuiState::load(&h.home).terminal_open);
        // No tabs: one is opened, sized for the panel.
        h.root.update(cx, |root, _| {
            root.terminal_update(Update::TerminalTabs {
                session: "s".into(),
                tabs: Vec::new(),
            })
        });
        let sent = h.sent();
        assert!(
            sent.iter().any(|c| matches!(
                c,
                Cmd::TerminalOpen { session, cols: Some(_), rows: Some(_) } if session == "s"
            )),
            "{sent:?}"
        );
        cx.simulate_click(button.center(), Modifiers::none());
        paint(cx);
        assert!(!h.root.read_with(cx, |r, _| r.ui.terminal_open));
        // Cmd-J does the same.
        cx.simulate_keystrokes("cmd-j");
        paint(cx);
        assert!(h.root.read_with(cx, |r, _| r.ui.terminal_open));
    }

    #[gpui::test]
    fn terminal_events_make_a_tab_the_panel_draws(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        terminal_with(&h, cx, "hello from the shell");
        assert!(cx.debug_bounds("term-tab-0").is_some(), "the tab bar");
        assert!(cx.debug_bounds("term-new").is_some(), "the + button");
        let panel = cx.debug_bounds("terminal-panel").unwrap();
        let transcript = cx.debug_bounds("transcript").unwrap();
        assert!(panel.origin.x > transcript.origin.x, "right of the chat");
        // A tab of the side panel, as wide as it (less its border).
        let side = cx.debug_bounds("side-panel").expect("in the side panel");
        let width = h.root.read_with(cx, |r, _| r.ui.panels_width);
        assert_eq!(f32::from(side.size.width), width);
        assert!((f32::from(panel.size.width) - width).abs() <= 1.);
        h.root.update(cx, |root, _| {
            let t = root.terminals.get_mut("s").unwrap();
            assert_eq!(t.active.as_deref(), Some("t1"));
            let tab = t.active_mut().unwrap();
            assert_eq!(tab.title, "zsh");
            // The render read the screen.
            let drawn: Vec<String> = tab.snapshot.rows.iter().map(|r| r.text()).collect();
            assert_eq!(drawn[0], "hello from the shell");
            assert_eq!(tab.snapshot.cursor.row, 1);
        });
        // A closed tab goes.
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Event(
                    "s".into(),
                    event(3, "terminal.closed", json!({ "tab": "t1" })),
                ),
                cx,
            );
            assert!(root.terminals["s"].tabs.is_empty());
        });
    }

    #[gpui::test]
    fn plus_opens_a_tab_and_x_closes_one(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        terminal_with(&h, cx, "hi");
        h.sent();
        let plus = cx.debug_bounds("term-new").unwrap();
        cx.simulate_click(plus.center(), Modifiers::none());
        paint(cx);
        let sent = h.sent();
        assert!(
            sent.iter()
                .any(|c| matches!(c, Cmd::TerminalOpen { session, .. } if session == "s")),
            "{sent:?}"
        );
        let close = cx.debug_bounds("term-close-0").unwrap();
        cx.simulate_click(close.center(), Modifiers::none());
        paint(cx);
        assert!(h.sent().contains(&Cmd::TerminalClose {
            session: "s".into(),
            tab: "t1".into()
        }));
    }

    #[gpui::test]
    fn keys_go_to_the_focused_terminal_not_the_composer(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        terminal_with(&h, cx, "hi");
        let body = cx.debug_bounds("terminal-body").unwrap();
        cx.simulate_click(body.center(), Modifiers::none());
        paint(cx);
        h.sent();
        cx.simulate_keystrokes("l s enter ctrl-c escape");
        paint(cx);
        let typed: Vec<String> = h
            .sent()
            .into_iter()
            .filter_map(|c| match c {
                Cmd::TerminalInput { session, tab, data } if session == "s" && tab == "t1" => {
                    Some(data)
                }
                _ => None,
            })
            .collect();
        assert_eq!(typed, ["l", "s", "\r", "\x03", "\x1b"]);
        assert!(
            h.root
                .read_with(cx, |r, cx| r.composer.read(cx).text().is_empty()),
            "nothing reached the composer"
        );
    }

    #[gpui::test]
    fn a_session_without_the_plugin_says_so_in_the_panel(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.ui.terminal_open = true;
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.apply(
                Update::TerminalError {
                    session: "s".into(),
                    message: "No terminal in this session".into(),
                },
                cx,
            );
        });
        paint(cx);
        h.sent();
        h.root.update(cx, |root, _| root.ensure_terminal());
        assert!(
            !h.sent()
                .iter()
                .any(|c| matches!(c, Cmd::TerminalOpen { .. } | Cmd::TerminalList { .. })),
            "no retry loop"
        );
        assert_eq!(
            h.root
                .read_with(cx, |r, _| r.terminals["s"].note.clone())
                .as_deref(),
            Some("No terminal in this session")
        );
    }
    #[gpui::test]
    fn a_long_chat_draws_its_newest_steps_and_shows_earlier_on_click(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let mut seq = 1;
        h.root.update(cx, |root, cx| {
            root.current = Some("s".into());
            root.apply(Update::Sessions(vec![session("s")]), cx);
            for turn in 0..30 {
                seq += 1;
                root.apply(
                    Update::Event("s".into(), event(seq, "session.user", json!({ "text": format!("ask {turn}") }))),
                    cx,
                );
                for call in 0..5 {
                    seq += 1;
                    root.apply(
                        Update::Event(
                            "s".into(),
                            event(
                                seq,
                                "tool.call.requested",
                                json!({ "call_id": format!("c{turn}-{call}"), "name": "fs.read", "input": {} }),
                            ),
                        ),
                        cx,
                    );
                }
                seq += 1;
                root.apply(Update::Event("s".into(), event(seq, "turn.finished", json!({}))), cx);
            }
        });
        paint(cx);
        // 30 turns of 6 steps: the newest 80 are drawn.
        assert!(
            cx.debug_bounds("user-s-30").is_some(),
            "the newest turn shows"
        );
        let button = cx.debug_bounds("show-earlier").expect("a Show earlier row");
        // (GPUI keeps stale debug bounds, so what is not drawn is checked
        // through the window.)
        let drawn = |cx: &mut VisualTestContext| {
            h.root.read_with(cx, |root, _| {
                let turns: Vec<&pdh_client::Turn> =
                    root.transcript().unwrap().turns.iter().collect();
                let budget = root
                    .shown_steps
                    .get("s")
                    .copied()
                    .unwrap_or(crate::transcript::WINDOW);
                crate::transcript::window(&turns, budget)
            })
        };
        assert_eq!(
            drawn(cx),
            (16, 4, 100),
            "turns 18-30, and turn 17's message and newest call"
        );
        assert!(cx.debug_bounds("user-s-17").is_some());
        // Scrolled to the top, the row is in view.
        let _ = button;
        h.root.update(cx, |root, _| {
            root.follow = false;
            root.scroll.set_offset(gpui::point(px(0.), px(0.)));
        });
        paint(cx);
        let button = cx.debug_bounds("show-earlier").unwrap();
        cx.simulate_click(button.center(), Modifiers::none());
        paint(cx);
        assert_eq!(drawn(cx), (3, 2, 20), "80 more");
        assert!(cx.debug_bounds("user-s-4").is_some());
    }

    fn archived(id: &str, title: &str) -> proto::ArchivedSession {
        let mut info = session(id);
        info.title = Some(title.into());
        proto::ArchivedSession {
            info,
            archived_at: chrono::Utc::now().to_rfc3339(),
            by: "auto".into(),
            hits: Vec::new(),
        }
    }

    /// ADR 0036: ⊟ on a sidebar row archives the session and takes it (and
    /// its subagents) off the list at once.
    #[gpui::test]
    fn a_sidebar_row_archives_its_session(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let mut child = session("child");
        child.parent = Some("s".into());
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Sessions(vec![session("s"), child, session("o")]),
                cx,
            );
            root.switch_to("s", cx);
            root.hovered_row = Some("s".into());
        });
        paint(cx);
        h.sent();
        let archive = cx
            .debug_bounds("archive-s")
            .expect("the ⊟ on a hovered row");
        cx.simulate_click(archive.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::Archive("s".into())));
        let (ids, current) = h.root.read_with(cx, |r, _| {
            (
                r.sessions
                    .iter()
                    .map(|s| s.session_id.clone())
                    .collect::<Vec<_>>(),
                r.current.clone(),
            )
        });
        assert_eq!(ids, ["o"], "its subagent goes with it");
        assert_eq!(current.as_deref(), Some("o"), "the next session opens");
    }

    /// ADR 0036: the Archive page lists and searches archived sessions;
    /// Open shows one read-only (no attach, no prompt) and Restore brings
    /// it back and attaches it.
    #[gpui::test]
    fn the_archive_finds_opens_and_restores_a_session(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("o")]), cx);
        });
        paint(cx);
        h.sent();
        let link = cx
            .debug_bounds("open-archive")
            .expect("the sidebar's Archive");
        cx.simulate_click(link.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::ArchivedList {
            query: String::new()
        }));
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Archived {
                    query: String::new(),
                    list: vec![archived("a", "Old work"), archived("b", "Older work")],
                },
                cx,
            );
        });
        paint(cx);
        assert!(cx.debug_bounds("archive-page").is_some());
        assert!(cx.debug_bounds("archived-1").is_some());
        cx.simulate_keystrokes("escape");
        assert!(
            !h.root.read_with(cx, |r, _| r.archive.open),
            "Escape closes it"
        );
        h.root.update(cx, |root, cx| root.open_archive(cx));
        paint(cx);
        // Typing searches; a stale answer is dropped.
        h.root.update(cx, |root, cx| {
            let (input, _) = root.archive.search.as_ref().unwrap();
            input.update(cx, |i, cx| i.set_text("older", cx));
        });
        cx.run_until_parked();
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Archived {
                    query: String::new(),
                    list: vec![archived("a", "Old work")],
                },
                cx,
            );
            root.archived_listed("older".into(), vec![archived("b", "Older work")], cx);
        });
        assert_eq!(
            h.root.read_with(cx, |r, _| r
                .archive
                .list
                .iter()
                .map(|a| a.info.session_id.clone())
                .collect::<Vec<_>>()),
            ["b"]
        );
        paint(cx);
        h.sent();
        let open = cx.debug_bounds("archived-open-0").expect("Open");
        cx.simulate_click(open.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::ReadArchived("b".into())));
        let events: Vec<Event> = fixture().into_iter().take(40).collect();
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::ArchivedEvents {
                    session: "b".into(),
                    events,
                },
                cx,
            );
        });
        paint(cx);
        assert!(
            cx.debug_bounds("archived-bar").is_some(),
            "read-only: no prompt"
        );
        let (current, open_page) = h
            .root
            .read_with(cx, |r, _| (r.current.clone(), r.archive.open));
        assert_eq!(current.as_deref(), Some("b"));
        assert!(!open_page);
        assert!(
            !h.sent().iter().any(|c| matches!(c, Cmd::Attach { .. })),
            "an archived session is not attached"
        );
        let restore = cx.debug_bounds("archived-restore").expect("Restore");
        cx.simulate_click(restore.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::Unarchive("b".into())));
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("o"), session("b")]), cx);
            root.apply(Update::Unarchived("b".into()), cx);
        });
        let sent = h.sent();
        assert!(
            sent.iter()
                .any(|c| matches!(c, Cmd::Attach { session, .. } if session == "b")),
            "restored, it attaches: {sent:?}"
        );
        assert!(h.root.read_with(cx, |r, _| r.archive.reading.is_none()));
    }

    /// ADR 0036: Settings → General → Archive sends the days as a number.
    #[gpui::test]
    fn the_archive_days_are_a_setting(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let mut page = settings_page();
        page["general"]["archive_after_days"] = json!(14);
        h.root.update(cx, |root, cx| {
            root.open_settings(cx);
            root.apply(Update::SettingsPage(page), cx);
            root.prefs.section = 5;
        });
        paint(cx);
        assert!(cx.debug_bounds("save-archive-after-days").is_some());
        h.sent();
        for (typed, sent) in [("30", Some(30)), ("0 days", Some(0)), ("soon", None)] {
            h.root.update(cx, |root, cx| {
                let input = root.prefs.inputs.get("archive-after-days").unwrap().clone();
                input.update(cx, |i, cx| i.set_text(typed, cx));
                root.save_archive_days(cx);
            });
            let cmds = h.sent();
            match sent {
                Some(days) => assert!(
                    cmds.contains(&Cmd::SettingsGeneral(json!({ "archive_after_days": days }))),
                    "{typed}: {cmds:?}"
                ),
                None => {
                    assert!(cmds.is_empty(), "{cmds:?}");
                    assert!(h.root.read_with(cx, |r, _| r.note.is_some()));
                }
            }
        }
    }

    /// Times opening a long session (ADR 0036): folding its backfill and
    /// laying out the chat. Feed it a backfill the `open_timing` example
    /// dumped: `PDH_GUI_TIMING_LOG=<file.jsonl> cargo nextest run -p pdh-gui
    /// --run-ignored only timing_`.
    #[gpui::test]
    #[ignore = "timing; needs PDH_GUI_TIMING_LOG"]
    fn timing_opening_a_long_session(cx: &mut TestAppContext) {
        let Some(path) = std::env::var_os("PDH_GUI_TIMING_LOG") else {
            return;
        };
        let events: Vec<Event> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let (h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.current = Some("s".into());
            // PDH_GUI_TIMING_ALL: every step, as before the window.
            if std::env::var_os("PDH_GUI_TIMING_ALL").is_some_and(|v| !v.is_empty()) {
                root.shown_steps.insert("s".into(), usize::MAX);
            }
            root.apply(Update::Sessions(vec![session("s")]), cx);
        });
        cx.run_until_parked();
        let clock = std::time::Instant::now();
        h.root.update(cx, |root, cx| {
            for e in &events {
                root.apply(Update::Event("s".into(), Box::new(e.clone())), cx);
            }
        });
        let fold = clock.elapsed();
        let clock = std::time::Instant::now();
        paint(cx);
        let first = clock.elapsed();
        assert!(cx.debug_bounds("transcript").is_some());
        let clock = std::time::Instant::now();
        const FRAMES: u32 = 10;
        for _ in 0..FRAMES {
            h.root
                .update(cx, |root, cx| root.chat.update(cx, |_, cx| cx.notify()));
            paint(cx);
        }
        let frame = clock.elapsed() / FRAMES;
        let renders = h.root.update(cx, |root, cx| root.chat.read(cx).renders);
        eprintln!(
            "events={} fold={}ms first_frame={}ms frame={}ms chat_renders={renders}",
            events.len(),
            fold.as_millis(),
            first.as_millis(),
            frame.as_millis()
        );
    }

    #[gpui::test]
    fn terminal_output_repaints_the_panel_but_not_the_chat(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        terminal_with(&h, cx, "hi");
        let md = "Some **bold** text and `code`.\n\n```rust\nfn main() {}\n```\n- one\n- two\n"
            .repeat(4);
        let mut seq = 100;
        h.root.update(cx, |root, cx| {
            for _ in 0..40 {
                for (topic, payload) in [
                    ("session.user", json!({ "text": "do the thing" })),
                    ("model.request", json!({ "model": "m" })),
                    ("model.chunk", json!({ "text": md })),
                ] {
                    seq += 1;
                    root.receive(Update::Event("s".into(), event(seq, topic, payload)), cx);
                }
            }
        });
        cx.run_until_parked();
        let renders =
            |cx: &mut VisualTestContext| h.root.update(cx, |root, cx| root.chat.read(cx).renders);
        let before = renders(cx);
        for i in 0..20 {
            seq += 1;
            h.root.update(cx, |root, cx| {
                root.receive(
                    Update::Event(
                        "s".into(),
                        event(
                            seq,
                            "terminal.output",
                            json!({ "tab": "t1", "seq": i + 1, "data": format!("x{i}") }),
                        ),
                    ),
                    cx,
                );
            });
            cx.run_until_parked();
        }
        assert_eq!(
            renders(cx),
            before,
            "terminal output laid the chat out again"
        );
        // Nor do the session-list poll (every 1.5 s) or another session's
        // events, while the open session stays the same.
        for _ in 0..3 {
            h.root.update(cx, |root, cx| {
                root.receive(Update::Sessions(vec![session("s"), session("o")]), cx);
                seq += 1;
                root.receive(
                    Update::Event(
                        "o".into(),
                        event(seq, "model.chunk", json!({ "text": "elsewhere" })),
                    ),
                    cx,
                );
            });
            cx.run_until_parked();
        }
        assert_eq!(
            renders(cx),
            before,
            "the session poll laid the chat out again"
        );
        // The cached box still gives the chat its height, beside the panel.
        paint(cx);
        let chat = cx.debug_bounds("transcript").unwrap();
        let panel = cx.debug_bounds("terminal-panel").unwrap();
        assert!(f32::from(chat.size.height) > 200., "chat {chat:?}");
        assert!(
            chat.origin.x + chat.size.width <= panel.origin.x,
            "{chat:?} {panel:?}"
        );
        h.root.update(cx, |root, _| {
            let tab = root.terminals.get_mut("s").unwrap().active_mut().unwrap();
            assert!(
                tab.snapshot.rows[1].text().contains("x19"),
                "the panel repainted"
            );
        });
        // Chat events still reach the chat.
        seq += 1;
        h.root.update(cx, |root, cx| {
            root.receive(
                Update::Event(
                    "s".into(),
                    event(seq, "model.chunk", json!({ "text": "more" })),
                ),
                cx,
            );
        });
        cx.run_until_parked();
        assert!(renders(cx) > before, "a chat event repaints the chat");
    }

    #[gpui::test]
    fn the_animation_costs_nothing_idle_and_bounds_the_chat_while_running(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx)
        });
        paint(cx);
        let renders =
            |cx: &mut VisualTestContext| h.root.update(cx, |root, cx| root.chat.read(cx).renders);
        let before = renders(cx);
        cx.executor().advance_clock(crate::activity::ANIM_TICK * 10);
        cx.run_until_parked();
        assert_eq!(renders(cx), before, "idle: no repaints");
        running(&h.root, cx);
        paint(cx);
        let before = renders(cx);
        cx.executor().advance_clock(crate::activity::ANIM_TICK * 10);
        cx.run_until_parked();
        // Ten ticks in well under CHAT_ANIM of wall time: one chat layout,
        // the rest through `tick`.
        let after = renders(cx);
        assert!(after > before, "the running chat animates");
        assert!(after - before <= 2, "{} chat layouts", after - before);
    }

    #[gpui::test]
    fn a_running_tool_shows_its_live_output_until_it_finishes(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        running(&h.root, cx);
        paint(cx);
        assert!(
            cx.debug_bounds("turn-working").is_some(),
            "a running turn with nothing else moving says it works"
        );
        let send =
            |seq: u64, topic: &str, payload: serde_json::Value, cx: &mut VisualTestContext| {
                h.root.update(cx, |root, cx| {
                    root.receive(Update::Event("s".into(), event(seq, topic, payload)), cx);
                });
            };
        let call = json!({ "call_id": "c1", "name": "shell.exec", "input": { "cmd": "make" } });
        send(2, "tool.call.requested", call, cx);
        send(3, "tool.call.started", json!({ "call_id": "c1" }), cx);
        for i in 0..12 {
            let text = format!("\u{1b}[32mline {i}\u{1b}[0m");
            send(
                4 + i,
                "tool.call.output",
                json!({ "call_id": "c1", "text": text }),
                cx,
            );
        }
        paint(cx);
        let live = cx.debug_bounds("live-c1").expect("the live output box");
        assert!(f32::from(live.size.height) < 120., "5 lines high: {live:?}");
        assert!(
            h.root
                .read_with(cx, |r, _| r.live_scroll.borrow().contains_key("c1"))
        );
        send(
            20,
            "tool.call.finished",
            json!({ "call_id": "c1", "status": "ok", "output": "done" }),
            cx,
        );
        paint(cx);
        // gpui 0.2.2 never clears a frame's debug bounds, so a box once
        // drawn stays listed; the box's scroll handle goes only when a
        // render leaves the box out.
        assert!(h.root.read_with(cx, |r, _| {
            let turn = r.transcript().unwrap().turns.last().unwrap();
            matches!(&turn.items[..], [pdh_client::Item::Tool(c)] if c.status.is_some())
        }));
        assert!(
            h.root
                .read_with(cx, |r, _| r.live_scroll.borrow().is_empty())
        );
    }

    /// A code-mode turn (ADR 0030): code.run run1 with nested run1:1
    /// (done) and run1:2 (asking, with the script).
    fn code_mode(h: &Harness, cx: &mut VisualTestContext) {
        let script =
            "const a = await tools.fs.read({path: \"a\"});\nawait tools.shell.exec({cmd: \"ls\"});";
        let events = [
            (
                "tool.call.requested",
                json!({ "call_id": "run1", "name": "code.run", "input": { "script": script } }),
            ),
            ("tool.call.started", json!({ "call_id": "run1" })),
            (
                "tool.call.requested",
                json!({ "call_id": "run1:1", "name": "fs.read", "input": { "path": "a" }, "parent": "run1" }),
            ),
            (
                "tool.call.finished",
                json!({ "call_id": "run1:1", "status": "ok", "output": "a" }),
            ),
            (
                "tool.call.requested",
                json!({ "call_id": "run1:2", "name": "shell.exec", "input": { "cmd": "ls" }, "parent": "run1" }),
            ),
            (
                "tool.call.approval.requested",
                json!({ "call_id": "run1:2", "name": "shell.exec", "input": { "cmd": "ls" }, "parent": "run1", "script": script }),
            ),
        ];
        h.root.update(cx, |root, cx| {
            for (i, (topic, payload)) in events.into_iter().enumerate() {
                root.receive(
                    Update::Event("s".into(), event(i as u64 + 2, topic, payload)),
                    cx,
                );
            }
        });
        paint(cx);
    }

    #[gpui::test]
    fn nested_calls_show_under_their_script_when_expanded(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        running(&h.root, cx);
        code_mode(&h, cx);
        let label = h.root.read_with(cx, |r, _| {
            let turn = r.transcript().unwrap().turns.last().unwrap();
            match &turn.items[..] {
                [pdh_client::Item::Tool(c)] => c.calls_label(),
                other => panic!("one top-level call, got {other:?}"),
            }
        });
        assert_eq!(label, "script · 2 calls");
        assert!(
            cx.debug_bounds("calls-run1").is_some(),
            "the collapsed row reads the label"
        );
        assert!(
            cx.debug_bounds("call-run1:1").is_none(),
            "nested rows hidden"
        );
        assert!(cx.debug_bounds("call-run1:2").is_none());
        let row = cx.debug_bounds("call-run1").unwrap();
        cx.simulate_click(row.center(), Modifiers::none());
        paint(cx);
        assert!(
            cx.debug_bounds("call-run1:1").is_some(),
            "expanded: run1:1 shows"
        );
        assert!(
            cx.debug_bounds("call-run1:2").is_some(),
            "expanded: run1:2 shows"
        );
        let child = cx.debug_bounds("call-run1:1").unwrap();
        cx.simulate_click(child.center(), Modifiers::none());
        paint(cx);
        assert!(
            h.root.read_with(cx, |r, _| r.expanded.contains("run1:1")),
            "a child expands"
        );
    }

    #[gpui::test]
    fn a_nested_approval_offers_deny_and_stop(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        running(&h.root, cx);
        code_mode(&h, cx);
        assert!(
            cx.debug_bounds("approval-from-script").is_some(),
            "from script line"
        );
        let toggle = cx.debug_bounds("approval-script-toggle").unwrap();
        cx.simulate_click(toggle.center(), Modifiers::none());
        paint(cx);
        assert!(
            h.root
                .read_with(cx, |r, _| r.expanded.contains("script-run1:2"))
        );
        h.sent();
        let stop = cx
            .debug_bounds("approval-deny-stop")
            .expect("Deny and stop");
        cx.simulate_click(stop.center(), Modifiers::none());
        assert_eq!(
            h.sent(),
            [Cmd::Approve {
                session: "s".into(),
                call_id: "run1:2".into(),
                approved: false,
                stop: true
            }]
        );
    }

    #[gpui::test]
    fn a_plain_approval_has_no_deny_and_stop(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        running(&h.root, cx);
        h.root.update(cx, |root, cx| {
            for (seq, topic) in [(2, "tool.call.requested"), (3, "tool.call.approval.requested")] {
                root.apply(
                    Update::Event(
                        "s".into(),
                        event(seq, topic, json!({ "call_id": "c1", "name": "shell.exec", "input": { "cmd": "ls" } })),
                    ),
                    cx,
                );
            }
        });
        paint(cx);
        assert!(cx.debug_bounds("approval-deny").is_some());
        assert!(cx.debug_bounds("approval-deny-stop").is_none());
        assert!(cx.debug_bounds("approval-from-script").is_none());
    }

    #[gpui::test]
    fn a_tool_row_shows_its_hook_time_beside_the_duration(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        running(&h.root, cx);
        let send =
            |seq: u64, topic: &str, payload: serde_json::Value, cx: &mut VisualTestContext| {
                h.root.update(cx, |root, cx| {
                    root.receive(Update::Event("s".into(), event(seq, topic, payload)), cx);
                });
            };
        for (seq, id, hooks) in [
            (2, "c1", json!({ "before": 1000, "after": 1500 })),
            (5, "c2", serde_json::Value::Null),
        ] {
            let call = json!({ "call_id": id, "name": "fs.edit", "input": { "path": "x" } });
            send(seq, "tool.call.requested", call, cx);
            send(seq + 1, "tool.call.started", json!({ "call_id": id }), cx);
            let mut done = json!({ "call_id": id, "status": "ok", "output": "done" });
            if !hooks.is_null() {
                done["hooks_ms"] = hooks;
            }
            send(seq + 2, "tool.call.finished", done, cx);
        }
        paint(cx);
        assert!(h.root.read_with(cx, |r, _| {
            let turn = r.transcript().unwrap().turns.last().unwrap();
            matches!(&turn.items[..], [pdh_client::Item::Tool(a), pdh_client::Item::Tool(b)]
                if a.hooks_ms == Some(2500) && b.hooks_ms.is_none())
        }));
        assert!(
            cx.debug_bounds("hooks-c1").is_some(),
            "hooks 2.5s in c1's row"
        );
        assert!(cx.debug_bounds("hooks-c2").is_none(), "no hooks, no label");
        assert_eq!(crate::transcript::short_ms(2500), "2.5s");
    }

    #[gpui::test]
    fn leaving_a_session_drops_its_live_scroll_handles(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        running(&h.root, cx);
        let send =
            |seq: u64, topic: &str, payload: serde_json::Value, cx: &mut VisualTestContext| {
                h.root.update(cx, |root, cx| {
                    root.receive(Update::Event("s".into(), event(seq, topic, payload)), cx);
                });
            };
        let call = json!({ "call_id": "c1", "name": "shell.exec", "input": { "cmd": "make" } });
        send(2, "tool.call.requested", call, cx);
        send(3, "tool.call.started", json!({ "call_id": "c1" }), cx);
        send(
            4,
            "tool.call.output",
            json!({ "call_id": "c1", "text": "line\n" }),
            cx,
        );
        paint(cx);
        assert!(
            h.root
                .read_with(cx, |r, _| r.live_scroll.borrow().contains_key("c1"))
        );
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s"), session("t")]), cx);
            root.switch_to("t", cx);
        });
        assert!(
            h.root
                .read_with(cx, |r, _| r.live_scroll.borrow().is_empty())
        );
    }

    #[gpui::test]
    fn deleting_the_open_session_drops_its_live_scroll_handles(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        running(&h.root, cx);
        let send =
            |seq: u64, topic: &str, payload: serde_json::Value, cx: &mut VisualTestContext| {
                h.root.update(cx, |root, cx| {
                    root.receive(Update::Event("s".into(), event(seq, topic, payload)), cx);
                });
            };
        let call = json!({ "call_id": "c1", "name": "shell.exec", "input": { "cmd": "make" } });
        send(2, "tool.call.requested", call, cx);
        send(3, "tool.call.started", json!({ "call_id": "c1" }), cx);
        send(
            4,
            "tool.call.output",
            json!({ "call_id": "c1", "text": "line\n" }),
            cx,
        );
        paint(cx);
        assert!(
            h.root
                .read_with(cx, |r, _| r.live_scroll.borrow().contains_key("c1"))
        );
        // The only session goes, so nothing is switched to.
        h.root.update(cx, |root, cx| root.delete_session("s", cx));
        assert!(h.root.read_with(cx, |r, _| r.current.is_none()
            && r.live_scroll.borrow().is_empty()));
    }
    #[gpui::test]
    fn a_view_form_draws_its_fields_and_submits_what_was_typed(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.current = Some("s".into());
            root.apply(Update::Global("g".into()), cx);
            root.apply(
                Update::Event(
                    "g".into(),
                    event(
                        1,
                        "ui.view.updated",
                        json!({ "plugin": "pdh.tasks", "view": "tasks", "region": "global", "title": "Tasks",
                                "tree": { "type": "form", "submit": "run", "submit_label": "Run",
                                    "fields": [{ "name": "pipeline", "label": "Pipeline", "value": "fix" },
                                               { "name": "input", "label": "Input", "value": "" }] } }),
                    ),
                ),
                cx,
            );
            root.open_tasks(cx);
        });
        paint(cx);
        assert!(cx.debug_bounds("tasks-page").is_some());
        let typed = h.root.read_with(cx, |r, _| r.form_inputs.borrow().len());
        assert_eq!(typed, 2, "a text field per form field");
        h.root.update(cx, |root, cx| {
            let input = root
                .form_inputs
                .borrow()
                .get("pdh.tasks/tasks/input")
                .cloned()
                .unwrap();
            input.update(cx, |t, cx| t.set_text("make b good", cx));
        });
        h.sent();
        let run = cx.debug_bounds("action-0").expect("the Run button");
        cx.simulate_click(run.center(), Modifiers::none());
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { session, command, args, .. }
                if session == "g" && command == "run" && args["pipeline"] == "fix" && args["input"] == "make b good")));
        let cleared = h.root.read_with(cx, |r, cx| {
            r.form_inputs
                .borrow()
                .get("pdh.tasks/tasks/input")
                .unwrap()
                .read(cx)
                .text()
                .to_owned()
        });
        assert_eq!(
            cleared, "",
            "a field that started empty clears after submitting"
        );
    }

    /// ADR 0042: the gallery draws, and a typed value survives a redraw
    /// that adds an `error` to its field.
    #[gpui::test]
    fn the_gallery_draws_and_keeps_typed_values_across_redraws(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        cx.simulate_resize(gpui::size(px(1800.), px(3000.)));
        let golden: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../fixtures/views/gallery.json"),
            )
            .unwrap(),
        )
        .unwrap();
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.current = Some("s".into());
            root.apply(
                Update::Event("s".into(), event(1, "ui.view.updated", golden.clone())),
                cx,
            );
            root.show_side_tab("pdh.ui.gallery/gallery");
        });
        paint(cx);
        let actions = h.root.read_with(cx, |r, _| {
            pdh_client::view_model::actions(&r.transcript().unwrap().views)
        });
        let at = |label: &str| actions.iter().position(|a| a.label == label).unwrap();
        for label in ["Primary", "Delete", "Save", "File"] {
            assert!(
                cx.debug_bounds(Box::leak(format!("action-{}", at(label)).into_boxed_str()))
                    .is_some(),
                "{label} is drawn"
            );
        }
        // Type a name, then the plugin redraws with an error on it.
        h.root.update(cx, |root, cx| {
            let input = root
                .form_inputs
                .borrow()
                .get("pdh.ui.gallery/gallery/name")
                .cloned()
                .unwrap();
            input.update(cx, |t, cx| t.set_text("Ada", cx));
            let mut again = golden.clone();
            again["tree"]["children"][10]["fields"][0]["error"] = "taken".into();
            assert_eq!(again["tree"]["children"][10]["id"], "form");
            root.apply(
                Update::Event("s".into(), event(2, "ui.view.updated", again)),
                cx,
            );
        });
        paint(cx);
        h.sent();
        let save = format!("action-{}", at("Save"));
        let save = cx.debug_bounds(Box::leak(save.into_boxed_str())).unwrap();
        cx.simulate_click(save.center(), Modifiers::none());
        let sent = h.sent();
        assert!(sent.iter().any(|c| matches!(c,
            Cmd::UiCommand { command, args, .. }
                if command == "echo" && args["name"] == "Ada" && args["count"] == 3
                    && args["key"] == "sk-secret")));
    }

    /// ADR 0042 phase B: details and tabs open on click, a sortable table
    /// sorts by a clicked header, `more` runs its command, rows run theirs,
    /// and columns stack in a narrow panel but not on a wide page.
    #[gpui::test]
    fn gallery_layout_and_collections_work_in_the_gui(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        cx.simulate_resize(gpui::size(px(1800.), px(4000.)));
        let golden: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../fixtures/views/gallery.json"),
            )
            .unwrap(),
        )
        .unwrap();
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.current = Some("s".into());
            root.apply(
                Update::Event("s".into(), event(1, "ui.view.updated", golden)),
                cx,
            );
            root.show_side_tab("pdh.ui.gallery/gallery");
        });
        paint(cx);
        let actions = h.root.read_with(cx, |r, _| {
            pdh_client::view_model::actions(&r.transcript().unwrap().views)
        });
        let at = |pred: &dyn Fn(&Action) -> bool| {
            let i = actions.iter().position(pred).unwrap();
            &*Box::leak(format!("action-{i}").into_boxed_str())
        };
        let click = |cx: &mut VisualTestContext, sel: &'static str| {
            let b = cx
                .debug_bounds(sel)
                .unwrap_or_else(|| panic!("{sel} is drawn"));
            cx.simulate_click(b.center(), Modifiers::none());
            paint(cx);
        };
        // A closed details doesn't draw its button; a click opens it.
        let inside = at(&|a| a.label == "Inside");
        assert!(cx.debug_bounds(inside).is_none());
        click(cx, at(&|a| a.label == "More details"));
        assert!(cx.debug_bounds(inside).is_some(), "opened");
        let in_tab = at(&|a| a.label == "In tab");
        assert!(cx.debug_bounds(in_tab).is_none());
        click(cx, at(&|a| a.label == "Second"));
        assert!(cx.debug_bounds(in_tab).is_some(), "the second tab");
        // Buttons after them still run their own commands.
        h.sent();
        click(cx, inside);
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { args, .. } if args["which"] == "inside")));
        // Rows run their command; `more` its own.
        click(cx, at(&|a| a.id == "r1"));
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { args, .. } if args["row"] == "r1")));
        click(cx, at(&|a| a.id == "runs.more"));
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { args, .. } if args["which"] == "more")));
        // Sorting by cost, descending on the second click.
        let key = "pdh.ui.gallery/gallery#runs";
        let y = |cx: &mut VisualTestContext, r: usize| {
            cx.debug_bounds(Box::leak(format!("row-{key}-{r}").into_boxed_str()))
                .unwrap()
                .origin
                .y
        };
        assert!(y(cx, 0) < y(cx, 1) && y(cx, 1) < y(cx, 2), "as sent");
        let header = Box::leak(format!("sort-{key}-1").into_boxed_str());
        click(cx, header);
        assert!(
            y(cx, 2) < y(cx, 0) && y(cx, 0) < y(cx, 1),
            "by cost ascending"
        );
        click(cx, header);
        assert!(
            y(cx, 1) < y(cx, 0) && y(cx, 0) < y(cx, 2),
            "by cost descending"
        );
        // The sorted row still runs its own command.
        h.sent();
        click(cx, at(&|a| a.id == "r1"));
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { args, .. } if args["row"] == "r1")));
        // The side panel is narrow: the columns stack.
        let col = |cx: &mut VisualTestContext, i: usize| {
            cx.debug_bounds(Box::leak(
                format!("col-pdh.ui.gallery/gallery#columns-{i}").into_boxed_str(),
            ))
            .unwrap()
        };
        let (a, b) = (col(cx, 0), col(cx, 1));
        assert!(b.origin.y > a.origin.y, "stacked: {a:?} {b:?}");
    }

    /// ADR 0042 phase C: the gallery's content nodes in the GUI: a diff's
    /// hunk actions send their hunk, a code line opens its file there, the
    /// charts draw, an icon button runs its command.
    #[gpui::test]
    fn gallery_content_nodes_work_in_the_gui(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        cx.simulate_resize(gpui::size(px(1800.), px(5000.)));
        let golden: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../fixtures/views/gallery.json"),
            )
            .unwrap(),
        )
        .unwrap();
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.current = Some("s".into());
            root.apply(
                Update::Event("s".into(), event(1, "ui.view.updated", golden)),
                cx,
            );
            root.show_side_tab("pdh.ui.gallery/gallery");
        });
        paint(cx);
        let actions = h.root.read_with(cx, |r, _| {
            pdh_client::view_model::actions(&r.transcript().unwrap().views)
        });
        let at = |pred: &dyn Fn(&Action) -> bool| {
            let i = actions.iter().position(pred).unwrap();
            &*Box::leak(format!("action-{i}").into_boxed_str())
        };
        let click = |cx: &mut VisualTestContext, sel: &'static str| {
            let b = cx
                .debug_bounds(sel)
                .unwrap_or_else(|| panic!("{sel} is drawn"));
            cx.simulate_click(b.center(), Modifiers::none());
            paint(cx);
        };
        h.sent();
        click(cx, at(&|a| a.id == "patch.1.Accept"));
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { command, args, .. } if command == "echo"
                && args["path"] == "src/x.rs" && args["hunk"] == 1 && args["header"] == "@@ -9,2 +9,2 @@")));
        click(cx, "code-line-10");
        let status = h.root.read_with(cx, |r, _| r.status.clone());
        assert_eq!(status, "open file src/x.rs:10");
        assert!(cx.debug_bounds("chart-pdh.ui.gallery/gallery").is_some());
        click(cx, at(&|a| a.id == "icon-button"));
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { args, .. } if args["which"] == "icon")));
    }

    #[gpui::test]
    fn typed_fields_confirm_and_disabled_actions_adr_0042(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.current = Some("s".into());
            root.apply(
                Update::Event(
                    "s".into(),
                    event(
                        1,
                        "ui.view.updated",
                        json!({ "plugin": "p", "view": "v", "region": "right", "title": "P",
                                "tree": { "type": "panel", "title": "P", "children": [
                                    { "type": "form", "submit": "set", "submit_on": "change", "fields": [
                                        { "name": "auto", "label": "Auto", "kind": "toggle", "value": "false" },
                                        { "name": "level", "label": "Level", "kind": "select", "value": "low",
                                          "options": [{ "value": "low" }, { "value": "high", "label": "High" }] } ] },
                                    { "type": "button", "label": "Delete", "command": "delete",
                                      "confirm": "Delete it?", "tone": "danger" },
                                    { "type": "button", "label": "Off", "command": "off", "disabled": true,
                                      "tooltip": "not now" } ] } }),
                    ),
                ),
                cx,
            );
            root.show_side_tab("p/v");
        });
        paint(cx);
        h.sent();
        // A toggle submits the form at once, typed.
        let toggle = cx.debug_bounds("field-p/v/auto").expect("the toggle");
        cx.simulate_click(toggle.center(), Modifiers::none());
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { command, args, .. }
                if command == "set" && args["auto"] == true && args["level"] == "low")));
        paint(cx);
        let high = cx
            .debug_bounds("field-p/v/level=high")
            .expect("the High option");
        cx.simulate_click(high.center(), Modifiers::none());
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { command, args, .. }
                if command == "set" && args["auto"] == true && args["level"] == "high")));
        // A confirm button arms first, runs on the second click.
        paint(cx);
        let delete = cx.debug_bounds("action-1").expect("Delete");
        cx.simulate_click(delete.center(), Modifiers::none());
        assert!(h.sent().is_empty(), "the first click only arms it");
        assert!(h.root.read_with(cx, |r, _| r.armed.is_some()));
        paint(cx);
        let delete = cx.debug_bounds("action-1").expect("Delete?");
        cx.simulate_click(delete.center(), Modifiers::none());
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { command, .. } if command == "delete")));
        // A disabled one does nothing.
        paint(cx);
        let off = cx.debug_bounds("action-2").expect("Off");
        cx.simulate_click(off.center(), Modifiers::none());
        assert!(h.sent().is_empty());
    }

    #[gpui::test]
    fn pipelines_stay_a_side_tab_beside_the_tasks_page_and_shift_tab_sets_every_sessions_mode(
        cx: &mut TestAppContext,
    ) {
        let (mut h, cx) = open(cx);
        let view = |plugin: &str, view: &str, title: &str, text: &str| {
            json!({ "plugin": plugin, "view": view, "region": "global", "title": title,
                    "tree": { "type": "panel", "title": title, "children": [{ "type": "text", "text": text }] } })
        };
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.current = Some("s".into());
            root.apply(Update::Global("g".into()), cx);
            for (n, v) in [
                view("pdh.pipeline", "pipelines", "Pipelines 1", "a run"),
                view("pdh.tasks", "tasks", "Tasks 2", "a task"),
            ]
            .into_iter()
            .enumerate()
            {
                root.apply(
                    Update::Event("g".into(), event(n as u64 + 1, "ui.view.updated", v)),
                    cx,
                );
            }
        });
        paint(cx);
        assert_eq!(
            h.root.read_with(cx, |r, _| r
                .global_views()
                .into_iter()
                .map(|v| v.2)
                .collect::<Vec<_>>()),
            ["Pipelines 1"],
            "Pipelines is a side tab; the task list is a page"
        );
        assert!(
            cx.debug_bounds("toggle-global").is_none(),
            "no header button"
        );
        let tabs = h.root.read_with(cx, |r, _| r.side_tabs());
        assert!(tabs.iter().any(|(k, _)| k == "pdh.pipeline/pipelines"));
        assert!(
            !tabs.iter().any(|(k, _)| k == "pdh.tasks/tasks"),
            "{tabs:?}"
        );
        h.root
            .update(cx, |root, _| root.show_side_tab("pdh.pipeline/pipelines"));
        paint(cx);
        assert!(cx.debug_bounds("global-panel").is_some());
        let button = cx.debug_bounds("open-tasks").expect("the sidebar's Tasks");
        cx.simulate_click(button.center(), Modifiers::none());
        paint(cx);
        assert!(cx.debug_bounds("tasks-page").is_some());
        assert!(
            !h.root.read_with(cx, |r, _| r.pages_closed()),
            "no prompt on the page"
        );
        assert!(cx.debug_bounds("global-panel").is_some(), "the panel stays");
        // Shift-Tab to auto: for every session.
        h.sent();
        h.root.update(cx, |root, _| root.cycle_mode());
        let sent = h.sent();
        assert!(sent.contains(&Cmd::DefaultMode("auto".into())), "{sent:?}");
    }

    /// ADR 0032: the Suggested section (the golden tree) on the Tasks page:
    /// Start sends `start` for its todo, and the daemon's answer opens the
    /// new session.
    #[gpui::test]
    fn a_todo_start_button_starts_and_opens_its_session(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let view: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../fixtures/views/todos.json"),
            )
            .unwrap(),
        )
        .unwrap();
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s"), session("child")]), cx);
            root.current = Some("s".into());
            root.apply(Update::Global("g".into()), cx);
            root.apply(
                Update::Event("g".into(), event(1, "ui.view.updated", view)),
                cx,
            );
            root.open_tasks(cx);
        });
        paint(cx);
        assert!(cx.debug_bounds("tasks-page").is_some());
        assert!(cx.debug_bounds("global-panel").is_none());
        let start = h.root.read_with(cx, |root, _| {
            let t = &root.global.transcript;
            pdh_client::view_model::actions(&t.views)
                .into_iter()
                .position(|a| a.label == "Start")
                .expect("a Start button")
        });
        h.sent();
        let button = cx
            .debug_bounds(Box::leak(format!("action-{start}").into_boxed_str()))
            .expect("Start is drawn");
        // Start, Plan and Edit sit on one row, left to right.
        let row: Vec<_> = (start..start + 3)
            .map(|i| {
                cx.debug_bounds(Box::leak(format!("action-{i}").into_boxed_str()))
                    .expect("a card button")
            })
            .collect();
        assert!(
            row.windows(2)
                .all(|w| w[0].origin.y == w[1].origin.y && w[0].origin.x < w[1].origin.x),
            "one row: {row:?}"
        );
        cx.simulate_click(button.center(), Modifiers::none());
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { session, plugin, command, args, .. }
                if session == "g" && plugin == "pdh.tasks" && command == "start" && args["id"] == "todo-here")));
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::CommandResult(
                    json!({ "action": { "kind": "open-session", "session": "child" } }),
                ),
                cx,
            );
            assert_eq!(
                root.current.as_deref(),
                Some("child"),
                "the new session opens"
            );
        });
    }

    #[gpui::test]
    fn the_tasks_button_opens_the_tasks_page_and_its_buttons_act(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s"), session("child")]), cx);
            root.apply(Update::Global("g".into()), cx);
            root.apply(
                Update::Event(
                    "g".into(),
                    event(
                        1,
                        "ui.view.updated",
                        json!({ "plugin": "pdh.tasks", "view": "tasks", "region": "global", "title": "Tasks 1",
                                "tree": { "type": "panel", "title": "Tasks", "children": [
                                    { "type": "panel", "title": "Ready to merge · 1", "children": [
                                        { "type": "button", "label": "Merge", "command": "merge", "args": { "id": "sub-1" } } ] } ] } }),
                    ),
                ),
                cx,
            );
        });
        paint(cx);
        assert!(cx.debug_bounds("tasks-page").is_none(), "closed at first");
        assert!(
            cx.debug_bounds("panels").is_none(),
            "not a right-panel view"
        );
        let button = cx.debug_bounds("open-tasks").expect("the Tasks button");
        cx.simulate_click(button.center(), Modifiers::none());
        paint(cx);
        assert!(cx.debug_bounds("tasks-page").is_some());
        assert!(
            cx.debug_bounds("global-panel").is_none(),
            "a page, not a tab"
        );
        h.sent();
        let merge = cx.debug_bounds("action-0").expect("the Merge button");
        cx.simulate_click(merge.center(), Modifiers::none());
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { session, plugin, command, args, .. }
                if session == "g" && plugin == "pdh.tasks" && command == "merge" && args["id"] == "sub-1")));
        // Open session: the task's (sub)session.
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::CommandResult(
                    json!({ "action": { "kind": "open-session", "session": "child" } }),
                ),
                cx,
            );
            assert_eq!(root.current.as_deref(), Some("child"));
            assert!(!root.tasks.open, "switching to a session leaves the page");
        });
    }

    /// ADR 0038: with no session open, the Tasks page and the sidebar's
    /// count come from the daemon's global host (attached on connect, and
    /// again after a reconnect), its buttons go there, it never becomes a
    /// session of the sidebar, and a `global` view from an ordinary session
    /// is ignored.
    #[gpui::test]
    fn the_tasks_page_works_without_a_session_from_the_global_host(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let tasks = |title: &str, id: &str| {
            json!({ "plugin": "pdh.tasks", "view": "tasks", "region": "global", "title": title,
                    "tree": { "type": "panel", "title": "Tasks", "children": [
                        { "type": "button", "label": "Merge", "command": "merge", "args": { "id": id } } ] } })
        };
        h.root
            .update(cx, |root, cx| root.apply(Update::Connected("t".into()), cx));
        assert!(
            h.sent().contains(&Cmd::FindGlobal),
            "connecting finds the global host"
        );
        h.root.update(cx, |root, cx| {
            root.apply(Update::Global("g".into()), cx);
            root.open_tasks(cx);
        });
        assert!(h.sent().contains(&Cmd::AttachGlobal {
            session: "g".into(),
            from_seq: 0
        }));
        paint(cx);
        assert!(
            cx.debug_bounds("tasks-empty").is_some(),
            "loading until its view arrives"
        );
        assert!(
            cx.debug_bounds("Connecting to the daemon's task list…")
                .is_some(),
            "not attached yet: connecting"
        );
        assert!(cx.debug_bounds("Loading tasks…").is_none());
        // `receive`, as the bridge delivers it: Root repaints for it.
        h.root.update(cx, |root, cx| {
            root.receive(
                Update::Event(
                    "g".into(),
                    event(1, "ui.view.updated", tasks("Tasks 2", "sub-g")),
                ),
                cx,
            );
        });
        paint(cx);
        h.root.read_with(cx, |root, _| {
            assert_eq!(root.tasks_title(), "Tasks 2", "the sidebar's count");
            assert!(root.current.is_none());
            assert!(root.transcripts.is_empty(), "not a session of the sidebar");
        });
        assert!(cx.debug_bounds("tasks-page").is_some());
        let merge = cx.debug_bounds("action-0").expect("the Merge button");
        cx.simulate_click(merge.center(), Modifiers::none());
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { session, plugin, command, args }
                if session == "g" && plugin == "pdh.tasks" && command == "merge" && args["id"] == "sub-g")));

        // A session's own copy of the view is not the source.
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.current = Some("s".into());
            root.apply(
                Update::Event(
                    "s".into(),
                    event(1, "ui.view.updated", tasks("Tasks 9", "sub-s")),
                ),
                cx,
            );
            assert_eq!(root.tasks_title(), "Tasks 2");
            assert!(root.global_views().is_empty());
            assert_ne!(root.current.as_deref(), Some("g"));
            root.open_tasks(cx);
        });
        paint(cx);
        h.sent();
        let merge = cx.debug_bounds("action-0").expect("the Merge button");
        cx.simulate_click(merge.center(), Modifiers::none());
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { session, args, .. } if session == "g" && args["id"] == "sub-g")));

        // A reconnect attaches it again, from where it left off.
        h.root.update(cx, |root, cx| {
            root.apply(Update::Disconnected("gone".into()), cx);
            root.apply(Update::Connected("t".into()), cx);
            root.apply(Update::Global("g".into()), cx);
        });
        let sent = h.sent();
        assert!(
            sent.iter().any(|c| matches!(c,
            Cmd::AttachGlobal { session, from_seq } if session == "g" && *from_seq > 0)),
            "{sent:?}"
        );
        assert_eq!(h.root.read_with(cx, |r, _| r.tasks_title()), "Tasks 2");
    }

    /// ADR 0038: a failed global attach is not taken for attached: the
    /// Tasks page shows why instead of loading forever, and opening the
    /// page again (or its Retry) attaches again.
    #[gpui::test]
    fn a_failed_global_attach_shows_the_error_and_is_retried(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let attaches = |sent: &[Cmd]| {
            sent.iter()
                .filter(|c| matches!(c, Cmd::AttachGlobal { session, .. } if session == "g"))
                .count()
        };
        h.root.update(cx, |root, cx| {
            root.apply(Update::Connected("t".into()), cx);
            root.apply(Update::Global("g".into()), cx);
            root.open_tasks(cx);
        });
        assert_eq!(attaches(&h.sent()), 1, "one attach while it is on its way");
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::GlobalAttached {
                    session: "g".into(),
                    result: Err("no such session".into()),
                },
                cx,
            );
            assert!(!root.global.attached);
        });
        paint(cx);
        assert!(cx.debug_bounds("tasks-error").is_some(), "the error shows");
        assert!(
            cx.debug_bounds("tasks-empty").is_none(),
            "not 'Loading tasks…'"
        );
        // Retry attaches again.
        click(cx, "tasks-retry");
        assert_eq!(attaches(&h.sent()), 1, "Retry attaches again");
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::GlobalAttached {
                    session: "g".into(),
                    result: Err("still down".into()),
                },
                cx,
            );
            // Opening the page again retries too.
            root.close_tasks(cx);
            root.open_tasks(cx);
        });
        assert_eq!(attaches(&h.sent()), 1, "reopening the page attaches again");
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::GlobalAttached {
                    session: "g".into(),
                    result: Ok(()),
                },
                cx,
            );
            assert!(root.global.attached && root.global.error.is_none());
            root.close_tasks(cx);
            root.open_tasks(cx);
        });
        paint(cx);
        assert_eq!(attaches(&h.sent()), 0, "attached: no more attaches");
        assert!(cx.debug_bounds("tasks-empty").is_some());
        assert!(
            cx.debug_bounds("Loading tasks…").is_some(),
            "attached, the view not here yet: loading"
        );
    }

    /// ADR 0038: a failed `session.global` is not left on "Loading
    /// tasks…": the page shows why, and its Retry (or opening it again)
    /// looks the host up again, once at a time.
    #[gpui::test]
    fn a_failed_global_lookup_shows_the_error_and_is_retried(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let finds = |sent: &[Cmd]| sent.iter().filter(|c| **c == Cmd::FindGlobal).count();
        h.root.update(cx, |root, cx| {
            root.apply(Update::Connected("t".into()), cx);
        });
        assert_eq!(finds(&h.sent()), 1, "looked up on connecting");
        h.root.update(cx, |root, cx| {
            root.apply(Update::GlobalFailed("unknown method".into()), cx);
            root.open_tasks(cx);
            assert!(root.global.id.is_none());
            assert_eq!(root.global.error.as_deref(), Some("unknown method"));
        });
        assert_eq!(finds(&h.sent()), 1, "opening the page looks it up again");
        paint(cx);
        assert!(cx.debug_bounds("tasks-error").is_some(), "the error shows");
        assert!(
            cx.debug_bounds("tasks-empty").is_none(),
            "not 'Loading tasks…'"
        );
        click(cx, "tasks-retry");
        assert_eq!(finds(&h.sent()), 0, "one lookup on its way at a time");
        h.root.update(cx, |root, cx| {
            root.apply(Update::GlobalFailed("still down".into()), cx);
        });
        click(cx, "tasks-retry");
        assert_eq!(finds(&h.sent()), 1, "Retry looks it up again");
        h.root.update(cx, |root, cx| {
            root.apply(Update::Global("g".into()), cx);
            assert!(root.global.error.is_none() && !root.global.finding);
        });
        let sent = h.sent();
        assert_eq!(finds(&sent), 0);
        assert!(
            sent.iter()
                .any(|c| matches!(c, Cmd::AttachGlobal { session, .. } if session == "g")),
            "found: attached"
        );
    }

    /// ADR 0037: Main, then the Archive and Tasks buttons, then Sessions
    /// and Agents; the Tasks button carries the list's count.
    #[gpui::test]
    fn the_sidebar_order_is_main_page_buttons_sessions_agents(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.current = Some("s".into());
            root.apply(Update::Global("g".into()), cx);
            root.apply(
                Update::Event(
                    "g".into(),
                    event(
                        1,
                        "ui.view.updated",
                        json!({ "plugin": "pdh.tasks", "view": "tasks", "region": "global", "title": "Tasks 3",
                                "tree": { "type": "text", "text": "x" } }),
                    ),
                ),
                cx,
            );
            assert_eq!(root.tasks_title(), "Tasks 3");
        });
        paint(cx);
        let y = |cx: &mut gpui::VisualTestContext, s: &'static str| {
            cx.debug_bounds(s)
                .unwrap_or_else(|| panic!("{s} is drawn"))
                .top()
        };
        let main = y(cx, "main-session");
        let archive = y(cx, "open-archive");
        let tasks = y(cx, "open-tasks");
        let sessions = y(cx, "sessions-list");
        let agents = y(cx, "agents-list");
        assert!(main < archive, "Main first");
        assert_eq!(archive, tasks, "one row of two buttons");
        assert!(tasks < sessions && sessions < agents);
        let list = cx.debug_bounds("sessions-list").unwrap();
        let archive = cx.debug_bounds("open-archive").unwrap();
        assert!(
            !list.contains(&archive.center()),
            "no Archive link in the list"
        );
    }

    /// ADR 0037: the Tasks, Archive and Settings pages close each other,
    /// and Esc closes the Tasks page.
    #[gpui::test]
    fn the_pages_close_each_other_and_esc_closes_tasks(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.open_archive(cx);
            root.open_tasks(cx);
            assert!(root.tasks.open && !root.archive.open);
            root.open_settings(cx);
            assert!(root.prefs.open && !root.tasks.open);
            root.open_tasks(cx);
            assert!(root.tasks.open && !root.prefs.open);
            root.open_archive(cx);
            assert!(root.archive.open && !root.tasks.open);
        });
        paint(cx);
        click(cx, "open-tasks");
        paint(cx);
        assert!(cx.debug_bounds("tasks-page").is_some());
        assert!(!h.root.read_with(cx, |r, _| r.archive.open));
        cx.simulate_keystrokes("escape");
        paint(cx);
        assert!(!h.root.read_with(cx, |r, _| r.tasks.open), "Esc closes it");
        // No global host's view yet (ADR 0038): the page is loading.
        h.root.update(cx, |root, cx| {
            root.current = None;
            root.open_tasks(cx);
        });
        paint(cx);
        assert!(cx.debug_bounds("tasks-empty").is_some());
    }

    /// ADR 0041: the Automations page draws the global host's
    /// `pdh.automations` view, routes its buttons there, is no side-panel
    /// tab, and closes (and is closed by) the other pages and Esc.
    #[gpui::test]
    fn the_automations_page_draws_the_global_hosts_view_and_closes_other_pages(
        cx: &mut TestAppContext,
    ) {
        let (mut h, cx) = open(cx);
        h.root
            .update(cx, |root, cx| root.apply(Update::Connected("t".into()), cx));
        h.root.update(cx, |root, cx| {
            root.apply(Update::Global("g".into()), cx);
            root.open_automations(cx);
        });
        paint(cx);
        assert!(cx.debug_bounds("automations-empty").is_some());
        h.root.update(cx, |root, cx| {
            root.receive(
                Update::Event(
                    "g".into(),
                    event(
                        1,
                        "ui.view.updated",
                        json!({ "plugin": "pdh.automations", "view": "automations", "region": "global", "title": "Automations",
                                "tree": { "type": "panel", "title": "Automations", "children": [
                                    { "type": "button", "label": "Run now", "command": "run_now", "args": { "id": "auto-1" } } ] } }),
                    ),
                ),
                cx,
            );
        });
        paint(cx);
        assert!(cx.debug_bounds("automations-page").is_some());
        h.sent();
        let run = cx.debug_bounds("action-0").expect("the Run now button");
        cx.simulate_click(run.center(), Modifiers::none());
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { session, plugin, command, args }
                if session == "g" && plugin == "pdh.automations" && command == "run_now" && args["id"] == "auto-1")));
        h.root.update(cx, |root, cx| {
            assert!(root.global_views().is_empty(), "not a side-panel tab");
            root.open_tasks(cx);
            assert!(root.tasks.open && !root.automations.open);
            root.open_automations(cx);
            assert!(root.automations.open && !root.tasks.open);
        });
        paint(cx);
        assert!(cx.debug_bounds("open-automations").is_some());
        cx.simulate_keystrokes("escape");
        paint(cx);
        assert!(
            !h.root.read_with(cx, |r, _| r.automations.open),
            "Esc closes it"
        );
    }

    /// ADR 0037: the session's checklist shows one line above the prompt;
    /// a click opens the Todos tab beside Chat (not a side-panel tab).
    #[gpui::test]
    fn the_todo_strip_opens_the_todos_tab(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let todos = |n: u64, second: &str| {
            event(
                n,
                "todo.updated",
                json!({ "todos": [
                    { "content": "Build", "active_form": "Building", "status": "completed" },
                    { "content": "Test", "active_form": "Running the tests", "status": second } ] }),
            )
        };
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.current = Some("s".into());
            for (n, (plugin, view, title, region)) in [
                ("pdh.cost", "cost", "Cost", "right"),
                ("pdh.todos", "todos", "Todos", "main"),
            ]
            .into_iter()
            .enumerate()
            {
                root.apply(
                    Update::Event(
                        "s".into(),
                        event(
                            n as u64 + 1,
                            "ui.view.updated",
                            json!({ "plugin": plugin, "view": view, "region": region, "title": title,
                                    "tree": { "type": "text", "text": title } }),
                        ),
                    ),
                    cx,
                );
            }
            root.apply(Update::Event("s".into(), todos(3, "in_progress")), cx);
        });
        paint(cx);
        let tabs = h.root.read_with(cx, |r, _| r.side_tabs());
        assert!(
            tabs.iter().all(|(k, _)| k != "pdh.todos/todos"),
            "not a side tab: {tabs:?}"
        );
        let mains = h.root.read_with(cx, |r, _| {
            r.main_views().into_iter().map(|v| v.2).collect::<Vec<_>>()
        });
        assert_eq!(mains, ["Todos"], "a centre tab beside Chat");
        let strip = cx.debug_bounds("todo-strip").expect("the strip");
        cx.simulate_click(strip.center(), Modifiers::none());
        paint(cx);
        assert_eq!(
            h.root.read_with(cx, |r, _| r.main_chosen()),
            Some(("pdh.todos".into(), "todos".into()))
        );
        assert!(
            cx.debug_bounds("main-view").is_some(),
            "in the chat's place"
        );
        h.root.update(cx, |root, _| root.choose_main_tab(0));
        // The page hides it with the prompt; all done hides it too.
        // (Bounds of cached views outlive a frame here: check the state.)
        let line = |r: &Root| crate::tasks_page::todo_line(&r.transcript().unwrap().todos);
        assert_eq!(
            h.root.read_with(cx, |r, _| line(r)).as_deref(),
            Some("◐ Running the tests · 1/2 ▸")
        );
        h.root.update(cx, |root, cx| root.open_tasks(cx));
        assert!(
            !h.root.read_with(cx, |r, _| r.pages_closed()),
            "no prompt, no strip"
        );
        h.root.update(cx, |root, cx| {
            root.close_tasks(cx);
            root.apply(Update::Event("s".into(), todos(4, "completed")), cx);
        });
        assert_eq!(
            h.root.read_with(cx, |r, _| line(r)),
            None,
            "all done: no strip"
        );
    }

    #[gpui::test]
    fn main_sessions_and_agents_in_the_sidebar(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let mut main = session("m");
        main.role = Some("main".into());
        let mut working = session("w");
        working.title = Some("fix tests".into());
        working.state = proto::SessionState::Running;
        working.doing = Some("shell.exec".into());
        working.delegated_by = Some("m".into());
        // No main session yet: the Main row asks the daemon for one.
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
        });
        paint(cx);
        h.sent();
        let row = cx.debug_bounds("main-session").expect("the Main row");
        cx.simulate_click(row.center(), Modifiers::none());
        assert!(h.sent().iter().any(|c| matches!(c, Cmd::OpenMain { .. })));
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Sessions(vec![main.clone(), working.clone(), session("s")]),
                cx,
            );
            root.apply(Update::Main("m".into()), cx);
            assert_eq!(root.current.as_deref(), Some("m"));
        });
        paint(cx);
        // The working agent is listed, from Main, with what it is doing.
        let rows = h.root.update(cx, |root, _| {
            pdh_client::agents::agents(&root.sessions, &root.transcripts, chrono::Utc::now())
        });
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].from.as_deref(), Some("Main"));
        assert_eq!(rows[0].doing.as_deref(), Some("shell.exec"));
        let agent = cx.debug_bounds("agent-w").expect("the agent row");
        cx.simulate_click(agent.center(), Modifiers::none());
        assert_eq!(
            h.root.read_with(cx, |r, _| r.current.clone()).as_deref(),
            Some("w")
        );
        // Folding a section hides its rows and is saved.
        let header = cx.debug_bounds("section-agents").unwrap();
        cx.simulate_click(header.center(), Modifiers::none());
        paint(cx);
        assert!(h.root.read_with(cx, |r, _| r.ui.agents_collapsed));
        assert!(GuiState::load(&h.home).agents_collapsed);
        let header = cx.debug_bounds("section-sessions").unwrap();
        cx.simulate_click(header.center(), Modifiers::none());
        assert!(h.root.read_with(cx, |r, _| r.ui.sessions_collapsed));
    }

    #[gpui::test]
    fn a_fresh_main_session_asks_first(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        // No main session yet: no ↻.
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
        });
        paint(cx);
        assert!(cx.debug_bounds("main-new").is_none());
        let mut main = session("m");
        main.role = Some("main".into());
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![main.clone(), session("s")]), cx);
        });
        paint(cx);
        h.sent();
        // ↻ asks; it doesn't open Main or start anything.
        let button = cx.debug_bounds("main-new").expect("the ↻ on Main");
        cx.simulate_click(button.center(), Modifiers::none());
        paint(cx);
        assert!(h.sent().is_empty(), "nothing sent before the answer");
        assert_ne!(
            h.root.read_with(cx, |r, _| r.current.clone()).as_deref(),
            Some("m"),
            "the card's click did not fire"
        );
        assert!(cx.debug_bounds("main-new-confirm").is_some());
        // Cancel sends nothing.
        let cancel = cx.debug_bounds("main-new-cancel").unwrap();
        cx.simulate_click(cancel.center(), Modifiers::none());
        paint(cx);
        assert!(h.sent().is_empty());
        assert!(!h.root.read_with(cx, |r, _| r.confirm_new_main));
        // Start fresh sends session.main.new.
        let button = cx.debug_bounds("main-new").unwrap();
        cx.simulate_click(button.center(), Modifiers::none());
        paint(cx);
        let start = cx.debug_bounds("main-new-start").unwrap();
        cx.simulate_click(start.center(), Modifiers::none());
        let sent = h.sent();
        assert_eq!(
            sent.iter()
                .filter(|c| matches!(c, Cmd::NewMain { .. }))
                .count(),
            1,
            "{sent:?}"
        );
        assert!(!sent.iter().any(|c| matches!(c, Cmd::OpenMain { .. })));
        // The new one opens.
        let mut fresh = session("m2");
        fresh.role = Some("main".into());
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![fresh, session("s")]), cx);
            root.apply(Update::Main("m2".into()), cx);
            assert_eq!(root.main_id().as_deref(), Some("m2"));
            assert_eq!(root.current.as_deref(), Some("m2"));
        });
    }

    #[gpui::test]
    fn a_failed_attach_is_shown_and_retried(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let mut main = session("m");
        main.role = Some("main".into());
        main.state = proto::SessionState::Stopped;
        h.root.update(cx, |root, cx| {
            root.ui.terminal_open = true;
            root.apply(Update::Sessions(vec![main.clone()]), cx);
            root.apply(Update::Main("m".into()), cx);
            assert!(root.attached.contains("m"));
            // The terminal list raced ahead of the attach: not an error.
            root.apply(
                Update::TerminalNotRunning {
                    session: "m".into(),
                },
                cx,
            );
            root.apply(
                Update::AttachFailed {
                    session: "m".into(),
                    reason: "capability \"env JINA_API_KEY\" is not supported".into(),
                },
                cx,
            );
            assert!(!root.attached.contains("m"), "forgotten, so it retries");
            let note = root.note.clone().unwrap_or_default();
            assert!(note.starts_with("Couldn't open the session: "), "{note}");
            assert!(note.contains("JINA_API_KEY"), "{note}");
            assert!(root.status.contains("Couldn't open the session"));
            let t = &root.terminals["m"];
            assert!(!t.listed && t.note.is_none(), "no \"not running\" note");
        });
        paint(cx);
        h.sent();
        let attaches = |sent: &[Cmd]| {
            sent.iter()
                .filter(|c| {
                    matches!(c, Cmd::Attach { session, .. } | Cmd::Peek(session) if session == "m")
                })
                .count()
        };
        // The session-list poll doesn't retry it.
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![main.clone()]), cx);
            root.apply(Update::Sessions(vec![main.clone()]), cx);
            assert!(!root.attached.contains("m"), "still not attached");
            assert!(root.attach_failures.contains("m"));
        });
        assert_eq!(attaches(&h.sent()), 0, "no attach from the poll");
        // A click on it tries again.
        h.root.update(cx, |root, cx| root.switch_to("m", cx));
        assert_eq!(attaches(&h.sent()), 1, "switch_to retries");
        h.root.update(cx, |root, _| {
            assert!(root.attached.contains("m"));
            assert!(!root.attach_failures.contains("m"));
        });
        // A reconnect clears it too.
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::AttachFailed {
                    session: "m".into(),
                    reason: "again".into(),
                },
                cx,
            );
            root.apply(Update::Disconnected("gone".into()), cx);
            assert!(root.attach_failures.is_empty());
            root.apply(Update::Sessions(vec![main.clone()]), cx);
        });
        assert_eq!(attaches(&h.sent()), 1, "the poll after a reconnect retries");
    }

    #[gpui::test]
    fn agents_stay_in_view_and_subagents_fold_under_their_parent(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let mut list: Vec<proto::SessionInfo> =
            (0..60).map(|i| session(&format!("s{i}"))).collect();
        let mut child = session("child");
        child.parent = Some("s0".into());
        child.title = Some("a subagent".into());
        list.insert(1, child);
        let mut busy = session("busy");
        busy.state = proto::SessionState::Running;
        list.push(busy);
        h.root
            .update(cx, |root, cx| root.apply(Update::Sessions(list), cx));
        paint(cx);
        // The Agents box is inside the window however long the list is.
        let agents = cx.debug_bounds("agents-list").expect("the Agents box");
        let window = cx.update(|window, _| window.viewport_size());
        assert!(
            agents.origin.y + px(10.) < window.height,
            "{agents:?} in {window:?}"
        );
        assert!(
            cx.debug_bounds("agent-busy").is_some(),
            "its working agent shows"
        );
        // The subagent is folded under s0 until ▸ opens it.
        let root = h.root.clone();
        let rows = |cx: &mut VisualTestContext| {
            root.update(cx, |root, _| {
                root.sessions
                    .iter()
                    .filter(|s| {
                        !pdh_client::sessions::folded_away(
                            &root.sessions,
                            s,
                            &root.ui.open_sessions,
                        )
                    })
                    .any(|s| s.session_id == "child")
            })
        };
        assert!(!rows(cx), "folded by default");
        h.root.update(cx, |root, cx| root.switch_to("s5", cx));
        h.sent();
        let fold = cx.debug_bounds("fold-s0").expect("s0 has a fold toggle");
        cx.simulate_click(fold.center(), Modifiers::none());
        paint(cx);
        assert!(rows(cx), "open now");
        assert!(
            GuiState::load(&h.home).open_sessions.contains("s0"),
            "and saved"
        );
        assert_eq!(
            h.root.read_with(cx, |r, _| r.current.clone()).as_deref(),
            Some("s5"),
            "the toggle does not open the session"
        );
    }
    #[gpui::test]
    fn the_terminal_scrolls_into_its_history_and_typing_returns(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let lines: String = (0..100).map(|i| format!("line {i}\r\n")).collect();
        terminal_with(&h, cx, &lines);
        let body = cx.debug_bounds("terminal-body").expect("the terminal");
        let root = h.root.clone();
        let visible = |cx: &mut VisualTestContext| -> Vec<String> {
            root.update(cx, |root, _| {
                let tab = root.terminals.get_mut("s").unwrap().active_mut().unwrap();
                tab.snapshot
                    .rows
                    .iter()
                    .map(|r| r.text().trim_end().to_owned())
                    .collect()
            })
        };
        let back = |cx: &mut VisualTestContext| {
            root.update(cx, |root, _| {
                root.terminals
                    .get_mut("s")
                    .unwrap()
                    .active_mut()
                    .unwrap()
                    .back
            })
        };
        assert!(visible(cx).iter().any(|l| l == "line 99"));
        assert!(cx.debug_bounds("terminal-scrolled").is_none());
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: body.center(),
            delta: gpui::ScrollDelta::Lines(point(0., 30.)),
            ..Default::default()
        });
        paint(cx);
        assert_eq!(back(cx), 30);
        let shown = visible(cx);
        assert!(!shown.iter().any(|l| l == "line 99"), "{shown:?}");
        assert!(shown.iter().any(|l| l == "line 65"), "{shown:?}");
        assert!(
            cx.debug_bounds("terminal-scrolled").is_some(),
            "the marker shows"
        );
        // More output while scrolled up: the same lines stay in view.
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Event(
                    "s".into(),
                    event(
                        9,
                        "terminal.output",
                        json!({ "tab": "t1", "seq": 1, "data": "new 1\r\nnew 2\r\n" }),
                    ),
                ),
                cx,
            );
        });
        paint(cx);
        assert_eq!(visible(cx), shown, "pinned while output arrives");
        // A keystroke goes back to the live screen.
        h.root.update(cx, |root, _| root.terminal_type("x".into()));
        paint(cx);
        assert_eq!(back(cx), 0);
        assert!(visible(cx).iter().any(|l| l == "new 2"));
    }
    #[gpui::test]
    fn a_long_message_gets_a_bubble_tall_enough_for_its_wrapped_lines(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let long = "word ".repeat(600);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            for (seq, topic, payload) in [
                (1, "session.user", json!({ "text": long })),
                (2, "model.request", json!({ "model": "m" })),
                (3, "session.steer", json!({ "text": "more ".repeat(600) })),
                (4, "model.chunk", json!({ "text": "after" })),
                (5, "session.turn.finished", json!({})),
                (6, "session.user", json!({ "text": "hi" })),
            ] {
                root.apply(Update::Event("s".into(), event(seq, topic, payload)), cx);
            }
        });
        paint(cx);
        let bubble = cx.debug_bounds("user-s-1").expect("the message bubble");
        let width: f32 = bubble.size.width.into();
        let height: f32 = bubble.size.height.into();
        // 3,000 characters at 720 px cannot fit in a few lines.
        assert!(height > 120., "bubble {width}x{height}: its text overflows");
        let steer = cx.debug_bounds("steer-s-1-1").expect("the steer bubble");
        assert!(f32::from(steer.size.height) > 120., "steer {steer:?}");
        // A short message keeps a bubble that fits it.
        let short = cx.debug_bounds("user-s-2").expect("the short bubble");
        assert!(f32::from(short.size.width) < 200., "short {short:?}");
    }
    #[gpui::test]
    fn markdown_handed_back_to_main_stays_inside_its_bubble(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let text = include_str!("handed_back_fixture.md");
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            for (seq, topic, payload) in [
                (1, "session.user", json!({ "text": text })),
                (2, "model.request", json!({ "model": "m" })),
                (3, "model.chunk", json!({ "text": "after the bubble" })),
            ] {
                root.apply(Update::Event("s".into(), event(seq, topic, payload)), cx);
            }
        });
        paint(cx);
        let bubble = cx.debug_bounds("user-s-1").expect("the bubble");
        let code = (0..12)
            .find_map(|n| {
                let selector: &'static str =
                    Box::leak(format!("code-handed-s-1-{n}").into_boxed_str());
                cx.debug_bounds(selector)
            })
            .expect("its code block");
        let bottom = |b: gpui::Bounds<gpui::Pixels>| f32::from(b.origin.y + b.size.height);
        assert!(
            bottom(code) <= bottom(bubble) + 1.,
            "the code block ends at {} but the bubble at {}",
            bottom(code),
            bottom(bubble)
        );
    }
    fn settings_page() -> serde_json::Value {
        json!({
            "keychain": true,
            "clis": [{ "name": "claude", "title": "Claude Code", "installed": true, "version": "2.1 (Claude Code)",
                       "logged_in": false, "login_cmd": "claude auth login", "used_by": "claude-plan", "install": "" }],
            "providers": [{ "id": "anthropic", "title": "Anthropic API", "env": "ANTHROPIC_API_KEY", "stored": false }],
            "credentials": [],
            "plugins": [
                { "slot": "web-search", "source": "web-search", "enabled": true, "required": false },
                { "slot": "model", "source": "router", "enabled": true, "required": true }
            ],
            "patches": [{ "name": "rust-hooks", "about": "cargo check after edits", "on": false }],
            "budgets": {},
            "general": { "default_profile": "coding", "profiles": ["coding", "main"], "aws": {} },
            "file": "/tmp/settings.toml"
        })
    }

    #[gpui::test]
    fn the_settings_page_has_custom_providers_and_a_web_switch(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let mut page = settings_page();
        page["web"] = json!(true);
        page["custom_providers"] = json!([{ "name": "Work router", "slot": "work-router",
            "base_url": "https://r.example.com", "env": "ANTHROPIC_CUSTOM_WORK_ROUTER_API_KEY",
            "models": [{ "id": "m1", "name": "Model one" }], "stored": true }]);
        page["credentials"] =
            json!([{ "provider": "tavily", "env": "TAVILY_API_KEY", "help": "", "stored": false }]);
        h.root.update(cx, |root, cx| {
            root.open_settings(cx);
            root.apply(Update::SettingsPage(page.clone()), cx);
            root.prefs.section = 1;
        });
        paint(cx);
        h.sent();
        // The web switch turns web off.
        let web = cx.debug_bounds("toggle-web").expect("the web toggle");
        cx.simulate_click(web.center(), Modifiers::none());
        assert!(
            h.sent()
                .contains(&Cmd::SettingsGeneral(json!({ "web": false })))
        );
        // Edit loads the saved provider; Save sends it back with its models.
        let edit = cx.debug_bounds("custom-edit-0").expect("Edit");
        cx.simulate_click(edit.center(), Modifiers::none());
        paint(cx);
        let save = cx.debug_bounds("custom-save").expect("Save");
        cx.simulate_click(save.center(), Modifiers::none());
        let sent = h.sent();
        assert!(
            sent.iter()
                .any(|c| matches!(c, Cmd::SettingsCustomProvider(r)
                if r.name == "Work router" && r.base_url == "https://r.example.com"
                    && r.models == vec![json!({ "id": "m1", "name": "Model one" })]
                    && !r.remove)),
            "{sent:?}"
        );
        let test = cx.debug_bounds("custom-test").expect("Test");
        cx.simulate_click(test.center(), Modifiers::none());
        assert!(
            h.sent()
                .contains(&Cmd::SettingsTest("custom:work-router".into()))
        );
        let remove = cx.debug_bounds("custom-remove").expect("Remove");
        cx.simulate_click(remove.center(), Modifiers::none());
        assert!(h.sent().iter().any(
            |c| matches!(c, Cmd::SettingsCustomProvider(r) if r.remove && r.name == "Work router")
        ));
    }

    #[gpui::test]
    fn the_settings_page_saves_keys_toggles_plugins_and_logs_in(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let mut main = session("m");
        main.role = Some("main".into());
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![main, session("s")]), cx);
        });
        paint(cx);
        h.sent();
        let gear = cx.debug_bounds("open-settings").expect("the ⚙ button");
        cx.simulate_click(gear.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::SettingsGet));
        h.root.update(cx, |root, cx| {
            root.apply(Update::SettingsPage(settings_page()), cx)
        });
        paint(cx);
        assert!(cx.debug_bounds("settings-page").is_some());
        // CLIs: Log in runs the login in the main session's terminal.
        let login = cx.debug_bounds("login-claude").expect("Log in");
        cx.simulate_click(login.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::TerminalRun {
            session: "m".into(),
            cmd: "claude auth login".into()
        }));
        assert!(
            h.root
                .read_with(cx, |r, _| r.ui.terminal_open && !r.prefs.open)
        );
        assert_eq!(
            h.root.read_with(cx, |r, _| r.current.clone()).as_deref(),
            Some("m")
        );
        // Back to Settings: Providers & keys.
        h.root.update(cx, |root, cx| root.open_settings(cx));
        h.root.update(cx, |root, cx| {
            root.apply(Update::SettingsPage(settings_page()), cx);
            root.prefs.section = 1;
        });
        paint(cx);
        h.sent();
        let field = h
            .root
            .read_with(cx, |r, _| {
                r.prefs.inputs.get("anthropic:ANTHROPIC_API_KEY").cloned()
            })
            .expect("the key field");
        field.update(cx, |i, cx| i.set_text("sk-or-secret-xyz", cx));
        let save = cx.debug_bounds("save-anthropic").expect("Save");
        cx.simulate_click(save.center(), Modifiers::none());
        let sent = h.sent();
        assert!(
            sent.contains(&Cmd::SettingsCredential(proto::SettingsCredential {
                name: "ANTHROPIC_API_KEY".into(),
                value: Some("sk-or-secret-xyz".into()),
            }))
        );
        assert!(
            !format!("{sent:?}").contains("sk-or-secret-xyz"),
            "Debug hides the key"
        );
        assert_eq!(
            field.read_with(cx, |i, _| i.text().to_owned()),
            "",
            "the field is cleared"
        );
        let test = cx.debug_bounds("test-anthropic").expect("Test");
        cx.simulate_click(test.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::SettingsTest("anthropic".into())));
        // Plugins: a toggle sends the change; a required one does nothing.
        h.root.update(cx, |root, _| root.prefs.section = 3);
        paint(cx);
        let off = cx
            .debug_bounds("toggle-plugin-web-search")
            .expect("its toggle");
        cx.simulate_click(off.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::SettingsPlugin {
            slot: "web-search".into(),
            enabled: false
        }));
        let locked = cx
            .debug_bounds("toggle-plugin-model")
            .expect("model's toggle");
        cx.simulate_click(locked.center(), Modifiers::none());
        assert!(
            h.sent().is_empty(),
            "a required plugin can't be switched off"
        );
        // Escape closes the page.
        cx.simulate_keystrokes("escape");
        assert!(!h.root.read_with(cx, |r, _| r.prefs.open));
    }

    /// ADR 0030: Settings → General sets code mode for new sessions, the
    /// header chip shows and switches the session's, and `/codemode`
    /// (commands-core's `code_mode` action) switches or sets it.
    #[gpui::test]
    fn code_mode_chip_and_setting_switch_code_mode(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let mut page = settings_page();
        page["general"]["code_mode"] = json!(false);
        h.root.update(cx, |root, cx| {
            root.open_settings(cx);
            root.apply(Update::SettingsPage(page), cx);
            root.prefs.section = 5;
        });
        paint(cx);
        h.sent();
        let toggle = cx
            .debug_bounds("toggle-code-mode-default")
            .expect("Code mode for new sessions");
        cx.simulate_click(toggle.center(), Modifiers::none());
        assert!(
            h.sent()
                .contains(&Cmd::SettingsGeneral(json!({ "code_mode": true })))
        );
        h.root.update(cx, |root, cx| {
            root.close_settings(cx);
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.current = Some("s".into());
        });
        paint(cx);
        h.sent();
        let configure = |on: bool| Cmd::Configure {
            session: "s".into(),
            mode: None,
            toggle_patch: None,
            refresh: false,
            codemax: None,
            code_mode: Some(on),
        };
        assert_eq!(
            h.root.read_with(cx, |r, _| r.code_mode_chip()),
            "code mode: off"
        );
        let chip = cx
            .debug_bounds("code-mode-chip")
            .expect("the Code mode chip");
        cx.simulate_click(chip.center(), Modifiers::none());
        assert!(h.sent().contains(&configure(true)));
        // The daemon's answer turns the chip on; a click turns it off.
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Settings {
                    session: "s".into(),
                    settings: json!({ "mode": "ask", "patches": [], "code_mode": true }),
                },
                cx,
            )
        });
        paint(cx);
        assert_eq!(
            h.root.read_with(cx, |r, _| r.code_mode_chip()),
            "code mode: on"
        );
        let chip = cx
            .debug_bounds("code-mode-chip")
            .expect("the Code mode chip");
        cx.simulate_click(chip.center(), Modifiers::none());
        assert!(h.sent().contains(&configure(false)));
        // `/codemode`: no `on` switches it, `on` sets it.
        h.root.update(cx, |root, cx| {
            root.command_result(json!({ "action": { "kind": "code_mode" } }), cx);
        });
        assert!(h.sent().contains(&configure(false)));
        h.root.update(cx, |root, cx| {
            root.command_result(json!({ "action": { "kind": "code_mode", "on": true } }), cx);
        });
        assert!(h.sent().contains(&configure(true)));
    }

    /// ADR 0035 and ADR 0042 decision 9: Settings → Skills is the global
    /// host's `settings`-region view, a section after the page's own; a
    /// toggle submits as it changes, to the global host.
    #[gpui::test]
    fn the_skills_section_is_the_global_hosts_settings_view(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Global("g".into()), cx);
            root.apply(
                Update::Event(
                    "g".into(),
                    event(
                        1,
                        "ui.view.updated",
                        json!({ "plugin": "pdh.settings.skills", "view": "skills", "region": "settings", "title": "Skills",
                                "tree": { "type": "panel", "title": "Skills in the prompt", "children": [
                                    { "type": "text", "id": "skills-total", "text": "about 40 tokens per request now · 90 with every skill listed" },
                                    { "type": "form", "id": "skills", "submit": "set", "submit_on": "change", "fields": [
                                        { "name": "grilling", "label": "grilling", "kind": "toggle", "value": "false", "id": "skill-grilling" }] },
                                    { "type": "details", "id": "skills-own", "summary": "PDH's own skills (1, always listed)", "children": [] }] } }),
                    ),
                ),
                cx,
            );
            root.open_settings(cx);
            root.apply(Update::SettingsPage(settings_page()), cx);
        });
        paint(cx);
        let nav_id = format!("settings-nav-{}", crate::settings::SECTIONS.len());
        let nav = cx
            .debug_bounds(Box::leak(nav_id.into_boxed_str()))
            .expect("the plugin section in the nav");
        cx.simulate_click(nav.center(), Modifiers::none());
        paint(cx);
        assert!(cx.debug_bounds("settings-plugin-section").is_some());
        h.sent();
        let toggle = cx
            .debug_bounds("field-pdh.settings.skills/skills#skill-grilling")
            .expect("the skill's toggle");
        cx.simulate_click(toggle.center(), Modifiers::none());
        assert!(h.sent().iter().any(|c| matches!(c,
            Cmd::UiCommand { session, plugin, command, args }
                if session == "g" && plugin == "pdh.settings.skills" && command == "set" && args["grilling"] == true)),
            "a toggle submits to the global host");
    }

    /// ADR 0031 decision 3: each ticked model's compaction limit is shown
    /// and saved from the Models section; an empty field clears it.
    #[gpui::test]
    fn models_section_shows_and_saves_compaction_limits(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let mut page = settings_page();
        page["models"] = json!(["claude-plan/claude-opus-5-5", "commandcode/glm"]);
        page["context_limits"] = json!({ "claude-plan/claude-opus-5-5": 120_000 });
        page["context_limit_default"] = json!(512_000);
        page["codemax"] = json!({});
        h.root.update(cx, |root, cx| {
            root.open_settings(cx);
            root.apply(Update::SettingsPage(page.clone()), cx);
            root.prefs.section = 2;
        });
        paint(cx);
        let placeholder = |cx: &mut gpui::VisualTestContext, id: &str| {
            h.root.read_with(cx, |root, cx| {
                root.prefs.inputs[&format!("limit:{id}")]
                    .read(cx)
                    .placeholder()
                    .to_owned()
            })
        };
        assert_eq!(
            placeholder(cx, "claude-plan/claude-opus-5-5"),
            "compacts at 120000"
        );
        assert_eq!(
            placeholder(cx, "commandcode/glm"),
            "compacts at 512000 (default)"
        );
        h.root.update(cx, |root, cx| {
            root.prefs.inputs["limit:commandcode/glm"].update(cx, |i, cx| i.set_text("90000", cx));
        });
        let set = cx
            .debug_bounds("limit-commandcode/glm")
            .expect("a Set button per ticked model");
        cx.simulate_click(set.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::SettingsGeneral(
            json!({ "context_limits": { "commandcode/glm": "90000" } })
        )));
        let set = cx
            .debug_bounds("limit-claude-plan/claude-opus-5-5")
            .expect("a Set button per ticked model");
        cx.simulate_click(set.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::SettingsGeneral(
            json!({ "context_limits": { "claude-plan/claude-opus-5-5": null } })
        )));
    }

    /// ADR 0025: a provider's Models list ticks models for the pickers,
    /// the Models section picks codemax's models, and the dialog and the
    /// header switch codemax.
    #[gpui::test]
    fn models_are_ticked_and_codemax_is_switched(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let mut page = settings_page();
        page["models"] = json!([]);
        page["codemax"] = json!({ "on_by_default": false,
            "plan": "claude-plan/claude-opus-5-5", "implement": "claude-plan/claude-sonnet-5-5" });
        h.root.update(cx, |root, cx| {
            root.open_settings(cx);
            root.apply(Update::SettingsPage(page.clone()), cx);
            root.prefs.section = 1;
        });
        paint(cx);
        h.sent();
        let models = cx.debug_bounds("models-anthropic").expect("Models");
        cx.simulate_click(models.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::SettingsModels("anthropic".into())));
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::SettingsResult(
                    "models:anthropic".into(),
                    json!({ "ok": true, "models": [{ "id": "anthropic/a" }, { "id": "anthropic/b" }] }),
                ),
                cx,
            )
        });
        paint(cx);
        let tick = cx
            .debug_bounds("toggle-pick-anthropic/a")
            .expect("a tick per model");
        cx.simulate_click(tick.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::SettingsPick {
            ids: vec!["anthropic/a".into()],
            on: true
        }));
        // Models: codemax on by default, and a plan model.
        h.root.update(cx, |root, _| root.prefs.section = 2);
        paint(cx);
        let on = cx
            .debug_bounds("toggle-codemax-default")
            .expect("on by default");
        cx.simulate_click(on.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::SettingsGeneral(
            json!({ "codemax": { "on_by_default": true } })
        )));
        let haiku = cx
            .debug_bounds("codemax-plan-claude-plan/claude-haiku-5-5")
            .expect("a plan model choice");
        cx.simulate_click(haiku.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::SettingsGeneral(
            json!({ "codemax": { "plan": "claude-plan/claude-haiku-5-5" } })
        )));
        // ADR 0029: the review model, a stage switch, and a threshold under
        // Advanced.
        let same = cx
            .debug_bounds("codemax-review-same")
            .expect("the review model's same-as-plan choice");
        cx.simulate_click(same.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::SettingsGeneral(
            json!({ "codemax": { "review_model": "" } })
        )));
        let review = cx
            .debug_bounds("toggle-codemax-review")
            .expect("the review stage");
        cx.simulate_click(review.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::SettingsGeneral(
            json!({ "codemax": { "review": false } })
        )));
        let advanced = cx.debug_bounds("codemax-advanced").expect("Advanced");
        cx.simulate_click(advanced.center(), Modifiers::none());
        paint(cx);
        let up = cx
            .debug_bounds("codemax-repeat-up")
            .expect("the repeat threshold");
        cx.simulate_click(up.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::SettingsGeneral(
            json!({ "codemax": { "friction": { "repeat": 4 } } })
        )));
        assert!(
            cx.debug_bounds("codemax-stats").is_some(),
            "the stats table"
        );
        // The default reaches the dialog.
        page["codemax"]["on_by_default"] = json!(true);
        h.root.update(cx, |root, cx| {
            root.apply(Update::SettingsPage(page), cx);
            root.close_settings(cx);
        });
        assert!(h.root.read_with(cx, |r, _| r.ui.codemax_default));
        // The header chip switches the open session's codemax.
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.current = Some("s".into());
        });
        paint(cx);
        h.sent();
        let chip = cx.debug_bounds("codemax-chip").expect("the Codemax chip");
        cx.simulate_click(chip.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::Configure {
            session: "s".into(),
            mode: None,
            toggle_patch: None,
            refresh: false,
            codemax: Some(true),
            code_mode: None,
        }));
        assert_eq!(short_model("claude-plan/claude-opus-5-5"), "Opus 5.5");
        let models = ("Opus 5.5".to_owned(), "inkling".to_owned());
        let opus = "claude-plan/claude-opus-5-5".to_owned();
        assert_eq!(
            [
                codemax_chip("plan", &pdh_client::Driver::Mode, &models),
                codemax_chip("auto", &pdh_client::Driver::Mode, &models),
                codemax_chip("auto", &pdh_client::Driver::TookOver(opus.clone()), &models),
                codemax_chip("auto", &pdh_client::Driver::Reviewing(opus), &models),
            ],
            [
                "codemax · planning on Opus 5.5",
                "codemax · implementing on inkling",
                "codemax · Opus 5.5 took over",
                "codemax · reviewing on Opus 5.5",
            ]
        );
        assert_eq!(
            short_model("commandcode/z-ai/glm-5.3-flash"),
            "glm-5.3-flash"
        );
        assert_eq!(provider_title("commandcode"), "Command Code");
        assert_eq!(
            short_model("openrouter/deepseek/deepseek-v4"),
            "deepseek-v4"
        );
    }

    // ---- layout (ADR 0034) -------------------------------------------------

    fn bounds(cx: &mut VisualTestContext, id: &'static str) -> gpui::Bounds<gpui::Pixels> {
        cx.debug_bounds(id)
            .unwrap_or_else(|| panic!("{id} is drawn"))
    }

    fn click(cx: &mut VisualTestContext, id: &'static str) {
        let at = bounds(cx, id).center();
        cx.simulate_click(at, Modifiers::none());
    }

    fn inside(inner: gpui::Bounds<gpui::Pixels>, outer: gpui::Bounds<gpui::Pixels>) -> bool {
        inner.origin.x >= outer.origin.x
            && inner.origin.y >= outer.origin.y
            && inner.origin.x + inner.size.width <= outer.origin.x + outer.size.width
            && inner.origin.y + inner.size.height <= outer.origin.y + outer.size.height
    }

    #[gpui::test]
    fn the_header_starts_with_spend_and_new_and_the_footer_has_settings_status_and_light(
        cx: &mut TestAppContext,
    ) {
        let (_h, cx) = open(cx);
        running(&_h.root, cx);
        paint(cx);
        let header = bounds(cx, "header");
        let footer = bounds(cx, "footer");
        let area = bounds(cx, "session-area");
        let (toggle, spend, new) = (
            bounds(cx, "toggle-sidebar"),
            bounds(cx, "spend-chip"),
            bounds(cx, "new-session"),
        );
        for b in [toggle, spend, new] {
            assert!(inside(b, header), "in the header");
        }
        assert!(toggle.origin.x < spend.origin.x && spend.origin.x < new.origin.x);
        assert!(
            new.origin.x < area.origin.x,
            "+ New is on the left, over the sidebar"
        );
        assert!(
            footer.origin.y >= area.origin.y + area.size.height,
            "under it all"
        );
        let (settings, status, light) = (
            bounds(cx, "open-settings"),
            bounds(cx, "status-text"),
            bounds(cx, "daemon-light"),
        );
        for b in [settings, status, light] {
            assert!(inside(b, footer), "in the footer");
        }
        assert!(settings.origin.x < status.origin.x && status.origin.x < light.origin.x);
        // Patches and the session's controls are gone from the header.
        assert!(cx.debug_bounds("patches-chip").is_none());
        for id in [
            "agent-chip",
            "model-chip",
            "mode-chip",
            "codemax-chip",
            "code-mode-chip",
        ] {
            assert!(!inside(bounds(cx, id), header), "{id} left the header");
        }
        // ⚙ in the footer opens Settings.
        cx.simulate_click(settings.center(), Modifiers::none());
        assert!(_h.root.read_with(cx, |r, _| r.prefs.open));
    }

    #[gpui::test]
    fn the_status_drawer_lists_the_last_eight_statuses_newest_first(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            for i in 0..10 {
                root.receive(Update::Status(format!("status {i}")), cx);
                // The same text twice is one change.
                root.receive(Update::Status(format!("status {i}")), cx);
            }
        });
        let log: Vec<String> = h.root.read_with(cx, |r, _| {
            r.status_log.iter().map(|(t, _)| t.clone()).collect()
        });
        assert_eq!(log.len(), 8);
        assert_eq!(log[0], "status 9");
        assert_eq!(log[7], "status 2");
        paint(cx);
        assert!(cx.debug_bounds("status-drawer").is_none());
        let status = bounds(cx, "status-text");
        cx.simulate_click(status.center(), Modifiers::none());
        paint(cx);
        let drawer = bounds(cx, "status-drawer");
        assert!(drawer.origin.y + drawer.size.height <= bounds(cx, "footer").origin.y + px(1.));
        let rows: Vec<_> = (0..9)
            .filter_map(|i| cx.debug_bounds(Box::leak(format!("status-row-{i}").into_boxed_str())))
            .collect();
        assert_eq!(rows.len(), 8);
        assert!(rows[0].origin.y < rows[1].origin.y, "newest first");
        // Clicking the status again closes it; so does Escape. (GPUI keeps
        // the debug bounds of elements no longer drawn: ask the state.)
        let shown = |cx: &mut VisualTestContext| {
            h.root.read_with(cx, |r, _| {
                r.drawer_open || r.motions.drawer.visible(Instant::now())
            })
        };
        cx.simulate_click(status.center(), Modifiers::none());
        paint(cx);
        assert!(!shown(cx));
        cx.simulate_click(status.center(), Modifiers::none());
        paint(cx);
        assert!(shown(cx));
        cx.simulate_keystrokes("escape");
        paint(cx);
        assert!(!shown(cx));
    }

    fn spend_summary() -> proto::SpendSummary {
        let b = |start: &str, label: &str, dollars: f64| proto::SpendBucket {
            start: start.into(),
            label: label.into(),
            unpriced: u64::from(label == "Fri 27") * 2,
            dollars,
            tokens: 1200,
            calls: 3,
            models: vec![],
        };
        proto::SpendSummary {
            today: b("2026-11-27", "Fri 27", 1.25),
            days: vec![
                b("2026-11-23", "Mon 23", 4.0),
                b("2026-11-24", "Tue 24", 2.0),
                b("2026-11-25", "Wed 25", 0.0),
                b("2026-11-26", "Thu 26", 0.5),
                b("2026-11-27", "Fri 27", 1.25),
            ],
            weeks: (0..4)
                .map(|i| b("2026-11-02", &format!("w{i}"), i as f64))
                .collect(),
            months: (0..4)
                .map(|i| b("2026-08-01", &format!("m{i}"), i as f64))
                .collect(),
            avg_day: 1.5,
            avg_week: 10.5,
            avg_month: 45.6,
            since: Some("2026-11-01".into()),
        }
    }

    #[gpui::test]
    fn the_spend_popup_breaks_the_period_down_by_model(cx: &mut TestAppContext) {
        let m = |model: &str, dollars: f64| proto::SpendModel {
            model: model.into(),
            provider: "anthropic".into(),
            dollars,
            tokens: 100,
            calls: 1,
        };
        let mut s = spend_summary();
        s.today.models = vec![m("claude-opus-5-5", 1.0), m("claude-sonnet-5", 0.25)];
        s.days[4] = s.today.clone();
        s.days[0].models = vec![m("glm-5", 4.0)];
        s.weeks[3].models = vec![
            m("claude-opus-5-5", 3.0),
            m("claude-sonnet-5", 1.5),
            m("glm-5", 0.5),
        ];
        let (h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.receive(Update::Spend(Ok(s)), cx);
            root.spend_open = true;
            cx.notify();
        });
        paint(cx);
        paint(cx);
        let rows = |cx: &mut VisualTestContext| {
            (0..8)
                .filter(|i| {
                    let id = format!("spend-model-{i}");
                    cx.debug_bounds(Box::leak(id.into_boxed_str())).is_some()
                })
                .count()
        };
        let width = |cx: &mut VisualTestContext, i: usize| {
            let id = format!("spend-model-seg-{i}");
            bounds(cx, Box::leak(id.into_boxed_str())).size.width
        };
        // Under the chart, inside the popup: today's two models.
        let popup = bounds(cx, "spend-popup");
        let section = bounds(cx, "spend-models");
        assert!(inside(section, popup), "in the popup");
        assert!(
            section.origin.y
                >= bounds(cx, "spend-chart").origin.y + bounds(cx, "spend-chart").size.height
        );
        assert!(inside(bounds(cx, "spend-models-bar"), section));
        assert_eq!(rows(cx), 2);
        let bar = bounds(cx, "spend-models-bar").size.width;
        let (w0, w1) = (width(cx, 0), width(cx, 1));
        assert!(w0 > w1, "most dollars first: {w0:?} {w1:?}");
        assert!(
            (f32::from(w0) - f32::from(bar) * 0.8).abs() < 1.5,
            "$1 of $1.25"
        );
        // Weekly: this week's three models.
        click(cx, "spend-range-weekly");
        paint(cx);
        assert_eq!(rows(cx), 3);
        let (w0, w1, w2) = (width(cx, 0), width(cx, 1), width(cx, 2));
        assert!(w0 > w1 && w1 > w2, "{w0:?} {w1:?} {w2:?}");
        // Daily again, and a click on Monday's bar: Monday's one model.
        click(cx, "spend-range-daily");
        paint(cx);
        click(cx, "spend-bar-daily-0");
        paint(cx);
        // (GPUI keeps the debug bounds of rows no longer drawn: compare
        // widths and heights, which each frame redraws.)
        assert_eq!(h.root.read_with(cx, |r, _| r.spend_pick), Some(0));
        let one_model = bounds(cx, "spend-models").size.height;
        assert!((f32::from(width(cx, 0)) - f32::from(bar)).abs() < 1.5);
        // Clicking it again goes back to today.
        click(cx, "spend-bar-daily-0");
        paint(cx);
        assert_eq!(h.root.read_with(cx, |r, _| r.spend_pick), None);
        assert!((f32::from(width(cx, 0)) - f32::from(bar) * 0.8).abs() < 1.5);
        assert!(bounds(cx, "spend-models").size.height > one_model);
        // A day without calls says so: no bar, no rows.
        click(cx, "spend-bar-daily-2");
        paint(cx);
        assert_eq!(h.root.read_with(cx, |r, _| r.spend_pick), Some(2));
        assert!(bounds(cx, "spend-models").size.height < one_model);
        // The range switch forgets the pick.
        click(cx, "spend-range-monthly");
        assert_eq!(h.root.read_with(cx, |r, _| r.spend_pick), None);
    }

    #[gpui::test]
    fn the_spend_chip_opens_averages_and_a_chart_by_day_week_and_month(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.receive(Update::Spend(Ok(spend_summary())), cx)
        });
        paint(cx);
        assert!(cx.debug_bounds("spend-popup").is_none());
        h.sent();
        click(cx, "spend-chip");
        paint(cx);
        assert!(h.sent().contains(&Cmd::Spend), "asks for fresh numbers");
        let popup = bounds(cx, "spend-popup");
        assert!(
            popup.origin.y >= bounds(cx, "header").size.height,
            "under the header"
        );
        for id in [
            "spend-avg-day",
            "spend-avg-week",
            "spend-avg-month",
            "spend-chart",
        ] {
            assert!(inside(bounds(cx, id), popup), "{id} in the popup");
        }
        let bars = |cx: &mut VisualTestContext, range: &str| {
            (0..6)
                .filter(|i| {
                    let id = format!("spend-bar-{range}-{i}");
                    cx.debug_bounds(Box::leak(id.into_boxed_str())).is_some()
                })
                .count()
        };
        assert_eq!(bars(cx, "daily"), 5, "five days");
        // Today has 2 calls without a price: its bar and the popup say so;
        // the other days have none.
        assert!(inside(bounds(cx, "spend-unpriced-today"), popup));
        assert!(cx.debug_bounds("spend-unpriced-daily-4").is_some());
        assert!(cx.debug_bounds("spend-unpriced-daily-0").is_none());
        assert_eq!(crate::layout::unpriced(2).as_deref(), Some("2 unpriced"));
        let (mon, wed) = (
            bounds(cx, "spend-bar-daily-0"),
            bounds(cx, "spend-bar-daily-2"),
        );
        assert_eq!(
            mon.size.height, wed.size.height,
            "bars share the chart height"
        );
        for (range, name) in [
            ("spend-range-weekly", "weekly"),
            ("spend-range-monthly", "monthly"),
        ] {
            click(cx, range);
            paint(cx);
            assert_eq!(bars(cx, name), 4, "{range}");
        }
        click(cx, "spend-range-daily");
        assert_eq!(
            h.root.read_with(cx, |r, _| r.spend_range),
            crate::layout::SpendRange::Daily
        );
        // A click elsewhere closes it (GPUI keeps the debug bounds of
        // elements no longer drawn: ask the state).
        click(cx, "session-area");
        paint(cx);
        assert!(!h.root.read_with(cx, |r, _| r.spend_open
            || r.motions.spend.visible(Instant::now())));
        // A daemon without the method: the popup says so, with no chart.
        h.root.update(cx, |root, cx| {
            root.receive(Update::Spend(Err("method not found".into())), cx);
            root.spend_open = true;
            cx.notify();
        });
        paint(cx);
        assert!(
            h.root
                .read_with(cx, |r, _| r.motions.spend.visible(Instant::now()))
        );
    }

    #[gpui::test]
    fn the_session_controls_sit_in_the_prompt_area_and_pick_upward(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        running(&h.root, cx);
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Models(vec!["claude-plan/claude-opus-5-5".into()]),
                cx,
            )
        });
        paint(cx);
        let prompt = bounds(cx, "prompt-area");
        let controls = bounds(cx, "prompt-controls");
        assert!(inside(controls, prompt));
        for id in [
            "agent-chip",
            "mode-chip",
            "codemax-chip",
            "code-mode-chip",
            "model-chip",
        ] {
            assert!(inside(bounds(cx, id), controls), "{id} under the composer");
        }
        assert!(bounds(cx, "agent-chip").origin.x < bounds(cx, "model-chip").origin.x);
        h.sent();
        click(cx, "model-chip");
        paint(cx);
        assert!(h.sent().iter().any(|c| matches!(c, Cmd::ListModels { .. })));
        let picker = bounds(cx, "picker");
        assert!(
            picker.origin.y + picker.size.height <= controls.origin.y,
            "opens upward, above the controls"
        );
        click(cx, "agent-chip");
        paint(cx);
        assert_eq!(h.root.read_with(cx, |r, _| r.picker), Some(Picker::Agent));
    }

    /// The Plan tab: its buttons on one row, fixed above the plan, which
    /// scrolls on its own.
    #[gpui::test]
    fn the_plan_tabs_buttons_are_one_row_and_stay_while_the_plan_scrolls(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let text: String = (0..200).map(|i| format!("{i}. step {i}\n")).collect();
        let tree = json!({ "type": "panel", "title": "", "children": [
            { "type": "badges", "items": [{ "label": "Plan 1", "tone": "" }] },
            { "type": "button", "label": "Approve & run", "command": "approve", "tone": "primary" },
            { "type": "button", "label": "Approve & run (auto)", "command": "approve" },
            { "type": "button", "label": "Edit", "command": "edit" },
            { "type": "button", "label": "Send back", "command": "revise", "tone": "quiet" },
            { "type": "scroll", "id": "plan", "follow": "none", "children": [
                { "type": "panel", "title": "", "children": [{ "type": "markdown", "text": text }] }
            ] },
        ] });
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.switch_to("s", cx);
            root.apply(
                Update::Event(
                    "s".into(),
                    event(
                        1,
                        "ui.view.updated",
                        json!({ "plugin": "pdh.plan", "view": "plan", "region": "main",
                                "title": "Plan", "tree": tree }),
                    ),
                ),
                cx,
            );
            root.choose_main_tab(1);
        });
        paint(cx);
        let buttons = |cx: &mut VisualTestContext| {
            (0..4)
                .map(|i| {
                    cx.debug_bounds(Box::leak(format!("action-{i}").into_boxed_str()))
                        .expect("a plan button")
                })
                .collect::<Vec<_>>()
        };
        let before = buttons(cx);
        assert!(
            before
                .windows(2)
                .all(|w| w[0].origin.y == w[1].origin.y && w[0].origin.x < w[1].origin.x),
            "one row: {before:?}"
        );
        let region = cx
            .debug_bounds("view-scroll-plan")
            .expect("the plan scrolls on its own");
        assert!(
            region.origin.y > before[0].origin.y,
            "the buttons are above it"
        );
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: region.center(),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-400.))),
            ..Default::default()
        });
        paint(cx);
        let key = crate::panels::view_scroll_key("s", "pdh.plan", "plan", "plan");
        let scrolled = h.root.read_with(cx, |r, _| {
            f32::from(r.view_scroll.borrow()[&key].handle.offset().y)
        });
        assert!(scrolled < 0., "the plan scrolled: {scrolled}");
        assert_eq!(buttons(cx), before, "the buttons stay put");
    }

    #[gpui::test]
    fn tabs_are_chat_trajectory_plan_and_plan_needs_a_plan(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let view = |seq: u64, plugin: &str, title: &str, children: serde_json::Value| {
            event(
                seq,
                "ui.view.updated",
                json!({ "plugin": plugin, "view": "v", "region": "main", "title": title,
                        "tree": { "type": "panel", "title": title, "children": children } }),
            )
        };
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.apply(
                Update::Event(
                    "s".into(),
                    view(
                        1,
                        "pdh.plan",
                        "Plan",
                        json!([{ "type": "markdown", "text": "No plan yet." }]),
                    ),
                ),
                cx,
            );
            root.apply(
                Update::Event(
                    "s".into(),
                    view(
                        2,
                        "pdh.trajectory",
                        "Trajectory",
                        json!([{ "type": "text", "text": "steps" }]),
                    ),
                ),
                cx,
            );
        });
        paint(cx);
        let titles = |cx: &mut VisualTestContext| {
            h.root.read_with(cx, |r, _| {
                r.main_views().into_iter().map(|v| v.2).collect::<Vec<_>>()
            })
        };
        assert_eq!(titles(cx), ["Trajectory"], "no plan, no Plan tab");
        assert!(cx.debug_bounds("main-tab-2").is_none());
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Event(
                    "s".into(),
                    view(
                        3,
                        "pdh.plan",
                        "Plan",
                        json!([
                        { "type": "text", "text": "Plan 1" },
                        { "type": "button", "label": "Approve & run", "command": "approve" },
                        { "type": "markdown", "text": "1. do it" }]),
                    ),
                ),
                cx,
            );
        });
        paint(cx);
        assert_eq!(titles(cx), ["Trajectory", "Plan"]);
        let (chat, trajectory, plan) = (
            bounds(cx, "main-tab-0"),
            bounds(cx, "main-tab-1"),
            bounds(cx, "main-tab-2"),
        );
        assert!(chat.origin.x < trajectory.origin.x && trajectory.origin.x < plan.origin.x);
        cx.simulate_click(plan.center(), Modifiers::none());
        assert_eq!(
            h.root.read_with(cx, |r, _| r.main_chosen()),
            Some(("pdh.plan".into(), "v".into()))
        );
        // The plan goes: the tab goes, and Chat shows.
        h.root.update(cx, |root, cx| {
            root.apply(
                Update::Event(
                    "s".into(),
                    view(
                        4,
                        "pdh.plan",
                        "Plan",
                        json!([{ "type": "markdown", "text": "No plan yet." }]),
                    ),
                ),
                cx,
            );
        });
        paint(cx);
        assert_eq!(h.root.read_with(cx, |r, _| r.main_chosen()), None);
        assert!(cx.debug_bounds("transcript").is_some());
    }

    #[gpui::test]
    fn one_side_panel_holds_pipelines_the_terminal_and_right_views(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        let view = |seq: u64, plugin: &str, region: &str, title: &str| {
            event(
                seq,
                "ui.view.updated",
                json!({ "plugin": plugin, "view": "v", "region": region, "title": title,
                        "tree": { "type": "panel", "title": title, "children": [{ "type": "text", "text": title }] } }),
            )
        };
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.apply(
                Update::Event("s".into(), view(1, "x.cost", "right", "Cost")),
                cx,
            );
            root.current = Some("s".into());
            // Global views come from the daemon's global host (ADR 0038).
            root.apply(Update::Global("g".into()), cx);
            root.apply(
                Update::Event("g".into(), view(1, "pdh.pipeline", "global", "Pipelines")),
                cx,
            );
            // The task list is a page (ADR 0037), never a tab.
            root.apply(
                Update::Event("g".into(), view(2, "pdh.tasks", "global", "Tasks")),
                cx,
            );
        });
        paint(cx);
        assert!(
            cx.debug_bounds("side-panel").is_none(),
            "closed until asked"
        );
        // ◧ opens it on its first tab: Pipelines.
        click(cx, "toggle-panels");
        paint(cx);
        let side = bounds(cx, "side-panel");
        let area = bounds(cx, "session-area");
        assert!(
            side.origin.x >= area.origin.x + area.size.width,
            "right of the session"
        );
        assert!(cx.debug_bounds("global-panel").is_some());
        // The terminal joins it as a tab, between Pipelines and the right views.
        click(cx, "toggle-terminal");
        paint(cx);
        assert!(cx.debug_bounds("terminal-panel").is_some());
        let tabs: Vec<String> = h
            .root
            .read_with(cx, |r, _| r.side_tabs().into_iter().map(|t| t.1).collect());
        assert_eq!(tabs, ["Pipelines", "Terminal", "Cost"]);
        click(cx, "side-tab-2");
        paint(cx);
        assert!(cx.debug_bounds("panels").is_some(), "the Cost view");
        assert!(!h.root.read_with(cx, |r, _| r.terminal_shown()));
        assert_eq!(
            GuiState::load(&h.home).side_tab.as_deref(),
            Some("x.cost/v"),
            "the tab is remembered"
        );
        // The sidebar's Tasks opens the centre page; the panel stays.
        click(cx, "open-tasks");
        paint(cx);
        assert!(cx.debug_bounds("tasks-page").is_some());
        assert!(h.root.read_with(cx, |r, _| r.side_shown()));
        // ✕ closes it.
        click(cx, "side-close");
        paint(cx);
        assert!(!h.root.read_with(cx, |r, _| r.ui.panels_open));
    }

    #[gpui::test]
    fn a_sliding_panel_overlays_the_session_until_it_lands(cx: &mut TestAppContext) {
        let (h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            // Real transitions for this test.
            root.motions = crate::layout::Motions::new(root.ui.sidebar_open, false);
        });
        paint(cx);
        let before = bounds(cx, "session-area");
        h.root.update(cx, |root, cx| {
            root.ui.terminal_open = true;
            root.show_side_tab(crate::layout::TERMINAL_TAB);
            cx.notify();
        });
        paint(cx);
        assert!(
            h.root
                .read_with(cx, |r, _| r.motions.side.moving(Instant::now())),
            "it slides"
        );
        assert!(
            cx.debug_bounds("side-panel").is_some(),
            "drawn while it slides"
        );
        assert_eq!(
            bounds(cx, "session-area").size.width,
            before.size.width,
            "an overlay: the session keeps its width"
        );
    }

    /// The connection light: red disconnected, yellow when slow or a new
    /// build waits, green otherwise; its popover shows the daemon and
    /// restarts it.
    #[gpui::test]
    fn the_connection_light_shows_health_and_restarts_the_daemon(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let status = proto::DaemonStatus {
            pid: 42,
            version: "0.1.0".into(),
            protocol: proto::PROTOCOL_VERSION,
            binary_hash: None,
            binary: None,
            started: "2026-11-22T10:00:00Z".into(),
            upgraded_from: None,
            upgrading: false,
            sessions: 3,
        };
        h.root.update(cx, |r, cx| {
            r.apply(Update::Disconnected("connection lost".into()), cx);
            assert_eq!(r.health().0, Health::Down);
            r.apply(Update::Connected("0.1.0".into()), cx);
            assert_eq!(r.health().0, Health::Warn, "no details yet");
            r.apply(Update::DaemonStatus(status.clone()), cx);
            r.apply(Update::Latency(40), cx);
            assert_eq!(r.health(), (Health::Ok, vec![]));
            r.apply(Update::Latency(SLOW_MS + 1), cx);
            assert_eq!(r.health().0, Health::Warn);
            r.apply(Update::Latency(40), cx);
        });
        paint(cx);
        h.sent();
        let light = cx.debug_bounds("daemon-light").expect("the light");
        cx.simulate_click(light.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::DaemonInfo));
        paint(cx);
        assert!(cx.debug_bounds("daemon-popover").is_some());
        let restart = cx.debug_bounds("daemon-restart").expect("Restart");
        cx.simulate_click(restart.center(), Modifiers::none());
        assert!(h.sent().contains(&Cmd::RestartDaemon));
        assert!(!h.root.read_with(cx, |r, _| r.daemon_open));
    }

    fn workspace(name: &str, path: &str) -> proto::WorkspaceInfo {
        proto::WorkspaceInfo {
            name: name.into(),
            path: path.into(),
            added: "2026-01-01T00:00:00Z".into(),
            sessions: 0,
            active: 0,
        }
    }

    /// ADR 0039: the sidebar has a section per workspace, empty ones too,
    /// and Other for sessions in no listed folder.
    #[gpui::test]
    fn workspace_sections_render_per_workspace(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let mut elsewhere = session("o");
        elsewhere.workspace = Some("/tmp/elsewhere".into());
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s"), elsewhere]), cx);
            root.apply(
                Update::Workspaces(vec![
                    workspace("sample", "/tmp/sample-repo"),
                    workspace("empty", "/tmp/empty-ws"),
                ]),
                cx,
            );
        });
        paint(cx);
        assert!(cx.debug_bounds("workspace-sample").is_some());
        assert!(
            cx.debug_bounds("workspace-empty").is_some(),
            "empty ones too"
        );
        assert!(cx.debug_bounds("workspace-Other").is_some());
        assert!(cx.debug_bounds("section-sessions").is_some());
        h.sent();
    }

    /// A workspace's + opens the New session dialog on its folder.
    #[gpui::test]
    fn workspace_plus_opens_new_session_on_its_folder(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.apply(
                Update::Workspaces(vec![workspace("sample", "/tmp/sample-repo")]),
                cx,
            );
        });
        paint(cx);
        let plus = cx
            .debug_bounds("workspace-new-sample")
            .expect("the workspace's +");
        cx.simulate_click(plus.center(), Modifiers::none());
        let folder = h.root.read_with(cx, |r, cx| {
            r.dialog
                .as_ref()
                .map(|d| d.workspace.read(cx).text().to_owned())
        });
        assert_eq!(folder.as_deref(), Some("/tmp/sample-repo"));
        h.sent();
    }

    /// The New workspace dialog's name follows the folder's directory name
    /// until typed in; Add needs an existing folder.
    #[gpui::test]
    fn workspace_dialog_names_itself_after_the_folder(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        let dir = h.home.join("my-project");
        std::fs::create_dir_all(&dir).unwrap();
        h.root
            .update_in(cx, |r, window, cx| r.open_new_workspace(window, cx));
        paint(cx);
        assert!(cx.debug_bounds("new-workspace-dialog").is_some());
        assert!(h.sent().contains(&Cmd::ListWorkspaces));
        let text = |h: &Harness, cx: &mut VisualTestContext| {
            h.root.read_with(cx, |r, cx| {
                r.ws_dialog.as_ref().map(|d| {
                    (
                        d.folder.read(cx).text().to_owned(),
                        d.name.read(cx).text().to_owned(),
                        d.add(cx),
                    )
                })
            })
        };
        let set_folder = |h: &Harness, cx: &mut VisualTestContext, t: &str| {
            h.root.update(cx, |r, cx| {
                if let Some(d) = r.ws_dialog.as_ref() {
                    d.folder.update(cx, |i, cx| i.set_text(t, cx));
                }
            });
        };
        set_folder(&h, cx, "/no/such/place");
        let (_, name, add) = text(&h, cx).unwrap();
        assert_eq!(name, "place");
        assert!(add.is_none(), "Add needs an existing folder");
        set_folder(&h, cx, &dir.display().to_string());
        let (_, name, add) = text(&h, cx).unwrap();
        assert_eq!(name, "my-project");
        assert!(matches!(add, Some(Cmd::AddWorkspace { .. })));
        // A typed name sticks.
        h.root.update(cx, |r, cx| {
            if let Some(d) = r.ws_dialog.as_ref() {
                d.name.update(cx, |i, cx| i.set_text("mine", cx));
            }
        });
        set_folder(&h, cx, "/no/such/other");
        assert_eq!(text(&h, cx).unwrap().1, "mine");
        set_folder(&h, cx, &dir.display().to_string());
        h.root
            .update_in(cx, |r, window, cx| r.add_workspace(window, cx));
        let sent = h.sent();
        assert!(sent.iter().any(|c| matches!(
            c,
            Cmd::AddWorkspace { name: Some(n), .. } if n == "mine"
        )));
        assert!(h.root.read_with(cx, |r, _| r.ws_dialog.is_none()));
    }

    /// Folding a workspace hides its rows (and remembers it).
    #[gpui::test]
    fn workspace_folding_hides_its_rows(cx: &mut TestAppContext) {
        let (mut h, cx) = open(cx);
        h.root.update(cx, |root, cx| {
            root.apply(Update::Sessions(vec![session("s")]), cx);
            root.apply(
                Update::Workspaces(vec![
                    workspace("sample", "/tmp/sample-repo"),
                    workspace("later", "/tmp/later"),
                ]),
                cx,
            );
        });
        paint(cx);
        assert!(cx.debug_bounds("session-s").is_some());
        // The next workspace's header moves up by the folded rows' height.
        let below =
            |cx: &mut VisualTestContext| cx.debug_bounds("workspace-later").unwrap().origin.y;
        let open_y = below(cx);
        let head = cx.debug_bounds("workspace-sample").expect("sub-header");
        cx.simulate_click(head.center(), Modifiers::none());
        paint(cx);
        assert!(h.root.read_with(cx, |r, _| {
            r.ui.collapsed_workspaces
                .contains(std::path::Path::new("/tmp/sample-repo"))
        }));
        assert!(below(cx) < open_y, "folded rows take no room");
        cx.simulate_click(head.center(), Modifiers::none());
        paint(cx);
        assert_eq!(below(cx), open_y);
        h.sent();
    }
}
