//! `pdh`: the daemon, and command-line clients of it.
//!
//! ```text
//! pdh daemon [stop|status]
//! pdh run --profile <name|path> [--workspace <dir>] [--resume <id>] [--yes] "prompt"
//! pdh tui
//! pdh log ... ; pdh replay ... ; pdh verify <session.jsonl>
//! ```

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use pdh_daemon::logcli::{self, TreeRoot};
use pdh_daemon::{Approvals, Session, SessionOptions, pdh_home, profile};
use tokio::io::AsyncBufReadExt;

const USAGE: &str = "usage:
  pdh [--safe] <command>    (--safe: built-in plugins only)
  pdh daemon [stop|status]
  pdh run --profile <name|path> [--agent <name>] [--workspace <dir>] [--patch <file>]... [--resume <id>] [--yes] \"prompt\"
  pdh run --in-process [--session <dir> | --resume <dir>] ...   (no daemon)
  pdh tui
  pdh log tail|tree|list|search|stats|verify|export [<session>|last] ...   (pdh log help)
  pdh replay <session> [--profile <p>] [--swap <slot>=<profile.toml>]... [--live-tools --workspace <dir>] [--yes]
  pdh verify <session.jsonl>
  pdh auth add|remove|test <provider|ENV_NAME> ; pdh auth list   (secrets in the OS keychain)
  pdh models [--refresh] [--provider <slot>] [--profile <p>] [--patch <file>]...   (the model catalog)";

const LOG_USAGE: &str = "usage (<session> is a session dir, an id under $PDH_HOME/sessions, or `last`):
  pdh log tail   [<session>] [-f]
  pdh log tree   [<session>] [<call_id> | --turn <n>]
  pdh log list   [<session>] [--topic <glob>] [--plugin <id>] [--call-id <id>] [--since <seq>] [--limit <n>] [--json]
  pdh log search [<session>] <fts query> [--limit <n>]
  pdh log stats  [<session>]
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
        Some("tui") => tui(&args[1..]),
        Some("log") => log(&args[1..]).await,
        Some("auth") => auth(&args[1..]).await,
        Some("models") => models(&args[1..]).await,
        Some("replay") => replay(&args[1..]).await,
        Some("verify") => {
            let path = args.get(1).context(USAGE)?;
            let report = pdh_log::verify(path).with_context(|| format!("verifying {path}"))?;
            println!("ok: {} events, head {}", report.count, report.head);
            Ok(())
        }
        Some("--version") | None => {
            println!("pdh {}", env!("CARGO_PKG_VERSION"));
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
            "--in-process" => out.in_process = true,
            "--patch" => out.patches.push(std::path::absolute(value()?)?),
            flag if flag.starts_with("--") => bail!("unknown flag {flag}\n{USAGE}"),
            text if prompt.is_none() => prompt = Some(text.to_owned()),
            extra => bail!("unexpected argument {extra:?}\n{USAGE}"),
        }
    }
    out.prompt = prompt.context(USAGE)?;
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

/// Phase 3's path: the session lives in this process.
async fn run_in_process(args: RunArgs) -> Result<()> {
    let home = pdh_home();
    let profile = profile::locate(args.profile.as_deref().unwrap_or("minimal"), &home)?;
    let (session_dir, resume) = match (&args.resume, args.session_dir) {
        (Some(dir), _) => (PathBuf::from(dir), true),
        (None, Some(dir)) => (dir, false),
        (None, None) => (
            home.join("sessions")
                .join(pdh_log::SessionId::new().to_string()),
            false,
        ),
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
        pdh_daemon::agent::apply(&mut composed.profile, &agent)?;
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
            session_id: None,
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
            env,
        })
        .await?;
    let submitted = client
        .call(proto::TurnSubmit {
            session_id: session_id.clone(),
            text: args.prompt.clone(),
            images: Vec::new(),
        })
        .await?;
    tracing::debug!(turn = submitted.turn, head = ?attached.head, "turn submitted");

    let mut printer = pdh_daemon::printer::Printer::new(Box::new(std::io::stdout()));
    let mut stdin = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let outcome: Result<()> = loop {
        let notice = tokio::select! {
            notice = notices.recv() => notice,
            _ = tokio::signal::ctrl_c() => {
                printer.finish();
                eprintln!("cancelling the turn…");
                let _ = client.call(proto::TurnCancel { session_id: session_id.clone() }).await;
                continue;
            }
        };
        let Some(notice) = notice else {
            break Err(anyhow::anyhow!("the daemon closed the connection"));
        };
        let proto::Notice::Event { event, .. } = notice else {
            continue;
        };
        printer.event(&event);
        let p = &event.payload;
        match event.topic.as_str() {
            "tool.call.approval.requested" => {
                // `--yes` never answers guarded requests: they need a person.
                let guarded = p["guarded"] == true;
                if guarded && args.yes {
                    printer.finish();
                    eprintln!(
                        "guarded request (needs a human): answer below; --yes does not apply"
                    );
                }
                let approved = if args.yes && !guarded {
                    true
                } else {
                    printer.finish();
                    eprint!(
                        "approve {} {}? [y/N] ",
                        p["name"].as_str().unwrap_or("?"),
                        p["input"]
                    );
                    use std::io::Write as _;
                    let _ = std::io::stderr().flush();
                    matches!(stdin.next_line().await, Ok(Some(line)) if line.trim().eq_ignore_ascii_case("y"))
                };
                let call_id = p["call_id"].as_str().unwrap_or_default().to_owned();
                if let Err(error) = client
                    .call(proto::ApprovalRespond {
                        session_id: session_id.clone(),
                        call_id,
                        approved,
                    })
                    .await
                {
                    tracing::warn!(%error, "answering an approval");
                }
            }
            "session.turn.finished" => match p["error"].as_str() {
                Some(error) => break Err(anyhow::anyhow!("turn stopped: {error}")),
                None => break Ok(()),
            },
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
    printer.finish();
    let _ = client
        .call(proto::SessionDetach {
            session_id: session_id.clone(),
        })
        .await;
    eprintln!("session: {session_id} (resume with --resume {session_id})");
    outcome
}

/// `pdh daemon` runs it in the foreground until Ctrl-C or SIGTERM;
/// `pdh daemon stop` stops the running one; `pdh daemon status` reports it.
async fn daemon(args: &[String]) -> Result<()> {
    use pdh_daemon::server::{Daemon, DaemonConfig, ServeOptions, new_token};
    let home = pdh_home();
    match args.first().map(String::as_str) {
        None => {}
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
            println!("stopped pid {}", info.pid);
            return Ok(());
        }
        Some(other) => bail!("unknown daemon command {other:?}\n{USAGE}"),
    }
    let daemon = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.clone(),
            token: new_token()?,
            redaction_key: None,
            safe: profile::safe_mode(),
            credentials: keychain(&home),
        },
        socket: None,
        websocket: true,
        write_runtime_info: true,
    })
    .await?;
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
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    eprintln!("pdh daemon stopping");
    daemon.shutdown().await;
    Ok(())
}

/// Runs the TUI (`pdh-tui`, next to this binary or on PATH).
fn tui(args: &[String]) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe()?;
    let sibling = exe.with_file_name("pdh-tui");
    let bin = if sibling.is_file() {
        sibling
    } else {
        PathBuf::from("pdh-tui")
    };
    let mut command = std::process::Command::new(&bin);
    command.args(args).env("PDH_BIN", &exe);
    if profile::safe_mode() {
        command.env("PDH_SAFE", "1");
    }
    let error = command.exec();
    bail!("running {}: {error}", bin.display())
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
    let mut rest: Vec<String> = args[1..].to_vec();
    let session = match rest.first() {
        Some(first)
            if !first.starts_with("--") && logcli::resolve_session(first, &home).is_ok() =>
        {
            rest.remove(0)
        }
        _ => "last".to_owned(),
    };
    let log = logcli::resolve_session(&session, &home)?;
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
                if !matches!(a.as_str(), "--json" | "-f") {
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
        "stats" => print!("{}", logcli::stats(&log, &logcli::read(&log)?)?),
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
async fn models(args: &[String]) -> Result<()> {
    let mut refresh = false;
    let mut only: Option<String> = None;
    let mut profile_name = "coding".to_owned();
    let mut patches = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--refresh" => refresh = true,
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
    let cache = home.join("catalog.json");
    if refresh {
        let creds = keychain(&home);
        let client = reqwest::Client::new();
        let mut fetched = Vec::new();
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
    for m in pdh_daemon::catalog::read_cache(&cache) {
        catalog.insert(m);
    }
    let providers: Vec<String> = infos
        .iter()
        .filter_map(|i| i["provider"].as_str().map(str::to_owned))
        .collect();
    println!(
        "{:<14} {:<44} {:>9} {:>5} {:>5} {:>9} {:>9}  source",
        "provider", "model", "context", "tools", "think", "in $/M", "out $/M"
    );
    let fmt = |v: Option<f64>| v.map_or("-".to_owned(), |x| format!("{x:.2}"));
    let flag = |v: Option<bool>| match v {
        Some(true) => "yes",
        Some(false) => "no",
        None => "-",
    };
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
        for m in list {
            println!(
                "{:<14} {:<44} {:>9} {:>5} {:>5} {:>9} {:>9}  {}",
                m.provider,
                m.model,
                m.context_window.map_or("-".into(), |c| c.to_string()),
                flag(m.tools),
                flag(m.thinking),
                fmt(m.input),
                fmt(m.output),
                m.source
            );
        }
    }
    Ok(())
}
