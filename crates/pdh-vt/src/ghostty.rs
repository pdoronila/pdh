//! libghostty-vt 0.2.2. Rows come from its render state with real per-cell
//! styles; plain text from its plain formatter.

use std::cell::RefCell;

use libghostty_vt::fmt::{Format, Formatter, FormatterOptions};
use libghostty_vt::render::{CellIterator, RenderState, RowIterator};
use libghostty_vt::screen::{CellContentTag, CellWide};
use libghostty_vt::style::{StyleColor, Underline};
use libghostty_vt::terminal::{Options, ScrollViewport, Terminal};

use crate::{Cell, Color, Cursor, Row, VtScreen, at_least_one, join_tail};

/// Nominal cell size in pixels, for Ghostty's size reports only.
const CELL_PX: (u32, u32) = (8, 16);

pub struct GhosttyScreen {
    term: Terminal<'static, 'static>,
    render: RefCell<Render>,
}

struct Render {
    state: RenderState<'static>,
    rows: RowIterator<'static>,
    cells: CellIterator<'static>,
}

impl GhosttyScreen {
    /// `None` if libghostty-vt can't allocate a terminal.
    pub fn new(rows: u16, cols: u16, scrollback: usize) -> Option<Self> {
        let term = Terminal::new(Options {
            cols: at_least_one(cols),
            rows: at_least_one(rows),
            max_scrollback: scrollback,
        })
        .ok()?;
        let render = Render {
            state: RenderState::new().ok()?,
            rows: RowIterator::new().ok()?,
            cells: CellIterator::new().ok()?,
        };
        Some(Self {
            term,
            render: RefCell::new(render),
        })
    }

    fn try_rows(&self) -> Result<Vec<Row>, libghostty_vt::error::Error> {
        let mut render = self.render.borrow_mut();
        let Render { state, rows, cells } = &mut *render;
        let snapshot = state.update(&self.term)?;
        let mut row_iter = rows.update(&snapshot)?;
        let mut out = Vec::new();
        while let Some(row) = row_iter.next() {
            let mut line = Vec::new();
            let mut cell_iter = cells.update(row)?;
            while let Some(c) = cell_iter.next() {
                let raw = c.raw_cell()?;
                let wide = match raw.wide()? {
                    CellWide::SpacerTail => continue,
                    CellWide::Wide => true,
                    _ => false,
                };
                let style = c.style()?;
                let text: String = c.graphemes()?.into_iter().collect();
                let bg = match raw.content_tag()? {
                    CellContentTag::BgColorPalette => Color::Idx(raw.bg_color_palette()?.0),
                    CellContentTag::BgColorRgb => {
                        let rgb = raw.bg_color_rgb()?;
                        Color::Rgb(rgb.r, rgb.g, rgb.b)
                    }
                    _ => color(style.bg_color),
                };
                line.push(Cell {
                    text,
                    fg: color(style.fg_color),
                    bg,
                    bold: style.bold,
                    italic: style.italic,
                    underline: style.underline != Underline::None,
                    inverse: style.inverse,
                    wide,
                });
            }
            out.push(Row { cells: line });
        }
        Ok(out)
    }
}

fn color(c: StyleColor) -> Color {
    match c {
        StyleColor::None => Color::Default,
        StyleColor::Palette(i) => Color::Idx(i.0),
        StyleColor::Rgb(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
    }
}

impl VtScreen for GhosttyScreen {
    fn feed(&mut self, bytes: &[u8]) {
        self.term.vt_write(bytes);
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        if let Err(error) =
            self.term
                .resize(at_least_one(cols), at_least_one(rows), CELL_PX.0, CELL_PX.1)
        {
            tracing::warn!(?error, "ghostty resize failed");
        }
    }

    fn size(&self) -> (u16, u16) {
        (self.term.rows().unwrap_or(1), self.term.cols().unwrap_or(1))
    }

    fn rows(&self) -> Vec<Row> {
        self.try_rows().unwrap_or_else(|error| {
            tracing::warn!(?error, "ghostty render state failed");
            Vec::new()
        })
    }

    fn rows_back(&mut self, back: usize) -> Vec<Row> {
        if back == 0 {
            return self.rows();
        }
        let back = back.min(self.history());
        self.term.scroll_viewport(ScrollViewport::Bottom);
        self.term
            .scroll_viewport(ScrollViewport::Delta(-(back as isize)));
        let rows = self.rows();
        self.term.scroll_viewport(ScrollViewport::Bottom);
        rows
    }

    fn history(&self) -> usize {
        self.term.scrollback_rows().unwrap_or(0)
    }

    fn plain_text(&self, scrollback_lines: usize) -> String {
        let opts = FormatterOptions::new()
            .with_format(Format::Plain)
            .with_unwrap(false)
            .with_trim(true);
        let text = Formatter::new(&self.term, opts)
            .and_then(|mut f| f.format_alloc(None).map(|b| b.to_vec()))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        let history = self.term.scrollback_rows().unwrap_or(0);
        let lines = text.split('\n').map(|l| l.trim_end().to_owned()).collect();
        join_tail(lines, history, scrollback_lines)
    }

    fn cursor(&self) -> Cursor {
        Cursor {
            row: self.term.cursor_y().unwrap_or(0),
            col: self.term.cursor_x().unwrap_or(0),
            visible: self.term.is_cursor_visible().unwrap_or(true),
        }
    }
}
