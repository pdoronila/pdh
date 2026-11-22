//! Terminal emulation for shell output panes: a thin adapter from
//! [`pdh_vt`] screens (Ghostty on macOS, vt100 elsewhere) to ratatui lines.

use pdh_vt::{Cell, Row};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Renders `output` (the whole stream so far) to at most `rows` lines.
pub fn render(output: &str, rows: u16, cols: u16) -> Vec<Line<'static>> {
    // Tool output arrives line by line without carriage returns.
    let normalized = output.replace("\r\n", "\n").replace('\n', "\r\n");
    let mut screen = pdh_vt::screen_with(rows.max(1), cols.max(10), 0);
    screen.feed(normalized.as_bytes());
    lines(&screen.rows())
}

/// Styled lines for `rows`, trailing blanks (and blank rows) trimmed.
pub fn lines(rows: &[Row]) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = rows.iter().map(line).collect();
    while out.last().is_some_and(|l| l.width() == 0) {
        out.pop();
    }
    out
}

fn line(row: &Row) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut text = String::new();
    let mut style = Style::default();
    for cell in &row.cells {
        let s = cell_style(cell);
        if s != style && !text.is_empty() {
            spans.push(Span::styled(std::mem::take(&mut text), style));
        }
        style = s;
        if cell.text.is_empty() {
            text.push(' ');
        } else {
            text.push_str(&cell.text);
        }
    }
    let trimmed = text.trim_end().to_owned();
    if !trimmed.is_empty() {
        spans.push(Span::styled(trimmed, style));
    }
    Line::from(spans)
}

fn cell_style(cell: &Cell) -> Style {
    let mut style = Style::default();
    if let Some(c) = color(cell.fg) {
        style = style.fg(c);
    }
    if let Some(c) = color(cell.bg) {
        style = style.bg(c);
    }
    if cell.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if cell.italic {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if cell.underline {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    if cell.inverse {
        style = style.add_modifier(Modifier::REVERSED);
    }
    style
}

fn color(c: pdh_vt::Color) -> Option<Color> {
    match c {
        pdh_vt::Color::Default => None,
        pdh_vt::Color::Idx(i) => Some(Color::Indexed(i)),
        pdh_vt::Color::Rgb(r, g, b) => Some(Color::Rgb(r, g, b)),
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
