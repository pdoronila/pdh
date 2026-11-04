use std::path::Path;

use crate::DaemonError;

/// `pdh log export`: sends a session to an OTLP/HTTP collector (e.g. Jaeger).
pub async fn export(log: &Path, endpoint: &str) -> Result<String, DaemonError> {
    let summary = pdh_otel::export_log(log, endpoint)
        .await
        .map_err(|e| DaemonError::Process(format!("OTLP export to {endpoint}: {e}")))?;
    Ok(summary.to_string())
}
