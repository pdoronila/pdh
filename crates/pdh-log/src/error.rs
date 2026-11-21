use crate::SessionId;

#[derive(Debug, thiserror::Error)]
pub enum LogError {
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("failed to serialize event: {0}")]
    Serialize(#[source] serde_json::Error),

    #[error("line {line}: invalid event: {source}")]
    Parse {
        line: usize,
        #[source]
        source: serde_json::Error,
    },

    /// A missing, duplicated or reordered line.
    #[error("seq gap: expected {expected}, found {found}")]
    Gap { expected: u64, found: u64 },

    /// The event at `seq` no longer hashes to its successor's `prev_hash`:
    /// either it was modified, or its successor's `prev_hash` was.
    #[error("hash chain broken at seq {seq}")]
    ChainBroken { seq: u64 },

    #[error("seq {seq} belongs to session {found}, expected {expected}")]
    SessionMismatch {
        seq: u64,
        expected: SessionId,
        found: SessionId,
    },

    /// The file verified internally but its last event does not match the
    /// head hash held elsewhere (the last line was modified or truncated).
    #[error("head hash mismatch (last seq {last_seq:?})")]
    HeadMismatch { last_seq: Option<u64> },

    #[error("log file is empty")]
    Empty,

    #[error("the log was closed")]
    Closed,

    /// Another sink (this process or another one) still writes this log.
    #[error("{} is being written by another process (waited {waited:?})", path.display())]
    Busy {
        path: std::path::PathBuf,
        waited: std::time::Duration,
    },

    #[error("blob {hash}: {problem}")]
    Blob { hash: String, problem: String },
}
