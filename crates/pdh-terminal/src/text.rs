//! Byte and text helpers: UTF-8 carry-over, event splitting, ANSI
//! stripping, key names.

/// How many leading bytes of `bytes` end on a complete UTF-8 sequence: a
/// multibyte character cut off at the end is left for the next batch.
/// Invalid bytes count as complete (lossy decoding replaces them).
pub fn complete_prefix(bytes: &[u8]) -> usize {
    let len = bytes.len();
    // A sequence is at most 4 bytes: look back for its lead byte.
    for back in 1..=len.min(4) {
        let i = len - back;
        let b = bytes[i];
        if b & 0xC0 == 0x80 {
            continue; // continuation byte
        }
        let need = match b {
            0x00..=0x7F => 1,
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => 1,
        };
        return if back < need { i } else { len };
    }
    len
}

/// Splits `text` into pieces of at most `max` bytes, at char boundaries.
pub fn split_at_most(text: &str, max: usize) -> Vec<&str> {
    let max = max.max(4);
    let mut out = Vec::new();
    let mut rest = text;
    while rest.len() > max {
        let mut cut = max;
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        let (head, tail) = rest.split_at(cut);
        out.push(head);
        rest = tail;
    }
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

/// The last `max` bytes of `text` (at a char boundary).
pub fn keep_end(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut cut = text.len() - max;
    while !text.is_char_boundary(cut) {
        cut += 1;
    }
    &text[cut..]
}

/// Terminal output as plain text: escape sequences (CSI, OSC, DCS and
/// friends) removed, `\r\n` → `\n`, other control characters dropped.
pub fn strip_ansi(text: &str) -> String {
    #[derive(PartialEq)]
    enum State {
        Text,
        Esc,
        Csi,
        /// OSC/DCS/SOS/PM/APC: until BEL or ST (`ESC \`).
        Str,
        StrEsc,
    }
    let mut out = String::with_capacity(text.len());
    let mut state = State::Text;
    for c in text.chars() {
        state = match state {
            State::Text => match c {
                '\x1b' => State::Esc,
                '\n' | '\t' => {
                    out.push(c);
                    State::Text
                }
                c if c.is_control() => State::Text,
                c => {
                    out.push(c);
                    State::Text
                }
            },
            State::Esc => match c {
                '[' => State::Csi,
                ']' | 'P' | 'X' | '^' | '_' => State::Str,
                // Two-byte sequences take one more (e.g. `ESC ( B`).
                '(' | ')' | '*' | '+' | '#' | ' ' => State::Csi,
                _ => State::Text,
            },
            State::Csi => {
                if ('\x40'..='\x7e').contains(&c) {
                    State::Text
                } else {
                    State::Csi
                }
            }
            State::Str => match c {
                '\x07' => State::Text,
                '\x1b' => State::StrEsc,
                _ => State::Str,
            },
            State::StrEsc => match c {
                '\\' => State::Text,
                _ => State::Str,
            },
        };
    }
    out
}

/// The bytes a named key sends.
pub fn key(name: &str) -> Option<&'static [u8]> {
    Some(match name {
        "ctrl-c" => b"\x03",
        "enter" => b"\r",
        "tab" => b"\t",
        "esc" => b"\x1b",
        "up" => b"\x1b[A",
        "down" => b"\x1b[B",
        "right" => b"\x1b[C",
        "left" => b"\x1b[D",
        "backspace" => b"\x7f",
        "ctrl-d" => b"\x04",
        "ctrl-z" => b"\x1a",
        "ctrl-l" => b"\x0c",
        _ => return None,
    })
}

pub const KEYS: [&str; 12] = [
    "ctrl-c",
    "enter",
    "tab",
    "esc",
    "up",
    "down",
    "left",
    "right",
    "backspace",
    "ctrl-d",
    "ctrl-z",
    "ctrl-l",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_utf8_is_carried() {
        let e = "é".as_bytes(); // C3 A9
        assert_eq!(complete_prefix(b"abc"), 3);
        assert_eq!(complete_prefix(&[b'a', e[0]]), 1);
        assert_eq!(complete_prefix(&[b'a', e[0], e[1]]), 3);
        let euro = "€".as_bytes(); // 3 bytes
        assert_eq!(complete_prefix(&euro[..2]), 0);
        assert_eq!(complete_prefix(euro), 3);
        let crab = "🦀".as_bytes(); // 4 bytes
        assert_eq!(complete_prefix(&crab[..3]), 0);
        assert_eq!(complete_prefix(crab), 4);
        assert_eq!(complete_prefix(&[0xFF, 0xFF]), 2);
        assert_eq!(complete_prefix(&[]), 0);
    }

    #[test]
    fn splitting_respects_char_boundaries() {
        let text = "éééé"; // 8 bytes
        let parts = split_at_most(text, 5);
        assert_eq!(parts, ["éé", "éé"]);
        assert_eq!(split_at_most("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert!(split_at_most("", 4).is_empty());
        assert_eq!(keep_end("aéb", 2), "b");
        assert_eq!(keep_end("aéb", 3), "éb");
    }

    #[test]
    fn ansi_is_stripped() {
        let raw = "\x1b[1;32mok\x1b[0m\r\n\x1b]0;title\x07next\x1b(B line\x1b[?2004h\r\n";
        assert_eq!(strip_ansi(raw), "ok\nnext line\n");
        assert_eq!(strip_ansi("a\x1b]133;A\x1b\\b"), "ab");
    }
}
