//! `pdh` binary: boots the kernel, loads a profile and serves the protocol.
//!
//! Stub until Phase 3; for now it can verify a session log.

use anyhow::{Context, Result, bail};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd, path] if cmd == "verify" => {
            let report = pdh_log::verify(path).with_context(|| format!("verifying {path}"))?;
            println!("ok: {} events, head {}", report.count, report.head);
            Ok(())
        }
        [] => {
            println!("pdh {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => bail!("usage: pdh [verify <log.jsonl>]"),
    }
}
