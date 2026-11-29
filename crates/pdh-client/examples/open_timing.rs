//! Times opening a session the way a client does after a restart (ADR 0036):
//! `session.attach {from_seq: 0}` (the daemon resumes it), the backfill,
//! and the transcript fold. Run it against a PDH_HOME copy, never `~/.pdh`:
//!
//! PDH_HOME=/tmp/home PDH_BIN=target/debug/pdh \
//!   cargo run -p pdh-client --example open_timing -- <session-id>...

use std::time::{Duration, Instant};

use pdh_client::Transcript;
use pdh_client::pdh_protocol as proto;
use pdh_client::{Endpoint, connect_or_start};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let home = std::env::var_os("PDH_HOME").ok_or_else(|| anyhow::anyhow!("set PDH_HOME"))?;
    let home = std::path::PathBuf::from(home);
    let mut endpoint = Endpoint::new(home, "open-timing");
    endpoint.pdh_bin = std::env::var_os("PDH_BIN").map(Into::into);
    let (client, mut notices) = connect_or_start(&endpoint).await?;
    // `--list`: time session.list (the first one reads every log listed).
    if std::env::args().nth(1).as_deref() == Some("--list") {
        for round in ["first", "again"] {
            let t0 = Instant::now();
            let list = client.call(proto::SessionList {}).await?;
            println!(
                "session.list {round}: {} sessions in {}ms",
                list.len(),
                t0.elapsed().as_millis()
            );
        }
        return Ok(());
    }
    for id in std::env::args().skip(1) {
        for round in ["cold", "warm"] {
            let t0 = Instant::now();
            let attached = client
                .call(proto::SessionAttach {
                    session_id: id.clone(),
                    topics: Vec::new(),
                    from_seq: Some(0),
                    compact: std::env::var_os("PDH_RAW").is_none(),
                    env: Default::default(),
                })
                .await?;
            let replied = t0.elapsed();
            eprintln!(
                "{id} {round}: replied in {}ms, head {:?}",
                replied.as_millis(),
                attached.head
            );
            let mut transcript = Transcript::new();
            // PDH_DUMP=<dir>: the backfill as received, one file per session.
            let mut dump = std::env::var_os("PDH_DUMP")
                .filter(|_| round == "cold")
                .and_then(|d| {
                    std::fs::File::create(std::path::Path::new(&d).join(format!("{id}.jsonl"))).ok()
                });
            let mut fold = Duration::ZERO;
            let mut events = 0usize;
            let mut bytes = 0usize;
            let head = attached.head;
            while head.is_some() && transcript.last_seq < head {
                let Ok(Some(notice)) =
                    tokio::time::timeout(Duration::from_secs(30), notices.recv()).await
                else {
                    eprintln!("stalled at {:?} after {events} events", transcript.last_seq);
                    break;
                };
                if let proto::Notice::Lagged { last_seq, .. } = &notice {
                    eprintln!("lagged at {last_seq:?}");
                    break;
                }
                if let proto::Notice::Event { session_id, event } = notice
                    && session_id == id
                {
                    events += 1;
                    if let Some(dump) = &mut dump {
                        use std::io::Write as _;
                        let _ = writeln!(
                            dump,
                            "{}",
                            serde_json::to_string(&event).unwrap_or_default()
                        );
                    }
                    bytes += serde_json::to_string(&event).map_or(0, |s| s.len());
                    let f = Instant::now();
                    transcript.apply(&event);
                    fold += f.elapsed();
                }
            }
            let total = t0.elapsed();
            println!(
                "{id} {round}: resumed={} reply={}ms backfill={}ms events={events} bytes={}KB fold={}ms turns={}",
                attached.resumed,
                replied.as_millis(),
                (total - replied).as_millis(),
                bytes / 1024,
                fold.as_millis(),
                transcript.turns.len(),
            );
            if std::env::var_os("PDH_COMPARE").is_some() && round == "cold" {
                let page = client
                    .call(proto::LogRead {
                        session_id: id.clone(),
                        from_seq: 0,
                        limit: None,
                        topics: Vec::new(),
                        compact: false,
                    })
                    .await?;
                let full =
                    Transcript::from_events(page.events.iter().filter(|e| Some(e.seq) <= head));
                println!(
                    "{id}: compact transcript == full transcript: {}",
                    full == transcript
                );
            }
            let _ = client
                .call(proto::SessionDetach {
                    session_id: id.clone(),
                })
                .await;
            // Drain what the detach left in flight.
            while let Ok(Some(_)) =
                tokio::time::timeout(Duration::from_millis(200), notices.recv()).await
            {}
        }
    }
    Ok(())
}
