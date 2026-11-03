use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One log record. Field set matches docs/design.md (Observability).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    /// Monotonic per session, gap-free, starting at 0.
    pub seq: u64,
    pub ts: DateTime<Utc>,
    pub session: SessionId,
    /// Dotted topic, e.g. `"tool.call.started"`.
    pub topic: String,
    pub source: PluginRef,
    pub scope: ScopeId,
    /// Seq of the event that caused this one.
    pub cause: Option<u64>,
    pub span: Option<SpanId>,
    pub payload: serde_json::Value,
    /// [`crate::event_hash`] of the previous event; zeros for seq 0.
    #[serde(with = "hex32")]
    pub prev_hash: [u8; 32],
}

/// An event before the sink assigns `seq`, `session` and `prev_hash`.
#[derive(Debug, Clone, PartialEq)]
pub struct EventDraft {
    pub ts: DateTime<Utc>,
    pub topic: String,
    pub source: PluginRef,
    pub scope: ScopeId,
    pub cause: Option<u64>,
    pub span: Option<SpanId>,
    pub payload: serde_json::Value,
}

impl EventDraft {
    /// A draft timestamped now, with no cause or span.
    pub fn new(
        topic: impl Into<String>,
        source: PluginRef,
        scope: ScopeId,
        payload: serde_json::Value,
    ) -> Self {
        Self {
            ts: Utc::now(),
            topic: topic.into(),
            source,
            scope,
            cause: None,
            span: None,
            payload,
        }
    }

    pub fn with_cause(mut self, cause: u64) -> Self {
        self.cause = Some(cause);
        self
    }

    pub fn with_span(mut self, span: SpanId) -> Self {
        self.span = Some(span);
        self
    }
}

/// Identifies the plugin that emitted an event.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginRef {
    pub id: String,
    pub version: String,
    /// Hash of the loaded artifact; `None` for native (in-binary) plugins.
    #[serde(default, with = "hex32::option")]
    pub artifact_hash: Option<[u8; 32]>,
}

impl PluginRef {
    pub fn new(id: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            version: version.into(),
            artifact_hash: None,
        }
    }

    pub fn with_artifact_hash(mut self, hash: [u8; 32]) -> Self {
        self.artifact_hash = Some(hash);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(pub Uuid);

impl SessionId {
    /// A new time-ordered (UUIDv7) session id.
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ScopeId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SpanId(pub u64);

/// A blake3 hash in the event chain. Displays and serializes as lowercase hex.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChainHash(#[serde(with = "hex32")] pub [u8; 32]);

impl ChainHash {
    /// `prev_hash` of the first event in a log.
    pub const GENESIS: Self = Self([0; 32]);
}

impl fmt::Display for ChainHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

/// Serde adapter: `[u8; 32]` as a 64-char hex string.
mod hex32 {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(bytes: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        decode(&String::deserialize(d)?).map_err(D::Error::custom)
    }

    fn decode(s: &str) -> Result<[u8; 32], hex::FromHexError> {
        let mut out = [0; 32];
        hex::decode_to_slice(s, &mut out)?;
        Ok(out)
    }

    pub mod option {
        use serde::{Deserialize, Deserializer, Serializer, de::Error};

        pub fn serialize<S: Serializer>(bytes: &Option<[u8; 32]>, s: S) -> Result<S::Ok, S::Error> {
            match bytes {
                Some(b) => s.serialize_some(&hex::encode(b)),
                None => s.serialize_none(),
            }
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<[u8; 32]>, D::Error> {
            Option::<String>::deserialize(d)?
                .map(|s| super::decode(&s).map_err(D::Error::custom))
                .transpose()
        }
    }
}
