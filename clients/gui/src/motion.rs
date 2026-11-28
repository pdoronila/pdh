//! Transitions (ADR 0034 decision 6): panels and drawers slide with
//! ease-in-out; popups and modals fade in from transparent and grow a
//! little into place. GPUI's `with_animation` runs only when an element
//! appears, so leaving and reversing midway are done here: a [`Motion`]
//! follows a target (open or closed) and `Root::render` asks for frames
//! while any is moving.

use std::time::{Duration, Instant};

use gpui::ease_in_out;

/// Panels and drawers.
pub const SLIDE: Duration = Duration::from_millis(220);
/// Popups and modals.
pub const POP: Duration = Duration::from_millis(160);

/// One animated open/closed state.
#[derive(Debug, Clone, Copy)]
pub struct Motion {
    open: bool,
    /// Where the current transition started (0 closed .. 1 open) and when.
    from: f32,
    since: Option<Instant>,
    duration: Duration,
}

impl Motion {
    /// At rest, open or closed.
    pub fn new(open: bool, duration: Duration) -> Self {
        Self {
            open,
            from: if open { 1. } else { 0. },
            since: None,
            duration,
        }
    }

    /// Moves toward `open`; a change midway reverses from where it is.
    pub fn sync(&mut self, open: bool, now: Instant) {
        if open == self.open {
            return;
        }
        let at = self.linear(now);
        self.open = open;
        self.from = at;
        self.since = Some(now);
    }

    /// Changes how long transitions take (zero: none, as in tests).
    #[cfg(test)]
    pub fn with_duration(mut self, duration: Duration) -> Self {
        self.duration = duration;
        self
    }

    /// The position without easing, 0 closed .. 1 open.
    fn linear(&self, now: Instant) -> f32 {
        let target = if self.open { 1. } else { 0. };
        let Some(since) = self.since else {
            return target;
        };
        // The whole way takes `duration`; a part of it, its share.
        let total = self.duration.as_secs_f32() * (target - self.from).abs();
        if total <= 0. {
            return target;
        }
        let t = (now.saturating_duration_since(since).as_secs_f32() / total).min(1.);
        self.from + (target - self.from) * t
    }

    /// The eased position, 0 closed .. 1 open.
    pub fn progress(&self, now: Instant) -> f32 {
        ease_in_out(self.linear(now))
    }

    /// Still moving.
    pub fn moving(&self, now: Instant) -> bool {
        let target = if self.open { 1. } else { 0. };
        self.since.is_some() && self.linear(now) != target
    }

    /// Worth drawing: open, or closing but not closed yet.
    pub fn visible(&self, now: Instant) -> bool {
        self.open || self.moving(now)
    }

    /// Forgets a finished transition (so `moving` is cheap afterwards).
    pub fn settle(&mut self, now: Instant) {
        if self.since.is_some() && !self.moving(now) {
            self.since = None;
            self.from = if self.open { 1. } else { 0. };
        }
    }
}

/// A popup's look at `p` (0..1, eased): opacity, the share of its full
/// width, and how far below its place it still is (px).
pub fn pop(p: f32) -> (f32, f32, f32) {
    (p, 0.96 + 0.04 * p, 6. * (1. - p))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn opens_with_ease_in_out_and_rests() {
        let t0 = Instant::now();
        let mut m = Motion::new(false, Duration::from_millis(200));
        assert!(!m.visible(t0));
        m.sync(true, t0);
        assert!(m.visible(t0) && m.moving(t0));
        assert_eq!(m.progress(t0), 0.);
        // Ease-in-out: slow at the ends, half way at half time.
        assert!(m.progress(t0 + 20 * MS) < 0.1);
        assert!((m.progress(t0 + 100 * MS) - 0.5).abs() < 1e-3);
        assert!(m.progress(t0 + 180 * MS) > 0.9);
        assert_eq!(m.progress(t0 + 200 * MS), 1.);
        assert!(!m.moving(t0 + 200 * MS));
        m.settle(t0 + 300 * MS);
        assert!(m.visible(t0 + 300 * MS) && !m.moving(t0 + 300 * MS));
    }

    #[test]
    fn stays_visible_while_closing_and_reverses_midway() {
        let t0 = Instant::now();
        let mut m = Motion::new(true, Duration::from_millis(200));
        m.sync(false, t0);
        assert!(m.visible(t0 + 100 * MS), "drawn while it slides out");
        // Reopened a quarter of the way out: back in a quarter of the time,
        // with no jump.
        let at = m.progress(t0 + 50 * MS);
        m.sync(true, t0 + 50 * MS);
        assert!((m.progress(t0 + 50 * MS) - at).abs() < 1e-6);
        assert!(m.moving(t0 + 99 * MS));
        assert_eq!(m.progress(t0 + 100 * MS), 1.);
        m.sync(false, t0 + 100 * MS);
        assert!(!m.visible(t0 + 300 * MS));
    }

    #[test]
    fn zero_duration_jumps() {
        let t0 = Instant::now();
        let mut m = Motion::new(false, SLIDE).with_duration(Duration::ZERO);
        m.sync(true, t0);
        assert_eq!(m.progress(t0), 1.);
        assert!(!m.moving(t0));
        m.sync(false, t0);
        assert!(!m.visible(t0));
    }

    #[test]
    fn popups_fade_and_grow_into_place() {
        assert_eq!(pop(0.), (0., 0.96, 6.));
        assert_eq!(pop(1.), (1., 1., 0.));
    }
}
