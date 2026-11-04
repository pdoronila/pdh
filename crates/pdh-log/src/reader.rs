use std::fs::File;
use std::io::{BufRead, BufReader, Lines};
use std::path::Path;

use crate::blob::{BlobStore, hydrate, refs};
use crate::{ChainHash, Event, LogError, SessionId, event_hash};

/// Streams events from a JSONL log without checking seq or chain.
pub struct Reader {
    lines: Lines<BufReader<File>>,
    line: usize,
    blobs: BlobStore,
    hydrate: bool,
}

impl Reader {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LogError> {
        let path = path.as_ref();
        Ok(Self {
            lines: BufReader::new(File::open(path)?).lines(),
            line: 0,
            blobs: BlobStore::for_log(path),
            hydrate: false,
        })
    }

    /// Inline blob references as events are read (checking each blob's
    /// hash). Do not combine with [`Self::verifying`]: the chain covers the
    /// stored form.
    pub fn hydrated(mut self) -> Self {
        self.hydrate = true;
        self
    }

    pub fn verifying(self) -> VerifyingReader {
        VerifyingReader::new(self)
    }
}

impl Iterator for Reader {
    type Item = Result<Event, LogError>;

    fn next(&mut self) -> Option<Self::Item> {
        let text = match self.lines.next()? {
            Ok(text) => text,
            Err(e) => return Some(Err(e.into())),
        };
        self.line += 1;
        let event = serde_json::from_str::<Event>(&text).map_err(|source| LogError::Parse {
            line: self.line,
            source,
        });
        Some(event.and_then(|mut event| {
            if self.hydrate {
                hydrate(&mut event.payload, &self.blobs)?;
            }
            Ok(event)
        }))
    }
}

/// Streams events while checking that seqs run 0, 1, 2, … within one session
/// and that each `prev_hash` matches the previous event's hash. Stops after
/// the first error.
///
/// An event is only confirmed untampered once its successor has been checked;
/// the last event can be confirmed against an external head with
/// [`verify_with_head`].
pub struct VerifyingReader {
    inner: Reader,
    expected_seq: u64,
    prev_hash: ChainHash,
    session: Option<SessionId>,
    done: bool,
}

impl VerifyingReader {
    fn new(inner: Reader) -> Self {
        Self {
            inner,
            expected_seq: 0,
            prev_hash: ChainHash::GENESIS,
            session: None,
            done: false,
        }
    }

    fn check(&mut self, event: &Event) -> Result<(), LogError> {
        if event.seq != self.expected_seq {
            return Err(LogError::Gap {
                expected: self.expected_seq,
                found: event.seq,
            });
        }
        match self.session {
            Some(expected) if expected != event.session => {
                return Err(LogError::SessionMismatch {
                    seq: event.seq,
                    expected,
                    found: event.session,
                });
            }
            _ => self.session = Some(event.session),
        }
        if event.prev_hash != self.prev_hash.0 {
            // Blame the predecessor: its content no longer produces the hash
            // this event recorded. For seq 0 the genesis hash itself is wrong.
            return Err(LogError::ChainBroken {
                seq: event.seq.saturating_sub(1),
            });
        }
        self.prev_hash = event_hash(event)?;
        self.expected_seq += 1;
        Ok(())
    }
}

impl Iterator for VerifyingReader {
    type Item = Result<Event, LogError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let result = self
            .inner
            .next()?
            .and_then(|event| self.check(&event).map(|()| event));
        self.done = result.is_err();
        Some(result)
    }
}

/// Summary of a verified log.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifyReport {
    /// Number of events (also the next seq to assign).
    pub count: u64,
    /// Hash of the last event, or [`ChainHash::GENESIS`] if empty.
    pub head: ChainHash,
    /// `None` if the log is empty.
    pub session: Option<SessionId>,
}

/// Verifies seq continuity and the hash chain of a whole file.
///
/// Edits to the *last* line cannot be detected this way; use
/// [`verify_with_head`] with a head hash recorded elsewhere.
pub fn verify(path: impl AsRef<Path>) -> Result<VerifyReport, LogError> {
    let mut reader = Reader::open(path)?.verifying();
    for event in &mut reader {
        event?;
    }
    Ok(VerifyReport {
        count: reader.expected_seq,
        head: reader.prev_hash,
        session: reader.session,
    })
}

/// Checks that every blob the log references exists and matches its hash.
/// Returns how many references were checked.
pub fn verify_blobs(path: impl AsRef<Path>) -> Result<usize, LogError> {
    let path = path.as_ref();
    let store = BlobStore::for_log(path);
    let mut checked = 0;
    for event in Reader::open(path)? {
        let mut hashes = Vec::new();
        refs(&event?.payload, &mut hashes);
        for hash in hashes {
            store.get(&hash)?;
            checked += 1;
        }
    }
    Ok(checked)
}

/// [`verify`], then checks the last event's hash against `expected_head`.
pub fn verify_with_head(
    path: impl AsRef<Path>,
    expected_head: ChainHash,
) -> Result<VerifyReport, LogError> {
    let report = verify(path)?;
    if report.head != expected_head {
        return Err(LogError::HeadMismatch {
            last_seq: report.count.checked_sub(1),
        });
    }
    Ok(report)
}
