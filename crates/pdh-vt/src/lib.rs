//! Terminal emulation shared by the daemon (the terminal plugin reads its
//! screens for `terminal.read`) and the clients (which draw them).
//!
//! A [`VtScreen`] interprets a VT byte stream and answers with styled
//! [`Row`]s, plain text (with scrollback) and the [`Cursor`]. Nothing here
//! knows a UI toolkit: clients convert [`Row`]s to their own types.
//!
//! Backends:
//! - [`Vt100Screen`] (the `vt100` crate): everywhere, and the fallback.
//! - `GhosttyScreen` (libghostty-vt 0.2.2): macOS with the default-on
//!   `ghostty` feature (needs Zig 0.15 at build time). [`screen`] picks it
//!   and falls back to vt100 if it can't be constructed.
//!
//! **Ghostty styling.** libghostty-vt 0.2.2 exposes a render-state API
//! (`RenderState` → `RowIterator` → `CellIterator`) with each cell's
//! graphemes, `Style` (fg/bg as palette index or RGB, bold, italic,
//! underline, inverse) and width, so `GhosttyScreen::rows` reads real
//! per-cell styles from Ghostty itself; there is no vt100 shadow. Plain text
//! (with scrollback) comes from Ghostty's plain formatter and the cursor
//! from the terminal.
//!
//! Ghostty's types are `!Send`, so a screen lives on one thread.
//! [`ScreenHandle`] owns one on a dedicated thread and is `Send + Sync +
//! Clone`, with blocking and async queries.

mod handle;
mod vt100_screen;

#[cfg(all(feature = "ghostty", target_os = "macos"))]
mod ghostty;

use serde::{Deserialize, Serialize};

#[cfg(all(feature = "ghostty", target_os = "macos"))]
pub use ghostty::GhosttyScreen;
pub use handle::{ScreenHandle, Snapshot, VtError};
pub use vt100_screen::Vt100Screen;

/// Scrollback lines a screen keeps unless told otherwise.
pub const DEFAULT_SCROLLBACK: usize = 2000;

/// A cell colour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Color {
    /// The terminal's default foreground/background.
    #[default]
    Default,
    /// A 256-colour palette index (0–15 are the ANSI colours).
    Idx(u8),
    Rgb(u8, u8, u8),
}

/// One screen cell. `text` is empty for a blank cell. A wide character's
/// cell has `wide` set and covers two columns; its spacer column is not a
/// separate cell.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cell {
    pub text: String,
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
    pub wide: bool,
}

impl Cell {
    /// Same colours and attributes (text aside).
    pub fn same_style(&self, other: &Cell) -> bool {
        self.fg == other.fg
            && self.bg == other.bg
            && self.bold == other.bold
            && self.italic == other.italic
            && self.underline == other.underline
            && self.inverse == other.inverse
    }
}

/// One screen row, left to right.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub cells: Vec<Cell>,
}

impl Row {
    /// The row as text, blanks as spaces, trailing whitespace trimmed.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for cell in &self.cells {
            if cell.text.is_empty() {
                out.push(' ');
            } else {
                out.push_str(&cell.text);
            }
        }
        out.truncate(out.trim_end().len());
        out
    }
}

/// Cursor position on the visible screen (0-based).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub row: u16,
    pub col: u16,
    pub visible: bool,
}

/// A screen that interprets VT sequences.
pub trait VtScreen {
    /// Feeds raw output (escape sequences included).
    fn feed(&mut self, bytes: &[u8]);
    /// Resizes the screen (zero is treated as one).
    fn resize(&mut self, rows: u16, cols: u16);
    /// `(rows, cols)`.
    fn size(&self) -> (u16, u16);
    /// Every visible row, top to bottom.
    fn rows(&self) -> Vec<Row>;
    /// The rows a screen's height shows `back` lines above the bottom (into
    /// the history; clamped to it). The screen stays at the bottom, so new
    /// output keeps landing there.
    fn rows_back(&mut self, back: usize) -> Vec<Row>;
    /// Lines of history above the visible screen.
    fn history(&self) -> usize;
    /// The visible screen plus up to `scrollback_lines` lines of history
    /// above it, one line per row, trailing blank lines dropped.
    fn plain_text(&self, scrollback_lines: usize) -> String;
    fn cursor(&self) -> Cursor;
}

/// A `rows` × `cols` screen with [`DEFAULT_SCROLLBACK`] lines of history,
/// from the best emulator available.
pub fn screen(rows: u16, cols: u16) -> Box<dyn VtScreen> {
    screen_with(rows, cols, DEFAULT_SCROLLBACK)
}

/// Like [`screen`], keeping `scrollback` lines of history.
pub fn screen_with(rows: u16, cols: u16, scrollback: usize) -> Box<dyn VtScreen> {
    #[cfg(all(feature = "ghostty", target_os = "macos"))]
    match GhosttyScreen::new(rows, cols, scrollback) {
        Some(screen) => return Box::new(screen),
        None => tracing::warn!("libghostty-vt failed to start; using vt100"),
    }
    Box::new(Vt100Screen::new(rows, cols, scrollback))
}

/// The name of the backend [`screen`] picks: `"ghostty"` or `"vt100"`.
pub fn backend() -> &'static str {
    #[cfg(all(feature = "ghostty", target_os = "macos"))]
    if GhosttyScreen::new(1, 1, 0).is_some() {
        return "ghostty";
    }
    "vt100"
}

pub(crate) fn at_least_one(n: u16) -> u16 {
    n.max(1)
}

/// Drops trailing blank lines and keeps the last `screen_rows +
/// scrollback_lines` of `lines`, where the first `history` lines are
/// scrollback.
pub(crate) fn join_tail(mut lines: Vec<String>, history: usize, scrollback_lines: usize) -> String {
    let skip = history.saturating_sub(scrollback_lines).min(lines.len());
    lines.drain(..skip);
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests;
