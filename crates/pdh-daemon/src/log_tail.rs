//! The session log for WASM plugins with the `log` capability (`read-log`,
//! docs/adr/0015).
//!
//! Recent events come from a live bus subscription, so a read sees every
//! event emitted before it without flushing the log. Older reads (a plugin's
//! first, after a reload) and reads after a gap fall back to the file.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use pdh_kernel::{Event, Kernel, Subscription};
use pdh_wasm_host::LogRead;

/// How many recent events stay in memory.
const KEEP: usize = 8192;

pub struct LogTail {
    kernel: Kernel,
    path: PathBuf,
    state: Mutex<State>,
}

struct State {
    live: Subscription,
    recent: VecDeque<Arc<Event>>,
    /// `recent` holds every event from this seq on.
    complete_from: u64,
}

impl LogTail {
    pub fn new(kernel: Kernel, path: PathBuf) -> Result<Self, pdh_kernel::KernelError> {
        // Subscribe first: every event after `head` is then on the channel.
        let live = kernel.subscribe("*", 1 << 16)?;
        let complete_from = kernel.head_seq().map_or(0, |h| h + 1);
        Ok(Self {
            kernel,
            path,
            state: Mutex::new(State {
                live,
                recent: VecDeque::new(),
                complete_from,
            }),
        })
    }

    fn read_file(&self, need: u64, keep: &dyn Fn(&str) -> bool) -> Result<LogRead, String> {
        self.kernel.flush_log().map_err(|e| e.to_string())?;
        if !self.path.exists() {
            return Ok(LogRead::default());
        }
        let blobs = pdh_log::BlobStore::for_log(&self.path);
        let mut out = LogRead::default();
        for event in pdh_log::Reader::open(&self.path).map_err(|e| e.to_string())? {
            let mut event = event.map_err(|e| e.to_string())?;
            out.last = Some(event.seq);
            if event.seq < need || !keep(&event.topic) {
                continue;
            }
            pdh_log::hydrate(&mut event.payload, &blobs).map_err(|e| e.to_string())?;
            out.events.push(Arc::new(event));
        }
        Ok(out)
    }
}

impl State {
    /// Moves what the bus delivered into `recent`; a gap restarts it.
    fn drain(&mut self) {
        while let Some(event) = self.live.try_recv() {
            let next = self.recent.back().map_or(self.complete_from, |e| e.seq + 1);
            if event.seq < next {
                continue;
            }
            if event.seq > next {
                self.recent.clear();
                self.complete_from = event.seq;
            }
            self.recent.push_back(event);
            if self.recent.len() > KEEP {
                self.recent.pop_front();
                self.complete_from = self.recent.front().map_or(self.complete_from, |e| e.seq);
            }
        }
    }
}

impl pdh_wasm_host::LogSource for LogTail {
    fn read(&self, after: Option<u64>, keep: &dyn Fn(&str) -> bool) -> Result<LogRead, String> {
        let need = after.map_or(0, |a| a + 1);
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.drain();
            if need >= state.complete_from {
                return Ok(LogRead {
                    events: state
                        .recent
                        .iter()
                        .filter(|e| e.seq >= need && keep(&e.topic))
                        .cloned()
                        .collect(),
                    last: state
                        .recent
                        .back()
                        .map(|e| e.seq)
                        .or(state.complete_from.checked_sub(1)),
                });
            }
        }
        self.read_file(need, keep)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use pdh_kernel::KernelBuilder;
    use pdh_wasm_host::LogSource as _;
    use serde_json::json;

    #[tokio::test]
    async fn reads_see_every_earlier_event_from_memory_or_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let kernel = KernelBuilder::new(&path).start().unwrap();
        kernel.emit("a.one", json!({ "n": 1 })).unwrap();
        let tail = LogTail::new(kernel.clone(), path).unwrap();
        kernel.emit("a.two", json!({ "n": 2 })).unwrap();
        kernel.emit("b.three", json!({ "n": 3 })).unwrap();
        let all = |_: &str| true;
        let topics = |read: LogRead| {
            read.events
                .iter()
                .map(|e| e.topic.clone())
                .filter(|t| !t.starts_with("plugin.") && !t.starts_with("kernel."))
                .collect::<Vec<_>>()
        };
        // From the start: the file (before the tail) and memory agree.
        assert_eq!(
            topics(tail.read(None, &all).unwrap()),
            ["a.one", "a.two", "b.three"]
        );
        let two = tail
            .read(None, &|t| t == "a.two")
            .unwrap()
            .events
            .first()
            .map(|e| e.seq)
            .unwrap();
        // The newest seq read, whatever matched.
        let last = tail.read(Some(two), &|_| false).unwrap();
        assert!(last.events.is_empty());
        assert_eq!(last.last, kernel.head_seq());
        assert_eq!(topics(tail.read(Some(two), &all).unwrap()), ["b.three"]);
        assert_eq!(
            topics(tail.read(None, &|t| t.starts_with("a.")).unwrap()),
            ["a.one", "a.two"]
        );
    }
}
