use std::path::Path;

use crate::DaemonError;

/// `pdh log export`: sends a session to an OTLP/HTTP collector (e.g. Jaeger)
/// as JSON (`/v1/traces` is added to `endpoint` if missing).
pub async fn export(log: &Path, endpoint: &str) -> Result<String, DaemonError> {
    let fail = |e: String| DaemonError::Process(format!("OTLP export to {endpoint}: {e}"));
    let events: Vec<pdh_log::Event> = pdh_log::Reader::open(log)
        .and_then(|r| r.hydrated().collect::<Result<_, _>>())
        .map_err(|e| fail(e.to_string()))?;
    let Some(first) = events.first() else {
        return Ok("nothing to export (empty log)".into());
    };
    let session = first.session.to_string();
    let json: Vec<serde_json::Value> = events.iter().map(event_json).collect();
    let spans = pdh_otel::spans(&session, &json, json.len());
    let body = pdh_otel::otlp_json(&session, &spans);
    let response = reqwest::Client::new()
        .post(pdh_otel::traces_url(endpoint))
        .header("content-type", "application/json")
        .body(body.to_string())
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| fail(e.to_string()))?;
    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        return Err(fail(format!(
            "HTTP {status} {}",
            text.chars().take(200).collect::<String>()
        )));
    }
    Ok(format!(
        "exported {} spans in trace {}",
        spans.len(),
        pdh_otel::trace_id(&session)
    ))
}

/// An event as plugins and the span mapping see it.
pub fn event_json(e: &pdh_log::Event) -> serde_json::Value {
    serde_json::json!({ "seq": e.seq, "ts": e.ts, "topic": e.topic, "source": e.source.id,
                        "cause": e.cause, "payload": e.payload })
}
