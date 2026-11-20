//! The append-only event log. Seqs start at 1 and never repeat.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub seq: u64,
    pub topic: String,
    pub payload: String,
}

#[derive(Debug, Default)]
pub struct Log {
    events: Vec<Event>,
}

impl Log {
    /// Appends an event and returns its seq.
    pub fn append(&mut self, topic: &str, payload: &str) -> u64 {
        let seq = self.events.len() as u64 + 1;
        self.events.push(Event {
            seq,
            topic: topic.to_owned(),
            payload: payload.to_owned(),
        });
        seq
    }

    pub fn events(&self) -> &[Event] {
        &self.events
    }

    /// The events after `seq`, for a reader that has seen up to `seq`.
    pub fn since(&self, seq: u64) -> &[Event] {
        let start = (seq as usize).saturating_sub(1).min(self.events.len());
        &self.events[start..]
    }

    pub fn last_seq(&self) -> u64 {
        self.events.last().map_or(0, |e| e.seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seqs_start_at_one_and_increase() {
        let mut log = Log::default();
        assert_eq!(log.append("a", ""), 1);
        assert_eq!(log.append("b", ""), 2);
        assert_eq!(log.last_seq(), 2);
    }
}
