//! `pdh`: the daemon, and command-line clients of it.
//!
//! ```text
//! pdh daemon [stop|status]
//! pdh run --profile <name|path> [--workspace <dir>] [--resume <id>] [--yes] "prompt"
//! pdh tui | pdh gui
//! pdh log ... ; pdh replay ... ; pdh verify <session.jsonl>
//! ```

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use pdh_daemon::logcli::{self, TreeRoot};
use pdh_daemon::{Approvals, Session, SessionOptions, pdh_home, profile};
use tokio::io::AsyncBufReadExt;

const USAGE: &str = "usage:
  pdh [--safe] <command>    (--safe: built-in plugins only)
  pdh daemon [stop|status|info]   (env PDH_DAEMON_PARENT_PID=<pid>: stop when that process ends; for tests)
  pdh version [--json]
  pdh run --profile <name|path> [--agent <name>] [--codemax] [--code-mode] [--workspace <dir>] [--patch <file>]... [--resume <id>] [--yes] \"prompt\"
  pdh run --in-process [--session <dir> | --resume <dir>] ...   (no daemon)
  pdh tui | pdh gui           (clients; cargo build -p pdh-tui / -p pdh-gui first)
  pdh log tail|tree|list|search|stats|verify|export [<session>|last] ...   (pdh log help)
  pdh replay <session> [--profile <p>] [--swap <slot>=<profile.toml>]... [--live-tools --workspace <dir>] [--yes]
  pdh verify <session.jsonl>
  pdh auth add|remove|test <provider|ENV_NAME> ; pdh auth list   (secrets in the OS keychain)
  pdh models [--refresh] [--provider <slot>] [--profile <p>] [--patch <file>]... [--json]   (the model catalog)
  pdh eval run [--suite <evals dir>] [--agent <name> [--repeat <n>]] [--dist <plugins-dist>] [--patch <file>]...
               [--task <glob>] [--json] [--out <file>] [--update-baseline] [--record-golden] [--no-gate] [--keep]
  pdh eval gate --report <report.json> [--suite <evals dir>] [--baseline <file>] [--json]
  pdh codemax stats [--since <YYYY-MM-DD>] [--implement <provider/model>] [--json]   (handbacks per implement model)
  pdh upgrade --from <worktree> [--repo <dir>] [--skip-tests] [--yes]   (build, test, gate, hand the daemon over)
  pdh update [--check]   (look for a newer PDH release; without --check install it and hand the daemon over; ADR 0046)
  pdh main new [--yes]        (a fresh main session; the current one is archived with a handoff)
  pdh sessions [--all] [--json]   (top-level sessions; --all adds subagents)
  pdh views [<session> | --group <g>] [--global] [--json]   (a session's views, default `last`; --global: the global host's, too or alone)
  pdh ui group select <group> <session> | show <group> [--json]   (the session a group of TUI panes follows)
  pdh ui preview <plugin dir | name> [--view <v>] [--events <file>] [--steps <file>] [--state <json>] [--width <n>] [--png <out.png>] [--json]";

const LOG_USAGE: &str = "usage (<session>, anywhere among the arguments, is a session dir, an id or unique id prefix under $PDH_HOME/sessions, or `last`, the default):
  pdh log tail   [<session>] [-f]
  pdh log tree   [<session>] [<call_id> | --turn <n>]
  pdh log list   [<session>] [--topic <glob>] [--plugin <id>] [--call-id <id>] [--since <seq>] [--limit <n>] [--json]
  pdh log search [<session>] <fts query> [--limit <n>]
  pdh log stats  [<session>] [--time] [--tree] [--json]
  pdh log stats  [<session> | --all] --tokens [--since <date>] [--tree] [--json]
  pdh log verify [<session>]
  pdh log export [<session>] [--otlp <url>]";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_env("PDH_LOG"))
        .with_writer(std::io::stderr)
        .init();
    pdh_daemon::init_tls();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // `pdh --safe <command>`: built-in plugins only, for this command and
    // anything it starts (a daemon, the TUI).
    if args.first().is_some_and(|a| a == "--safe") {
        args.remove(0);
        profile::set_safe();
    }
    match args.first().map(String::as_str) {
        Some("run") => run(&args[1..]).await,
        Some("daemon") => daemon(&args[1..]).await,
        Some("tui") => client("pdh-tui", &args[1..]),
        Some("gui") => client("pdh-gui", &args[1..]),
        Some("log") => log(&args[1..]).await,
        Some("auth") => auth(&args[1..]).await,
        Some("models") => models(&args[1..]).await,
        Some("eval") => eval(&args[1..]).await,
        Some("codemax") => codemax(&args[1..]),
        Some("upgrade") => upgrade(&args[1..]).await,
        Some("update") => update_cmd(&args[1..]).await,
        Some("main") => main_session(&args[1..]).await,
        Some("sessions") => sessions_cmd(&args[1..]).await,
        Some("views") => views_cmd(&args[1..]).await,
        Some("ui") => ui(&args[1..]).await,
        Some("version") => {
            let v = serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "protocol": pdh_client::pdh_protocol::PROTOCOL_VERSION,
                "binary_hash": pdh_daemon::eval::current_binary_hash(),
            });
            if args.get(1).is_some_and(|a| a == "--json") {
                println!("{v}");
            } else {
                println!(
                    "pdh {} (protocol {}){}",
                    v["version"].as_str().unwrap_or_default(),
                    v["protocol"],
                    if pdh_daemon::WEB_ENABLED {
                        ""
                    } else {
                        " (no-web)"
                    }
                );
            }
            Ok(())
        }
        Some("replay") => replay(&args[1..]).await,
        Some("verify") => {
            let path = args.get(1).context(USAGE)?;
            let report = pdh_log::verify(path).with_context(|| format!("verifying {path}"))?;
            println!("ok: {} events, head {}", report.count, report.head);
            Ok(())
        }
        Some("--version") | None => {
            let variant = if pdh_daemon::WEB_ENABLED {
                ""
            } else {
                " (no-web)"
            };
            println!("pdh {}{variant}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => bail!(USAGE),
    }
}

struct RunArgs {
    profile: Option<String>,
    workspace: PathBuf,
    session_dir: Option<PathBuf>,
    resume: Option<String>,
    yes: bool,
    in_process: bool,
    patches: Vec<PathBuf>,
    agent: Option<String>,
    /// Codemax (ADR 0025); `--profile codemaxing` is `coding` with it on.
    codemax: Option<bool>,
    /// Code mode (ADR 0030): `code.run` beside the direct tools.
    code_mode: Option<bool>,
    prompt: String,
}

fn run_args(args: &[String]) -> Result<RunArgs> {
    let mut out = RunArgs {
        profile: None,
        workspace: std::env::current_dir()?,
        session_dir: None,
        resume: None,
        yes: false,
        in_process: false,
        patches: Vec::new(),
        agent: None,
        codemax: None,
        code_mode: None,
        prompt: String::new(),
    };
    let mut prompt = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--profile" => out.profile = Some(value()?.clone()),
            "--workspace" => out.workspace = PathBuf::from(value()?),
            // A session dir of your choosing means running in this process.
            "--session" => {
                out.session_dir = Some(PathBuf::from(value()?));
                out.in_process = true;
            }
            "--resume" => out.resume = Some(value()?.clone()),
            "--yes" => out.yes = true,
            "--agent" => out.agent = Some(value()?.clone()),
            "--codemax" => out.codemax = Some(true),
            "--code-mode" => out.code_mode = Some(true),
            "--in-process" => out.in_process = true,
            "--patch" => out.patches.push(std::path::absolute(value()?)?),
            flag if flag.starts_with("--") => bail!("unknown flag {flag}\n{USAGE}"),
            text if prompt.is_none() => prompt = Some(text.to_owned()),
            extra => bail!("unexpected argument {extra:?}\n{USAGE}"),
        }
    }
    out.prompt = prompt.context(USAGE)?;
    if let Some((name, codemax)) = out.profile.as_deref().and_then(profile::alias) {
        out.profile = Some(name.to_owned());
        out.codemax = out.codemax.or(Some(codemax));
    }
    out.workspace = out
        .workspace
        .canonicalize()
        .with_context(|| format!("workspace {}", out.workspace.display()))?;
    Ok(out)
}

async fn run(args: &[String]) -> Result<()> {
    let args = run_args(args)?;
    if args.in_process {
        run_in_process(args).await
    } else {
        run_client(args).await
    }
}

/// The session id of `<home>/sessions/<id>` (or any dir named by a session
/// id), or `None` when the dir does not name one. The daemon's leftover
/// sweep labels a session's containers from the log's path, so the folder
/// and the session id must agree.
fn session_id_from_dir(dir: &std::path::Path) -> Option<pdh_log::SessionId> {
    let name = dir.file_name()?;
    let uuid = name.to_string_lossy().parse::<uuid::Uuid>().ok()?;
    Some(pdh_log::SessionId(uuid))
}

/// Phase 3's path: the session lives in this process.
async fn run_in_process(args: RunArgs) -> Result<()> {
    let home = pdh_home();
    let profile = profile::locate(args.profile.as_deref().unwrap_or("minimal"), &home)?;
    let (session_dir, resume) = match (&args.resume, args.session_dir) {
        (Some(dir), _) => (PathBuf::from(dir), true),
        (None, Some(dir)) => (dir, false),
        (None, None) => {
            let id = pdh_log::SessionId::new();
            (home.join("sessions").join(id.to_string()), false)
        }
    };
    std::fs::create_dir_all(&session_dir)
        .with_context(|| format!("creating {}", session_dir.display()))?;
    // The composed profile (built-in, profile, $PDH_HOME patch, --patch)
    // is what the session runs from and watches.
    let mut composed = profile::compose_with(&profile, &home, &args.patches, profile::safe_mode())?;
    std::fs::write(
        session_dir.join("profile.base.toml"),
        toml::to_string(&composed.profile)?,
    )?;
    if let Some(name) = &args.agent {
        let agent = pdh_daemon::agent::load(&pdh_daemon::agent::locate(
            name,
            &home,
            Some(&args.workspace),
        )?)?;
        // The user's Settings budgets win per field over the agent's.
        let budgets = if profile::safe_mode() {
            serde_json::json!({})
        } else {
            pdh_daemon::user_settings::UserSettings::load_or_default(&home)
                .map(|u| u.budgets())
                .unwrap_or_else(|| serde_json::json!({}))
        };
        pdh_daemon::agent::apply_with_settings(&mut composed.profile, &agent, &budgets)?;
    }
    if !profile::safe_mode() {
        let saved = pdh_daemon::user_settings::UserSettings::load_or_default(&home)
            .and_then(|u| u.agent_step_limit);
        pdh_daemon::settings::global_agent_step_limit(&mut composed.profile, saved);
    }
    let effective = session_dir.join("profile.toml");
    std::fs::write(&effective, toml::to_string(&composed.profile)?)?;
    let granted = pdh_client::granted_env(&effective);
    let session = Session::start_with(
        SessionOptions {
            profile: effective,
            workspace: args.workspace,
            log_path: session_dir.join("session.jsonl"),
            resume,
            approvals: if args.yes {
                Approvals::Always(true)
            } else {
                Approvals::Stdin
            },
            transcript: Some(Box::new(std::io::stdout())),
            redaction_key: None,
            replay: None,
            session_id: session_id_from_dir(&session_dir),
            // This process is the client: its env wins over the keychain,
            // as it does for `pdh run` through the daemon.
            env: granted,
            layers: Some(composed.layers_json()),
        },
        pdh_daemon::Links {
            credentials: keychain(&home),
            ..Default::default()
        },
    )
    .await?;
    let outcome = session.run_turn(&args.prompt).await;
    session.shutdown().await?;
    eprintln!("session: {} (resume with --resume)", session_dir.display());
    outcome?;
    Ok(())
}

/// `pdh main new [--yes]`: starts a fresh main session (ADR 0023); the
/// current one moves to the Archive and the new one starts with a handoff.
/// A connection to the daemon, starting it when needed.
async fn connect(name: &str) -> Result<pdh_client::Client> {
    let mut endpoint = pdh_client::Endpoint::new(pdh_home(), name);
    endpoint.pdh_bin = std::env::current_exe().ok();
    let (client, _notices) = pdh_client::connect_or_start(&endpoint).await?;
    Ok(client)
}

/// `pdh sessions [--all] [--json]` (ADR 0044).
async fn sessions_cmd(args: &[String]) -> Result<()> {
    use pdh_client::pdh_protocol as proto;
    use pdh_daemon::listcli;
    let (mut all, mut json) = (false, false);
    for arg in args {
        match arg.as_str() {
            "--all" => all = true,
            "--json" => json = true,
            other => bail!("unknown argument {other}; usage: pdh sessions [--all] [--json]"),
        }
    }
    let client = connect("pdh-sessions").await?;
    let list = client.call(proto::SessionList {}).await?;
    let workspaces = client.call(proto::WorkspaceList {}).await?;
    let rows = listcli::session_rows(&list, &workspaces, all);
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        println!("{}", listcli::table(&rows, &listcli::SESSION_COLUMNS));
    }
    Ok(())
}

/// `pdh ui group select <group> <session>` and `pdh ui group show <group>
/// [--json]` (ADR 0044): steer or read a client group.
async fn ui_group(args: &[String]) -> Result<()> {
    use pdh_client::pdh_protocol as proto;
    const USAGE: &str =
        "usage: pdh ui group select <group> <session> | pdh ui group show <group> [--json]";
    let json = args.iter().any(|a| a == "--json");
    let words: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| *a != "--json")
        .collect();
    let client = connect("pdh-ui-group").await?;
    match words.as_slice() {
        ["select", group, session] => {
            // Resolve a prefix the way `pdh log` does, so scripts can pass
            // a short id; an unknown one is refused, not stored.
            let id = session_id_of(session)?;
            let g = client
                .call(proto::UiGroupSelect {
                    group: (*group).to_owned(),
                    session_id: id,
                })
                .await?;
            if json {
                println!("{}", serde_json::to_string(&g)?);
            }
        }
        ["show", group] => {
            let g = client
                .call(proto::UiGroupGet {
                    group: (*group).to_owned(),
                })
                .await?;
            if json {
                println!("{}", serde_json::to_string(&g)?);
            } else {
                println!("{}", g.session_id.as_deref().unwrap_or("(none)"));
            }
        }
        _ => bail!(USAGE),
    }
    Ok(())
}

/// A session id from an id, a unique prefix or a session folder.
fn session_id_of(arg: &str) -> Result<String> {
    let log = logcli::resolve_session(arg, &pdh_home())?;
    log.parent()
        .and_then(|d| d.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .context("a session folder")
}

/// `pdh views [<session>] [--global] [--json]` (ADR 0044): read from the
/// log (`log.read` compact), so nothing attaches.
async fn views_cmd(args: &[String]) -> Result<()> {
    use pdh_client::pdh_protocol as proto;
    use pdh_daemon::listcli;
    const USAGE: &str = "usage: pdh views [<session> | --group <g>] [--global] [--json]";
    let (mut global, mut json, mut session) = (false, false, None);
    let mut group = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--global" => global = true,
            "--json" => json = true,
            "--group" => group = Some(it.next().context(USAGE)?.clone()),
            other if other.starts_with('-') => bail!("unknown argument {other}; {USAGE}"),
            other if session.is_none() => session = Some(other.to_owned()),
            other => bail!("one session only (got {other}); {USAGE}"),
        }
    }
    let client = connect("pdh-views").await?;
    if group.is_some() && session.is_some() {
        bail!("a session or --group, not both; {USAGE}");
    }
    // --group: its session, if it has one (else none, as with --global
    // alone).
    let session = match group {
        Some(group) => client
            .call(proto::UiGroupGet { group })
            .await?
            .session_id
            .or(session),
        None => session,
    };
    let grouped = args.iter().any(|a| a == "--group");
    // A session: the one named, or `last` unless --global stands alone.
    let session = match (session, global || grouped) {
        (Some(s), _) => Some(s),
        (None, false) => Some("last".to_owned()),
        (None, true) => None,
    };
    async fn read(client: &pdh_client::Client, id: &str) -> Result<pdh_client::Transcript> {
        let mut events = Vec::new();
        let mut from_seq = 0;
        loop {
            let page = client
                .call(proto::LogRead {
                    session_id: id.to_owned(),
                    from_seq,
                    limit: None,
                    topics: vec!["ui.view.*".into()],
                    compact: true,
                })
                .await
                .with_context(|| format!("reading session {id}"))?;
            events.extend(page.events);
            match page.next {
                Some(next) if next > from_seq => from_seq = next,
                _ => break,
            }
        }
        Ok(pdh_client::Transcript::from_events(&events))
    }
    let mut rows = Vec::new();
    if let Some(arg) = session {
        // `last` is the newest session the daemon lists, never the hidden
        // global host (whose log is written often).
        let id = if arg == "last" {
            let list = client.call(proto::SessionList {}).await?;
            list.iter()
                .max_by(|a, b| a.updated.cmp(&b.updated))
                .map(|s| s.session_id.clone())
                .context("no sessions")?
        } else {
            session_id_of(&arg)?
        };
        // The global host named by id is still the global host: its views
        // open with --global.
        let host = client.call(proto::SessionGlobal {}).await?.session_id;
        if id == host {
            global = true;
        } else {
            rows.extend(listcli::view_rows(&read(&client, &id).await?, false));
        }
    }
    if global {
        let host = client.call(proto::SessionGlobal {}).await?;
        rows.extend(listcli::view_rows(
            &read(&client, &host.session_id).await?,
            true,
        ));
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        println!("{}", listcli::table(&rows, &listcli::VIEW_COLUMNS));
    }
    Ok(())
}

async fn main_session(args: &[String]) -> Result<()> {
    use pdh_client::pdh_protocol as proto;
    let mut yes = false;
    match args.first().map(String::as_str) {
        Some("new") => {}
        _ => bail!("usage: pdh main new [--yes]"),
    }
    for arg in &args[1..] {
        match arg.as_str() {
            "--yes" | "-y" => yes = true,
            other => bail!("unknown argument {other}; usage: pdh main new [--yes]"),
        }
    }
    if !yes {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            bail!("stdin is not a terminal: pass --yes to start a fresh main session");
        }
        eprint!("Start a fresh main session? The current one is archived. [y/N] ");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            eprintln!("nothing changed");
            return Ok(());
        }
    }
    let home = pdh_home();
    let mut endpoint = pdh_client::Endpoint::new(home, "pdh-main");
    endpoint.pdh_bin = std::env::current_exe().ok();
    let (client, _notices) = pdh_client::connect_or_start(&endpoint).await?;
    let rotated = client
        .call(proto::SessionMainNew { profile: None })
        .await
        .context("starting a fresh main session")?;
    println!("main session: {}", rotated.session_id);
    match &rotated.previous {
        Some(old) => {
            println!("previous: {old} (archived)");
            println!();
            println!("{}", rotated.handoff);
        }
        None => println!("previous: none (this is the first main session)"),
    }
    Ok(())
}

/// A thin protocol client: the session lives in the daemon (started if
/// needed) and outlives this process.
async fn run_client(args: RunArgs) -> Result<()> {
    use pdh_client::pdh_protocol as proto;
    let home = pdh_home();
    let mut endpoint = pdh_client::Endpoint::new(home.clone(), "pdh-run");
    endpoint.pdh_bin = std::env::current_exe().ok();
    let (client, mut notices) = pdh_client::connect_or_start(&endpoint).await?;

    let profile = match &args.profile {
        Some(p) => Some(std::path::absolute(profile::locate(p, &home)?)?),
        None if args.resume.is_none() => {
            Some(std::path::absolute(profile::locate("minimal", &home)?)?)
        }
        None => None,
    };
    // Names granted by the profile or any --patch (provider presets grant
    // their key env there).
    let mut env = profile
        .as_deref()
        .map(pdh_client::granted_env)
        .unwrap_or_default();
    for patch in &args.patches {
        env.extend(pdh_client::granted_env(patch));
    }
    let session_id = match &args.resume {
        Some(arg) => {
            // An id, or a session dir named by its id.
            PathBuf::from(arg)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| arg.clone())
        }
        None => {
            let created = client
                .call(proto::SessionCreate {
                    profile: profile.clone().context("a profile is needed")?,
                    workspace: args.workspace.clone(),
                    env: env.clone(),
                    title: None,
                    patches: args.patches.clone(),
                    safe: profile::safe_mode(),
                    agent: args.agent.clone(),
                    codemax: args.codemax,
                    code_mode: args.code_mode,
                })
                .await?;
            created.session_id
        }
    };
    let attached = client
        .call(proto::SessionAttach {
            session_id: session_id.clone(),
            topics: Vec::new(),
            from_seq: None,
            compact: false,
            env: env.clone(),
        })
        .await?;
    let submitted = client
        .call(proto::TurnSubmit {
            session_id: session_id.clone(),
            text: args.prompt.clone(),
            images: Vec::new(),
            when: None,
        })
        .await?;
    tracing::debug!(turn = submitted.turn, head = ?attached.head, "turn submitted");

    let mut printer = pdh_daemon::printer::Printer::new(Box::new(std::io::stdout()));
    let mut stdin = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let terminal = std::io::stdin();
    let interactive = std::io::IsTerminal::is_terminal(&terminal);
    let mut client = client;
    let mut last_seq = attached.head;
    // Approvals already waiting (a resumed session).
    let mut approvals: std::collections::VecDeque<_> = attached
        .pending_approvals
        .into_iter()
        .map(|p| (session_id.clone(), p))
        .collect();
    let mut prompting = false;
    let mut input = Vec::new();
    // Subagent sessions (`agent.run`) this run has attached to: their
    // approvals are asked here too, or the parent's turn would wait forever.
    let mut children: std::collections::BTreeMap<String, Option<u64>> = Default::default();
    let outcome: Result<()> = loop {
        if !prompting && let Some((from, request)) = approvals.front() {
            let sub = (from != &session_id).then(|| short_id(from));
            let immediate = if args.yes && !request.guarded {
                Some(true)
            } else if !interactive && request.name == "loop.continue" {
                Some(false)
            } else {
                print_approval(&mut printer, args.yes, sub, request);
                if interactive {
                    prompting = true;
                    None
                } else {
                    Some(
                        matches!(stdin.next_line().await, Ok(Some(line)) if line.trim().eq_ignore_ascii_case("y")),
                    )
                }
            };
            if let Some(approved) = immediate {
                respond(&client, from, request.call_id.clone(), approved).await;
                approvals.pop_front();
                continue;
            }
        }
        let notice = tokio::select! {
            biased;
            notice = notices.recv() => notice,
            _ = tokio::signal::ctrl_c() => {
                printer.finish();
                eprintln!("cancelling the turn…");
                let _ = client.call(proto::TurnCancel { session_id: session_id.clone() }).await;
                continue;
            }
            approved = terminal_approval(&terminal, &mut input), if prompting => {
                if let Some((from, request)) = approvals.pop_front() {
                    respond(&client, &from, request.call_id, approved).await;
                }
                prompting = false;
                input.clear();
                continue;
            }
        };
        let Some(notice) = notice else {
            if prompting {
                eprintln!();
                prompting = false;
                input.clear();
            }
            // The daemon went away (an upgrade hands over to a new one, or
            // it restarted): reconnect and pick up after the last event.
            printer.finish();
            eprintln!("reconnecting to the daemon…");
            match reattach(&endpoint, &session_id, &env, last_seq).await {
                Ok((c, n)) => {
                    client = c;
                    notices = n;
                    let mut kept = std::collections::BTreeMap::new();
                    for (child, last) in std::mem::take(&mut children) {
                        let attach = proto::SessionAttach {
                            session_id: child.clone(),
                            topics: Vec::new(),
                            from_seq: last.map(|s| s + 1),
                            compact: false,
                            env: env.clone(),
                        };
                        if client.call(attach).await.is_ok() {
                            kept.insert(child, last);
                        }
                    }
                    children = kept;
                    approvals
                        .retain(|(from, _)| from == &session_id || children.contains_key(from));
                    continue;
                }
                Err(error) => break Err(error.context("the daemon closed the connection")),
            }
        };
        let proto::Notice::Event {
            session_id: from,
            event,
        } = notice
        else {
            continue;
        };
        let topic = event.topic.as_str();
        let closes_prompt = |session: &String, request: &proto::PendingApproval| {
            if session == &from {
                match topic {
                    "tool.call.approval.resolved" => event.payload["call_id"] == request.call_id,
                    "session.turn.finished"
                    | "session.turn.failed"
                    | "session.turn.cancelled"
                    | "session.turn.incomplete" => true,
                    _ => false,
                }
            } else {
                from == session_id
                    && topic == "subagent.finished"
                    && event.payload["child"] == *session
            }
        };
        // Ignore replayed events when closing an approval loaded by attach.
        let last = if from == session_id {
            last_seq
        } else {
            children.get(&from).copied().flatten()
        };
        if last.is_some_and(|s| event.seq <= s) {
            continue;
        }
        if prompting
            && approvals
                .front()
                .is_some_and(|(session, request)| closes_prompt(session, request))
        {
            eprintln!("\n(approval no longer pending)");
            prompting = false;
            input.clear();
        }
        approvals.retain(|(session, request)| !closes_prompt(session, request));
        if from != session_id {
            // A subagent's event: show its tool calls, ask its approvals.
            let Some(last) = children.get_mut(&from) else {
                continue;
            };
            *last = Some(event.seq);
            let tag = short_id(&from);
            let p = &event.payload;
            match event.topic.as_str() {
                "tool.call.started" => {
                    printer.finish();
                    println!(
                        "  ↳ [sub {tag}] {} {}",
                        p["name"].as_str().unwrap_or("?"),
                        clip(&p["input"].to_string(), 100)
                    );
                }
                "session.turn.incomplete" => {
                    printer.finish();
                    eprintln!(
                        "  ↳ [sub {tag}] {}",
                        p["message"].as_str().unwrap_or("Turn incomplete")
                    );
                }
                "tool.call.approval.requested" => {
                    approvals.push_back((from, pending_from(p, event.seq)));
                }
                _ => {}
            }
            continue;
        }
        last_seq = Some(event.seq);
        printer.event(&event);
        let p = &event.payload;
        match event.topic.as_str() {
            "tool.call.approval.requested" => {
                approvals.push_back((from, pending_from(p, event.seq)));
            }
            "subagent.started" => {
                let Some(child) = p["child"].as_str().map(str::to_owned) else {
                    continue;
                };
                let attach = proto::SessionAttach {
                    session_id: child.clone(),
                    topics: Vec::new(),
                    from_seq: None,
                    compact: false,
                    env: env.clone(),
                };
                match client.call(attach).await {
                    Ok(attached) => {
                        children.insert(child.clone(), attached.head);
                        approvals.extend(
                            attached
                                .pending_approvals
                                .into_iter()
                                .map(|p| (child.clone(), p)),
                        );
                    }
                    Err(error) => {
                        printer.finish();
                        eprintln!(
                            "could not attach to subagent {child} ({error}); answer its approvals in `pdh tui`"
                        );
                    }
                }
            }
            "subagent.finished" => {
                if let Some(child) = p["child"].as_str()
                    && children.remove(child).is_some()
                {
                    let _ = client
                        .call(proto::SessionDetach {
                            session_id: child.to_owned(),
                        })
                        .await;
                }
            }
            "session.turn.finished" => match p["error"].as_str() {
                Some(error) => break Err(anyhow::anyhow!("turn stopped: {error}")),
                None => break Ok(()),
            },
            "session.turn.incomplete" => {
                break Err(pdh_daemon::DaemonError::Incomplete(
                    p["message"]
                        .as_str()
                        .unwrap_or("Turn incomplete")
                        .to_owned(),
                )
                .into());
            }
            "session.turn.failed" => {
                break Err(anyhow::anyhow!(
                    "{}",
                    p["error"].as_str().unwrap_or("the turn failed")
                ));
            }
            "session.turn.cancelled" => break Err(anyhow::anyhow!("turn cancelled")),
            _ => {}
        }
    };
    if prompting {
        eprintln!();
    }
    printer.finish();
    let _ = client
        .call(proto::SessionDetach {
            session_id: session_id.clone(),
        })
        .await;
    eprintln!("session: {session_id} (resume with --resume {session_id})");
    outcome
}

fn pending_from(p: &serde_json::Value, seq: u64) -> pdh_client::pdh_protocol::PendingApproval {
    pdh_client::pdh_protocol::PendingApproval {
        call_id: p["call_id"].as_str().unwrap_or_default().to_owned(),
        name: p["name"].as_str().unwrap_or_default().to_owned(),
        input: p["input"].clone(),
        seq,
        reason: p["reason"].as_str().map(str::to_owned),
        guarded: p["guarded"] == true,
    }
}

/// The tail of a session id (ids are time-ordered, so the head repeats).
fn short_id(id: &str) -> &str {
    &id[id.len().saturating_sub(8)..]
}

fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_owned(),
    }
}

fn print_approval(
    printer: &mut pdh_daemon::printer::Printer,
    yes: bool,
    sub: Option<&str>,
    request: &pdh_client::pdh_protocol::PendingApproval,
) {
    use std::io::Write as _;
    let step_limit = request.name == "loop.continue";
    printer.finish();
    if request.guarded && yes {
        eprintln!("guarded request (needs a human): answer below; --yes does not apply");
    }
    let who = sub.map(|s| format!("[sub {s}] ")).unwrap_or_default();
    if let Some(reason) = request.reason.as_deref().filter(|_| step_limit) {
        eprint!("{who}{reason} [y/N] ");
    } else {
        eprint!(
            "{who}approve {} {}? [y/N] ",
            if request.name.is_empty() {
                "?"
            } else {
                &request.name
            },
            request.input
        );
    }
    let _ = std::io::stderr().flush();
}

/// A canonical terminal becomes readable when a line is ready. Check it
/// without starting a background stdin read that could outlive this prompt.
#[cfg(unix)]
async fn terminal_approval(stdin: &impl std::os::fd::AsFd, input: &mut Vec<u8>) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let mut ticks = tokio::time::interval(std::time::Duration::from_millis(30));
    loop {
        ticks.tick().await;
        let mut fds = [PollFd::new(stdin, PollFlags::IN)];
        match poll(
            &mut fds,
            Some(&Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            }),
        ) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return false,
            Ok(_) => {}
        }
        // Read at most one canonical line, without prefetching the next one.
        let mut byte = [0];
        match rustix::io::read(stdin, &mut byte) {
            Ok(0) => return false,
            Ok(_) if byte[0] == b'\n' => {
                return String::from_utf8_lossy(input)
                    .trim()
                    .eq_ignore_ascii_case("y");
            }
            Ok(_) => input.push(byte[0]),
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return false,
        }
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
#[allow(clippy::unwrap_used)]
async fn dismissed_terminal_approval_leaves_input_for_next_prompt() {
    use std::io::Write as _;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let (read, mut write) = UnixStream::pair().unwrap();
    let mut input = Vec::new();
    // A prompt can stop without waiting for input (unlike tokio::io::stdin's
    // background read). No read is left running to consume a later answer.
    assert!(
        tokio::time::timeout(
            Duration::from_millis(50),
            terminal_approval(&read, &mut input)
        )
        .await
        .is_err()
    );
    write.write_all(b"y\nn\n").unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), terminal_approval(&read, &mut input))
            .await
            .unwrap()
    );
    input.clear();
    assert!(
        !tokio::time::timeout(Duration::from_secs(1), terminal_approval(&read, &mut input))
            .await
            .unwrap()
    );
    assert_eq!(input, b"n");
}

async fn respond(client: &pdh_client::Client, session_id: &str, call_id: String, approved: bool) {
    let answer = pdh_client::pdh_protocol::ApprovalRespond {
        session_id: session_id.to_owned(),
        call_id,
        approved,
        stop: false,
    };
    if let Err(error) = client.call(answer).await {
        tracing::warn!(%error, "answering an approval");
    }
}

/// Connects again (starting a daemon if none answers) and attaches to
/// `session_id` from just after `last_seq`; retries for up to a minute.
async fn reattach(
    endpoint: &pdh_client::Endpoint,
    session_id: &str,
    env: &std::collections::BTreeMap<String, String>,
    last_seq: Option<u64>,
) -> Result<(pdh_client::Client, pdh_client::Notices)> {
    use pdh_client::pdh_protocol as proto;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let attempt = async {
            let (client, notices) = pdh_client::connect_or_start(endpoint).await?;
            client
                .call(proto::SessionAttach {
                    session_id: session_id.to_owned(),
                    topics: Vec::new(),
                    from_seq: last_seq.map(|s| s + 1),
                    compact: false,
                    env: env.clone(),
                })
                .await?;
            anyhow::Ok((client, notices))
        };
        match attempt.await {
            Ok(connected) => return Ok(connected),
            Err(error) if tokio::time::Instant::now() >= deadline => return Err(error),
            Err(error) => {
                tracing::debug!(%error, "reattaching");
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    }
}

/// `pdh daemon` runs it in the foreground until Ctrl-C or SIGTERM (or, with
/// `PDH_DAEMON_PARENT_PID=<pid>`, until that process ends: test harnesses set
/// it so their daemons don't outlive them; see `parent_watch`);
/// `pdh daemon stop` stops the running one; `pdh daemon status` reports it.
async fn daemon(args: &[String]) -> Result<()> {
    use pdh_daemon::server::{Daemon, DaemonConfig, ServeOptions, new_token};
    let home = pdh_home();
    let mut takeover = false;
    match args.first().map(String::as_str) {
        None => {}
        // Started by an upgrade: the handoff arrives on stdin (ADR 0013).
        Some("--takeover") => takeover = true,
        Some("info") => {
            let info =
                pdh_client::pdh_protocol::runtime::read(&home).context("no daemon is running")?;
            let (client, _notices) =
                pdh_client::Client::connect(&info.socket, &info.token, "pdh-daemon-info").await?;
            let info = client
                .call(pdh_client::pdh_protocol::DaemonInfo::default())
                .await?;
            println!("{}", serde_json::to_string_pretty(&info)?);
            return Ok(());
        }
        Some("status") => {
            match pdh_client::pdh_protocol::runtime::read(&home) {
                Some(info) => println!(
                    "pid {}\nsocket {}\nwebsocket {}",
                    info.pid,
                    info.socket.display(),
                    info.ws_url.as_deref().unwrap_or("-")
                ),
                None => println!("no daemon running ({})", home.display()),
            }
            return Ok(());
        }
        Some("stop") => {
            let info =
                pdh_client::pdh_protocol::runtime::read(&home).context("no daemon is running")?;
            let status = std::process::Command::new("kill")
                .arg(info.pid.to_string())
                .status()?;
            if !status.success() {
                bail!("could not signal pid {}", info.pid);
            }
            // Wait for it to exit: it closes its sessions on the way out, and a
            // daemon started before then would resume them while it still
            // writes their logs.
            // Alive unless gone or a zombie (exited, its parent client has
            // not reaped it yet).
            let alive = || {
                std::process::Command::new("ps")
                    .args(["-o", "stat=", "-p", &info.pid.to_string()])
                    .output()
                    .is_ok_and(|o| {
                        let stat = String::from_utf8_lossy(&o.stdout);
                        let stat = stat.trim();
                        !stat.is_empty() && !stat.starts_with('Z')
                    })
            };
            // Generous: closing many sessions on a busy machine takes a while.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while alive() {
                if std::time::Instant::now() > deadline {
                    bail!("pid {} is still shutting down after 60s", info.pid);
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            println!("stopped pid {}", info.pid);
            return Ok(());
        }
        Some(other) => bail!("unknown daemon command {other:?}\n{USAGE}"),
    }
    // Clients start the daemon wherever they run (a Rex pane in `~`):
    // work where its data is, which it reads relative to here.
    if let (Ok(cwd), Ok(exe)) = (std::env::current_dir(), std::env::current_exe())
        && let Some(root) = profile::data_root(&cwd, &exe, &home)
    {
        std::env::set_current_dir(&root)
            .with_context(|| format!("working in {}", root.display()))?;
        eprintln!(
            "started in {}: working in {} (its profiles/)",
            cwd.display(),
            root.display()
        );
    }
    let handoff: Option<pdh_daemon::server::upgrade::Handoff> = if takeover {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
        Some(serde_json::from_str(&text).context("reading the handoff")?)
    } else {
        None
    };
    let socket = handoff.as_ref().map(|_| {
        pdh_daemon::server::upgrade::next_socket(&pdh_client::pdh_protocol::runtime::socket_path(
            &home,
        ))
    });
    let served = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.clone(),
            token: new_token()?,
            redaction_key: None,
            safe: profile::safe_mode(),
            credentials: keychain(&home),
        },
        socket,
        websocket: true,
        write_runtime_info: handoff.is_none(),
    })
    .await;
    let mut daemon = match served {
        Ok(d) => d,
        Err(e) => {
            if handoff.is_some() {
                println!("failed: {e}");
            }
            return Err(e.into());
        }
    };
    if let Some(handoff) = handoff {
        match daemon.take_over(handoff).await {
            Ok(resumed) => {
                eprintln!(
                    "pdh daemon {} took over ({} sessions resumed)",
                    std::process::id(),
                    resumed.len()
                );
                println!("ready {}", std::process::id());
            }
            Err(e) => {
                println!("failed: {e}");
                let _ = std::fs::remove_file(&daemon.socket);
                return Err(e.into());
            }
        }
    }
    eprintln!(
        "pdh daemon {} listening on {}{}",
        std::process::id(),
        daemon.socket.display(),
        daemon
            .ws_addr
            .map(|a| format!(" and ws://{a}"))
            .unwrap_or_default()
    );
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let stop = daemon.stop_token();
    // A test harness owns this daemon: stop when it ends (PDH_DAEMON_PARENT_PID).
    let parent = pdh_daemon::parent_watch::from_env();
    if let Some(pid) = parent {
        eprintln!(
            "pdh daemon watches pid {pid} ({})",
            pdh_daemon::parent_watch::ENV
        );
    }
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
        // Handed over to a new daemon.
        () = stop.cancelled() => {}
        () = pdh_daemon::parent_watch::parent_ended(parent) => {
            eprintln!("pdh daemon: pid {} ended", parent.unwrap_or_default());
        }
    }
    eprintln!("pdh daemon stopping");
    daemon.shutdown().await;
    Ok(())
}

/// Runs the TUI (`pdh-tui`, next to this binary or on PATH).
/// Runs a client binary (`pdh-tui`, `pdh-gui`) next to this one, else from
/// `PATH`.
fn client(name: &str, args: &[String]) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe()?;
    let sibling = exe.with_file_name(name);
    let bin = if sibling.is_file() {
        sibling
    } else {
        PathBuf::from(name)
    };
    let mut command = std::process::Command::new(&bin);
    command.args(args).env("PDH_BIN", &exe);
    if profile::safe_mode() {
        command.env("PDH_SAFE", "1");
    }
    let error = command.exec();
    bail!(
        "running {}: {error} (build it: cargo build -p {name})",
        bin.display()
    )
}

/// Splits `pdh log <cmd> [<session>] rest...` where the session is optional
/// (defaults to `last`) and recognised as the first non-flag argument that
/// resolves to a session.
async fn log(args: &[String]) -> Result<()> {
    let Some(cmd) = args.first().map(String::as_str) else {
        bail!(LOG_USAGE)
    };
    if cmd == "help" {
        println!("{LOG_USAGE}");
        return Ok(());
    }
    let home = pdh_home();
    let (log, rest) = logcli::split_args(cmd, &args[1..], &home)?;
    let flag = |name: &str| {
        rest.iter()
            .position(|a| a == name)
            .and_then(|i| rest.get(i + 1))
            .cloned()
    };
    let positional: Vec<&String> = {
        let mut out = Vec::new();
        let mut it = rest.iter();
        while let Some(a) = it.next() {
            if a.starts_with("--") {
                if !matches!(
                    a.as_str(),
                    "--json" | "-f" | "--time" | "--tokens" | "--all" | "--tree"
                ) {
                    it.next();
                }
            } else if a != "-f" {
                out.push(a);
            }
        }
        out
    };
    match cmd {
        "tail" => {
            for event in logcli::read(&log)? {
                println!("{}", logcli::line(&event));
            }
            if rest.iter().any(|a| a == "-f") {
                follow(&log).await?;
            }
        }
        "tree" => {
            let events = logcli::read(&log)?;
            let root = match (flag("--turn"), positional.first()) {
                (Some(n), _) => TreeRoot::Turn(n.parse().context("--turn takes a number")?),
                (None, Some(call)) => TreeRoot::Call((*call).clone()),
                (None, None) => TreeRoot::Turn(
                    events
                        .iter()
                        .filter(|e| e.topic == "session.user")
                        .count()
                        .max(1),
                ),
            };
            print!("{}", logcli::tree(&events, &root)?);
        }
        "list" | "search" => {
            let index = pdh_index::Index::open(&log)?;
            let limit = flag("--limit")
                .map(|l| l.parse())
                .transpose()
                .context("--limit takes a number")?;
            let rows = if cmd == "search" {
                let query = positional
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                if query.is_empty() {
                    bail!(LOG_USAGE);
                }
                index.search(&query, limit.unwrap_or(20))?
            } else {
                index.list(&pdh_index::Filter {
                    topic: flag("--topic"),
                    plugin: flag("--plugin"),
                    call_id: flag("--call-id"),
                    since: flag("--since")
                        .map(|s| s.parse())
                        .transpose()
                        .context("--since takes a seq")?,
                    limit,
                })?
            };
            if rest.iter().any(|a| a == "--json") {
                let wanted: std::collections::HashSet<u64> = rows.iter().map(|r| r.seq).collect();
                for event in pdh_log::Reader::open(&log)?.hydrated() {
                    let event = event?;
                    if wanted.contains(&event.seq) {
                        println!("{}", serde_json::to_string(&event)?);
                    }
                }
            } else {
                let events = logcli::read(&log)?;
                for row in rows {
                    if let Some(event) = events.get(row.seq as usize).filter(|e| e.seq == row.seq) {
                        println!("{}", logcli::line(event));
                    }
                }
            }
        }
        "stats" => {
            let events = logcli::read(&log)?;
            let json = rest.iter().any(|a| a == "--json");
            let tree = rest.iter().any(|a| a == "--tree");
            if rest.iter().any(|a| a == "--tokens") {
                let all = rest.iter().any(|a| a == "--all");
                let since = flag("--since")
                    .map(|s| pdh_daemon::tokenstats::parse_since(&s))
                    .transpose()?;
                let logs = pdh_daemon::tokenstats::logs(&log, &home, all, tree);
                let (stats, skipped) = pdh_daemon::tokenstats::collect(&logs, since);
                for why in skipped {
                    eprintln!("skipped: {why}");
                }
                if json {
                    println!("{}", stats.to_json());
                } else {
                    print!("{}", stats.render());
                }
            } else if rest.iter().any(|a| a == "--time") {
                if json {
                    println!("{}", logcli::time_breakdown_json(&log, &events, tree)?);
                } else {
                    print!("{}", logcli::time_breakdown(&log, &events, tree)?);
                }
            } else if json {
                let v = logcli::stats_json(&log, &events)?;
                println!("{v}");
            } else {
                print!("{}", logcli::stats(&log, &events)?);
            }
        }
        "verify" => println!("{}", logcli::verify(&log)?),
        "export" => {
            let endpoint = flag("--otlp").unwrap_or_else(|| "http://localhost:4318".to_owned());
            let summary = pdh_daemon::export::export(&log, &endpoint).await?;
            println!("{summary}");
        }
        _ => bail!(LOG_USAGE),
    }
    Ok(())
}

/// Prints events as they are appended, until interrupted.
async fn follow(log: &std::path::Path) -> Result<()> {
    use std::io::{BufRead, Seek, SeekFrom};
    let mut offset = std::fs::metadata(log)?.len();
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let mut file = std::fs::File::open(log)?;
        if file.metadata()?.len() <= offset {
            continue;
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut reader = std::io::BufReader::new(file);
        let mut line = String::new();
        while reader.read_line(&mut line)? > 0 {
            if !line.ends_with('\n') {
                break;
            }
            offset += line.len() as u64;
            if let Ok(event) = serde_json::from_str::<pdh_kernel::Event>(line.trim_end()) {
                println!("{}", logcli::line(&event));
            }
            line.clear();
        }
    }
}

async fn replay(args: &[String]) -> Result<()> {
    let home = pdh_home();
    let mut session = None;
    let mut profile_arg = None;
    let mut swaps = Vec::new();
    let mut live_tools = false;
    let mut workspace = None;
    let mut approvals = Approvals::Stdin;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--profile" => profile_arg = Some(value()?.clone()),
            "--swap" => {
                let spec = value()?;
                let (slot, file) = spec
                    .split_once('=')
                    .context("--swap takes <slot>=<profile.toml>")?;
                swaps.push((slot.to_owned(), profile::locate(file, &home)?));
            }
            "--live-tools" => live_tools = true,
            "--workspace" => workspace = Some(PathBuf::from(value()?)),
            "--yes" => approvals = Approvals::Always(true),
            flag if flag.starts_with("--") => bail!("unknown flag {flag}\n{USAGE}"),
            other if session.is_none() => session = Some(other.to_owned()),
            extra => bail!("unexpected argument {extra:?}\n{USAGE}"),
        }
    }
    let original = logcli::resolve_session(session.as_deref().unwrap_or("last"), &home)?;
    let profile = profile_arg
        .map(|p| profile::locate(&p, &home))
        .transpose()?;
    let session_dir = home
        .join("sessions")
        .join(pdh_log::SessionId::new().to_string());
    let report = pdh_daemon::replay::replay(pdh_daemon::replay::ReplayOptions {
        original,
        profile,
        swaps,
        live_tools,
        workspace,
        session_dir,
        approvals,
        redaction_key: None,
    })
    .await?;
    print!("{}", report.diff);
    Ok(())
}

/// The suite dir: `--suite`, else `$PDH_EVALS`, else `./evals`.
fn suite_dir(arg: Option<String>) -> PathBuf {
    arg.or_else(|| std::env::var("PDH_EVALS").ok())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("evals"))
}

/// `pdh eval run|gate`. A blocked gate exits non-zero.
async fn eval(args: &[String]) -> Result<()> {
    use pdh_daemon::eval;
    let home = pdh_home();
    let (cmd, rest) = args.split_first().context(USAGE)?;
    let mut suite_arg = None;
    let mut agent = None;
    let mut dist = None;
    let mut patches = Vec::new();
    let mut filter = None;
    let mut json_out = false;
    let mut out = None;
    let mut update_baseline = false;
    let mut record_golden = false;
    let mut no_gate = false;
    let mut keep = false;
    let mut repeat = None;
    let mut report_arg = None;
    let mut baseline_arg = None;
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--suite" => suite_arg = Some(value()?.clone()),
            "--agent" => agent = Some(value()?.clone()),
            "--dist" => dist = Some(std::path::absolute(value()?)?),
            "--patch" => patches.push(std::path::absolute(value()?)?),
            "--task" => filter = Some(value()?.clone()),
            "--json" => json_out = true,
            "--out" => out = Some(PathBuf::from(value()?)),
            "--update-baseline" => update_baseline = true,
            "--record-golden" => record_golden = true,
            "--no-gate" => no_gate = true,
            "--keep" => keep = true,
            "--repeat" => {
                repeat = Some(value()?.parse::<u32>().context("--repeat takes a number")?)
            }
            "--report" => report_arg = Some(PathBuf::from(value()?)),
            "--baseline" => baseline_arg = Some(PathBuf::from(value()?)),
            other => bail!("unexpected argument {other:?}\n{USAGE}"),
        }
    }
    let suite = eval::Suite::load(&suite_dir(suite_arg))?;
    let config = eval::GateConfig::read(&suite.dir.join("gate.toml"))?;
    match cmd.as_str() {
        "run" => {
            let thresholds = config.for_mode(if agent.is_some() { "live" } else { "mock" });
            let baseline_file = baseline_arg
                .clone()
                .unwrap_or_else(|| eval::baseline_path(&suite, &home, agent.as_deref()));
            let work_dir = home
                .join("evals/work")
                .join(pdh_log::SessionId::new().to_string());
            let credentials = agent.as_ref().and_then(|_| keychain(&home));
            let report = eval::run(eval::EvalOptions {
                suite: suite.clone(),
                agent: agent.clone(),
                dist,
                patches,
                filter: filter.clone(),
                work_dir: work_dir.clone(),
                home: Some(home.clone()),
                credentials,
                repeat: repeat.unwrap_or(thresholds.repeat),
                record_golden,
            })
            .await;
            if keep {
                eprintln!("kept sessions and workspaces: {}", work_dir.display());
            } else {
                let _ = std::fs::remove_dir_all(&work_dir);
            }
            let report = report?;
            let saved = out.unwrap_or_else(|| {
                home.join("evals/runs").join(format!(
                    "{}.json",
                    chrono::Utc::now().format("%Y%m%dT%H%M%SZ")
                ))
            });
            report.write(&saved)?;
            if json_out {
                println!("{}", serde_json::to_string(&report)?);
                return Ok(());
            }
            let baseline = eval::Report::read(&baseline_file).ok();
            print!("{}", report.table(baseline.as_ref()));
            eprintln!("report: {}", saved.display());
            if update_baseline {
                if filter.is_some() {
                    bail!("--update-baseline needs the whole suite (drop --task)");
                }
                report.baseline().write(&baseline_file)?;
                println!("baseline updated: {}", baseline_file.display());
                return Ok(());
            }
            match (&baseline, no_gate) {
                (Some(b), false) => {
                    let g = eval::gate(&report, b, thresholds);
                    print!("{}", g.summary());
                    if !g.passed {
                        std::process::exit(1);
                    }
                }
                (None, false) => println!(
                    "no baseline at {} (create one with --update-baseline)",
                    baseline_file.display()
                ),
                _ => {}
            }
            Ok(())
        }
        "gate" => {
            let report = eval::Report::read(&report_arg.context("eval gate needs --report")?)?;
            let baseline_file = baseline_arg
                .unwrap_or_else(|| eval::baseline_path(&suite, &home, report.agent.as_deref()));
            let baseline = eval::Report::read(&baseline_file)?;
            let g = eval::gate(&report, &baseline, config.for_mode(&report.mode));
            if json_out {
                println!("{}", serde_json::to_string(&g)?);
            } else {
                print!("{}", g.summary());
            }
            if !g.passed {
                std::process::exit(1);
            }
            Ok(())
        }
        other => bail!("unknown eval command {other:?}\n{USAGE}"),
    }
}

/// `pdh update [--check]`: asks the daemon for `daemon.update` (ADR 0046).
async fn update_cmd(args: &[String]) -> Result<()> {
    let mut install = true;
    for arg in args {
        match arg.as_str() {
            "--check" => install = false,
            other => bail!("unexpected argument {other:?}\n{USAGE}"),
        }
    }
    let home = pdh_home();
    let info = pdh_client::pdh_protocol::runtime::read(&home)
        .context("no daemon is running; start PDH first")?;
    let (client, _notices) =
        pdh_client::Client::connect(&info.socket, &info.token, "pdh-update").await?;
    let status = client
        .call(pdh_client::pdh_protocol::DaemonUpdate { install })
        .await?;
    let mut line = format!("{}: PDH {}", status.state, status.current);
    if let Some(latest) = &status.latest {
        line.push_str(&format!(", latest {latest}"));
    }
    if let Some(message) = &status.message {
        line.push_str(&format!(" — {message}"));
    }
    println!("{line}");
    Ok(())
}

/// `pdh upgrade --from <worktree>`: build the worktree's HEAD, run the tests
/// and the eval gate (trusted suite: the repo's `evals/`), then hand the
/// running daemon over to the new build (ADR 0013).
async fn upgrade(args: &[String]) -> Result<()> {
    use pdh_daemon::selfhost;
    if !pdh_daemon::SELFHOST_ENABLED {
        bail!("pdh upgrade: {}", pdh_daemon::SELFHOST_COMPILED_OUT);
    }
    let home = pdh_home();
    let mut from = None;
    let mut repo = None;
    let mut skip_tests = false;
    let mut yes = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--from" => from = Some(std::path::absolute(value()?)?),
            "--repo" => repo = Some(std::path::absolute(value()?)?),
            "--skip-tests" => skip_tests = true,
            "--yes" => yes = true,
            other => bail!("unexpected argument {other:?}\n{USAGE}"),
        }
    }
    let from = from.context("pdh upgrade needs --from <worktree>")?;
    let repo = match repo {
        Some(r) => r,
        None => {
            let out = std::process::Command::new("git")
                .args(["rev-parse", "--show-toplevel"])
                .output()?;
            PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
        }
    };
    let config = selfhost::Config::from_json(&serde_json::json!({ "repo": repo }), home.clone());
    let (wt, commit) = selfhost::worktree_head(&repo, &from).map_err(anyhow::Error::msg)?;
    // Command output as it arrives, on stderr (stdout keeps the final report).
    let progress = |_stream: &'static str, line: &str| eprint!("{line}");
    if !skip_tests {
        eprintln!("testing {commit} in {}…", wt.display());
        let (passed, results) = selfhost::run_tests(&config, &wt, &progress).await;
        if !passed {
            for r in results {
                eprintln!("{}", r["output"].as_str().unwrap_or_default());
            }
            bail!("tests failed; the daemon was not touched");
        }
    }
    eprintln!("building and evaluating {commit}…");
    let judged = selfhost::judge(&config, &wt, &commit, &progress)
        .await
        .map_err(anyhow::Error::msg)?;
    if let Some(scores) = judged.output["scores"].as_str() {
        print!("{scores}");
    }
    if let Some(summary) = judged.output["summary"].as_str() {
        print!("{summary}");
    }
    let Some(pass) = judged.pass else {
        if judged.gate.is_none() {
            eprintln!("{}", serde_json::to_string_pretty(&judged.output)?);
        }
        bail!("the eval gate did not pass; the daemon was not touched");
    };
    if !yes {
        eprint!(
            "hand the daemon over to {} ({commit})? [y/N] ",
            pass.binary.display()
        );
        use std::io::Write as _;
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let answer = line.trim();
        if !(answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes")) {
            bail!("not upgraded (answer y to hand over; got {answer:?})");
        }
    }
    let info = pdh_client::pdh_protocol::runtime::read(&home).context("no daemon is running")?;
    let (client, _notices) =
        pdh_client::Client::connect(&info.socket, &info.token, "pdh-upgrade").await?;
    eprintln!("waiting for running turns, then handing over…");
    let upgraded = client
        .call(pdh_client::pdh_protocol::DaemonUpgrade {
            binary: pass.binary,
            gate: pass.gate,
            commit: Some(commit),
        })
        .await?;
    println!(
        "upgraded: pid {} → {}; {} session(s) resumed",
        info.pid,
        upgraded.pid,
        upgraded.sessions.len()
    );
    Ok(())
}

/// The OS keychain for granted secrets, or `None` (with a warning) if it is
/// unavailable.
fn keychain(home: &std::path::Path) -> Option<pdh_credentials::Credentials> {
    match pdh_credentials::Credentials::keychain(home) {
        Ok(c) => Some(c),
        Err(error) => {
            tracing::warn!(%error, "no keychain; secrets come from the environment only");
            None
        }
    }
}

/// `pdh auth`: secrets in the OS keychain, named by the env var profiles
/// grant. Values are read from a hidden prompt (or stdin when piped), never
/// from arguments, and never printed.
async fn auth(args: &[String]) -> Result<()> {
    let home = pdh_home();
    let creds = pdh_credentials::Credentials::keychain(&home)?;
    match (args.first().map(String::as_str), args.get(1)) {
        (Some("add"), Some(what)) => {
            let name = pdh_credentials::env_name(what)?;
            if let Some(p) = pdh_credentials::preset(what) {
                eprintln!("{}: {} ({})", p.provider, p.env, p.help);
            }
            let value = if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                rpassword::prompt_password(format!("{name}: "))?
            } else {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                line
            };
            creds.set(&name, &value)?;
            println!("stored {name} in the keychain");
        }
        (Some("remove"), Some(what)) => {
            let name = pdh_credentials::env_name(what)?;
            let had = creds.delete(&name)?;
            println!(
                "{}",
                if had {
                    format!("removed {name}")
                } else {
                    format!("{name} was not stored")
                }
            );
        }
        (Some("test"), Some(what)) => {
            let name = pdh_credentials::env_name(what)?;
            let from = if creds.get(&name)?.is_some() {
                "keychain"
            } else if std::env::var(&name).is_ok() {
                "environment"
            } else {
                bail!("{name} is not set (pdh auth add {what})")
            };
            println!("{name}: set ({from})");
        }
        (Some("list"), _) => {
            println!("{:<18} {:<30} stored", "provider", "env");
            let names = creds.names();
            for p in pdh_credentials::PRESETS {
                println!(
                    "{:<18} {:<30} {}",
                    p.provider,
                    p.env,
                    if names.contains(p.env) { "yes" } else { "-" }
                );
            }
            for n in names
                .iter()
                .filter(|n| !pdh_credentials::PRESETS.iter().any(|p| p.env == n.as_str()))
            {
                println!("{:<18} {:<30} yes", "-", n);
            }
        }
        _ => bail!("{USAGE}"),
    }
    Ok(())
}

/// `pdh models`: the catalog (shipped prices + cached live lists) for the
/// providers in a profile; `--refresh` fetches their live model lists.
/// `pdh codemax stats`: the handback ledger (ADR 0029 decision 9) summed
/// per implement model. Reads `$PDH_HOME/data/pdh.codemax-guard` directly,
/// so it needs no daemon.
const UI_USAGE: &str = "usage: pdh ui preview <plugin dir | name> [--view <v>] [--events <file>] [--steps <file>] [--state <json>] [--width <n>] [--png <out.png>] [--json]
  A UI plugin's views (ADR 0042): lint problems and a text render; --steps runs scripted input
  ([{\"click\": \"id\"}, {\"type\": {\"id\", \"text\"}}, …]); --png asks an attached GUI for an image.
usage: pdh ui group select <group> <session> | pdh ui group show <group> [--json]
  A client group's session (ADR 0044): the TUI panes started with --group <group> follow it.";

/// `pdh ui preview`: a UI plugin's views, linted and drawn as text.
async fn ui(args: &[String]) -> Result<()> {
    if args.first().map(String::as_str) == Some("group") {
        return ui_group(&args[1..]).await;
    }
    if args.first().map(String::as_str) != Some("preview") {
        bail!(UI_USAGE);
    }
    let mut it = args[1..].iter();
    let mut plugin = None;
    let mut req = pdh_creator::preview::Request {
        width: 80,
        state: serde_json::json!({}),
        ..Default::default()
    };
    let (mut png, mut json) = (None::<PathBuf>, false);
    let read_list = |path: &str| -> Result<Vec<serde_json::Value>> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
        let v: serde_json::Value =
            serde_json::from_str(&text).with_context(|| format!("parsing {path}"))?;
        v.as_array()
            .cloned()
            .with_context(|| format!("{path} is not a JSON array"))
    };
    while let Some(a) = it.next() {
        let mut value = |what: &str| {
            it.next()
                .cloned()
                .with_context(|| format!("{a} needs {what}"))
        };
        match a.as_str() {
            "--view" => req.view = value("a view")?,
            "--events" => req.events = read_list(&value("a file")?)?,
            "--steps" => req.steps = read_list(&value("a file")?)?,
            "--state" => req.state = serde_json::from_str(&value("JSON")?).context("--state")?,
            "--width" => req.width = value("columns")?.parse().context("--width")?,
            "--png" => png = Some(PathBuf::from(value("a file")?)),
            "--json" => json = true,
            other if !other.starts_with('-') && plugin.is_none() => plugin = Some(other.to_owned()),
            other => bail!("unknown argument {other:?}\n{UI_USAGE}"),
        }
    }
    let plugin = plugin.context(UI_USAGE)?;
    let package = [
        PathBuf::from(&plugin),
        PathBuf::from("plugins-dist").join(&plugin),
        pdh_home().join("plugins").join(&plugin),
    ]
    .into_iter()
    .find(|p| p.join("pdh-plugin.toml").is_file())
    .with_context(|| {
        format!("no plugin {plugin:?}: give its folder (with pdh-plugin.toml and its .wasm)")
    })?;
    req.image = png.is_some();
    let workspace = std::env::current_dir()?;
    let client = if png.is_some() {
        let mut endpoint = pdh_client::Endpoint::new(pdh_home(), "pdh-ui-preview");
        endpoint.pdh_bin = std::env::current_exe().ok();
        Some(pdh_client::connect_or_start(&endpoint).await?.0)
    } else {
        None
    };
    let capture =
        |r: serde_json::Value| -> pdh_kernel::BoxFuture<'_, Result<serde_json::Value, String>> {
            let client = client.as_ref();
            Box::pin(async move {
                match client {
                    Some(c) => c
                        .call(pdh_client::pdh_protocol::UiCaptureRequest { request: r })
                        .await
                        .map_err(|e| e.to_string()),
                    None => Err("no GUI is attached".into()),
                }
            })
        };
    let out = pdh_creator::preview::run(&package, &workspace, &req, Some(&capture))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(path) = &png {
        let b64 = out["views"][0]["image"]["png"].as_str();
        match b64 {
            Some(b64) => {
                use base64::Engine as _;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .context("the GUI's PNG")?;
                std::fs::write(path, bytes)
                    .with_context(|| format!("writing {}", path.display()))?;
                eprintln!("wrote {}", path.display());
            }
            None => eprintln!("{}", out["image"].as_str().unwrap_or("no image")),
        }
    }
    if json {
        println!("{out}");
    } else {
        print!("{}", pdh_creator::preview::summary(&out));
    }
    if out["ok"] != true {
        std::process::exit(1);
    }
    Ok(())
}

fn codemax(args: &[String]) -> Result<()> {
    if args.first().map(String::as_str) != Some("stats") {
        bail!(
            "usage: pdh codemax stats [--since <YYYY-MM-DD>] [--implement <provider/model>] [--json]"
        );
    }
    let (mut since, mut implement, mut json) = (None, None, false);
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--since" => since = Some(it.next().context("--since needs a date")?.clone()),
            "--implement" => {
                implement = Some(it.next().context("--implement needs a model")?.clone());
            }
            "--json" => json = true,
            other => bail!("unknown argument {other:?}\n{USAGE}"),
        }
    }
    let ledger = pdh_daemon::settings::codemax_ledger(&pdh_home());
    let text = match std::fs::read_to_string(&ledger) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", ledger.display())),
    };
    let stats = pdh_codemax::sum(&text, since.as_deref(), implement.as_deref());
    if json {
        println!("{stats}");
    } else {
        print!("{}", pdh_codemax::table(&stats));
    }
    Ok(())
}

async fn models(args: &[String]) -> Result<()> {
    let mut refresh = false;
    let mut json = false;
    let mut only: Option<String> = None;
    let mut profile_name = "coding".to_owned();
    let mut patches = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--refresh" => refresh = true,
            "--json" => json = true,
            "--provider" => only = it.next().cloned(),
            "--profile" => profile_name = it.next().context("--profile needs a value")?.clone(),
            "--patch" => patches.push(PathBuf::from(it.next().context("--patch needs a value")?)),
            other => bail!("unknown argument {other:?}\n{USAGE}"),
        }
    }
    let home = pdh_home();
    let path = profile::locate(&profile_name, &home)?;
    let composed = profile::compose_with(&path, &home, &patches, false)?;
    // Providers as the catalog sees them, from their profile entries.
    let infos: Vec<serde_json::Value> = composed
        .profile
        .plugins
        .iter()
        .filter(|e| e.provide_as.as_deref() == Some("model-provider@1"))
        .map(|e| {
            let source = e.wasm.as_ref().or(e.process.as_ref()).map(|p| p.display().to_string()).unwrap_or_default();
            let c = &e.config;
            let key = c["api_key_env"].as_str().map(str::to_owned).or_else(|| {
                source.contains("anthropic").then(|| if c["auth"] == "oauth" { "CLAUDE_CODE_OAUTH_TOKEN" } else { "ANTHROPIC_API_KEY" }.to_owned())
            });
            serde_json::json!({ "provider": e.slot, "plugin": source, "base_url": c["base_url"], "models_url": c["models_url"],
                                "api_key_env": key, "auth": c["auth"], "model": c["model"] })
        })
        .collect();
    let cache = pdh_daemon::catalog::cache_path(&home);
    if refresh {
        let creds = keychain(&home);
        let client = reqwest::Client::new();
        let mut fetched = Vec::new();
        // OpenRouter's public list, for reference prices only: always.
        match pdh_daemon::catalog::fetch(&client, &pdh_catalog::reference_info(), None).await {
            Ok(models) => {
                eprintln!(
                    "{}: {} reference prices",
                    pdh_catalog::REFERENCE,
                    models.len()
                );
                fetched.extend(models);
            }
            Err(e) => eprintln!("{}: {e}", pdh_catalog::REFERENCE),
        }
        for info in &infos {
            let name = info["provider"].as_str().unwrap_or_default();
            if only.as_deref().is_some_and(|o| o != name) {
                continue;
            }
            if info["plugin"]
                .as_str()
                .unwrap_or_default()
                .contains("bedrock")
            {
                eprintln!(
                    "{name}: skipped (Bedrock model lists need SigV4; priced from the shipped catalog)"
                );
                continue;
            }
            let key = info["api_key_env"].as_str().and_then(|k| {
                creds
                    .as_ref()
                    .and_then(|c| c.get(k).ok().flatten())
                    .or_else(|| std::env::var(k).ok())
            });
            match pdh_daemon::catalog::fetch(&client, info, key).await {
                Ok(models) => {
                    eprintln!("{name}: {} models", models.len());
                    fetched.extend(models);
                }
                Err(e) => eprintln!("{name}: {e}"),
            }
        }
        let refreshed: std::collections::BTreeSet<String> =
            fetched.iter().map(|m| m.provider.clone()).collect();
        let mut all: Vec<_> = pdh_daemon::catalog::read_cache(&cache)
            .into_iter()
            .filter(|m| !refreshed.contains(&m.provider))
            .collect();
        all.extend(fetched);
        pdh_daemon::catalog::write_cache(&cache, &all);
    }
    let mut catalog = pdh_daemon::catalog::Catalog::shipped();
    catalog.add_cached(pdh_daemon::catalog::read_cache(&cache));
    let providers: Vec<String> = infos
        .iter()
        .filter_map(|i| i["provider"].as_str().map(str::to_owned))
        .collect();
    let mut rows = Vec::new();
    for p in providers
        .iter()
        .filter(|p| only.as_deref().is_none_or(|o| o == p.as_str()))
    {
        let mut list = catalog.list(Some(p));
        // A provider without live entries: show its configured model, priced
        // across providers when the catalog knows it.
        if list.is_empty() {
            let model = infos
                .iter()
                .find(|i| i["provider"] == p.as_str())
                .and_then(|i| i["model"].as_str())
                .unwrap_or_default();
            list = vec![
                catalog
                    .get(p, model)
                    .unwrap_or_else(|| pdh_daemon::catalog::Model {
                        provider: p.clone(),
                        model: model.to_owned(),
                        source: "not in the catalog (pdh models --refresh)".into(),
                        ..Default::default()
                    }),
            ];
        }
        rows.extend(list);
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&pdh_daemon::catalog::models_json(&rows))?
        );
    } else {
        print!("{}", pdh_daemon::catalog::models_table(&rows));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_from_dir_reads_a_uuid_folder() {
        let dir = std::path::PathBuf::from("/tmp/x/sessions/123e4567-e89b-42d3-a456-426614174000");
        let id = session_id_from_dir(&dir).unwrap();
        assert_eq!(id.to_string(), "123e4567-e89b-42d3-a456-426614174000");
    }

    #[test]
    fn session_id_from_dir_rejects_a_plain_name() {
        assert_eq!(
            session_id_from_dir(std::path::Path::new("/tmp/x/notes")),
            None
        );
    }

    #[test]
    fn session_id_from_dir_rejects_a_root() {
        assert_eq!(session_id_from_dir(std::path::Path::new("/")), None);
    }
}
