//! `pdh`: run the agent headless, or verify a session log.
//!
//! ```text
//! pdh run --profile <name|path> [--workspace <dir>] [--session <dir> | --resume <dir>] [--yes] "prompt"
//! pdh verify <session.jsonl>
//! ```

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use pdh_daemon::logcli::{self, TreeRoot};
use pdh_daemon::{Approvals, Session, SessionOptions, pdh_home, profile};

const USAGE: &str = "usage:
  pdh run --profile <name|path> [--workspace <dir>] [--session <dir> | --resume <dir>] [--yes] \"prompt\"
  pdh log tail|tree|list|search|stats|verify|export [<session>|last] ...   (pdh log help)
  pdh replay <session> [--profile <p>] [--swap <slot>=<profile.toml>]... [--live-tools --workspace <dir>] [--yes]
  pdh verify <session.jsonl>";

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
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("run") => run(&args[1..]).await,
        Some("log") => log(&args[1..]).await,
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

async fn run(args: &[String]) -> Result<()> {
    let mut profile_arg = None;
    let mut workspace = std::env::current_dir()?;
    let mut session_dir = None;
    let mut resume = false;
    let mut approvals = Approvals::Stdin;
    let mut prompt = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--profile" => profile_arg = Some(value()?.clone()),
            "--workspace" => workspace = PathBuf::from(value()?),
            "--session" => session_dir = Some(PathBuf::from(value()?)),
            "--resume" => {
                session_dir = Some(PathBuf::from(value()?));
                resume = true;
            }
            "--yes" => approvals = Approvals::Always(true),
            flag if flag.starts_with("--") => bail!("unknown flag {flag}\n{USAGE}"),
            text if prompt.is_none() => prompt = Some(text.to_owned()),
            extra => bail!("unexpected argument {extra:?}\n{USAGE}"),
        }
    }
    let home = pdh_home();
    let profile = profile::locate(profile_arg.as_deref().unwrap_or("minimal"), &home)?;
    let prompt = prompt.context(USAGE)?;
    let workspace = workspace
        .canonicalize()
        .with_context(|| format!("workspace {}", workspace.display()))?;
    let session_dir = session_dir.unwrap_or_else(|| {
        home.join("sessions")
            .join(pdh_log::SessionId::new().to_string())
    });
    std::fs::create_dir_all(&session_dir)
        .with_context(|| format!("creating {}", session_dir.display()))?;

    let session = Session::start(SessionOptions {
        profile,
        workspace,
        log_path: session_dir.join("session.jsonl"),
        resume,
        approvals,
        transcript: Some(Box::new(std::io::stdout())),
        redaction_key: None,
        replay: None,
    })
    .await?;
    let outcome = session.run_turn(&prompt).await;
    session.shutdown().await?;
    eprintln!("session: {} (resume with --resume)", session_dir.display());
    outcome?;
    Ok(())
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
