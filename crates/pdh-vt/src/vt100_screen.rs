use std::cell::RefCell;
use std::num::NonZeroU16;

use crate::{Cell, Color, Cursor, Row, VtScreen, at_least_one, join_tail};

/// The `vt100` crate's emulator.
pub struct Vt100Screen {
    // Reading scrollback moves the parser's viewport, so `plain_text`
    // (which takes `&self`) needs interior mutability.
    parser: RefCell<vt100::Parser>,
}

impl Vt100Screen {
    pub fn new(rows: u16, cols: u16, scrollback: usize) -> Self {
        Self {
            parser: RefCell::new(vt100::Parser::new(nonzero(rows), nonzero(cols), scrollback)),
        }
    }
}

fn nonzero(n: u16) -> NonZeroU16 {
    NonZeroU16::new(at_least_one(n)).unwrap_or(NonZeroU16::MIN)
}

impl VtScreen for Vt100Screen {
    fn feed(&mut self, bytes: &[u8]) {
        self.parser.get_mut().process(bytes);
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        self.parser
            .get_mut()
            .screen_mut()
            .set_size(nonzero(rows), nonzero(cols));
    }

    fn size(&self) -> (u16, u16) {
        let parser = self.parser.borrow();
        let (rows, cols) = parser.screen().size();
        (rows.get(), cols.get())
    }

    fn rows(&self) -> Vec<Row> {
        let parser = self.parser.borrow();
        let screen = parser.screen();
        let (rows, cols) = screen.size();
        (0..rows.get())
            .map(|row| Row {
                cells: (0..cols.get())
                    .filter_map(|col| screen.cell(row, col))
                    .filter(|cell| !cell.is_wide_continuation())
                    .map(cell)
                    .collect(),
            })
            .collect()
    }

    fn rows_back(&mut self, back: usize) -> Vec<Row> {
        if back == 0 {
            return self.rows();
        }
        self.parser.get_mut().screen_mut().set_scrollback(back);
        let rows = self.rows();
        self.parser.get_mut().screen_mut().set_scrollback(0);
        rows
    }

    fn history(&self) -> usize {
        let mut parser = self.parser.borrow_mut();
        let screen = parser.screen_mut();
        screen.set_scrollback(usize::MAX);
        let n = screen.scrollback();
        screen.set_scrollback(0);
        n
    }

    fn plain_text(&self, scrollback_lines: usize) -> String {
        let mut parser = self.parser.borrow_mut();
        let screen = parser.screen_mut();
        let rows = usize::from(screen.size().0.get());
        // Scroll back as far as we can, then read forward a page at a time:
        // at offset `o` the first `min(o, rows)` visible rows are history.
        screen.set_scrollback(usize::MAX);
        let history = screen.scrollback().min(scrollback_lines);
        let mut lines = Vec::new();
        let mut offset = history;
        while offset > 0 {
            screen.set_scrollback(offset);
            let take = offset.min(rows);
            lines.extend(screen.rows(0, u16::MAX).take(take));
            offset -= take;
        }
        screen.set_scrollback(0);
        lines.extend(screen.rows(0, u16::MAX));
        let lines = lines.into_iter().map(|l| l.trim_end().to_owned()).collect();
        join_tail(lines, history, scrollback_lines)
    }

    fn cursor(&self) -> Cursor {
        let parser = self.parser.borrow();
        let screen = parser.screen();
        let (row, col) = screen.cursor_position();
        Cursor {
            row,
            col,
            visible: !screen.hide_cursor(),
        }
    }
}

fn cell(c: &vt100::Cell) -> Cell {
    Cell {
        text: c.contents().to_owned(),
        fg: color(c.fgcolor()),
        bg: color(c.bgcolor()),
        bold: c.bold(),
        italic: c.italic(),
        underline: c.underline(),
        inverse: c.inverse(),
        wide: c.is_wide(),
    }
}

fn color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Default,
        vt100::Color::Idx(i) => Color::Idx(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}
