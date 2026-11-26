//! Animation for work in progress: a spinner, dots and elapsed times, all
//! computed from the wall clock so a render needs no stored counter. The
//! window repaints them while something runs (`Root::animate`).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How often the window repaints while something runs.
pub(crate) const ANIM_TICK: Duration = Duration::from_millis(300);
/// The chat is laid out again at most this often for its animation.
pub(crate) const CHAT_ANIM: Duration = Duration::from_millis(500);

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const DOTS: [&str; 3] = ["·  ", "·· ", "···"];

/// The frame of a `frames`-frame animation at `ms` milliseconds, each
/// frame shown for `period_ms`.
pub(crate) fn frame_at(ms: u128, period_ms: u64, frames: usize) -> usize {
    if frames == 0 {
        return 0;
    }
    ((ms / u128::from(period_ms.max(1))) % frames as u128) as usize
}

/// The frame now.
pub(crate) fn frame(period_ms: u64, frames: usize) -> usize {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    frame_at(ms, period_ms, frames)
}

/// A braille spinner, one frame per repaint.
pub(crate) fn spinner() -> &'static str {
    SPINNER[frame(ANIM_TICK.as_millis() as u64, SPINNER.len())]
}

/// `·  `, `·· `, `···`: the same width each frame (monospace).
pub(crate) fn dots() -> &'static str {
    DOTS[frame(CHAT_ANIM.as_millis() as u64, DOTS.len())]
}

/// `42s`, `1m 05s`, `2h 03m`.
pub(crate) fn elapsed(secs: i64) -> String {
    let s = secs.max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
    }
}

/// The last `max` lines of `s`.
pub(crate) fn last_lines(s: &str, max: usize) -> Vec<&str> {
    let s = s.strip_suffix('\n').unwrap_or(s);
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(max)..].to_vec()
}

/// The suffix of `s` holding its last `max` lines (a trailing '\n' doesn't
/// count as an extra empty line). No allocation.
pub(crate) fn tail(s: &str, max: usize) -> &str {
    if max == 0 {
        return "";
    }
    let body = s.strip_suffix('\n').unwrap_or(s);
    match body.rmatch_indices('\n').nth(max - 1) {
        Some((i, _)) => &s[i + 1..],
        None => s,
    }
}

/// The suffix of `s` holding at most its last `max` bytes, starting on a
/// char boundary (so it may be a little shorter). No allocation.
pub(crate) fn tail_bytes(s: &str, max: usize) -> &str {
    let mut start = s.len().saturating_sub(max);
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_advance_with_time_and_wrap() {
        assert_eq!(frame_at(0, 300, 10), 0);
        assert_eq!(frame_at(299, 300, 10), 0);
        assert_eq!(frame_at(300, 300, 10), 1);
        assert_eq!(frame_at(3000, 300, 10), 0);
        assert_eq!(frame_at(3300, 300, 10), 1);
        assert_eq!(frame_at(5, 0, 3), 2, "a zero period counts each ms");
        assert_eq!(frame_at(5, 300, 0), 0);
    }

    #[test]
    fn spinner_and_dots_are_frames() {
        assert!(SPINNER.contains(&spinner()));
        assert!(DOTS.contains(&dots()));
        assert!(DOTS.iter().all(|d| d.chars().count() == 3), "fixed width");
    }

    #[test]
    fn elapsed_reads_like_a_clock() {
        assert_eq!(elapsed(-3), "0s");
        assert_eq!(elapsed(42), "42s");
        assert_eq!(elapsed(65), "1m 05s");
        assert_eq!(elapsed(600), "10m 00s");
        assert_eq!(elapsed(3600 + 180 + 9), "1h 03m");
    }

    #[test]
    fn last_lines_keeps_the_tail() {
        assert_eq!(last_lines("a\nb\nc\n", 2), vec!["b", "c"]);
        assert_eq!(last_lines("a\nb", 5), vec!["a", "b"]);
        assert!(last_lines("", 5).is_empty());
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        assert_eq!(tail("a\nb\nc\n", 2), "b\nc\n");
        assert_eq!(tail("a\nb\nc", 2), "b\nc");
        assert_eq!(tail("a\nb", 5), "a\nb");
        assert_eq!(tail("", 3), "");
        assert_eq!(tail("x\ny", 0), "");
        assert_eq!(tail("a\n\nb\n", 2), "\nb\n");
    }

    #[test]
    fn tail_bytes_keeps_the_last_bytes_on_a_char_boundary() {
        assert_eq!(tail_bytes("abcdef", 3), "def");
        // "héllo": 'é' is bytes 1..3; the last 4 bytes start inside it.
        assert_eq!(tail_bytes("héllo", 4), "llo");
        assert_eq!(tail_bytes("héllo", 5), "éllo");
        assert_eq!(tail_bytes("héllo", 6), "héllo");
        assert_eq!(tail_bytes("hi", 64), "hi");
        assert_eq!(tail_bytes("", 4), "");
    }
}
