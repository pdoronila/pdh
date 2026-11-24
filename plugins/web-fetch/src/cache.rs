//! The in-memory page cache: LRU, with a time to live and caps on the number
//! of entries and on total bytes. Lost on reload; nothing depends on it.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Time source, so tests can move the clock.
pub trait Clock {
    fn now_ms(&self) -> u64;
}

/// Milliseconds since the cache was made.
pub struct MonotonicClock(Instant);

impl Default for MonotonicClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl Clock for MonotonicClock {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.0.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

/// Defaults: 15 minutes, 64 pages, 32 MB.
pub const TTL: Duration = Duration::from_secs(15 * 60);
pub const MAX_ENTRIES: usize = 64;
pub const MAX_BYTES: usize = 32 * 1024 * 1024;

/// A fetched page, converted: what `web.fetch_range` and cache hits serve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedPage {
    pub final_url: String,
    pub title: Option<String>,
    pub method: String,
    /// The full Markdown, before any truncation.
    pub markdown: String,
}

impl CachedPage {
    fn bytes(&self) -> usize {
        self.markdown.len() + self.final_url.len() + self.title.as_ref().map_or(0, String::len)
    }
}

struct Slot {
    page: CachedPage,
    stored_ms: u64,
    used: u64,
}

pub struct Cache<C: Clock> {
    clock: C,
    ttl_ms: u64,
    max_entries: usize,
    max_bytes: usize,
    slots: HashMap<String, Slot>,
    bytes: usize,
    tick: u64,
}

impl<C: Clock> Cache<C> {
    pub fn new(clock: C, ttl: Duration, max_entries: usize, max_bytes: usize) -> Self {
        Self {
            clock,
            ttl_ms: u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX),
            max_entries: max_entries.max(1),
            max_bytes,
            slots: HashMap::new(),
            bytes: 0,
            tick: 0,
        }
    }

    /// The page for `url`, if stored and younger than the TTL. A hit makes it
    /// the most recently used; an expired page is dropped.
    pub fn get(&mut self, url: &str) -> Option<CachedPage> {
        let now = self.clock.now_ms();
        let expired = self
            .slots
            .get(url)
            .is_some_and(|s| now.saturating_sub(s.stored_ms) >= self.ttl_ms);
        if expired {
            self.remove(url);
            return None;
        }
        self.tick += 1;
        let slot = self.slots.get_mut(url)?;
        slot.used = self.tick;
        Some(slot.page.clone())
    }

    /// Stores `page` under `url`, evicting least recently used pages until
    /// the caps hold. A page bigger than the byte cap is not stored.
    pub fn put(&mut self, url: &str, page: CachedPage) {
        self.remove(url);
        let size = page.bytes();
        if size > self.max_bytes {
            return;
        }
        let now = self.clock.now_ms();
        self.slots
            .retain(|_, s| now.saturating_sub(s.stored_ms) < self.ttl_ms);
        self.bytes = self.slots.values().map(|s| s.page.bytes()).sum();
        while self.slots.len() >= self.max_entries || self.bytes + size > self.max_bytes {
            let Some(oldest) = self
                .slots
                .iter()
                .min_by_key(|(_, s)| s.used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
        self.tick += 1;
        self.bytes += size;
        self.slots.insert(
            url.to_owned(),
            Slot {
                page,
                stored_ms: now,
                used: self.tick,
            },
        );
    }

    fn remove(&mut self, url: &str) {
        if let Some(s) = self.slots.remove(url) {
            self.bytes = self.bytes.saturating_sub(s.page.bytes());
        }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;

    #[derive(Clone, Default)]
    pub struct FakeClock(pub Rc<Cell<u64>>);

    impl Clock for FakeClock {
        fn now_ms(&self) -> u64 {
            self.0.get()
        }
    }

    fn page(text: &str) -> CachedPage {
        CachedPage {
            final_url: "https://e.com/".into(),
            title: None,
            method: "local".into(),
            markdown: text.into(),
        }
    }

    fn cache(clock: &FakeClock, entries: usize, bytes: usize) -> Cache<FakeClock> {
        Cache::new(clock.clone(), TTL, entries, bytes)
    }

    #[test]
    fn entries_expire_after_fifteen_minutes() {
        let clock = FakeClock::default();
        let mut c = cache(&clock, 8, 1 << 20);
        c.put("a", page("hello"));
        clock.0.set(14 * 60_000 + 59_999);
        assert_eq!(c.get("a").map(|p| p.markdown), Some("hello".into()));
        // A hit does not extend the lifetime.
        clock.0.set(15 * 60_000);
        assert_eq!(c.get("a"), None);
        assert!(c.is_empty() && c.bytes() == 0);
    }

    #[test]
    fn the_least_recently_used_entry_goes_first() {
        let clock = FakeClock::default();
        let mut c = cache(&clock, 2, 1 << 20);
        c.put("a", page("1"));
        c.put("b", page("2"));
        assert!(c.get("a").is_some()); // a is now newer than b
        c.put("c", page("3"));
        assert!(c.get("b").is_none());
        assert!(c.get("a").is_some() && c.get("c").is_some());
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn the_byte_cap_evicts_and_refuses_giants() {
        let clock = FakeClock::default();
        let one = page(&"x".repeat(100)).bytes();
        let mut c = cache(&clock, 10, one * 2 + 10);
        c.put("a", page(&"x".repeat(100)));
        c.put("b", page(&"x".repeat(100)));
        c.put("c", page(&"x".repeat(100)));
        assert_eq!((c.len(), c.get("a").is_none()), (2, true));
        assert!(c.bytes() <= one * 2 + 10);
        c.put("giant", page(&"x".repeat(10_000)));
        assert!(c.get("giant").is_none());
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn replacing_an_entry_keeps_the_byte_count_right() {
        let clock = FakeClock::default();
        let mut c = cache(&clock, 4, 1 << 20);
        c.put("a", page(&"x".repeat(500)));
        let big = c.bytes();
        c.put("a", page("tiny"));
        assert!(c.bytes() < big && c.len() == 1);
    }
}
