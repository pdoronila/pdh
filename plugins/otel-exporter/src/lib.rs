//! OTel exporter (world `service-plugin`): when a turn finishes
//! (`session.turn.finished`, delivered as an event), reads the session from
//! the log, maps it to GenAI spans with [`pdh_otel`] and sends that turn's
//! spans, plus the session root, to `config.endpoint` as OTLP/HTTP JSON.
//!
//! Nothing is kept between turns: span ids come from event seqs, so each
//! export is the same however often the plugin reloads. `export {}` sends
//! the whole session now.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "service-plugin",
});

use exports::pdh::core::service::Guest;
use pdh::core::host;
use pdh_guest::http;
use serde_json::{Value, json};

fn endpoint() -> String {
    serde_json::from_str::<Value>(&host::config())
        .ok()
        .and_then(|c| c["endpoint"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "http://localhost:4318".into())
}

/// The session so far: its id, the mapped events and how many there are.
fn session() -> Result<(String, Vec<Value>, usize), String> {
    let topics: Vec<String> = pdh_otel::TOPICS.iter().map(|t| (*t).to_owned()).collect();
    let read: Value =
        serde_json::from_str(&host::read_log(None, &topics)?).map_err(|e| e.to_string())?;
    let info: Value = serde_json::from_str(&host::session_info()).unwrap_or_default();
    let id = info["session"].as_str().unwrap_or_default().to_owned();
    let total = read["last"].as_u64().map_or(0, |l| l as usize + 1);
    let events = read["events"].as_array().cloned().unwrap_or_default();
    Ok((id, events, total))
}

async fn send(session: &str, spans: &[pdh_otel::Span]) -> Result<Value, String> {
    let body = pdh_otel::otlp_json(session, spans).to_string();
    let headers = [("content-type".to_owned(), "application/json".to_owned())];
    let r = http::post(
        &pdh_otel::traces_url(&endpoint()),
        &headers,
        body.into_bytes(),
    )
    .await?;
    let status = r.status;
    if !(200..300).contains(&status) {
        let text = r.text().await;
        return Err(format!(
            "HTTP {status} {}",
            text.chars().take(200).collect::<String>()
        ));
    }
    Ok(json!({ "spans": spans.len(), "trace_id": pdh_otel::trace_id(session) }))
}

async fn turn_finished(finished: u64) -> Result<Value, String> {
    let (id, events, total) = session()?;
    let Some(start) = pdh_otel::turn_start(&events, finished) else {
        return Ok(json!({ "spans": 0 }));
    };
    let spans = pdh_otel::turn(pdh_otel::spans(&id, &events, total), start);
    send(&id, &spans).await
}

struct Exporter;

impl Guest for Exporter {
    async fn call(method: String, args: String) -> Result<String, String> {
        let args: Value = serde_json::from_str(&args).unwrap_or_default();
        let out = match method.as_str() {
            "event" if args["topic"] == "session.turn.finished" => {
                match turn_finished(args["seq"].as_u64().unwrap_or(0)).await {
                    Ok(v) => v,
                    // A collector being down is not the session's problem.
                    Err(e) => {
                        host::log("warn", &format!("OTLP export failed: {e}"));
                        json!({ "error": e })
                    }
                }
            }
            "event" => json!({}),
            "export" => {
                let (id, events, total) = session()?;
                send(&id, &pdh_otel::spans(&id, &events, total)).await?
            }
            other => return Err(format!("unknown method {other}")),
        };
        Ok(out.to_string())
    }
}

export!(Exporter);
