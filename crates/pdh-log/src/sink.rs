use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::blob::{BlobStore, offload};
use crate::{ChainHash, Event, EventDraft, LogError, Redactor, SessionId, event_hash, verify};

/// How long [`JsonlSink::open`] waits for another writer to let go of a log.
pub const LOCK_WAIT: Duration = Duration::from_secs(30);

/// Takes the exclusive lock that makes a sink the log's only writer, waiting
/// up to `wait` for another holder (a daemon still shutting the session
/// down) to close it. The lock goes with the file when the sink is dropped.
fn lock(file: &File, path: &Path, wait: Duration) -> Result<(), LogError> {
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < wait => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(LogError::Busy {
                    path: path.to_owned(),
                    waited: wait,
                });
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}

/// Default size above which payload parts move to the blob store.
pub const DEFAULT_BLOB_THRESHOLD: usize = 8 * 1024;

/// Appends events to a session's JSONL file, maintaining seq and hash chain.
///
/// Before an event is hashed and written, secrets are redacted (if a
/// [`Redactor`] is set) and payloads over the blob threshold have their
/// largest parts moved into the session's [`BlobStore`].
///
/// Writes are buffered; nothing is durable until [`JsonlSink::flush`].
///
/// A sink holds an exclusive lock on its file, so two sinks (in one process
/// or two) never interleave lines with clashing seqs.
pub struct JsonlSink {
    writer: BufWriter<File>,
    session: SessionId,
    next_seq: u64,
    head: ChainHash,
    redactor: Option<Arc<Redactor>>,
    blobs: Option<(BlobStore, usize)>,
    stats: SinkStats,
    /// Set by [`JsonlSink::close`]: the lock is released, appends fail.
    closed: bool,
}

/// Counters for log overhead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SinkStats {
    pub events: u64,
    /// Bytes written to the JSONL file.
    pub bytes: u64,
    /// Bytes moved into blobs.
    pub blob_bytes: u64,
    /// Strings changed by redaction.
    pub redactions: u64,
    /// Time spent in `append` (redact + offload + hash + write).
    pub append_time: Duration,
}

impl JsonlSink {
    /// Creates a new log file. Fails if `path` already exists.
    pub fn create(path: impl AsRef<Path>, session: SessionId) -> Result<Self, LogError> {
        let file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(path.as_ref())?;
        lock(&file, path.as_ref(), Duration::ZERO)?;
        Ok(Self::new(
            BufWriter::new(file),
            session,
            0,
            ChainHash::GENESIS,
        ))
    }

    fn new(writer: BufWriter<File>, session: SessionId, next_seq: u64, head: ChainHash) -> Self {
        Self {
            writer,
            session,
            next_seq,
            head,
            redactor: None,
            blobs: None,
            stats: SinkStats::default(),
            closed: false,
        }
    }

    /// Redacts every event's payload before it is written.
    pub fn with_redactor(mut self, redactor: Arc<Redactor>) -> Self {
        self.redactor = Some(redactor);
        self
    }

    /// Moves payload parts into `store` while a payload exceeds `threshold`.
    pub fn with_blobs(mut self, store: BlobStore, threshold: usize) -> Self {
        self.blobs = Some((store, threshold));
        self
    }

    pub fn stats(&self) -> SinkStats {
        self.stats
    }

    /// Verifies an existing, non-empty log and resumes appending after its
    /// last event. Waits up to [`LOCK_WAIT`] for another writer to close it.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LogError> {
        Self::open_waiting(path, LOCK_WAIT)
    }

    /// [`Self::open`], waiting up to `wait` for the lock. The lock is taken
    /// before the log is read, so the last events of a writer that was still
    /// closing are part of the chain this sink continues.
    pub fn open_waiting(path: impl AsRef<Path>, wait: Duration) -> Result<Self, LogError> {
        let path = path.as_ref();
        let file = OpenOptions::new().append(true).open(path)?;
        lock(&file, path, wait)?;
        let report = verify(path)?;
        let session = report.session.ok_or(LogError::Empty)?;
        Ok(Self::new(
            BufWriter::new(file),
            session,
            report.count,
            report.head,
        ))
    }

    /// Assigns the next seq and `prev_hash`, writes the event and returns it
    /// as stored (redacted, blobs referenced).
    pub fn append(&mut self, draft: EventDraft) -> Result<Event, LogError> {
        Ok(self.append_full(draft)?.0)
    }

    /// Like [`Self::append`], also returning the event with its blobs
    /// inlined (still redacted): what live subscribers should see.
    pub fn append_full(&mut self, mut draft: EventDraft) -> Result<(Event, Event), LogError> {
        if self.closed {
            return Err(LogError::Closed);
        }
        let started = Instant::now();
        if let Some(redactor) = &self.redactor {
            self.stats.redactions += redactor.redact_value(&mut draft.payload) as u64;
        }
        let mut inline = None;
        let mut payload = draft.payload;
        if let Some((store, threshold)) = &self.blobs {
            let full = payload.clone();
            let moved = offload(&mut payload, *threshold, store)?;
            if moved > 0 {
                self.stats.blob_bytes += moved;
                inline = Some(full);
            }
        }
        let event = Event {
            seq: self.next_seq,
            ts: draft.ts,
            session: self.session,
            topic: draft.topic,
            source: draft.source,
            scope: draft.scope,
            cause: draft.cause,
            span: draft.span,
            payload,
            prev_hash: self.head.0,
        };
        let hash = event_hash(&event)?;
        let mut line = serde_json::to_vec(&event).map_err(LogError::Serialize)?;
        line.push(b'\n');
        self.writer.write_all(&line)?;
        self.head = hash;
        self.next_seq += 1;
        self.stats.events += 1;
        self.stats.bytes += line.len() as u64;
        let full = match inline {
            Some(payload) => Event {
                payload,
                ..event.clone()
            },
            None => event.clone(),
        };
        self.stats.append_time += started.elapsed();
        Ok((event, full))
    }

    /// Flushes buffered events and fsyncs the file.
    pub fn flush(&mut self) -> Result<(), LogError> {
        self.writer.flush()?;
        self.writer.get_ref().sync_data()?;
        Ok(())
    }

    /// Flushes and releases the writer lock while the sink is still alive
    /// (its owner may outlive the session); later appends fail with
    /// [`LogError::Closed`]. Closing twice is a no-op.
    pub fn close(&mut self) -> Result<(), LogError> {
        if self.closed {
            return Ok(());
        }
        self.flush()?;
        self.closed = true;
        self.writer.get_ref().unlock()?;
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
