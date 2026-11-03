use serde_json::{Map, Value};

use crate::{ChainHash, Event, LogError};

/// Compact JSON with object keys sorted at every level.
///
/// Sorting is explicit so hashes stay stable even if serde_json's
/// `preserve_order` feature gets enabled somewhere in the dependency graph.
pub fn canonical_json(event: &Event) -> Result<Vec<u8>, LogError> {
    let value = serde_json::to_value(event).map_err(LogError::Serialize)?;
    serde_json::to_vec(&sorted(value)).map_err(LogError::Serialize)
}

/// `blake3(prev_hash || canonical_json(event))`. The next event's
/// `prev_hash` must equal this.
pub fn event_hash(event: &Event) -> Result<ChainHash, LogError> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&event.prev_hash);
    hasher.update(&canonical_json(event)?);
    Ok(ChainHash(*hasher.finalize().as_bytes()))
}

fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(k, v)| (k, sorted(v)))
                    .collect::<Map<_, _>>(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}
