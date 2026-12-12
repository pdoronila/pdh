//! `pdh-tui`: the terminal UI, a client of the PDH daemon.
//!
//! It attaches to every live session, so approvals and finished turns in any
//! of them raise a notification. Killing it loses nothing: the daemon keeps
//! the sessions, and a restart re-attaches from the log.

/// False in a `no-web` build (mirrors `pdh_daemon::WEB_ENABLED`).
#[allow(dead_code)]
pub const WEB_ENABLED: bool = !cfg!(feature = "no-web");

mod app;
mod input;
mod native;
mod notify;
mod panels;
mod rex;
mod rex_osc;
#[cfg(test)]
mod tests;
mod ui;
mod vt;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
    Event as TermEvent, EventStream, KeyEventKind,
};
use crossterm::execute;
use futures_util::StreamExt;
use pdh_client::pdh_protocol::{self as proto, Notice};
use pdh_client::{Client, Endpoint, Notices, attach};
use ratatui::DefaultTerminal;

use crate::app::{Action, App, Pane, Tab};

const USAGE: &str = "usage: pdh tui [--pane sidebar|chat|log|daemon|settings|tasks|spend|automations | --pane view <id> [--global]] [--group <g> | --session <id>] [--home <dir>] [--no-status] [--no-steal-focus]
       pdh tui --rex [--workspace <dir>] [--home <dir>]
       pdh tui --rex --install-lua [--home <dir>]
  --rex              build PDH's panes in Rex (this Rex session, or a new one) and exit
  --install-lua      write pdh.lua beside Rex's init.lua (session restore for the panes, PDH actions)
  --pane sidebar     the sessions and agents; Enter picks the group's session
  --pane chat        the session's transcript, approvals and composer
  --pane view <id>   one view full-screen: <plugin>/<view>, a plugin or a view name (`pdh views`)
  --global           the view is the daemon's global host's (tasks, pipelines, automations, settings)
  --pane log         the session's events
  --pane daemon      the daemon's health and details; R twice restarts it
  --pane settings    the Settings page; Enter flips switches, plugins and patches
  --pane tasks|spend|automations   the global host's Tasks, Spend or Automations view
  --group <g>        follow (and, sidebar and chat, choose) one session with the other panes of group <g>;
                     `rex`: the Rex session this terminal is in
  --session <id>     the session a pane shows (id, or a unique prefix or suffix); default: the first live one
  --home <dir>       instead of $PDH_HOME
  --no-status        don't report status to the terminal (OSC 7501)
  --no-steal-focus   in Rex, the chat pane doesn't take focus when an approval arrives";

/// Command-line options (ADR 0044).
#[derive(Debug, Default, PartialEq)]
struct Opts {
    pane: Option<Pane>,
    session: Option<String>,
    group: Option<String>,
    home: Option<PathBuf>,
    no_status: bool,
    no_steal_focus: bool,
    rex: bool,
    install_lua: bool,
    workspace: Option<PathBuf>,
}

fn parse_args(args: &[String]) -> Result<Opts, String> {
    let mut opts = Opts::default();
    let mut global = false;
    let mut it = args.iter();
    let value = |it: &mut std::slice::Iter<'_, String>, flag: &str| {
        it.next()
            .cloned()
            .ok_or_else(|| format!("{flag} needs a value"))
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--pane" => {
                opts.pane = Some(match value(&mut it, "--pane")?.as_str() {
                    "view" => Pane::View {
                        id: value(&mut it, "--pane view")?,
                        global: false,
                    },
                    "log" => Pane::Log,
                    "sidebar" => Pane::Sidebar,
                    "chat" => Pane::Chat,
                    "daemon" => Pane::Daemon,
                    "settings" => Pane::Settings,
                    name if rex::global_view(name).is_some() => Pane::View {
                        id: rex::global_view(name).unwrap_or(name).to_owned(),
                        global: true,
                    },
                    other => {
                        return Err(format!(
                            "unknown pane `{other}` (sidebar, chat, view, log, daemon, settings, tasks, spend, automations)"
                        ));
                    }
                })
            }
            "--global" => global = true,
            "--session" => opts.session = Some(value(&mut it, "--session")?),
            "--group" => opts.group = Some(value(&mut it, "--group")?),
            "--home" => opts.home = Some(PathBuf::from(value(&mut it, "--home")?)),
            "--no-status" => opts.no_status = true,
            "--no-steal-focus" => opts.no_steal_focus = true,
            "--rex" => opts.rex = true,
            "--install-lua" => opts.install_lua = true,
            "--workspace" => opts.workspace = Some(PathBuf::from(value(&mut it, "--workspace")?)),
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    match (&mut opts.pane, global) {
        (Some(Pane::View { global: g, .. }), true) => *g = true,
        (_, true) => return Err("--global goes with --pane view".into()),
        _ => {}
    }
    if opts.session.is_some() && opts.pane.is_none() {
        return Err("--session goes with --pane".into());
    }
    if opts.group.is_some() && opts.pane.is_none() {
        return Err("--group goes with --pane".into());
    }
    if opts.rex && (opts.pane.is_some() || opts.session.is_some() || opts.group.is_some()) {
        return Err("--rex builds the panes itself: leave out --pane, --session, --group".into());
    }
    if opts.install_lua && (!opts.rex || opts.workspace.is_some()) {
        return Err("--install-lua goes with --rex (and not --workspace)".into());
    }
    if opts.workspace.is_some() && !opts.rex {
        return Err("--workspace goes with --rex".into());
    }
    if opts.group.is_some() && opts.session.is_some() {
        return Err("--session pins a pane; --group makes it follow: pick one".into());
    }
    if global && opts.session.is_some() {
        return Err("--global shows the global host; leave out --session".into());
    }
    Ok(opts)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_args(&args) {
        Ok(o) => o,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("pdh tui: {e}");
            }
            eprintln!("{USAGE}");
            std::process::exit(if e.is_empty() { 0 } else { 2 });
        }
    };
    let home = opts
        .home
        .clone()
        .or_else(|| std::env::var_os("PDH_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".pdh")))
        .context("set PDH_HOME or HOME")?;
    // `--home` given or `PDH_HOME` set: panes and restarts pass it on.
    let home_flag = opts
        .home
        .clone()
        .or_else(|| std::env::var_os("PDH_HOME").map(PathBuf::from));
    let _ = rex::HOME.set(home_flag.clone());
    if opts.install_lua {
        return install_lua(home_flag.as_deref());
    }
    if opts.rex {
        return launch_rex(&opts, home_flag.as_deref());
    }
    let mut group = opts.group.clone();
    if group.as_deref() == Some("rex") {
        // The Rex session this terminal is in: the key `pdh tui --rex` and
        // pdh.lua use (ADR 0044, decision 3).
        match rex::Rex::locate()
            .and_then(|r| r.own_session_within(std::time::Duration::from_secs(5)))
        {
            Ok(id) => group = Some(id),
            Err(e) => {
                eprintln!("pdh tui: --group rex: {e}");
                std::process::exit(2);
            }
        }
    }
    let mut endpoint = Endpoint::new(home.clone(), "pdh-tui");
    endpoint.pdh_bin = std::env::var_os("PDH_BIN").map(PathBuf::from);
    let cwd = std::env::current_dir()?.display().to_string();
    let mut app = App::new("minimal", &cwd);
    match &opts.pane {
        Some(Pane::View { .. }) => {
            app.tab = Tab::Panels;
            app.focus = app::Focus::Main;
        }
        Some(Pane::Log) => {
            app.tab = Tab::Log;
            app.focus = app::Focus::Main;
        }
        Some(Pane::Sidebar) => app.focus = app::Focus::Sessions,
        Some(Pane::Daemon | Pane::Settings) => app.focus = app::Focus::Main,
        Some(Pane::Chat) | None => {}
    }
    app.pane = opts.pane.clone();
    app.pin = opts.session.clone();
    app.group = group;
    app.rex = rex::inside() && opts.pane.is_some() && rex::cli().is_some();
    // Status (ADR 0044, decision 5): the whole TUI reports everything; in
    // a layout the chat reports its session and the sidebar the others.
    let scope = match (&opts.pane, opts.no_status) {
        (_, true) => rex_osc::Scope::Off,
        (None, false) => rex_osc::Scope::All,
        (Some(Pane::Chat), false) => rex_osc::Scope::Root,
        (Some(Pane::Sidebar), false) => rex_osc::Scope::Children,
        (Some(Pane::View { .. } | Pane::Log | Pane::Daemon | Pane::Settings), false) => {
            rex_osc::Scope::Off
        }
    };
    let mut reporter = rex_osc::Reporter::new(scope);

    let mut terminal = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableBracketedPaste, EnableFocusChange);
    // Tell the terminal how to start this again (OSC 7577; Rex restores
    // it after a restart when a trust rule allows, pdh.lua's).
    let token = std::env::var("OSC7577_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    if let Some(token) = &token
        && let Some(bytes) = resume_report(&args, home_flag.as_deref(), token)
    {
        write_raw(&bytes);
    }
    let steal_focus = !opts.no_steal_focus && matches!(opts.pane, Some(Pane::Chat));
    let result = run(
        &mut terminal,
        &mut app,
        &endpoint,
        &mut reporter,
        steal_focus,
    )
    .await;
    if let Some(bytes) = reporter.finish() {
        write_raw(&bytes);
    }
    if let Some(token) = &token {
        write_raw(&rex_osc::resume_clear(
            std::process::id(),
            now_secs(),
            token,
        ));
    }
    let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableFocusChange);
    ratatui::restore();
    result
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The OSC 7577 report for this process: `pdh-tui`'s absolute path, the
/// arguments it was started with, and `--home` when only `PDH_HOME` gave it
/// (a restart gets a fresh environment). `None` when an argument can't be
/// reported.
fn resume_report(args: &[String], home: Option<&Path>, token: &str) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let mut argv = vec![exe.display().to_string()];
    argv.extend(args.iter().cloned());
    if let Some(home) = home
        && !args.iter().any(|a| a == "--home")
    {
        argv.extend(["--home".into(), home.display().to_string()]);
    }
    if !argv.iter().all(|a| rex_osc::reportable(a)) {
        return None;
    }
    let cwd = std::env::current_dir().ok()?.display().to_string();
    Some(rex_osc::resume(
        &argv,
        &cwd,
        std::process::id(),
        now_secs(),
        token,
    ))
}

/// `pdh tui --rex --install-lua` (ADR 0044, decision 8): `pdh.lua` beside
/// Rex's `init.lua`, with this machine's paths. It never edits `init.lua`.
fn install_lua(home: Option<&Path>) -> Result<()> {
    let tui = std::env::current_exe()?;
    // `pdh` beside `pdh-tui` (both in one build or install), else PDH_BIN.
    let sibling = tui.with_file_name("pdh");
    let pdh = if sibling.is_file() {
        sibling
    } else if let Some(bin) = std::env::var_os("PDH_BIN") {
        PathBuf::from(bin)
    } else {
        anyhow::bail!("no `pdh` beside {}; set PDH_BIN", tui.display());
    };
    let dir = rex::config_dir().context("no Rex config folder (set REX_CONFIG or HOME)")?;
    std::fs::create_dir_all(&dir).with_context(|| format!("{}", dir.display()))?;
    let path = dir.join("pdh.lua");
    std::fs::write(&path, rex::pdh_lua(&pdh, &tui, home))
        .with_context(|| format!("{}", path.display()))?;
    println!("wrote {}", path.display());
    println!();
    println!(
        "Add this line to {} and reload:",
        dir.join("init.lua").display()
    );
    println!();
    println!("    require(\"pdh\")");
    println!();
    println!("    rex config reload");
    println!();
    println!("It trusts PDH's panes for session restore (resume.trust.pdh) and adds");
    println!("PDH: Switch Session…, PDH: Open Pane… and PDH: Open Panes to the palette.");
    Ok(())
}

/// `pdh tui --rex` (ADR 0044, decision 4): PDH's panes in one Rex window,
/// in this Rex session or a new one. Then it exits; the panes run on.
fn launch_rex(opts: &Opts, home: Option<&Path>) -> Result<()> {
    let rex = rex::Rex::locate().map_err(anyhow::Error::msg)?;
    rex.whoami()
        .map_err(|e| anyhow::anyhow!("no Rex server answers: {e}"))?;
    let missing = rex.missing_methods().map_err(anyhow::Error::msg)?;
    if !missing.is_empty() {
        anyhow::bail!("this Rex is too old: no {}", missing.join(", "));
    }
    let tui = std::env::current_exe()?;
    let workspace = match &opts.workspace {
        Some(w) => std::fs::canonicalize(w).with_context(|| format!("{}", w.display()))?,
        None => std::env::current_dir()?,
    };
    let layout = rex::default_layout(&tui, home, &workspace);
    let key = format!("pdh-tui-rex-{}-{}", std::process::id(), now_secs());
    // The Rex session to add a tab to: pdh.lua's `pdh_panes` names it (it
    // runs with no terminal); else the one this terminal is in.
    let target = std::env::var("REX_PDH_SESSION")
        .ok()
        .filter(|s| !s.is_empty());
    if target.is_some() || rex::inside() {
        let session = match target {
            Some(s) => s,
            None => rex.own_session().map_err(anyhow::Error::msg)?,
        };
        rex.call(
            "session.new_window",
            Some(&session),
            &serde_json::json!({"window_label": "PDH", "layout": layout, "idempotency_key": key}),
        )
        .map_err(anyhow::Error::msg)?;
        println!("PDH's panes are in a new tab of this Rex session.");
    } else {
        let name = workspace
            .file_name()
            .map_or("PDH".into(), |n| format!("PDH {}", n.to_string_lossy()));
        let created = rex
            .call(
                "session.create",
                None,
                &serde_json::json!({
                    "label": name,
                    "initial_windows": [{"window_label": "PDH", "layout": layout}],
                    "idempotency_key": key,
                }),
            )
            .map_err(anyhow::Error::msg)?;
        let session = created["session_id"].as_str().unwrap_or_default();
        // Show it in the Rex app, if one is connected and lets us.
        let shown = rex
            .run(&["do", "session.select", &format!("session_id={session}")])
            .is_ok();
        println!("PDH's panes are in the Rex session \"{name}\" ({session}).");
        if !shown {
            println!(
                "Open it in Rex (its session picker), or: rex do session.select session_id={session}"
            );
        }
    }
    Ok(())
}

/// Writes escape sequences straight to the terminal, between draws.
fn write_raw(bytes: &str) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(bytes.as_bytes());
    let _ = out.flush();
}

struct Conn {
    client: Arc<Client>,
    notices: Notices,
    /// Sessions this connection is attached to.
    attached: BTreeSet<String>,
    /// Sessions a background open is attaching right now.
    attaching: BTreeSet<String>,
}

/// Connects (starting the daemon if needed) in the background; the result
/// arrives as [`Outcome::Connected`] or [`Outcome::ConnectFailed`].
fn spawn_connect(endpoint: Endpoint, tx: tokio::sync::mpsc::UnboundedSender<Outcome>) {
    tokio::spawn(async move {
        let outcome = match pdh_client::connect_or_start(&endpoint).await {
            Ok((client, notices)) => Outcome::Connected(Conn {
                client: Arc::new(client),
                notices,
                attached: BTreeSet::new(),
                attaching: BTreeSet::new(),
            }),
            Err(e) => Outcome::ConnectFailed(e.to_string()),
        };
        let _ = tx.send(outcome);
    });
}

async fn run(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    endpoint: &Endpoint,
    reporter: &mut rex_osc::Reporter,
    steal_focus: bool,
) -> Result<()> {
    let mut shown_title = String::new();
    let mut last_approval: Option<String> = None;
    let mut keys = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(1500));
    let mut conn: Option<Conn> = None;
    let (result_tx, mut results) = tokio::sync::mpsc::unbounded_channel::<Outcome>();
    let notifier = notify::Notifier::from_env();

    let mut connecting = false;
    loop {
        // Reconnect (and start the daemon) when disconnected, in the
        // background so keys keep working.
        if conn.is_none() && !connecting {
            app.connected = false;
            connecting = true;
            spawn_connect(endpoint.clone(), result_tx.clone());
        }
        // This pane chose a session the group hasn't heard of: tell it.
        if let (Some(id), Some(group), Some(c)) = (app.to_announce(), app.group.clone(), &conn) {
            app.announced = Some(id.clone());
            let client = c.client.clone();
            tokio::spawn(async move {
                let _ = client
                    .call(proto::UiGroupSelect {
                        group,
                        session_id: id,
                    })
                    .await;
            });
        }
        terminal.draw(|f| ui::draw(f, app))?;
        // The terminal's title: what this TUI shows.
        let title = pane_title(app);
        if title != shown_title {
            write_raw(&rex_osc::title(&title));
            shown_title = title;
        }
        // In Rex, a new approval in the chat's session brings the chat
        // forward (ADR 0044, decision 5).
        let approval = app.approval_in().map(|(_, a)| a.call_id.clone());
        if steal_focus
            && approval.is_some()
            && approval != last_approval
            && let (Some(cli), Some(block)) = (rex::cli(), rex::own_block())
        {
            tokio::task::spawn_blocking(move || {
                let _ = cli.focus(&block);
            });
        }
        last_approval = approval;
        if let Some(bytes) = reporter.update(app, Instant::now()) {
            write_raw(&bytes);
        }
        tokio::select! {
            event = keys.next() => {
                let Some(Ok(event)) = event else { break };
                let actions = match event {
                    TermEvent::Key(key) if key.kind != KeyEventKind::Release => app.on_key(key),
                    TermEvent::Paste(text) => match app.on_paste(&text) {
                        Some(path) => attach_image_file(app, &path),
                        None => Vec::new(),
                    },
                    TermEvent::FocusGained => { app.focused = true; Vec::new() }
                    TermEvent::FocusLost => { app.focused = false; Vec::new() }
                    _ => Vec::new(),
                };
                for action in actions {
                    if action == Action::Quit {
                        return Ok(());
                    }
                    if let Action::EditConfig { session, slot, config } = &action {
                        edit_config(terminal, app, conn.as_ref(), session, slot, config).await;
                        continue;
                    }
                    if action == Action::PasteImage {
                        paste_clipboard_image(app);
                        continue;
                    }
                    perform(app, &mut conn, action, &result_tx).await;
                }
            }
            notice = async {
                match conn.as_mut() {
                    Some(c) => c.notices.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match notice {
                    Some(Notice::Event { session_id, event }) => {
                        // Desktop notifications come from the whole TUI, not
                        // from each pane.
                        if let Some(text) = app.apply(&session_id, &event)
                            && app.attaches_all()
                        {
                            notifier.send("PDH", &text);
                        }
                        if let Some(c) = &conn {
                            for (session, plugin, view) in std::mem::take(&mut app.resync) {
                                let client = c.client.clone();
                                tokio::spawn(async move {
                                    let _ = client
                                        .call(proto::UiResync { session_id: session, plugin, view })
                                        .await;
                                });
                            }
                        }
                        if event.topic.starts_with("plugin.") && app.tab == Tab::Plugins
                            && app.current.as_deref() == Some(session_id.as_str())
                            && let Some(c) = &conn
                        {
                            spawn_plugins(c.client.clone(), session_id, result_tx.clone());
                        }
                    }
                    Some(Notice::Lagged { .. }) | None => {
                        app.status = "connection lost; reconnecting…".into();
                        conn = None;
                    }
                    // Views also arrive as `ui.view.updated` events, which
                    // the transcript folds; nothing more to do.
                    Some(Notice::UiGroupSelected { group, session_id }) => {
                        if app.group.as_deref() == Some(group.as_str()) {
                            app.group_selected(&session_id);
                            if let Some(c) = &conn
                                && app.current.as_deref() == Some(session_id.as_str())
                            {
                                open_now(c, app, &session_id, &result_tx);
                            }
                        }
                    }
                    Some(Notice::ViewUpdate { .. } | Notice::UiCapture { .. }) => {}
                }
            }
            outcome = results.recv() => {
                match outcome {
                    Some(Outcome::Connected(c)) => {
                        connecting = false;
                        app.connected = true;
                        let version = c.client.info.daemon_version.clone();
                        app.status = format!("connected to daemon {version}");
                        conn = Some(c);
                        // Opens begun on an older connection no longer count:
                        // this one opens them again (their late results are
                        // dropped as stale), and backoff from the old one
                        // does not delay them.
                        let mut notices = app.clear_opening_state();
                        // A pane in a group follows its session (ADR 0044).
                        if let (Some(group), Some(c)) = (app.group.clone(), conn.as_ref()) {
                            match c.client.call(proto::UiGroupJoin { group }).await {
                                Ok(joined) => {
                                    if let Some(id) = joined.session_id {
                                        app.group_selected(&id);
                                    }
                                }
                                Err(e) => app.status = format!("group: {e}"),
                            }
                        }
                        // A global view pane shows the daemon's global host
                        // (ADR 0038), whatever the session list holds.
                        if app.pane_global()
                            && let Some(c) = conn.as_ref()
                        {
                            match c.client.call(proto::SessionGlobal {}).await {
                                Ok(global) => {
                                    app.global = Some(global.session_id.clone());
                                    app.switch_to(&global.session_id);
                                }
                                Err(e) => app.status = format!("no global host: {e}"),
                            }
                        }
                        refresh(&mut conn, app, &result_tx).await;
                        // Messages held for a session this connection does
                        // not reopen get a word instead of waiting silently;
                        // the rest go out when their attach answers.
                        if let Some(c) = conn.as_ref() {
                            let now = Instant::now();
                            notices.extend(app.reconnect_notices(&c.attached, &c.attaching, now));
                            if !notices.is_empty() {
                                app.status = format!("connected to daemon {version}; {}", notices.join("; "));
                            }
                        }
                    }
                    Some(Outcome::ConnectFailed(e)) => {
                        app.status = format!("daemon unavailable: {e} (retrying)");
                        // Retry after a pause; the tick re-arms it.
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        connecting = false;
                    }
                    Some(outcome) => {
                        for action in handle_outcome(app, &mut conn, outcome, &result_tx).await {
                            perform(app, &mut conn, action, &result_tx).await;
                        }
                    }
                    None => {}
                }
            }
            _ = tick.tick() => {
                refresh(&mut conn, app, &result_tx).await;
            }
        }
    }
    Ok(())
}

/// Runs `f` with the `rex` CLI and this pane's block, off the UI thread;
/// its answer (or error) becomes the status line.
fn rex_action(
    app: &mut App,
    tx: &Results,
    f: impl FnOnce(&'static rex::Rex, String) -> Result<String, String> + Send + 'static,
) {
    let (Some(cli), Some(anchor)) = (rex::cli(), rex::own_block()) else {
        app.status = "not in a Rex terminal".into();
        return;
    };
    let tx = tx.clone();
    tokio::task::spawn_blocking(move || {
        let status = f(cli, anchor).unwrap_or_else(|e| format!("rex: {e}"));
        let _ = tx.send(Outcome::Status(status));
    });
}

/// `PDH · <pane> · <session>` (the whole TUI: `PDH · <session>`).
fn pane_title(app: &App) -> String {
    let session = if app.pane_global() {
        "global".to_owned()
    } else {
        app.current
            .as_deref()
            .map(|id| app.title_of(id))
            .unwrap_or_default()
    };
    let pane = match &app.pane {
        None => None,
        Some(Pane::Sidebar) => Some("sessions".to_owned()),
        Some(Pane::Chat) => Some("chat".to_owned()),
        Some(Pane::Log) => Some("log".to_owned()),
        Some(Pane::Daemon) => return "PDH · daemon".into(),
        Some(Pane::Settings) => return "PDH · settings".into(),
        Some(Pane::View { id, .. }) => Some(id.clone()),
    };
    match (pane, session.is_empty()) {
        (Some(p), false) => format!("PDH · {p} · {session}"),
        (Some(p), true) => format!("PDH · {p}"),
        (None, false) => format!("PDH · {session}"),
        (None, true) => "PDH".into(),
    }
}

/// `daemon.info` and its round trip, for the Daemon pane.
fn spawn_daemon_info(client: Arc<Client>, tx: Results) {
    tokio::spawn(async move {
        let start = Instant::now();
        let outcome = match client.call(proto::DaemonInfo {}).await {
            Ok(status) => Outcome::Daemon(status, start.elapsed().as_millis() as u64),
            Err(e) => Outcome::Status(format!("daemon.info: {e}")),
        };
        let _ = tx.send(outcome);
    });
}

/// `settings.get`, for the Settings pane.
fn spawn_settings(client: Arc<Client>, tx: Results) {
    tokio::spawn(async move {
        let outcome = match client.call(proto::SettingsGet {}).await {
            Ok(page) => Outcome::Settings(page),
            Err(e) => Outcome::Status(format!("settings: {e}")),
        };
        let _ = tx.send(outcome);
    });
}

/// Results of requests run in the background.
enum Outcome {
    /// The Daemon pane's `daemon.info` and its round trip (ms).
    Daemon(proto::DaemonStatus, u64),
    /// The Settings pane's `settings.get` page.
    Settings(serde_json::Value),
    Connected(Conn),
    ConnectFailed(String),
    Status(String),
    Plugins(String, Vec<proto::PluginInfo>),
    Hits(Vec<proto::SearchHit>),
    Created(String),
    CommandResult(serde_json::Value),
    /// A background open read `id` (`None`: no read, or it failed). The
    /// main loop folds the events and answers with the `from_seq` to
    /// attach from, or `None` when `id` needs no attach any more.
    Peeked {
        /// The connection the open runs on; a result from an older one is
        /// stale (the same below).
        client: Arc<Client>,
        id: String,
        events: Option<Vec<proto::Event>>,
        reply: tokio::sync::oneshot::Sender<Option<u64>>,
    },
    /// A background attach answered.
    Attached {
        client: Arc<Client>,
        id: String,
        result: Result<(), String>,
    },
    /// A `SubmitHeld` batch sent all `sent` of its messages.
    BatchDone {
        session: String,
        batch_id: u64,
        sent: usize,
    },
    /// A `SubmitHeld` batch stopped at a failure after `sent` messages.
    /// `maybe_delivered`: the connection was lost during the failed call,
    /// so it may have reached the daemon; a daemon refusal (an RPC error)
    /// was not delivered (see `batch_failed_status`).
    BatchFailed {
        session: String,
        batch_id: u64,
        sent: usize,
        error: String,
        maybe_delivered: bool,
    },
}

/// Refreshes the session list and attaches to every live session not yet
/// attached (backfilling from what this TUI has already seen).
async fn refresh(conn: &mut Option<Conn>, app: &mut App, tx: &Results) {
    let Some(c) = conn.as_mut() else { return };
    match c.client.call(proto::SessionList {}).await {
        Ok(list) => app.sessions = app::nest(list),
        Err(_) => {
            *conn = None;
            return;
        }
    }
    // The daemon and Settings panes show no session: they read their own.
    match app.pane {
        Some(Pane::Daemon) => {
            spawn_daemon_info(c.client.clone(), tx.clone());
            return;
        }
        Some(Pane::Settings) => {
            if app.settings_page.is_none() {
                spawn_settings(c.client.clone(), tx.clone());
            }
            return;
        }
        _ => {}
    }
    // A pane keeps to its session: `--session`, the global host, or the
    // first live one once it has none.
    if let Some(pinned) = app.pinned()
        && app.current.as_deref() != Some(pinned.as_str())
    {
        app.switch_to(&pinned);
    } else if app.pin.is_some() && app.pinned().is_none() {
        app.status = format!(
            "no session {} (or more than one)",
            app.pin.as_deref().unwrap_or_default()
        );
    }
    if app.current.is_none()
        && !app.pane_global()
        && app.pin.is_none()
        && let Some(first) = app
            .sessions
            .iter()
            .find(|s| s.state != proto::SessionState::Stopped)
    {
        let id = first.session_id.clone();
        app.switch_to(&id);
    }
    // Every live session in the background (for notifications), the one
    // you are looking at first, so it draws without waiting for the
    // others. The current session opens on the same machinery as the rest:
    // the main loop never waits for it.
    let mut rest: Vec<(String, bool, BTreeMap<String, String>)> = Vec::new();
    if let Some(current) = app.current.clone()
        && needs_open(c, app, &current)
    {
        let peek = !app.transcripts.contains_key(&current);
        let env = session_env(app, &current);
        rest.push((current, peek, env));
    }
    // The whole TUI opens every live session (for notifications); a pane
    // only its own.
    for s in app
        .sessions
        .iter()
        .filter(|s| s.state != proto::SessionState::Stopped && app.attaches_all())
    {
        let id = s.session_id.clone();
        if rest.iter().any(|(r, ..)| *r == id) {
            continue;
        }
        if !needs_open(c, app, &id) {
            continue;
        }
        let peek = !app.transcripts.contains_key(&id);
        let env = session_env(app, &id);
        rest.push((id, peek, env));
    }
    if rest.is_empty() {
        return;
    }
    for (id, ..) in &rest {
        app.attach_started(id);
    }
    spawn_open(c.client.clone(), rest, tx.clone());
}

/// Whether `id` still needs an attach on this connection: not attached,
/// no background attach of it in flight, and no open started for it.
fn needs_open(c: &Conn, app: &App, id: &str) -> bool {
    !c.attached.contains(id)
        && !c.attaching.contains(id)
        && !app.opening.contains(id)
        && app.gated_till(id, Instant::now()).is_none()
}

/// Opens `id` now, on its own, because you are looking at it: also when a
/// background batch has it queued (that batch skips it once this one has
/// read it). Nothing when it is attached or being attached.
fn open_now(c: &Conn, app: &mut App, id: &str, tx: &Results) {
    if c.attached.contains(id) || c.attaching.contains(id) {
        return;
    }
    let peek = !app.transcripts.contains_key(id);
    let env = session_env(app, id);
    app.attach_started(id);
    spawn_open(
        c.client.clone(),
        vec![(id.to_owned(), peek, env)],
        tx.clone(),
    );
}

/// The env a session's profile is granted (sent with its attach).
fn session_env(app: &App, id: &str) -> BTreeMap<String, String> {
    app.sessions
        .iter()
        .find(|s| s.session_id == id)
        .and_then(|s| s.profile.as_deref())
        .map(pdh_client::granted_env)
        .unwrap_or_default()
}

/// Opens `sessions` (id, read first?, env) one after another off the main
/// loop: each read goes to the main loop as [`Outcome::Peeked`] and is
/// folded there before its attach is sent, so live events never arrive
/// ahead of what was read. Each session's attach answers on its own.
fn spawn_open(
    client: Arc<Client>,
    sessions: Vec<(String, bool, BTreeMap<String, String>)>,
    tx: Results,
) {
    tokio::spawn(async move {
        for (id, peek, env) in sessions {
            let events = if peek {
                client
                    .call(peek_request(&id))
                    .await
                    .ok()
                    .map(|page| page.events)
            } else {
                None
            };
            let (reply, answer) = tokio::sync::oneshot::channel();
            if tx
                .send(Outcome::Peeked {
                    client: client.clone(),
                    id: id.clone(),
                    events,
                    reply,
                })
                .is_err()
            {
                return;
            }
            let Ok(from) = answer.await else { return };
            let Some(from) = from else { continue };
            let result = client
                .call(proto::SessionAttach {
                    session_id: id.clone(),
                    topics: Vec::new(),
                    from_seq: Some(from),
                    compact: true,
                    env,
                })
                .await
                .map(|_| ())
                .map_err(|e| e.to_string());
            // A failed attach (an archived session, say) does not stop the
            // rest of the batch.
            let _ = tx.send(Outcome::Attached {
                client: client.clone(),
                id,
                result,
            });
        }
    });
}

/// The read before an attach: the whole log, compacted, without resuming.
fn peek_request(id: &str) -> proto::LogRead {
    proto::LogRead {
        session_id: id.to_owned(),
        from_seq: 0,
        limit: None,
        topics: Vec::new(),
        compact: true,
    }
}

/// Folds a session's read (`None`: none, or it failed) into its transcript
/// the way live events fold, unless this TUI already has one; returns the
/// `from_seq` to attach from.
fn fold_read(app: &mut App, id: &str, events: Option<Vec<proto::Event>>) -> u64 {
    if let Some(events) = events
        && !app.transcripts.contains_key(id)
    {
        for event in &events {
            app.apply(id, event);
        }
    }
    app.transcripts.get(id).map_or(0, |t| t.next_seq())
}

/// Where background results go.
type Results = tokio::sync::mpsc::UnboundedSender<Outcome>;

async fn perform(
    app: &mut App,
    conn: &mut Option<Conn>,
    action: Action,
    results: &tokio::sync::mpsc::UnboundedSender<Outcome>,
) {
    let Some(c) = conn.as_mut() else {
        app.status = "not connected".into();
        return;
    };
    let client = c.client.clone();
    let tx = results.clone();
    match action {
        Action::Archive(id) => match client.call(proto::SessionArchive { session_id: id }).await {
            Ok(change) => {
                app.status = format!(
                    "archived {} session(s) (/archived lists them)",
                    change.sessions.len()
                );
                for gone in &change.sessions {
                    c.attached.remove(gone);
                }
                if let Ok(list) = client.call(proto::SessionList {}).await {
                    app.sessions = app::nest(list);
                }
                if app
                    .current
                    .as_ref()
                    .is_some_and(|cur| change.sessions.contains(cur))
                {
                    app.current = None;
                }
            }
            Err(e) => app.status = format!("not archived: {e}"),
        },
        Action::ListArchived(query) => match client
            .call(proto::SessionArchivedList {
                query: Some(query).filter(|q| !q.is_empty()),
                limit: None,
            })
            .await
        {
            Ok(list) => {
                app.status = crate::app::archived_summary(&list);
                app.archived = list;
            }
            Err(e) => app.status = format!("archive: {e}"),
        },
        Action::Unarchive(id) => match client
            .call(proto::SessionUnarchive {
                session_id: id.clone(),
            })
            .await
        {
            Ok(_) => {
                app.archived.retain(|a| a.info.session_id != id);
                if let Ok(list) = client.call(proto::SessionList {}).await {
                    app.sessions = app::nest(list);
                }
                app.status = format!("restored {}", pdh_client::sessions::short(&id));
            }
            Err(e) => app.status = format!("not restored: {e}"),
        },
        Action::ShowSettings => {
            let summary = match client.call(proto::SettingsGet {}).await {
                Ok(page) => crate::app::settings_summary(&page),
                Err(e) => format!("settings: {e}"),
            };
            // The Settings sections drawn as views (Skills, ADR 0042) are
            // the global host's: open it in the Panels tab.
            match client.call(proto::SessionGlobal {}).await {
                Ok(global) => {
                    let id = global.session_id;
                    app.global = Some(id.clone());
                    open_now(c, app, &id, &tx);
                    app.switch_to(&id);
                    app.tab = crate::app::Tab::Panels;
                    app.panel_sel = 0;
                    app.status = format!("{summary} · Panels: Settings sections (Skills)");
                }
                Err(_) => app.status = summary,
            }
        }
        Action::OpenMain => match client.call(proto::SessionMain { profile: None }).await {
            Ok(main) => {
                let id = main.session_id;
                open_now(c, app, &id, &tx);
                app.switch_to(&id);
                app.status = "main session".into();
            }
            Err(e) => app.status = format!("the main session could not start: {e}"),
        },
        Action::NewMain => match client.call(proto::SessionMainNew { profile: None }).await {
            Ok(rotated) => {
                let id = rotated.session_id;
                // The archived one leaves the list, the new one joins it.
                if let Ok(list) = client.call(proto::SessionList {}).await {
                    app.sessions = app::nest(list);
                }
                open_now(c, app, &id, &tx);
                app.switch_to(&id);
                app.status = match rotated.previous {
                    Some(old) => format!(
                        "fresh main session; {} is archived",
                        pdh_client::sessions::short(&old)
                    ),
                    None => "main session".into(),
                };
            }
            Err(e) => app.status = format!("no fresh main session: {e}"),
        },
        Action::Attach(id) => {
            if c.attached.contains(&id) {
                app.status.clear();
            } else {
                // Opened off the main loop, ahead of any background batch,
                // so the draw never waits for it; the held messages go out
                // when it answers (Outcome::Attached).
                open_now(c, app, &id, &tx);
                app.status = "opening the session…".into();
            }
            app.switch_to(&id);
            if app.tab == Tab::Plugins {
                spawn_plugins(client, id, tx);
            }
        }
        Action::ListAgents(session) => {
            tokio::spawn(async move {
                let r = client
                    .call(proto::AgentList {
                        session_id: Some(session),
                    })
                    .await;
                let _ = tx.send(Outcome::Status(match r {
                    Ok(list) if list.is_empty() => "no agents (add agents/<name>.toml)".into(),
                    Ok(list) => format!(
                        "agents: {} — /agent <name>",
                        list.iter()
                            .map(|a| a.name.clone())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    Err(e) => format!("agent.list failed: {e}"),
                }));
            });
        }
        Action::Configure {
            session,
            mode,
            toggle_patch,
            codemax,
            code_mode,
            refresh,
        } => {
            // Awaited, not spawned: a following Submit (plan approval: mode,
            // then the plan) must reach the daemon after the change.
            let r = client
                .call(proto::SessionConfigure {
                    session_id: session,
                    mode,
                    toggle_patch,
                    codemax,
                    code_mode,
                    refresh,
                    ..Default::default()
                })
                .await;
            let _ = tx.send(Outcome::Status(match r {
                Ok(s) => format!(
                    "mode {} · patches {}",
                    s["mode"].as_str().unwrap_or("?"),
                    s["patches"].as_array().map_or(0, Vec::len)
                ),
                Err(e) => format!("settings: {e}"),
            }));
        }
        Action::SwitchAgent { session, name } => {
            tokio::spawn(async move {
                let r = client
                    .call(proto::SessionAgent {
                        session_id: session,
                        name: name.clone(),
                    })
                    .await;
                let _ = tx.send(Outcome::Status(match r {
                    Ok(_) => format!("agent: {name}"),
                    Err(e) => format!("/agent {name}: {e}"),
                }));
            });
        }
        Action::ListModels(session) => {
            tokio::spawn(async move {
                let r = client
                    .call(proto::ModelList {
                        session_id: session,
                        refresh: false,
                    })
                    .await;
                let _ = tx.send(Outcome::Status(match r {
                    Ok(list) => {
                        let names: Vec<String> = list
                            .iter()
                            .take(12)
                            .map(|m| {
                                format!(
                                    "{}/{}",
                                    m["provider"].as_str().unwrap_or("?"),
                                    m["model"].as_str().unwrap_or("?")
                                )
                            })
                            .collect();
                        format!(
                            "models ({}): {} — /model <provider>/<model>",
                            list.len(),
                            names.join(", ")
                        )
                    }
                    Err(e) => format!("model.list failed: {e}"),
                }));
            });
        }
        Action::SelectModel {
            session,
            provider,
            model,
        } => {
            tokio::spawn(async move {
                let r = client
                    .call(proto::SessionModel {
                        session_id: session,
                        provider: provider.clone(),
                        model: model.clone(),
                    })
                    .await;
                let _ = tx.send(Outcome::Status(match r {
                    Ok(_) => format!(
                        "model: {provider}{}",
                        model.map(|m| format!("/{m}")).unwrap_or_default()
                    ),
                    Err(e) => format!("/model: {e}"),
                }));
            });
        }
        Action::Submit {
            session,
            text,
            images,
            when,
        } => {
            tokio::spawn(async move {
                let r = client
                    .call(proto::TurnSubmit {
                        session_id: session,
                        text,
                        images,
                        when,
                    })
                    .await;
                if let Err(e) = r {
                    let _ = tx.send(Outcome::Status(format!("submit failed: {e}")));
                }
            });
        }
        Action::SubmitHeld {
            session,
            batch_id,
            messages,
        } => {
            // One task, one message at a time; the main loop learns how many
            // went out (BatchDone/BatchFailed) and sets the status.
            tokio::spawn(async move {
                let mut sent = 0usize;
                for (text, images, when) in messages {
                    if let Err(e) = client
                        .call(proto::TurnSubmit {
                            session_id: session.clone(),
                            text,
                            images,
                            when,
                        })
                        .await
                    {
                        let maybe_delivered = !matches!(e, pdh_client::ClientError::Rpc(_));
                        let _ = tx.send(Outcome::BatchFailed {
                            session,
                            batch_id,
                            sent,
                            error: e.to_string(),
                            maybe_delivered,
                        });
                        return;
                    }
                    sent += 1;
                }
                let _ = tx.send(Outcome::BatchDone {
                    session,
                    batch_id,
                    sent,
                });
            });
        }
        Action::Unqueue { session, id, send } => {
            tokio::spawn(async move {
                let r = client
                    .call(proto::TurnUnqueue {
                        session_id: session,
                        id,
                        send,
                    })
                    .await;
                if let Err(e) = r {
                    let _ = tx.send(Outcome::Status(format!("unqueue failed: {e}")));
                }
            });
        }
        Action::Approve {
            session,
            call_id,
            approved,
            stop,
        } => {
            tokio::spawn(async move {
                let r = client
                    .call(proto::ApprovalRespond {
                        session_id: session,
                        call_id,
                        approved,
                        stop,
                    })
                    .await;
                if let Err(e) = r {
                    let _ = tx.send(Outcome::Status(format!("approval failed: {e}")));
                }
            });
        }
        Action::RunCommand {
            session,
            name,
            args,
            context,
        } => {
            tokio::spawn(async move {
                let r = client
                    .call(proto::CommandRun {
                        session_id: session,
                        name: name.clone(),
                        args,
                        context,
                    })
                    .await;
                let _ = tx.send(match r {
                    Ok(result) => Outcome::CommandResult(result),
                    Err(e) => Outcome::Status(format!("/{name}: {e}")),
                });
            });
        }
        Action::Rename { session, title } => {
            tokio::spawn(async move {
                let r = client
                    .call(proto::SessionRename {
                        session_id: session,
                        title: title.clone(),
                    })
                    .await;
                let _ = tx.send(Outcome::Status(match r {
                    Ok(true) => format!("renamed to {title}"),
                    Ok(false) => "rename failed: no such session".into(),
                    Err(e) => format!("rename failed: {e}"),
                }));
            });
        }
        Action::RexPane { spec, cwd } => rex_action(app, &tx, move |cli, anchor| {
            let tui = std::env::current_exe().map_err(|e| e.to_string())?;
            let home = rex::HOME.get().cloned().flatten();
            cli.open_pane(&anchor, &spec, &tui, home.as_deref(), cwd.as_deref())
        }),
        Action::RexEdit { path, line } => rex_action(app, &tx, move |cli, anchor| {
            let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".into());
            let mut cmd = vec![editor];
            if let Some(l) = line {
                cmd.push(format!("+{l}"));
            }
            cmd.push(path.clone());
            let leaf = rex::shell_block(cmd, None, &format!("edit:{path}"));
            cli.split(&anchor, "horizontal", "after", leaf)?;
            Ok(format!("editing {path}"))
        }),
        Action::SettingsReload => spawn_settings(client, tx),
        Action::SettingsChange(act) => {
            app.status = "saving…".into();
            tokio::spawn(async move {
                let r = match &act {
                    native::SettingsAct::Plugin { slot, enabled } => {
                        client
                            .call(proto::SettingsPlugin {
                                slot: slot.clone(),
                                enabled: *enabled,
                            })
                            .await
                    }
                    native::SettingsAct::Patch { name, on } => {
                        client
                            .call(proto::SettingsPatch {
                                name: name.clone(),
                                on: *on,
                            })
                            .await
                    }
                    native::SettingsAct::General(general) => {
                        client
                            .call(proto::SettingsGeneral {
                                general: general.clone(),
                            })
                            .await
                    }
                    native::SettingsAct::Pane(_) => Ok(serde_json::Value::Null),
                };
                match r {
                    Ok(page) => {
                        let _ = tx.send(Outcome::Status(native::settings_done(&act)));
                        // Most changes answer with the whole page; the mode
                        // answers only itself, so read the page again.
                        if page.get("general").is_some() {
                            let _ = tx.send(Outcome::Settings(page));
                        } else {
                            spawn_settings(client, tx);
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Outcome::Status(format!("not saved: {e}")));
                    }
                }
            });
        }
        Action::DaemonRestart => {
            // Stop it: the connection goes and this TUI starts a new daemon
            // (clients start it on demand), as the GUI's Restart does.
            let home = rex::HOME.get().cloned().flatten();
            tokio::task::spawn_blocking(move || {
                let mut cmd = std::process::Command::new(pdh_client::find_pdh());
                cmd.args(["daemon", "stop"]);
                if let Some(home) = home {
                    cmd.env("PDH_HOME", home);
                }
                let status = match cmd.output() {
                    Ok(o) if o.status.success() => "daemon stopped; starting a new one…".to_owned(),
                    Ok(o) => format!(
                        "the daemon did not stop: {}",
                        String::from_utf8_lossy(&o.stderr).trim()
                    ),
                    Err(e) => format!("the daemon did not stop: {e}"),
                };
                let _ = tx.send(Outcome::Status(status));
            });
        }
        Action::RexOpen(url) => rex_action(app, &tx, move |cli, _| {
            cli.open(&url)?;
            Ok(format!("opened {url}"))
        }),
        Action::Copy(text) => {
            app.status = match arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
                Ok(()) => "copied".into(),
                Err(e) => format!("copy failed: {e}"),
            };
        }
        Action::Cancel(session) => {
            tokio::spawn(async move {
                let r = client
                    .call(proto::TurnCancel {
                        session_id: session,
                    })
                    .await;
                let _ = tx.send(Outcome::Status(match r {
                    Ok(c) if c.cancelled => "turn cancelled".into(),
                    Ok(_) => "no turn running".into(),
                    Err(e) => format!("cancel failed: {e}"),
                }));
            });
        }
        Action::Create { profile, workspace } => {
            let profile_path = locate_profile(&profile, &client.info.home);
            let workspace = PathBuf::from(shellexpand(&workspace));
            let env = pdh_client::granted_env(&profile_path);
            app.status = "starting session…".into();
            tokio::spawn(async move {
                let workspace = std::path::absolute(&workspace).unwrap_or(workspace);
                let r = client
                    .call(proto::SessionCreate {
                        profile: profile_path,
                        workspace,
                        env,
                        title: None,
                        patches: Vec::new(),
                        safe: std::env::var("PDH_SAFE").is_ok_and(|v| v == "1"),
                        agent: None,
                        codemax: None,
                        code_mode: None,
                    })
                    .await;
                let _ = tx.send(match r {
                    Ok(created) => Outcome::Created(created.session_id),
                    Err(e) => Outcome::Status(format!("could not start: {e}")),
                });
            });
        }
        Action::Fork { session, turn } => {
            app.status = format!("forking at turn {turn}…");
            tokio::spawn(async move {
                let r = client
                    .call(proto::SessionFork {
                        session_id: session,
                        turn,
                        env: Default::default(),
                    })
                    .await;
                let _ = tx.send(match r {
                    Ok(created) => Outcome::Created(created.session_id),
                    Err(e) => Outcome::Status(format!("fork failed: {e}")),
                });
            });
        }
        Action::Close(session) => {
            c.attached.remove(&session);
            tokio::spawn(async move {
                let r = client
                    .call(proto::SessionClose {
                        session_id: session,
                    })
                    .await;
                let _ = tx.send(Outcome::Status(match r {
                    Ok(_) => "session stopped".into(),
                    Err(e) => format!("stop failed: {e}"),
                }));
            });
        }
        Action::Search(query) => {
            tokio::spawn(async move {
                let r = client.call(proto::SessionSearch { query, limit: 50 }).await;
                let _ = tx.send(match r {
                    Ok(hits) => Outcome::Hits(hits),
                    Err(e) => Outcome::Status(format!("search failed: {e}")),
                });
            });
        }
        Action::RefreshPlugins(session) => spawn_plugins(client, session, tx),
        Action::Reload { session, slot } => {
            tokio::spawn(async move {
                let r = client
                    .call(proto::PluginLoad {
                        session_id: session.clone(),
                        slot: slot.clone(),
                        source: None,
                        config: None,
                        env: None,
                    })
                    .await;
                let _ = tx.send(Outcome::Status(match r {
                    Ok(l) => format!("reloaded {slot}: {} {}", l.plugin, l.state),
                    Err(e) => format!("reload failed: {e}"),
                }));
                spawn_plugins(client, session, tx);
            });
        }
        Action::Unload { session, slot } => {
            tokio::spawn(async move {
                let r = client
                    .call(proto::PluginUnload {
                        session_id: session.clone(),
                        slot: slot.clone(),
                    })
                    .await;
                let _ = tx.send(Outcome::Status(match r {
                    Ok(_) => format!("unloaded {slot}"),
                    Err(e) => format!("unload failed: {e}"),
                }));
                spawn_plugins(client, session, tx);
            });
        }
        Action::LoadPlugin {
            session,
            slot,
            source,
        } => {
            tokio::spawn(async move {
                let r = client
                    .call(proto::PluginLoad {
                        session_id: session.clone(),
                        slot: slot.clone(),
                        source: Some(source),
                        config: None,
                        env: None,
                    })
                    .await;
                let _ = tx.send(Outcome::Status(match r {
                    Ok(l) => format!("loaded {slot}: {} {}", l.plugin, l.state),
                    Err(e) => format!("load failed: {e}"),
                }));
                spawn_plugins(client, session, tx);
            });
        }
        Action::UiCommand {
            session,
            plugin,
            command,
            args,
        } => {
            tokio::spawn(async move {
                let r = client
                    .call(proto::UiCommand {
                        session_id: session,
                        plugin,
                        command,
                        args,
                    })
                    .await;
                match r {
                    // A button may ask for what a command can (ADR 0018).
                    Ok(result) if pdh_client::sessions::is_command_result(&result) => {
                        let _ = tx.send(Outcome::CommandResult(result));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let _ = tx.send(Outcome::Status(format!("command failed: {e}")));
                    }
                }
            });
        }
        Action::EditConfig { .. } | Action::PasteImage | Action::Quit => {}
    }
}

fn spawn_plugins(
    client: Arc<Client>,
    session: String,
    tx: tokio::sync::mpsc::UnboundedSender<Outcome>,
) {
    tokio::spawn(async move {
        if let Ok(list) = client
            .call(proto::PluginList {
                session_id: session.clone(),
            })
            .await
        {
            let _ = tx.send(Outcome::Plugins(session, list));
        }
    });
}

/// Whether a background open read should fold its events and allow the
/// attach: same connection, not attached, the session is opening and not
/// already attaching (a stale connection, a session already attached, or
/// one already being attached must not fold).
fn peek_folds(same_conn: bool, attached: bool, opening: bool, attaching: bool) -> bool {
    same_conn && !attached && opening && !attaching
}

/// What to do with an attach result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachedDecision {
    /// Stale connection: drop the result.
    Ignore,
    /// Attached: fold, then answer with the held messages.
    SettleOk,
    /// Attach failed: back off, return held messages to the composer.
    SettleErr,
}

fn attached_action(same_conn: bool, ok: bool) -> AttachedDecision {
    if !same_conn {
        AttachedDecision::Ignore
    } else if ok {
        AttachedDecision::SettleOk
    } else {
        AttachedDecision::SettleErr
    }
}

/// A read for `id` arrived on this connection: `id` is attaching from now
/// on; folds the read and returns the `from_seq` to attach from.
fn peek_bookkeeping(
    attaching: &mut BTreeSet<String>,
    app: &mut App,
    id: &str,
    events: Option<Vec<proto::Event>>,
) -> u64 {
    attaching.insert(id.to_owned());
    fold_read(app, id, events)
}

/// `id` attached: moves it from attaching to attached, clears its backoff
/// and an opening status, and returns the held batch (if any).
fn settle_attach(
    attached: &mut BTreeSet<String>,
    attaching: &mut BTreeSet<String>,
    app: &mut App,
    id: &str,
) -> Vec<Action> {
    attaching.remove(id);
    attached.insert(id.to_owned());
    app.attach_succeeded(id);
    if app.status == "opening the session…" || app.status == "sending when the session is ready…"
    {
        app.status.clear();
    }
    app.attach_answered(id)
}

/// `id`'s attach failed: no longer attaching; backs it off (and returns its
/// held messages to the composer if it is the current session).
fn fail_attach(attaching: &mut BTreeSet<String>, app: &mut App, id: &str, error: &str) {
    attaching.remove(id);
    app.attach_failed(id, error);
}

/// After a failed batch (its sent messages already removed): the first
/// held message is the one whose call failed, and it may have reached the
/// daemon (a dropped connection fails a call that was delivered), so it is
/// never sent again. The current session's messages, that one included,
/// go back into the composer; another session's failed one is let go and
/// named, and the rest stay held and go out, in order, ahead of the next
/// message to it (or once it is attached again after a reconnect).
/// Returns the status line.
fn batch_failed_status(app: &mut App, session: &str, error: &str, maybe_delivered: bool) -> String {
    if app.current.as_deref() == Some(session) {
        let n = app.return_held_to_composer(session);
        let what = if n == 1 { "message" } else { "messages" };
        let note = if maybe_delivered {
            " (the first may have been delivered)"
        } else {
            ""
        };
        return format!("submit failed: {error}; {n} held {what} returned to the composer{note}");
    }
    let mut status = format!("submit failed: {error}");
    if maybe_delivered && app.let_go_first_held(session) {
        status.push_str(&format!(
            "; 1 message for {} may have been delivered (not sent again)",
            app::short(session)
        ));
    }
    let left = app
        .pending_submits
        .iter()
        .filter(|(s, ..)| s == session)
        .count();
    if left > 0 {
        let what = if left == 1 { "message" } else { "messages" };
        status.push_str(&format!(
            "; {left} held {what} not sent for {} (they go before the next message to it)",
            app::short(session)
        ));
    }
    status
}

/// Applies a background result; returns the actions it leads to (a
/// command's result, or what to do in a fork a command made).
async fn handle_outcome(
    app: &mut App,
    conn: &mut Option<Conn>,
    outcome: Outcome,
    tx: &Results,
) -> Vec<Action> {
    match outcome {
        Outcome::CommandResult(result) => app.command_result(&result),
        Outcome::Peeked {
            client,
            id,
            events,
            reply,
        } => {
            let from = match conn.as_mut() {
                // The open was started by refresh/attach on this connection;
                // the app is marked `opening` and must fold its read, then
                // allow the attach.
                Some(c)
                    if peek_folds(
                        Arc::ptr_eq(&c.client, &client),
                        c.attached.contains(&id),
                        app.opening.contains(&id),
                        c.attaching.contains(&id),
                    ) =>
                {
                    Some(peek_bookkeeping(&mut c.attaching, app, &id, events))
                }
                // Attached or being attached meanwhile (you opened it), or
                // a stale connection, or disconnected.
                _ => None,
            };
            // No attach here leaves `opening` alone: the open that is
            // attaching (or attached) it settles it, and a new connection
            // already cleared what older ones began.
            let _ = reply.send(from);
            Vec::new()
        }
        Outcome::Attached { client, id, result } => {
            let same_conn = conn
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(&c.client, &client));
            match attached_action(same_conn, result.is_ok()) {
                // An older connection's attach: dropped. The new connection
                // cleared `opening` and opens the session again.
                AttachedDecision::Ignore => Vec::new(),
                AttachedDecision::SettleOk => {
                    let Some(c) = conn.as_mut() else {
                        return Vec::new();
                    };
                    settle_attach(&mut c.attached, &mut c.attaching, app, &id)
                }
                AttachedDecision::SettleErr => {
                    let Some(c) = conn.as_mut() else {
                        return Vec::new();
                    };
                    let e = match result {
                        Ok(()) => "attach failed".to_owned(),
                        Err(e) => e,
                    };
                    fail_attach(&mut c.attaching, app, &id, &e);
                    Vec::new()
                }
            }
        }
        Outcome::BatchDone {
            session,
            batch_id,
            sent,
        } => {
            if !app.batch_outcome(&session, batch_id, sent) {
                app.orphan_result(batch_id, None, false);
                return Vec::new();
            }
            let next: Vec<Action> = app.take_followup_batch(&session).into_iter().collect();
            if next.is_empty() && app.status == "sending when the session is ready…" {
                app.status.clear();
            }
            next
        }
        Outcome::BatchFailed {
            session,
            batch_id,
            sent,
            error,
            maybe_delivered,
        } => {
            if app.batch_outcome(&session, batch_id, sent) {
                app.status = batch_failed_status(app, &session, &error, maybe_delivered);
            } else if let Some(status) = app.orphan_result(batch_id, Some(sent), maybe_delivered) {
                app.status = status;
                // Re-held messages for a session attached meanwhile: nothing
                // else would send them.
                if let Some(c) = conn.as_ref() {
                    return app.reopen_held_batches(&c.attached, &c.attaching, Instant::now());
                }
            }
            Vec::new()
        }
        Outcome::Created(id) => {
            apply_outcome(app, conn, Outcome::Created(id.clone()), tx).await;
            app.forked(&id)
        }
        other => {
            apply_outcome(app, conn, other, tx).await;
            Vec::new()
        }
    }
}

async fn apply_outcome(app: &mut App, conn: &mut Option<Conn>, outcome: Outcome, tx: &Results) {
    match outcome {
        Outcome::CommandResult(_)
        | Outcome::Peeked { .. }
        | Outcome::Attached { .. }
        | Outcome::BatchDone { .. }
        | Outcome::BatchFailed { .. } => {}
        Outcome::Status(s) => app.status = s,
        Outcome::Daemon(status, ms) => {
            app.daemon_pane.status = Some(status);
            app.daemon_pane.latency_ms = Some(ms);
        }
        Outcome::Settings(page) => {
            let rows = native::settings_rows(&page).len();
            app.settings_sel = app.settings_sel.min(rows.saturating_sub(1));
            app.settings_page = Some(page);
        }
        Outcome::Plugins(session, list) => {
            if app.current.as_deref() == Some(session.as_str()) {
                // Slot-bearing plugins first, in slot order.
                let mut list = list;
                list.sort_by(|a, b| {
                    (a.slot.is_none(), &a.slot, &a.plugin).cmp(&(
                        b.slot.is_none(),
                        &b.slot,
                        &b.plugin,
                    ))
                });
                app.plugins = list;
                app.plugin_sel = app.plugin_sel.min(app.plugins.len().saturating_sub(1));
            }
        }
        Outcome::Hits(hits) => {
            if let Some(app::Modal::Search {
                hits: h, selected, ..
            }) = app.modal.as_mut()
            {
                *h = hits;
                *selected = 0;
            }
        }
        Outcome::Connected(_) | Outcome::ConnectFailed(_) => {}
        Outcome::Created(id) => {
            refresh(conn, app, tx).await;
            app.switch_to(&id);
            if let Some(c) = conn.as_ref() {
                open_now(c, app, &id, tx);
            }
            app.focus = app::Focus::Composer;
            app.status = format!("session {}", app::short(&id));
        }
    }
}

/// A profile name (`minimal`) or path, as the daemon will read it.
fn locate_profile(arg: &str, home: &Path) -> PathBuf {
    let expanded = PathBuf::from(shellexpand(arg));
    if expanded.extension().is_some() || expanded.components().count() > 1 {
        return std::path::absolute(&expanded).unwrap_or(expanded);
    }
    let file = format!("{arg}.toml");
    for candidate in [
        home.join("profiles").join(&file),
        PathBuf::from("profiles").join(&file),
    ] {
        if candidate.is_file() {
            return std::path::absolute(&candidate).unwrap_or(candidate);
        }
    }
    expanded
}

fn shellexpand(s: &str) -> String {
    match (s.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) => format!("{home}/{rest}"),
        _ => s.to_owned(),
    }
}

/// Reads a clipboard image, PNG-encodes it and attaches it to the composer.
fn paste_clipboard_image(app: &mut App) {
    let image = arboard::Clipboard::new().and_then(|mut c| c.get_image());
    match image {
        Ok(img) => match attach::encode_png(img.width as u32, img.height as u32, &img.bytes)
            .and_then(|png| attach::image("image/png", &png))
        {
            Ok(image) => add_image(app, image),
            Err(e) => app.status = e.to_string(),
        },
        Err(_) => app.status = "no image on the clipboard".into(),
    }
}

fn attach_image_file(app: &mut App, path: &Path) -> Vec<Action> {
    match attach::image_file(path) {
        Ok(image) => add_image(app, image),
        Err(e) => app.status = e.to_string(),
    }
    Vec::new()
}

fn add_image(app: &mut App, image: proto::Image) {
    app.status = format!("attached image ({} KB)", image.data.len() * 3 / 4 / 1024);
    app.images.push(image);
}

/// Opens the slot's config in `$EDITOR` as TOML, then sends it.
async fn edit_config(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    conn: Option<&Conn>,
    session: &str,
    slot: &str,
    config: &serde_json::Value,
) {
    let Some(c) = conn else { return };
    let text = toml::to_string_pretty(config).unwrap_or_default();
    let path = std::env::temp_dir().join(format!("pdh-{slot}-config.toml"));
    if std::fs::write(&path, &text).is_err() {
        app.status = "could not write a temp file".into();
        return;
    }
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".into());
    let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableFocusChange);
    ratatui::restore();
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("sh")
        .arg(&path)
        .status();
    *terminal = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableBracketedPaste, EnableFocusChange);
    if !status.is_ok_and(|s| s.success()) {
        app.status = "editor exited with an error; config unchanged".into();
        return;
    }
    let edited = std::fs::read_to_string(&path).unwrap_or_default();
    let _ = std::fs::remove_file(&path);
    if edited == text {
        app.status = "config unchanged".into();
        return;
    }
    let value: serde_json::Value = match edited.parse::<toml::Table>() {
        Ok(table) => serde_json::to_value(table).unwrap_or_default(),
        Err(e) => {
            app.status = format!("invalid TOML: {e}");
            return;
        }
    };
    app.status = match c
        .client
        .call(proto::PluginConfigSet {
            session_id: session.to_owned(),
            slot: slot.to_owned(),
            config: value,
        })
        .await
    {
        Ok(l) => format!("{slot} reconfigured: {} {}", l.plugin, l.state),
        Err(e) => format!("config rejected: {e}"),
    };
}
