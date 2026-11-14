//! The text a [`crate::input::TextInput`] edits, with its selection and undo
//! history. Pure (no GPUI), so the editing rules are unit-tested.
//!
//! Offsets are UTF-8 byte indexes on grapheme boundaries.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation as _;

const UNDO_LIMIT: usize = 200;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Snapshot {
    text: String,
    selection: Range<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct Buffer {
    text: String,
    /// `start..end`; the cursor is `end` unless `reversed`.
    selection: Range<usize>,
    reversed: bool,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// Consecutive typing is undone as one step.
    typing: bool,
}

impl Buffer {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn selection(&self) -> Range<usize> {
        self.selection.clone()
    }

    pub fn reversed(&self) -> bool {
        self.reversed
    }

    pub fn cursor(&self) -> usize {
        if self.reversed {
            self.selection.start
        } else {
            self.selection.end
        }
    }

    pub fn selected_text(&self) -> &str {
        &self.text[self.selection.clone()]
    }

    /// Replaces everything (a recalled prompt, a cleared composer); undoable.
    pub fn set_text(&mut self, text: &str) {
        self.checkpoint();
        self.text = text.to_owned();
        self.selection = self.text.len()..self.text.len();
        self.reversed = false;
    }

    /// Sets the selection (clamped to boundaries), e.g. from the platform
    /// input handler.
    pub fn select(&mut self, range: Range<usize>, reversed: bool) {
        let start = self.clamp(range.start.min(range.end));
        let end = self.clamp(range.end.max(range.start));
        self.selection = start..end;
        self.reversed = reversed && start != end;
        self.typing = false;
    }

    /// Replaces `range` (default: the selection) with `new`, leaving the
    /// cursor after it.
    pub fn replace(&mut self, range: Option<Range<usize>>, new: &str) {
        let range = range.unwrap_or_else(|| self.selection.clone());
        let range = self.clamp(range.start)..self.clamp(range.end);
        let typing = !new.is_empty() && !new.contains('\n') && range.is_empty();
        if !(typing && self.typing) {
            self.checkpoint();
        }
        self.typing = typing;
        self.text.replace_range(range.clone(), new);
        let at = range.start + new.len();
        self.selection = at..at;
        self.reversed = false;
    }

    pub fn insert(&mut self, s: &str) {
        self.replace(None, s);
    }

    pub fn backspace(&mut self) {
        if self.selection.is_empty() {
            let from = self.prev_boundary(self.cursor());
            self.selection = from..self.selection.end;
        }
        self.typing = false;
        self.replace(None, "");
    }

    pub fn delete(&mut self) {
        if self.selection.is_empty() {
            let to = self.next_boundary(self.cursor());
            self.selection = self.selection.start..to;
        }
        self.typing = false;
        self.replace(None, "");
    }

    /// Deletes back to the start of the previous word.
    pub fn delete_word_back(&mut self) {
        if self.selection.is_empty() {
            let from = self.prev_word(self.cursor());
            self.selection = from..self.selection.end;
        }
        self.typing = false;
        self.replace(None, "");
    }

    /// Moves the cursor to `to`; with `extend`, moves only the cursor end of
    /// the selection.
    pub fn move_to(&mut self, to: usize, extend: bool) {
        let to = self.clamp(to);
        self.typing = false;
        if !extend {
            self.selection = to..to;
            self.reversed = false;
            return;
        }
        let anchor = if self.reversed {
            self.selection.end
        } else {
            self.selection.start
        };
        if to < anchor {
            self.selection = to..anchor;
            self.reversed = true;
        } else {
            self.selection = anchor..to;
            self.reversed = false;
        }
    }

    pub fn left(&mut self, extend: bool) {
        let to = if !extend && !self.selection.is_empty() {
            self.selection.start
        } else {
            self.prev_boundary(self.cursor())
        };
        self.move_to(to, extend);
    }

    pub fn right(&mut self, extend: bool) {
        let to = if !extend && !self.selection.is_empty() {
            self.selection.end
        } else {
            self.next_boundary(self.cursor())
        };
        self.move_to(to, extend);
    }

    pub fn word_left(&mut self, extend: bool) {
        self.move_to(self.prev_word(self.cursor()), extend);
    }

    pub fn word_right(&mut self, extend: bool) {
        self.move_to(self.next_word(self.cursor()), extend);
    }

    /// Start of the cursor's (hard) line.
    pub fn line_start(&self, at: usize) -> usize {
        self.text[..at].rfind('\n').map_or(0, |i| i + 1)
    }

    /// End of the cursor's (hard) line.
    pub fn line_end(&self, at: usize) -> usize {
        self.text[at..]
            .find('\n')
            .map_or(self.text.len(), |i| at + i)
    }

    pub fn home(&mut self, extend: bool) {
        self.move_to(self.line_start(self.cursor()), extend);
    }

    pub fn end(&mut self, extend: bool) {
        self.move_to(self.line_end(self.cursor()), extend);
    }

    pub fn select_all(&mut self) {
        self.selection = 0..self.text.len();
        self.reversed = false;
        self.typing = false;
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo.pop() else {
            return false;
        };
        self.redo.push(self.snapshot());
        self.restore(prev);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo.pop() else {
            return false;
        };
        self.undo.push(self.snapshot());
        self.restore(next);
        true
    }

    pub fn prev_boundary(&self, at: usize) -> usize {
        self.text
            .grapheme_indices(true)
            .rev()
            .find_map(|(i, _)| (i < at).then_some(i))
            .unwrap_or(0)
    }

    pub fn next_boundary(&self, at: usize) -> usize {
        self.text
            .grapheme_indices(true)
            .find_map(|(i, _)| (i > at).then_some(i))
            .unwrap_or(self.text.len())
    }

    /// The start of the word before `at` (skipping whitespace first).
    pub fn prev_word(&self, at: usize) -> usize {
        self.text
            .split_word_bound_indices()
            .rev()
            .find(|(i, w)| *i < at && !w.trim().is_empty())
            .map_or(0, |(i, _)| i)
    }

    /// The end of the word after `at` (skipping whitespace first).
    pub fn next_word(&self, at: usize) -> usize {
        self.text
            .split_word_bound_indices()
            .find(|(i, w)| i + w.len() > at && !w.trim().is_empty())
            .map_or(self.text.len(), |(i, w)| i + w.len())
    }

    fn clamp(&self, at: usize) -> usize {
        let mut at = at.min(self.text.len());
        while !self.text.is_char_boundary(at) {
            at -= 1;
        }
        at
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            text: self.text.clone(),
            selection: self.selection.clone(),
        }
    }

    fn restore(&mut self, s: Snapshot) {
        self.text = s.text;
        self.selection = s.selection;
        self.reversed = false;
        self.typing = false;
    }

    fn checkpoint(&mut self) {
        let snap = self.snapshot();
        if self.undo.last() != Some(&snap) {
            self.undo.push(snap);
            if self.undo.len() > UNDO_LIMIT {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(s: &str) -> Buffer {
        let mut b = Buffer::default();
        for c in s.chars() {
            b.insert(&c.to_string());
        }
        b
    }

    #[test]
    fn typing_backspace_and_delete() {
        let mut b = typed("héllo");
        b.backspace();
        assert_eq!(b.text(), "héll");
        b.left(false);
        b.left(false);
        b.delete();
        assert_eq!(b.text(), "hél");
        b.backspace();
        assert_eq!(b.text(), "hl", "é is one grapheme");
    }

    #[test]
    fn selection_extends_and_collapses() {
        let mut b = typed("one two");
        b.word_left(true);
        assert_eq!(b.selected_text(), "two");
        assert!(b.reversed());
        b.insert("2");
        assert_eq!(b.text(), "one 2");
        b.select_all();
        assert_eq!(b.selected_text(), "one 2");
        b.left(false);
        assert_eq!(b.cursor(), 0, "left collapses to the selection start");
    }

    #[test]
    fn words_lines_and_home_end() {
        let mut b = typed("alpha beta\ngamma delta");
        assert_eq!(b.prev_word(b.cursor()), "alpha beta\ngamma ".len());
        b.home(false);
        assert_eq!(b.cursor(), "alpha beta\n".len());
        b.word_right(false);
        assert_eq!(b.cursor(), "alpha beta\ngamma".len());
        b.end(true);
        assert_eq!(b.selected_text(), " delta");
        b.move_to(3, false);
        b.delete_word_back();
        assert_eq!(b.text(), "ha beta\ngamma delta");
    }

    #[test]
    fn typing_undoes_as_one_step() {
        let mut b = typed("hello");
        b.insert(" ");
        b.insert("world");
        b.backspace();
        assert_eq!(b.text(), "hello worl");
        assert!(b.undo());
        assert_eq!(b.text(), "hello world");
        assert!(b.undo());
        assert_eq!(b.text(), "");
        assert!(b.redo());
        assert_eq!(b.text(), "hello world");
        b.set_text("recalled");
        assert!(b.undo());
        assert_eq!(b.text(), "hello world");
    }

    #[test]
    fn out_of_range_offsets_are_clamped() {
        let mut b = typed("añ");
        b.select(0..99, false);
        assert_eq!(b.selected_text(), "añ");
        b.move_to(2, false);
        assert_eq!(b.cursor(), 1, "inside ñ snaps back to a boundary");
    }
}
