//! Terminal emulation for shell output panes, behind a trait so the
//! emulator can be swapped (vt100 today; libghostty-vt behind the `ghostty`
//! feature once its bindings settle).

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// A screen that interprets VT sequences and renders styled rows.
pub trait VtScreen {
    /// Feeds raw output (escape sequences included).
    fn feed(&mut self, bytes: &[u8]);
    /// The screen's rows, trailing blank rows trimmed.
    fn lines(&self) -> Vec<Line<'static>>;
}

/// A screen of `rows` × `cols` from the configured emulator.
pub fn screen(rows: u16, cols: u16) -> Box<dyn VtScreen> {
    #[cfg(feature = "ghostty")]
    if let Some(screen) = ghostty::GhosttyScreen::new(rows, cols) {
        return Box::new(screen);
    }
    Box::new(Vt100Screen::new(rows, cols))
}

/// libghostty-vt (Ghostty's emulator). Its bindings are young (0.2, API
/// marked unstable), so this backend renders plain text rows; vt100 stays
/// the default and the fallback.
#[cfg(feature = "ghostty")]
mod ghostty {
    use libghostty_vt::fmt::{Format, Formatter, FormatterOptions};
    use libghostty_vt::terminal::{Options, Terminal};
    use ratatui::text::Line;

    pub struct GhosttyScreen {
        term: Terminal<'static, 'static>,
    }

    impl GhosttyScreen {
        pub fn new(rows: u16, cols: u16) -> Option<Self> {
            let term = Terminal::new(Options {
                cols,
                rows,
                max_scrollback: 0,
            })
            .ok()?;
            Some(Self { term })
        }
    }

    impl super::VtScreen for GhosttyScreen {
        fn feed(&mut self, bytes: &[u8]) {
            self.term.vt_write(bytes);
        }

        fn lines(&self) -> Vec<Line<'static>> {
            let opts = FormatterOptions::new()
                .with_format(Format::Plain)
                .with_trim(true);
            let text = Formatter::new(&self.term, opts)
                .and_then(|mut f| f.format_alloc(None).map(|b| b.to_vec()))
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            let mut lines: Vec<Line<'static>> =
                text.lines().map(|l| Line::from(l.to_owned())).collect();
            while lines.last().is_some_and(|l| l.width() == 0) {
                lines.pop();
            }
            lines
        }
    }
}

/// Renders `output` (the whole stream so far) to at most `rows` lines.
pub fn render(output: &str, rows: u16, cols: u16) -> Vec<Line<'static>> {
    // Tool output arrives line by line without carriage returns.
    let normalized = output.replace("\r\n", "\n").replace('\n', "\r\n");
    let mut screen = screen(rows.max(1), cols.max(10));
    screen.feed(normalized.as_bytes());
    screen.lines()
}

pub struct Vt100Screen {
    parser: vt100::Parser,
}

impl Vt100Screen {
    pub fn new(rows: u16, cols: u16) -> Self {
        Self {
            parser: vt100::Parser::new(nonzero(rows), nonzero(cols), 0),
        }
    }
}

impl VtScreen for Vt100Screen {
    fn feed(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    fn lines(&self) -> Vec<Line<'static>> {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let (rows, cols) = (rows.get(), cols.get());
        let mut out: Vec<Line<'static>> = Vec::new();
        for row in 0..rows {
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut text = String::new();
            let mut style = Style::default();
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let s = cell_style(cell);
                if s != style && !text.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut text), style));
                }
                style = s;
                let contents = cell.contents();
                if contents.is_empty() {
                    text.push(' ');
                } else {
                    text.push_str(contents);
                }
            }
            let trimmed = text.trim_end().to_owned();
            if !trimmed.is_empty() {
                spans.push(Span::styled(trimmed, style));
            }
            out.push(Line::from(spans));
        }
        while out.last().is_some_and(|l| l.width() == 0) {
            out.pop();
        }
        out
    }
}

fn nonzero(n: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(n).unwrap_or(std::num::NonZeroU16::MIN)
}

fn cell_style(cell: &vt100::Cell) -> Style {
    let mut style = Style::default();
    if let Some(c) = color(cell.fgcolor()) {
        style = style.fg(c);
    }
    if let Some(c) = color(cell.bgcolor()) {
        style = style.bg(c);
    }
    if cell.bold() {
        style = style.add_modifier(Modifier::BOLD);
    }
    if cell.italic() {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if cell.underline() {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    if cell.inverse() {
        style = style.add_modifier(Modifier::REVERSED);
    }
    style
}

fn color(c: vt100::Color) -> Option<Color> {
    match c {
        vt100::Color::Default => None,
        vt100::Color::Idx(i) => Some(Color::Indexed(i)),
        vt100::Color::Rgb(r, g, b) => Some(Color::Rgb(r, g, b)),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn colors_and_carriage_returns_render() {
        let lines = render(
            "\x1b[32mok\x1b[0m   add\nprogress 10%\rprogress 99%\n",
            10,
            40,
        );
        assert_eq!(lines[0].spans[0].content, "ok");
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::Indexed(2)));
        let second: String = lines[1].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(second, "progress 99%");
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn only_the_last_screenful_is_kept() {
        let output: String = (0..50).map(|i| format!("line {i}\n")).collect();
        let lines = render(&output, 5, 40);
        let last: String = lines
            .last()
            .unwrap()
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(last, "line 49");
        assert!(lines.len() <= 5);
    }
}
