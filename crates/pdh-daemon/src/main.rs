//! `pdh`: run the agent headless, or verify a session log.
//!
//! ```text
//! pdh run --profile <name|path> [--workspace <dir>] [--session <dir> | --resume <dir>] [--yes] "prompt"
//! pdh verify <session.jsonl>
//! ```

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use pdh_daemon::{Approvals, Session, SessionOptions, pdh_home, profile};

const USAGE: &str = "usage:
  pdh run --profile <name|path> [--workspace <dir>] [--session <dir> | --resume <dir>] [--yes] \"prompt\"
  pdh verify <session.jsonl>";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_env("PDH_LOG"))
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("run") => run(&args[1..]).await,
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
    })
    .await?;
    let outcome = session.run_turn(&prompt).await;
    session.shutdown().await?;
    eprintln!("session: {} (resume with --resume)", session_dir.display());
    outcome?;
    Ok(())
}
