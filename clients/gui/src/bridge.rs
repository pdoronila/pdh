//! The daemon connection, on its own tokio runtime thread. The GPUI side
//! sends [`Cmd`]s and receives [`Update`]s over tokio channels (which work
//! from any executor). The window decides what to attach; this only talks.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use pdh_client::pdh_protocol::{self as proto, Event, Notice};
use pdh_client::{Client, ClientError, Endpoint};
use serde_json::Value;
use tokio::sync::mpsc;

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// workspace.list (ADR 0039).
    ListWorkspaces,
    AddWorkspace {
        path: PathBuf,
        name: Option<String>,
    },
    RenameWorkspace {
        path: PathBuf,
        name: String,
    },
    RemoveWorkspace {
        path: PathBuf,
    },
    /// Attach from `from_seq`; `profile` grants the env a stopped session
    /// needs to resume.
    Attach {
        session: String,
        profile: Option<PathBuf>,
        from_seq: u64,
    },
    Submit {
        session: String,
        text: String,
        images: Vec<proto::Image>,
        /// While a turn runs: steer into it or queue (ADR 0021).
        when: Option<proto::When>,
    },
    /// The Settings page (ADR 0024).
    SettingsGet,
    /// A key for the keychain (its Debug never shows the value).
    SettingsCredential(proto::SettingsCredential),
    SettingsPlugin {
        slot: String,
        enabled: bool,
    },
    SettingsPatch {
        name: String,
        on: bool,
    },
    SettingsBudgets(Value),
    SettingsGeneral(Value),
    /// Probe one CLI again.
    SettingsCheck(String),
    /// List a provider's models with its saved key.
    SettingsTest(String),
    SettingsCustomProvider(proto::SettingsCustomProvider),
    /// `daemon.info` again (opening the connection light's popover).
    DaemonInfo,
    /// `spend.summary` now (opening the spend popup; ADR 0034).
    Spend,
    /// The header's mode for every session (ask or auto): the default for
    /// new ones; open ones switch when idle.
    DefaultMode(String),
    /// Stops the daemon; the bridge reconnects, which starts a new one.
    RestartDaemon,
    /// A provider's whole model list (`models:<provider>` result).
    SettingsModels(String),
    SettingsPick {
        ids: Vec<String>,
        on: bool,
    },
    /// Runs `cmd` in a new terminal tab of `session` (a CLI's login).
    TerminalRun {
        session: String,
        cmd: String,
    },
    /// Re-reads every listed session's profile (Settings' "Apply to open
    /// sessions").
    RefreshAll(Vec<String>),
    /// Opens the main session (ADR 0023), creating it on first use with
    /// `profile` (the listed `main` profile, if the window knows it).
    OpenMain {
        profile: Option<PathBuf>,
    },
    /// Starts a fresh main session (`session.main.new`): the current one
    /// moves to the Archive with a handoff. Answers [`Update::Main`].
    NewMain {
        profile: Option<PathBuf>,
    },
    /// Finds the daemon's global host (ADR 0038, `session.global`): it
    /// answers [`Update::Global`].
    FindGlobal,
    /// Attaches the global host from `from_seq` (only that: it has no
    /// settings or terminals).
    AttachGlobal {
        session: String,
        from_seq: u64,
    },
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
    UiCommand {
        session: String,
        plugin: String,
        command: String,
        args: serde_json::Value,
    },
    /// A capture drawn (`result`: `{png, width, height, steps}`) or why
    /// not (ADR 0042, previews layer 3).
    UiCaptureDone {
        request_id: String,
        result: Result<Value, String>,
    },
    /// A view's patch didn't apply: ask for it whole (ADR 0042).
    UiResync {
        session: String,
        plugin: String,
        view: String,
    },
    Create {
        profile: PathBuf,
        workspace: PathBuf,
        agent: Option<String>,
        title: Option<String>,
        /// Profile patches, applied in this order.
        patches: Vec<PathBuf>,
        /// Codemax (ADR 0025); `None` takes Settings' default.
        codemax: Option<bool>,
        /// Code mode (ADR 0030); `None` takes Settings' default.
        code_mode: Option<bool>,
    },
    /// Stop the session and remove it (and its subagents) from disk.
    Delete(String),
    /// Archive a session (ADR 0036): it leaves the list, stays on disk.
    Archive(String),
    /// Bring an archived session back to the list.
    Unarchive(String),
    /// The archived sessions matching `query` (all for an empty one).
    ArchivedList {
        query: String,
    },
    /// An archived session's events, folded, to read without resuming it.
    ReadArchived(String),
    /// A session's compact log, folded before it is attached (or read
    /// ahead in the background): the chat draws without waiting for the
    /// attach's replay.
    Peek(String),
    Rename {
        session: String,
        title: String,
    },
    ListProfiles {
        workspace: Option<PathBuf>,
    },
    ListAgents {
        session: Option<String>,
    },
    ListModels {
        session: String,
    },
    SetAgent {
        session: String,
        name: String,
    },
    /// `session.configure`: a mode, a patch to toggle, or a refresh.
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
    /// `session.mode_submit`: set the mode, then send `text`, as one step
    /// (approving a plan). Falls back to Configure then Submit on daemons
    /// without it; the text is sent only once the mode is set.
    ModeSubmit {
        session: String,
        mode: String,
        text: String,
    },
    SetModel {
        session: String,
        provider: String,
        model: Option<String>,
    },
    Fork {
        session: String,
        turn: u64,
    },
    ListCommands {
        session: String,
    },
    RunCommand {
        session: String,
        name: String,
        args: String,
        context: serde_json::Value,
    },
    Complete {
        session: String,
        prefix: String,
        query: String,
    },
    /// `terminal.open`: a new shell tab in the session, sized for the panel.
    TerminalOpen {
        session: String,
        cols: Option<u16>,
        rows: Option<u16>,
    },
    /// Keystrokes (or a paste) for a tab, typed by the person (`user`).
    /// Sent in order: the bridge does not reorder input.
    TerminalInput {
        session: String,
        tab: String,
        data: String,
    },
    TerminalResize {
        session: String,
        tab: String,
        cols: u16,
        rows: u16,
    },
    TerminalClose {
        session: String,
        tab: String,
    },
    /// `terminal.list`: the session's live tabs (also sent after attaching).
    TerminalList {
        session: String,
    },
}

#[derive(Debug, Clone)]
pub enum Update {
    Connected(String),
    /// The running daemon's executable (from `daemon.info`).
    DaemonBinary(std::path::PathBuf),
    /// What `daemon.info` says (the connection light's popover).
    DaemonStatus(proto::DaemonStatus),
    /// How long the last session-list poll took, in ms (the light's health).
    Latency(u64),
    /// `spend.summary`, or why it failed (a daemon without the method).
    Spend(Result<proto::SpendSummary, String>),
    Disconnected(String),
    Sessions(Vec<proto::SessionInfo>),
    Event(String, Box<Event>),
    Created(String),
    /// `session.archived` answered (for the query it was asked with).
    Archived {
        query: String,
        list: Vec<proto::ArchivedSession>,
    },
    /// An archived session's compact log, to show read-only.
    ArchivedEvents {
        session: String,
        events: Vec<Event>,
    },
    /// A [`Cmd::Peek`]'s answer: the session's compact log so far.
    Peeked {
        session: String,
        events: Vec<Event>,
    },
    /// A [`Cmd::Peek`] failed (no banner: the attach that follows shows
    /// what is wrong).
    PeekFailed {
        session: String,
    },
    /// `session.unarchive` succeeded: the session is listed again.
    Unarchived(String),
    /// The main session's id (`session.main`).
    Main(String),
    /// The global host's id (`session.global`, ADR 0038).
    Global(String),
    /// `session.global` failed: why (the Tasks page shows it, and looks
    /// the host up again on its Retry or when it opens).
    GlobalFailed(String),
    /// `AttachGlobal` answered: `Ok` attached, `Err` why it failed (the
    /// window retries and shows the reason meanwhile).
    GlobalAttached {
        session: String,
        result: Result<(), String>,
    },
    /// The Settings page as the daemon sees it.
    SettingsPage(Value),
    /// One check or test's answer: `("cli:claude" | "test:openrouter", …)`.
    SettingsResult(String, Value),
    Status(String),
    /// Something went wrong that a person must see: the note banner above
    /// the composer (like a command's `{note}`), not just the status line.
    Note(String),
    /// A session's settings as `session.configure` answered them (the mode
    /// chip updates before `session.settings.changed` arrives).
    Settings {
        session: String,
        settings: serde_json::Value,
    },
    /// `text` was sent as a turn by a [`Cmd::ModeSubmit`]: the composer
    /// can let go of it.
    Submitted {
        session: String,
        text: String,
    },
    Profiles(Vec<proto::ProfileInfo>),
    /// The remembered workspaces (ADR 0039).
    Workspaces(Vec<proto::WorkspaceInfo>),
    Agents(Vec<proto::AgentInfo>),
    /// `provider/model` ids.
    Models(Vec<String>),
    /// A fork was created (its id).
    Forked(String),
    Commands {
        session: String,
        list: Vec<proto::CommandInfo>,
    },
    /// What a command asks the client to do (`{submit}`, `{insert}`,
    /// `{note}` or `{action}`).
    CommandResult(serde_json::Value),
    Completions {
        query: String,
        list: Vec<proto::Completion>,
    },
    /// `terminal.list` answered: the session's tabs as the daemon has them.
    TerminalTabs {
        session: String,
        tabs: Vec<serde_json::Value>,
    },
    /// `terminal.open` answered with the new tab's id.
    TerminalOpened {
        session: String,
        tab: String,
    },
    /// A `terminal.*` call failed (e.g. no `terminal` slot in the profile):
    /// shown in the terminal panel.
    TerminalError {
        session: String,
        message: String,
    },
    /// A `terminal.*` call reached the daemon before the session was
    /// loaded (its attach still on the way, or failed): asked again after
    /// the attach, nothing to show.
    TerminalNotRunning {
        session: String,
    },
    /// `session.attach` failed: the window forgets it (so a click retries)
    /// and shows `reason`.
    AttachFailed {
        session: String,
        reason: String,
    },
    /// `session.attach` answered for `session`.
    Attached(String),
    /// The daemon asks for a view drawn and captured (`ui.capture`).
    Capture {
        request_id: String,
        request: Value,
    },
}

pub fn start(endpoint: Endpoint) -> (mpsc::UnboundedSender<Cmd>, mpsc::UnboundedReceiver<Update>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (up_tx, up_rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                let _ = up_tx.send(Update::Disconnected(format!("tokio: {e}")));
                return;
            }
        };
        runtime.block_on(run(endpoint, cmd_rx, up_tx));
    });
    (cmd_tx, up_rx)
}

async fn run(
    endpoint: Endpoint,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
    up: mpsc::UnboundedSender<Update>,
) {
    // Set while Restart stops the daemon: reconnecting then would start a
    // new daemon while the old one still closes its sessions.
    let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
    loop {
        while stopping.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let (client, mut notices) = match pdh_client::connect_or_start(&endpoint).await {
            Ok(c) => c,
            Err(e) => {
                let _ = up.send(Update::Disconnected(e.to_string()));
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        let client = Arc::new(client);
        let _ = up.send(Update::Connected(client.info.daemon_version.clone()));
        // Previews may ask this window to draw and capture views (ADR 0042).
        {
            let client = Arc::clone(&client);
            tokio::spawn(async move {
                let _ = client.call(proto::UiCaptureServe { on: true }).await;
            });
        }
        // On its own: the first session list must not wait for it.
        let info_task = {
            let (client, up) = (Arc::clone(&client), up.clone());
            tokio::spawn(async move {
                if let Ok(info) = client.call(proto::DaemonInfo {}).await {
                    if let Some(binary) = info.binary.clone() {
                        let _ = up.send(Update::DaemonBinary(binary));
                    }
                    let _ = up.send(Update::DaemonStatus(info));
                }
            })
        };
        // The session list is polled in its own task: this loop carries
        // keystrokes and their echoes, which must never wait for it.
        let (lost_tx, mut lost) = tokio::sync::oneshot::channel::<()>();
        let poller = {
            let client = Arc::clone(&client);
            let up = up.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(1500));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let mut n: u64 = 0;
                // Workspaces change rarely: fetched on the first poll, then
                // every WORKSPACES_EVERY polls, or when a session sits in a
                // folder no known workspace covers (a new one). Adding,
                // renaming, removing and creating refresh them on their own.
                let mut ws_polls = WORKSPACES_EVERY;
                let mut known: Vec<PathBuf> = Vec::new();
                let mut seen_unmatched = std::collections::BTreeSet::new();
                loop {
                    tick.tick().await;
                    // Spend every 30 s, on its own: the first read of a
                    // big home takes a while.
                    if n.is_multiple_of(SPEND_EVERY) {
                        let (client, up) = (Arc::clone(&client), up.clone());
                        tokio::spawn(async move { spend(&client, &up).await });
                    }
                    n += 1;
                    let asked = std::time::Instant::now();
                    // The first poll asks for both lists at once: the
                    // sidebar needs both.
                    let first = if n == 1 {
                        let (list, ws) = tokio::join!(
                            client.call(proto::SessionList {}),
                            client.call(proto::WorkspaceList {})
                        );
                        if let Ok(ws) = ws {
                            if let Ok(list) = &list {
                                known = ws.iter().map(|w| w.path.clone()).collect();
                                seen_unmatched = unmatched_folders(list, &known);
                                ws_polls = 0;
                            }
                            let _ = up.send(Update::Workspaces(ws));
                        }
                        Some(list)
                    } else {
                        None
                    };
                    let answer = match first {
                        Some(list) => list,
                        None => client.call(proto::SessionList {}).await,
                    };
                    match answer {
                        Ok(list) => {
                            let ms = u64::try_from(asked.elapsed().as_millis()).unwrap_or(u64::MAX);
                            let _ = up.send(Update::Latency(ms));
                            ws_polls += 1;
                            let unmatched = unmatched_folders(&list, &known);
                            let due = ws_polls >= WORKSPACES_EVERY
                                || !unmatched.is_subset(&seen_unmatched);
                            if due {
                                // Also on failure: retry at the normal cadence.
                                ws_polls = 0;
                                if let Ok(ws) = client.call(proto::WorkspaceList {}).await {
                                    known = ws.iter().map(|w| w.path.clone()).collect();
                                    seen_unmatched = unmatched_folders(&list, &known);
                                    let _ = up.send(Update::Workspaces(ws));
                                } else {
                                    seen_unmatched = unmatched;
                                }
                            }
                            let _ = up.send(Update::Sessions(list));
                        }
                        Err(_) => {
                            let _ = lost_tx.send(());
                            return;
                        }
                    }
                }
            })
        };
        loop {
            tokio::select! {
                _ = &mut lost => break,
                notice = notices.recv() => match notice {
                    Some(Notice::Event { session_id, event }) => {
                        let _ = up.send(Update::Event(session_id, event));
                    }
                    Some(Notice::UiCapture { request_id, request }) => {
                        let _ = up.send(Update::Capture { request_id, request });
                    }
                    Some(_) => {}
                    None => break,
                },
                cmd = cmds.recv() => {
                    let Some(cmd) = cmd else { return };
                    if matches!(cmd, Cmd::RestartDaemon) {
                        // Stop it; this loop sees the connection go and
                        // starts a new daemon (clients start it on demand).
                        let bin = endpoint.pdh_bin.clone().unwrap_or_else(|| "pdh".into());
                        let up = up.clone();
                        let stopping = Arc::clone(&stopping);
                        stopping.store(true, std::sync::atomic::Ordering::SeqCst);
                        tokio::task::spawn_blocking(move || {
                            let _ = up.send(Update::Status("restarting the daemon…".into()));
                            let out = std::process::Command::new(&bin)
                                .args(["daemon", "stop"])
                                .output();
                            if let Err(e) = out.as_ref().map_err(ToString::to_string).and_then(|o| {
                                if o.status.success() {
                                    Ok(())
                                } else {
                                    Err(String::from_utf8_lossy(&o.stderr).trim().to_owned())
                                }
                            }) {
                                let _ = up.send(Update::Note(format!("The daemon did not stop: {e}")));
                            }
                            stopping.store(false, std::sync::atomic::Ordering::SeqCst);
                        });
                        continue;
                    }
                    // Settings changes finish before later commands start:
                    // approving a plan is "mode, then send the plan".
                    // Keystrokes must reach the shell in the order typed.
                    if matches!(
                        cmd,
                        Cmd::Configure { .. } | Cmd::ModeSubmit { .. } | Cmd::TerminalInput { .. }
                    ) {
                        perform(&client, cmd, &up).await;
                        continue;
                    }
                    let client = Arc::clone(&client);
                    let up = up.clone();
                    tokio::spawn(async move { perform(&client, cmd, &up).await });
                }
            }
        }
        poller.abort();
        info_task.abort();
        let _ = up.send(Update::Disconnected("connection lost; reconnecting".into()));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Session-list polls (1.5 s each) between spend polls.
const SPEND_EVERY: u64 = 20;

/// Session-list polls between workspace.list calls (30 s).
const WORKSPACES_EVERY: u64 = 20;

/// The folders of top-level sessions that no workspace in `known` covers.
/// A new one means the workspace list changed behind our back.
fn unmatched_folders(
    sessions: &[proto::SessionInfo],
    known: &[PathBuf],
) -> std::collections::BTreeSet<PathBuf> {
    let known: Vec<PathBuf> = known.iter().map(|p| proto::clean_path(p)).collect();
    sessions
        .iter()
        .filter(|s| s.parent.is_none())
        .filter(|s| !matches!(s.role.as_deref(), Some("main" | "global")))
        .filter_map(|s| s.workspace.as_deref())
        .map(proto::clean_path)
        .filter(|p| p.is_absolute() && !known.contains(p))
        .collect()
}

/// Asks for `spend.summary` and hands on the answer or why it failed.
async fn spend(client: &Client, up: &mpsc::UnboundedSender<Update>) {
    let answer = client
        .call(proto::SpendSummaryParams {})
        .await
        .map_err(|e| reason(&e));
    let _ = up.send(Update::Spend(answer));
}

/// Asks for workspace.list and hands on the answer.
async fn refresh_workspaces(client: &Client, up: &mpsc::UnboundedSender<Update>) {
    if let Ok(list) = client.call(proto::WorkspaceList {}).await {
        let _ = up.send(Update::Workspaces(list));
    }
}

async fn perform(client: &Client, cmd: Cmd, up: &mpsc::UnboundedSender<Update>) {
    let status = |s: String| {
        let _ = up.send(Update::Status(s));
    };
    // A failure a person must see: the banner, and the status line too.
    let note = |s: String| {
        let _ = up.send(Update::Status(first_line(&s)));
        let _ = up.send(Update::Note(s));
    };
    match cmd {
        Cmd::Attach {
            session,
            profile,
            from_seq,
        } => {
            let env = profile
                .as_deref()
                .map(pdh_client::granted_env)
                .unwrap_or_default();
            if let Err(e) = client
                .call(proto::SessionAttach {
                    session_id: session.clone(),
                    topics: Vec::new(),
                    from_seq: Some(from_seq),
                    compact: true,
                    env,
                })
                .await
            {
                // The window forgets the attach (a click retries it) and
                // shows why.
                let _ = up.send(Update::AttachFailed {
                    session,
                    reason: reason(&e),
                });
                return;
            }
            let _ = up.send(Update::Attached(session.clone()));
            // Its settings as they are now: a replay from a later seq would
            // miss the event that set them (the chips would read defaults).
            if let Ok(settings) = client
                .call(proto::SessionSettings {
                    session_id: session.clone(),
                })
                .await
            {
                let _ = up.send(Update::Settings {
                    session: session.clone(),
                    settings,
                });
            }
            // Which tabs are still alive: the replay may hold tabs of a
            // daemon that has since restarted.
            terminal_list(client, session, up).await;
        }
        Cmd::TerminalList { session } => terminal_list(client, session, up).await,
        Cmd::TerminalOpen {
            session,
            cols,
            rows,
        } => match pdh_client::terminal::open(client, &session, None, cols, rows).await {
            Ok(v) => {
                if let Some(tab) = v["tab"].as_str() {
                    let _ = up.send(Update::TerminalOpened {
                        session,
                        tab: tab.to_owned(),
                    });
                }
            }
            Err(e) => terminal_failed(up, session, "opening a terminal", &e),
        },
        Cmd::TerminalInput { session, tab, data } => {
            if let Err(e) =
                pdh_client::terminal::input(client, &session, &tab, &data, Some("user")).await
            {
                terminal_failed(up, session, "typing into the terminal", &e);
            }
        }
        Cmd::TerminalResize {
            session,
            tab,
            cols,
            rows,
        } => {
            if let Err(e) = pdh_client::terminal::resize(client, &session, &tab, cols, rows).await {
                terminal_failed(up, session, "resizing the terminal", &e);
            }
        }
        Cmd::TerminalClose { session, tab } => {
            if let Err(e) = pdh_client::terminal::close(client, &session, &tab).await {
                terminal_failed(up, session, "closing the terminal", &e);
            }
        }
        Cmd::Submit {
            session,
            text,
            images,
            when,
        } => {
            if let Err(e) = client
                .call(proto::TurnSubmit {
                    session_id: session,
                    text,
                    images,
                    when,
                })
                .await
            {
                note(format!("Your message was not sent: {}", reason(&e)));
            }
        }
        Cmd::Unqueue { session, id, send } => {
            if let Err(e) = client
                .call(proto::TurnUnqueue {
                    session_id: session,
                    id,
                    send,
                })
                .await
            {
                note(format!("The queued message was not sent: {}", reason(&e)));
            }
        }
        Cmd::Approve {
            session,
            call_id,
            approved,
            stop,
        } => {
            if let Err(e) = client
                .call(proto::ApprovalRespond {
                    session_id: session,
                    call_id,
                    approved,
                    stop,
                })
                .await
            {
                status(format!("approval failed: {e}"));
            }
        }
        Cmd::Cancel(session) => {
            if let Err(e) = client
                .call(proto::TurnCancel {
                    session_id: session,
                })
                .await
            {
                status(format!("stop failed: {e}"));
            }
        }
        Cmd::UiResync {
            session,
            plugin,
            view,
        } => {
            // A failure leaves the view as it is; the next patch that
            // doesn't fit asks again.
            let _ = client
                .call(proto::UiResync {
                    session_id: session,
                    plugin,
                    view,
                })
                .await;
        }
        Cmd::UiCaptureDone { request_id, result } => {
            let (result, error) = match result {
                Ok(v) => (v, None),
                Err(e) => (Value::Null, Some(e)),
            };
            let _ = client
                .call(proto::UiCaptureDone {
                    request_id,
                    result,
                    error,
                })
                .await;
        }
        Cmd::UiCommand {
            session,
            plugin,
            command,
            args,
        } => {
            match client
                .call(proto::UiCommand {
                    session_id: session,
                    plugin,
                    command: command.clone(),
                    args,
                })
                .await
            {
                // A button may ask for what a command can (ADR 0018).
                Ok(result) if pdh_client::sessions::is_command_result(&result) => {
                    let _ = up.send(Update::CommandResult(result));
                }
                Ok(result) if asks_for_nothing(&result) => {}
                Ok(result) => note(format!(
                    "This window doesn't understand what the `{command}` button answered \
                     (`{}`). {STALE_GUI}",
                    short(&result)
                )),
                Err(e) => note(format!("`{command}` failed: {}", reason(&e))),
            }
        }
        Cmd::SettingsGet => settings(client, proto::SettingsGet {}, up).await,
        Cmd::SettingsCredential(req) => settings(client, req, up).await,
        Cmd::SettingsCustomProvider(req) => settings(client, req, up).await,
        Cmd::SettingsPlugin { slot, enabled } => {
            settings(client, proto::SettingsPlugin { slot, enabled }, up).await
        }
        Cmd::SettingsPatch { name, on } => {
            settings(client, proto::SettingsPatch { name, on }, up).await
        }
        Cmd::SettingsBudgets(budgets) => {
            settings(client, proto::SettingsBudgets { budgets }, up).await
        }
        Cmd::SettingsGeneral(general) => {
            settings(client, proto::SettingsGeneral { general }, up).await
        }
        Cmd::SettingsCheck(cli) => {
            let key = format!("cli:{cli}");
            match client.call(proto::SettingsCheck { cli }).await {
                Ok(v) => {
                    let _ = up.send(Update::SettingsResult(key, v));
                }
                Err(e) => note(format!("The check failed: {}", reason(&e))),
            }
        }
        Cmd::SettingsTest(provider) => {
            let key = format!("test:{provider}");
            match client.call(proto::SettingsTest { provider }).await {
                Ok(v) => {
                    let _ = up.send(Update::SettingsResult(key, v));
                }
                Err(e) => note(format!("The test failed: {}", reason(&e))),
            }
        }
        Cmd::DefaultMode(mode) => {
            if let Err(e) = client
                .call(proto::SettingsGeneral {
                    general: serde_json::json!({ "default_mode": mode }),
                })
                .await
            {
                note(format!(
                    "Setting the mode for every session failed: {}",
                    reason(&e)
                ));
            }
        }
        Cmd::Spend => spend(client, up).await,
        Cmd::DaemonInfo => {
            if let Ok(info) = client.call(proto::DaemonInfo {}).await {
                let _ = up.send(Update::DaemonStatus(info));
            }
        }
        // Handled in the connection loop (it needs the endpoint).
        Cmd::RestartDaemon => {}
        Cmd::SettingsModels(provider) => {
            let key = format!("models:{provider}");
            match client.call(proto::SettingsModels { provider }).await {
                Ok(v) => {
                    let _ = up.send(Update::SettingsResult(key, v));
                }
                Err(e) => note(format!("Listing models failed: {}", reason(&e))),
            }
        }
        Cmd::SettingsPick { ids, on } => {
            settings(client, proto::SettingsPick { ids, on }, up).await
        }
        Cmd::TerminalRun { session, cmd } => {
            // An interactive login: don't wait for it to finish.
            let r = client
                .call(proto::TerminalRun {
                    session_id: session,
                    tab: None,
                    cmd,
                    idle_ms: Some(1_500),
                    timeout_s: Some(5),
                })
                .await;
            if let Err(e) = r {
                note(format!("The login could not start: {}", reason(&e)));
            }
        }
        Cmd::RefreshAll(ids) => {
            for session_id in ids {
                let _ = client
                    .call(proto::SessionConfigure {
                        session_id,
                        mode: None,
                        patches: None,
                        agent: None,
                        toggle_patch: None,
                        refresh: true,
                        codemax: None,
                        code_mode: None,
                    })
                    .await;
            }
            note("Open sessions now use the new settings.".into());
        }
        Cmd::FindGlobal => match client.call(proto::SessionGlobal {}).await {
            Ok(global) => {
                let _ = up.send(Update::Global(global.session_id));
            }
            // E.g. a daemon from before ADR 0038: the Tasks page says so.
            Err(e) => {
                let why = reason(&e);
                status(format!("no global task list: {why}"));
                let _ = up.send(Update::GlobalFailed(why));
            }
        },
        Cmd::AttachGlobal { session, from_seq } => {
            let result = client
                .call(proto::SessionAttach {
                    session_id: session.clone(),
                    topics: Vec::new(),
                    from_seq: Some(from_seq),
                    compact: true,
                    env: Default::default(),
                })
                .await
                .map(|_| ())
                .map_err(|e| reason(&e));
            if let Err(e) = &result {
                status(format!("attaching the global task list failed: {e}"));
            }
            let _ = up.send(Update::GlobalAttached { session, result });
        }
        Cmd::OpenMain { profile } => match client.call(proto::SessionMain { profile }).await {
            Ok(main) => {
                let _ = up.send(Update::Main(main.session_id));
            }
            Err(e) => note(format!("The main session could not start: {}", reason(&e))),
        },
        Cmd::NewMain { profile } => match client.call(proto::SessionMainNew { profile }).await {
            Ok(rotated) => {
                // The new one in the list (and the archived one gone) before
                // the window switches, so ◆ Main finds it.
                if let Ok(list) = client.call(proto::SessionList {}).await {
                    let _ = up.send(Update::Sessions(list));
                }
                let _ = up.send(Update::Main(rotated.session_id));
            }
            Err(e) => note(format!("No fresh main session: {}", reason(&e))),
        },
        Cmd::Create {
            profile,
            workspace,
            agent,
            title,
            patches,
            codemax,
            code_mode,
        } => {
            let env = pdh_client::granted_env(&profile);
            match client
                .call(proto::SessionCreate {
                    profile,
                    workspace,
                    env,
                    title,
                    patches,
                    safe: false,
                    agent,
                    codemax,
                    code_mode,
                })
                .await
            {
                Ok(c) => {
                    // Show it in the sidebar now, not on the next poll.
                    if let Ok(list) = client.call(proto::SessionList {}).await {
                        let _ = up.send(Update::Sessions(list));
                    }
                    let _ = up.send(Update::Created(c.session_id));
                    // The daemon may have added its folder as a workspace.
                    refresh_workspaces(client, up).await;
                }
                Err(e) => status(format!("could not start the session: {e}")),
            }
        }
        Cmd::Delete(session) => {
            match client
                .call(proto::SessionDelete {
                    session_id: session,
                })
                .await
            {
                Ok(true) => {
                    if let Ok(list) = client.call(proto::SessionList {}).await {
                        let _ = up.send(Update::Sessions(list));
                    }
                }
                Ok(false) => status("delete failed: no such session".into()),
                Err(e) => status(format!("delete failed: {e}")),
            }
        }
        Cmd::Archive(session) => match client
            .call(proto::SessionArchive {
                session_id: session,
            })
            .await
        {
            Ok(change) => {
                if let Ok(list) = client.call(proto::SessionList {}).await {
                    let _ = up.send(Update::Sessions(list));
                }
                status(format!("archived {} session(s)", change.sessions.len()));
            }
            Err(e) => note(format!("Not archived: {e}")),
        },
        Cmd::Unarchive(session) => match client
            .call(proto::SessionUnarchive {
                session_id: session.clone(),
            })
            .await
        {
            Ok(_) => {
                if let Ok(list) = client.call(proto::SessionList {}).await {
                    let _ = up.send(Update::Sessions(list));
                }
                let _ = up.send(Update::Unarchived(session));
            }
            Err(e) => note(format!("Not restored: {e}")),
        },
        Cmd::ArchivedList { query } => match client
            .call(proto::SessionArchivedList {
                query: Some(query.clone()).filter(|q| !q.trim().is_empty()),
                limit: None,
            })
            .await
        {
            Ok(list) => {
                let _ = up.send(Update::Archived { query, list });
            }
            Err(e) => status(format!("archive: {e}")),
        },
        Cmd::ReadArchived(session) => match client
            .call(proto::LogRead {
                session_id: session.clone(),
                from_seq: 0,
                limit: None,
                topics: Vec::new(),
                compact: true,
            })
            .await
        {
            Ok(page) => {
                let _ = up.send(Update::ArchivedEvents {
                    session,
                    events: page.events,
                });
            }
            Err(e) => note(format!("Could not read the session: {e}")),
        },
        Cmd::Peek(session) => match client
            .call(proto::LogRead {
                session_id: session.clone(),
                from_seq: 0,
                limit: None,
                topics: Vec::new(),
                compact: true,
            })
            .await
        {
            Ok(page) => {
                let _ = up.send(Update::Peeked {
                    session,
                    events: page.events,
                });
            }
            Err(_) => {
                let _ = up.send(Update::PeekFailed { session });
            }
        },
        Cmd::Rename { session, title } => {
            match client
                .call(proto::SessionRename {
                    session_id: session,
                    title,
                })
                .await
            {
                Ok(true) => {
                    if let Ok(list) = client.call(proto::SessionList {}).await {
                        let _ = up.send(Update::Sessions(list));
                    }
                }
                Ok(false) => status("rename failed: no such session".into()),
                Err(e) => status(format!("rename failed: {e}")),
            }
        }
        Cmd::ListWorkspaces => refresh_workspaces(client, up).await,
        Cmd::AddWorkspace { path, name } => {
            match client.call(proto::WorkspaceAdd { path, name }).await {
                Ok(w) => {
                    status(format!("workspace {} added", w.name));
                    refresh_workspaces(client, up).await;
                }
                Err(e) => note(format!("Workspace not added: {e}")),
            }
        }
        Cmd::RenameWorkspace { path, name } => {
            match client.call(proto::WorkspaceRename { path, name }).await {
                Ok(_) => refresh_workspaces(client, up).await,
                Err(e) => note(format!("Workspace not renamed: {e}")),
            }
        }
        Cmd::RemoveWorkspace { path } => match client.call(proto::WorkspaceRemove { path }).await {
            Ok(_) => refresh_workspaces(client, up).await,
            Err(e) => note(format!("Workspace not removed: {e}")),
        },
        Cmd::ListProfiles { workspace } => {
            match client.call(proto::ProfileList { workspace }).await {
                Ok(list) => {
                    let _ = up.send(Update::Profiles(list));
                }
                Err(e) => status(format!("listing profiles failed: {e}")),
            }
        }
        Cmd::ListAgents { session } => {
            match client
                .call(proto::AgentList {
                    session_id: session,
                })
                .await
            {
                Ok(list) => {
                    let _ = up.send(Update::Agents(list));
                }
                Err(e) => status(format!("listing agents failed: {e}")),
            }
        }
        Cmd::ListModels { session } => {
            match client
                .call(proto::ModelList {
                    session_id: session,
                    refresh: false,
                })
                .await
            {
                Ok(list) => {
                    let ids = list
                        .iter()
                        .filter_map(|m| {
                            Some(format!(
                                "{}/{}",
                                m["provider"].as_str()?,
                                m["model"].as_str()?
                            ))
                        })
                        .collect();
                    let _ = up.send(Update::Models(ids));
                }
                Err(e) => status(format!("listing models failed: {e}")),
            }
        }
        Cmd::Configure {
            session,
            mode,
            toggle_patch,
            codemax,
            code_mode,
            refresh,
        } => match client
            .call(proto::SessionConfigure {
                session_id: session.clone(),
                mode,
                toggle_patch,
                codemax,
                code_mode,
                refresh,
                ..Default::default()
            })
            .await
        {
            Ok(settings) => settings_changed(up, session, settings),
            Err(e) => note(settings_failed(&e)),
        },
        Cmd::ModeSubmit {
            session,
            mode,
            text,
        } => {
            let call = proto::SessionModeSubmit {
                session_id: session.clone(),
                mode: mode.clone(),
                text: text.clone(),
            };
            match client.call(call).await {
                Ok(done) => {
                    settings_changed(up, session.clone(), done.settings);
                    let _ = up.send(Update::Submitted { session, text });
                }
                Err(ClientError::Rpc(e))
                    if e.is_unknown_method(<proto::SessionModeSubmit as proto::Method>::NAME) =>
                {
                    // An older daemon: the mode, and only then the text.
                    let configure = proto::SessionConfigure {
                        session_id: session.clone(),
                        mode: Some(mode),
                        ..Default::default()
                    };
                    match client.call(configure).await {
                        Ok(settings) => settings_changed(up, session.clone(), settings),
                        Err(e) => return note(mode_submit_failed(&e)),
                    }
                    let submit = proto::TurnSubmit {
                        session_id: session.clone(),
                        text: text.clone(),
                        images: Vec::new(),
                        when: None,
                    };
                    match client.call(submit).await {
                        Ok(_) => {
                            let _ = up.send(Update::Submitted { session, text });
                        }
                        Err(e) => note(mode_submit_failed(&e)),
                    }
                }
                Err(e) => note(mode_submit_failed(&e)),
            }
        }
        Cmd::SetAgent { session, name } => {
            if let Err(e) = client
                .call(proto::SessionAgent {
                    session_id: session,
                    name,
                })
                .await
            {
                status(format!("switching agent failed: {e}"));
            }
        }
        Cmd::Fork { session, turn } => {
            let profile = client
                .call(proto::SessionList {})
                .await
                .ok()
                .and_then(|l| l.into_iter().find(|s| s.session_id == session))
                .and_then(|s| s.profile);
            let env = profile
                .as_deref()
                .map(pdh_client::granted_env)
                .unwrap_or_default();
            match client
                .call(proto::SessionFork {
                    session_id: session,
                    turn,
                    env,
                })
                .await
            {
                Ok(c) => {
                    // Show it in the sidebar now, not on the next poll.
                    if let Ok(list) = client.call(proto::SessionList {}).await {
                        let _ = up.send(Update::Sessions(list));
                    }
                    let _ = up.send(Update::Forked(c.session_id));
                }
                Err(e) => status(format!("fork failed: {e}")),
            }
        }
        Cmd::ListCommands { session } => {
            match client
                .call(proto::CommandList {
                    session_id: session.clone(),
                })
                .await
            {
                Ok(list) => {
                    let _ = up.send(Update::Commands { session, list });
                }
                // A session without command plugins has no commands.
                Err(_) => {
                    let _ = up.send(Update::Commands {
                        session,
                        list: Vec::new(),
                    });
                }
            }
        }
        Cmd::RunCommand {
            session,
            name,
            args,
            context,
        } => {
            match client
                .call(proto::CommandRun {
                    session_id: session,
                    name: name.clone(),
                    args,
                    context,
                })
                .await
            {
                Ok(result) => {
                    let _ = up.send(Update::CommandResult(result));
                }
                Err(e) => note(format!("/{name} failed: {}", reason(&e))),
            }
        }
        Cmd::Complete {
            session,
            prefix,
            query,
        } => {
            if let Ok(list) = client
                .call(proto::CommandComplete {
                    session_id: session,
                    prefix,
                    query: query.clone(),
                })
                .await
            {
                let _ = up.send(Update::Completions { query, list });
            }
        }
        Cmd::SetModel {
            session,
            provider,
            model,
        } => {
            if let Err(e) = client
                .call(proto::SessionModel {
                    session_id: session,
                    provider,
                    model,
                })
                .await
            {
                status(format!("switching model failed: {e}"));
            }
        }
    }
}

async fn terminal_list(client: &Client, session: String, up: &mpsc::UnboundedSender<Update>) {
    match pdh_client::terminal::list(client, &session).await {
        Ok(v) => {
            let tabs = v.as_array().cloned().unwrap_or_default();
            let _ = up.send(Update::TerminalTabs { session, tabs });
        }
        Err(e) => terminal_failed(up, session, "listing terminals", &e),
    }
}

fn terminal_failed(
    up: &mpsc::UnboundedSender<Update>,
    session: String,
    doing: &str,
    e: &ClientError,
) {
    if matches!(e, ClientError::Rpc(r) if r.code == proto::code::NO_SUCH_SESSION) {
        let _ = up.send(Update::TerminalNotRunning { session });
        return;
    }
    let _ = up.send(Update::TerminalError {
        session,
        message: terminal_message(doing, e),
    });
}

/// What the terminal panel says when a call fails; a session without the
/// plugin gets a hint at the fix.
pub fn terminal_message(doing: &str, e: &ClientError) -> String {
    let why = reason(e);
    if why.contains("no terminal@1 provider") {
        format!(
            "No terminal in this session: its profile has no `terminal` slot \
             (add [[plugin]] slot = \"terminal\", native = \"terminal\"). ({why})"
        )
    } else {
        format!("{doing} failed: {why}")
    }
}

/// Said when this window gets something it can't carry out.
pub const STALE_GUI: &str = "pdh-gui may be older than the daemon: rebuild it \
    (`cargo build -p pdh-gui`) and restart.";

/// The daemon's message without the `daemon: ` prefix.
fn reason(e: &ClientError) -> String {
    match e {
        ClientError::Rpc(r) => r.message.clone(),
        other => other.to_string(),
    }
}

fn busy(e: &ClientError) -> bool {
    matches!(e, ClientError::Rpc(r) if r.code == proto::code::BUSY)
}

fn settings_failed(e: &ClientError) -> String {
    if busy(e) {
        "A turn is running, and settings change between turns: press Stop (or wait for it \
         to finish), then try again."
            .into()
    } else {
        format!("The settings didn't change: {}", reason(e))
    }
}

/// Why approving (mode, then send) failed; the text stays in the composer.
fn mode_submit_failed(e: &ClientError) -> String {
    if busy(e) {
        "A turn is running: press Stop, then approve again. Nothing was sent.".into()
    } else {
        format!(
            "Nothing was sent: {}. The text is still in the composer.",
            reason(e)
        )
    }
}

/// Raises the new settings (the mode chip) and says so in the status line.
fn settings_changed(up: &mpsc::UnboundedSender<Update>, session: String, s: serde_json::Value) {
    let _ = up.send(Update::Status(format!(
        "mode {} · {} patch(es)",
        s["mode"].as_str().unwrap_or("?"),
        s["patches"].as_array().map_or(0, Vec::len)
    )));
    let _ = up.send(Update::Settings {
        session,
        settings: s,
    });
}

/// A UI command answer that asks for nothing (`null`, `{}`, `[]`, a flag).
pub fn asks_for_nothing(v: &serde_json::Value) -> bool {
    use serde_json::Value;
    match v {
        Value::Object(o) => o.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::String(_) => false,
        Value::Null | Value::Bool(_) | Value::Number(_) => true,
    }
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or_default().to_owned()
}

/// A JSON value cut short for a message.
fn short(v: &serde_json::Value) -> String {
    let s = v.to_string();
    match s.char_indices().nth(80) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s,
    }
}

/// A settings call whose answer is the whole page.
async fn settings<M>(client: &Client, req: M, up: &mpsc::UnboundedSender<Update>)
where
    M: proto::Method<Result = Value> + Send,
{
    match client.call(req).await {
        Ok(page) => {
            let _ = up.send(Update::SettingsPage(page));
        }
        Err(e) => {
            let _ = up.send(Update::Note(format!("Settings: {}", reason(&e))));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn listed(id: &str, ws: &str, parent: Option<&str>, role: Option<&str>) -> proto::SessionInfo {
        serde_json::from_value(json!({
            "session_id": id, "workspace": ws, "state": "stopped", "turns": 0,
            "parent": parent, "role": role,
        }))
        .unwrap()
    }

    #[test]
    fn workspace_unmatched_folders_only_counts_new_top_level_folders() {
        let known = [PathBuf::from("/p/app")];
        let sessions = [
            listed("a", "/p/app/", None, None),
            listed("b", "/p/other/", None, None),
            listed("c", "/wt/sub", Some("a"), None),
            listed("d", "/home/main", None, Some("main")),
        ];
        let un = unmatched_folders(&sessions, &known);
        assert_eq!(un.len(), 1);
        assert!(un.contains(&PathBuf::from("/p/other")));
        assert!(unmatched_folders(&sessions[..1], &known).is_empty());
    }

    #[test]
    fn empty_answers_ask_for_nothing() {
        for v in [json!(null), json!({}), json!([]), json!(true), json!(1)] {
            assert!(asks_for_nothing(&v), "{v}");
        }
        for v in [json!({ "open_url": "x" }), json!([{ "x": 1 }]), json!("hi")] {
            assert!(!asks_for_nothing(&v), "{v}");
        }
    }

    #[test]
    fn failures_say_what_to_do() {
        let busy = ClientError::Rpc(proto::RpcError::new(proto::code::BUSY, "a turn is running"));
        assert!(mode_submit_failed(&busy).contains("press Stop, then approve again"));
        assert!(settings_failed(&busy).contains("press Stop"));
        let bad = ClientError::Rpc(proto::RpcError::new(proto::code::FAILED, "unknown mode"));
        let text = mode_submit_failed(&bad);
        assert!(text.contains("unknown mode") && text.contains("still in the composer"));
        assert_eq!(short(&json!("x".repeat(200))).chars().count(), 81);
    }

    #[test]
    fn a_session_without_the_terminal_plugin_says_how_to_add_it() {
        let e = ClientError::Rpc(proto::RpcError::new(
            proto::code::FAILED,
            "not ready: no terminal@1 provider",
        ));
        let text = terminal_message("opening a terminal", &e);
        assert!(text.contains("slot = \"terminal\""), "{text}");
        let e = ClientError::Rpc(proto::RpcError::new(proto::code::FAILED, "too many tabs"));
        assert_eq!(
            terminal_message("opening a terminal", &e),
            "opening a terminal failed: too many tabs"
        );
    }
}
