use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::{ChainHash, Event, EventDraft, LogError, SessionId, event_hash, verify};

/// Appends events to a session's JSONL file, maintaining seq and hash chain.
///
/// Writes are buffered; nothing is durable until [`JsonlSink::flush`].
pub struct JsonlSink {
    writer: BufWriter<File>,
    session: SessionId,
    next_seq: u64,
    head: ChainHash,
}

impl JsonlSink {
    /// Creates a new log file. Fails if `path` already exists.
    pub fn create(path: impl AsRef<Path>, session: SessionId) -> Result<Self, LogError> {
        let file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(path)?;
        Ok(Self {
            writer: BufWriter::new(file),
            session,
            next_seq: 0,
            head: ChainHash::GENESIS,
        })
    }

    /// Verifies an existing, non-empty log and resumes appending after its
    /// last event.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LogError> {
        let path = path.as_ref();
        let report = verify(path)?;
        let session = report.session.ok_or(LogError::Empty)?;
        let file = OpenOptions::new().append(true).open(path)?;
        Ok(Self {
            writer: BufWriter::new(file),
            session,
            next_seq: report.count,
            head: report.head,
        })
    }

    /// Assigns the next seq and `prev_hash`, writes the event and returns it.
    pub fn append(&mut self, draft: EventDraft) -> Result<Event, LogError> {
        let event = Event {
            seq: self.next_seq,
            ts: draft.ts,
            session: self.session,
            topic: draft.topic,
            source: draft.source,
            scope: draft.scope,
            cause: draft.cause,
            span: draft.span,
            payload: draft.payload,
            prev_hash: self.head.0,
        };
        let hash = event_hash(&event)?;
        let mut line = serde_json::to_vec(&event).map_err(LogError::Serialize)?;
        line.push(b'\n');
        self.writer.write_all(&line)?;
        self.head = hash;
        self.next_seq += 1;
        Ok(event)
    }

    /// Flushes buffered events and fsyncs the file.
    pub fn flush(&mut self) -> Result<(), LogError> {
        self.writer.flush()?;
        self.writer.get_ref().sync_data()?;
        Ok(())
    }

    /// Hash of the last appended event ([`ChainHash::GENESIS`] if none).
    /// Keep it to detect edits to the last line via [`crate::verify_with_head`].
    pub fn head(&self) -> ChainHash {
        self.head
    }

    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    pub fn session(&self) -> SessionId {
        self.session
    }
}
