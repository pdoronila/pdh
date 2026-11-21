//! Event records and the append-only, hash-chained session log.
//!
//! One JSONL file per session. Each line is an [`Event`]; each event's
//! `prev_hash` is the [`event_hash`] of the event before it (all zeros for the
//! first), so editing, dropping or reordering lines breaks the chain.
//!
//! - [`JsonlSink`] appends events, assigning `seq` and `prev_hash`.
//! - [`Reader`] streams events; [`VerifyingReader`] also checks seq and chain.
//! - [`verify`] / [`verify_with_head`] check a whole file.

mod blob;
mod chain;
mod error;
mod event;
mod reader;
mod redact;
mod sink;

pub use blob::{BlobStore, blob_ref, hydrate, offload, refs, refs_of};
pub use redact::{Redactor, load_or_create_key};

pub use chain::{canonical_json, event_hash};
pub use error::LogError;
pub use event::{ChainHash, Event, EventDraft, PluginRef, ScopeId, SessionId, SpanId};
pub use reader::{Reader, VerifyReport, VerifyingReader, verify, verify_blobs, verify_with_head};
pub use sink::{DEFAULT_BLOB_THRESHOLD, JsonlSink, LOCK_WAIT, SinkStats};
