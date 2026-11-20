//! Scopes and the event bus. The kernel knows nothing about tools.

use log::{Event, Log};

/// Runs its disposers in reverse order when disposed or dropped.
#[derive(Default)]
pub struct Scope {
    disposers: Vec<Box<dyn FnOnce()>>,
}

impl Scope {
    pub fn on_dispose(&mut self, f: impl FnOnce() + 'static) {
        self.disposers.push(Box::new(f));
    }

    pub fn dispose(&mut self) {
        while let Some(f) = self.disposers.pop() {
            f();
        }
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        self.dispose();
    }
}

type Handler = Box<dyn FnMut(&Event)>;

struct Subscriber {
    /// A topic, or a prefix ending in `*`.
    pattern: String,
    handler: Handler,
}

fn matches(pattern: &str, topic: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => topic.starts_with(prefix),
        None => pattern == topic,
    }
}

/// Every emit is written to the log, then dispatched to matching subscribers.
#[derive(Default)]
pub struct Bus {
    log: Log,
    subscribers: Vec<Subscriber>,
}

impl Bus {
    pub fn subscribe(&mut self, pattern: &str, handler: impl FnMut(&Event) + 'static) {
        self.subscribers.push(Subscriber {
            pattern: pattern.to_owned(),
            handler: Box::new(handler),
        });
    }

    pub fn emit(&mut self, topic: &str, payload: &str) -> u64 {
        let seq = self.log.append(topic, payload);
        let event = self.log.events()[seq as usize - 1].clone();
        for s in &mut self.subscribers {
            if matches(&s.pattern, &event.topic) {
                (s.handler)(&event);
            }
        }
        seq
    }

    pub fn log(&self) -> &Log {
        &self.log
    }

    /// Events a reconnecting reader missed after `seq`.
    pub fn replay_since(&self, seq: u64) -> Vec<Event> {
        self.log.since(seq).to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn disposers_run_in_reverse() {
        let order = Rc::new(RefCell::new(Vec::new()));
        let mut scope = Scope::default();
        for i in 0..3 {
            let o = Rc::clone(&order);
            scope.on_dispose(move || o.borrow_mut().push(i));
        }
        scope.dispose();
        assert_eq!(*order.borrow(), vec![2, 1, 0]);
    }

    #[test]
    fn prefix_patterns_match() {
        assert!(matches("tool.*", "tool.called"));
        assert!(!matches("tool.called", "tool.failed"));
    }
}
