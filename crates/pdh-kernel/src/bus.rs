use std::mem;
use std::sync::Arc;

use pdh_log::{Event, EventDraft, JsonlSink, PluginRef, ScopeId};
use serde_json::{Value, json};
use tokio::sync::mpsc::{self, error::TrySendError};

use crate::{KernelError, PluginId};

/// `a.b` (exact), `a.*` (prefix) or `*` (everything).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pattern {
    All,
    Prefix(String),
    Exact(String),
}

impl Pattern {
    pub(crate) fn parse(pattern: &str) -> Result<Self, KernelError> {
        if pattern == "*" {
            return Ok(Self::All);
        }
        let (body, prefix) = match pattern.strip_suffix(".*") {
            Some(body) => (body, true),
            None => (pattern, false),
        };
        if !valid_topic(body) {
            return Err(KernelError::InvalidPattern(pattern.to_owned()));
        }
        Ok(if prefix {
            Self::Prefix(format!("{body}."))
        } else {
            Self::Exact(body.to_owned())
        })
    }

    fn matches(&self, topic: &str) -> bool {
        match self {
            Self::All => true,
            Self::Prefix(prefix) => topic.starts_with(prefix.as_str()),
            Self::Exact(exact) => topic == exact,
        }
    }
}

pub(crate) fn valid_topic(topic: &str) -> bool {
    !topic.is_empty()
        && topic.split('.').all(|seg| {
            !seg.is_empty()
                && seg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
}

/// Receives events matching a pattern, outside any plugin scope.
pub struct Subscription {
    pub(crate) rx: mpsc::Receiver<Arc<Event>>,
}

impl Subscription {
    pub async fn recv(&mut self) -> Option<Arc<Event>> {
        self.rx.recv().await
    }

    pub fn try_recv(&mut self) -> Option<Arc<Event>> {
        self.rx.try_recv().ok()
    }
}

struct Subscriber {
    id: u64,
    pattern: Pattern,
    raw: String,
    owner: Option<PluginId>,
    tx: mpsc::Sender<Arc<Event>>,
    dropped: u64,
}

/// Writes every event to the log, then dispatches it. The caller holds the
/// kernel lock across both, so log order is dispatch order.
pub(crate) struct Bus {
    sink: JsonlSink,
    subscribers: Vec<Subscriber>,
    next_id: u64,
    kernel: PluginRef,
    lag_notices: Vec<Value>,
}

impl Bus {
    pub(crate) fn new(sink: JsonlSink, kernel: PluginRef) -> Self {
        Self {
            sink,
            subscribers: Vec::new(),
            next_id: 1,
            kernel,
            lag_notices: Vec::new(),
        }
    }

    pub(crate) fn subscribe(
        &mut self,
        pattern: Pattern,
        raw: &str,
        capacity: usize,
        owner: Option<PluginId>,
    ) -> (u64, mpsc::Receiver<Arc<Event>>) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        let id = self.next_id;
        self.next_id += 1;
        self.subscribers.push(Subscriber {
            id,
            pattern,
            raw: raw.to_owned(),
            owner,
            tx,
            dropped: 0,
        });
        (id, rx)
    }

    pub(crate) fn unsubscribe(&mut self, id: u64) -> Result<(), KernelError> {
        if let Some(pos) = self.subscribers.iter().position(|s| s.id == id) {
            let sub = self.subscribers.remove(pos);
            if sub.dropped > 0 {
                self.lag_notices.push(lag_notice(&sub));
                self.drain_lag_notices()?;
            }
        }
        Ok(())
    }

    pub(crate) fn emit(&mut self, draft: EventDraft) -> Result<u64, KernelError> {
        let seq = self.write_and_dispatch(draft)?;
        self.drain_lag_notices()?;
        Ok(seq)
    }

    pub(crate) fn stats(&self) -> pdh_log::SinkStats {
        self.sink.stats()
    }

    pub(crate) fn head_seq(&self) -> Option<u64> {
        self.sink.next_seq().checked_sub(1)
    }

    pub(crate) fn flush(&mut self) -> Result<(), KernelError> {
        Ok(self.sink.flush()?)
    }

    /// Flushes and lets go of the log so another kernel can resume it.
    pub(crate) fn close(&mut self) -> Result<(), KernelError> {
        Ok(self.sink.close()?)
    }

    fn write_and_dispatch(&mut self, draft: EventDraft) -> Result<u64, KernelError> {
        // The log gets the stored form (redacted, blobs referenced);
        // subscribers get it with blobs inlined.
        let (_, live) = self.sink.append_full(draft)?;
        let event = Arc::new(live);
        let notices = &mut self.lag_notices;
        self.subscribers.retain_mut(|sub| {
            if !sub.pattern.matches(&event.topic) {
                return true;
            }
            match sub.tx.try_send(Arc::clone(&event)) {
                Ok(()) => {
                    if sub.dropped > 0 {
                        notices.push(lag_notice(sub));
                        sub.dropped = 0;
                    }
                    true
                }
                Err(TrySendError::Full(_)) => {
                    sub.dropped += 1;
                    true
                }
                Err(TrySendError::Closed(_)) => {
                    if sub.dropped > 0 {
                        notices.push(lag_notice(sub));
                    }
                    false
                }
            }
        });
        Ok(event.seq)
    }

    /// `bus.lagged` goes out once a lagging subscriber catches up or goes
    /// away, after the event that revealed it. Iterative, not recursive:
    /// each notice resets a counter, so this terminates.
    fn drain_lag_notices(&mut self) -> Result<(), KernelError> {
        while !self.lag_notices.is_empty() {
            for payload in mem::take(&mut self.lag_notices) {
                let draft = EventDraft::new("bus.lagged", self.kernel.clone(), ScopeId(0), payload);
                self.write_and_dispatch(draft)?;
            }
        }
        Ok(())
    }
}

fn lag_notice(sub: &Subscriber) -> Value {
    json!({
        "subscriber": sub.id,
        "pattern": sub.raw,
        "plugin": sub.owner,
        "dropped": sub.dropped,
    })
}
