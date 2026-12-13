//! Markdown as terminal lines (ADR 0045): the TUI's chat and `markdown` view
//! nodes in the text render. Paragraphs wrap at word boundaries keeping their
//! styles; code blocks are boxed and coloured; lists, quotes and tables are
//! indented and ruled.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span as TSpan};

use super::{Block, Span};
use crate::highlight;
use crate::view_text::code_style;

const DIM: Style = Style::new().fg(Color::DarkGray);

/// `md` as lines at most `width` columns wide, in `base` (the text's own
/// style), with a blank line between blocks.
pub fn text_lines(md: &str, width: usize, base: Style) -> Vec<Line<'static>> {
    blocks(&super::parse(md), width.max(8), base, true)
}

fn blocks(bs: &[Block], width: usize, base: Style, gaps: bool) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for (i, b) in bs.iter().enumerate() {
        if gaps && i > 0 {
            out.push(Line::default());
        }
        block(&mut out, b, width, base);
    }
    out
}

fn block(out: &mut Vec<Line<'static>>, b: &Block, width: usize, base: Style) {
    match b {
        Block::Heading(level, spans) => {
            let mut style = base.add_modifier(Modifier::BOLD);
            if *level <= 2 {
                style = style.fg(Color::Cyan);
            }
            if *level == 1 {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            out.extend(lines(&inline(spans, style), width, true));
        }
        Block::Paragraph(spans) => out.extend(lines(&inline(spans, base), width, true)),
        Block::Code { lang, text } => code(out, lang, text, width),
        Block::List { start, items } => {
            for (i, item) in items.iter().enumerate() {
                let bullet = match start {
                    Some(s) => format!("{}. ", s + i as u64),
                    None => "• ".to_owned(),
                };
                let w = width_of(&bullet);
                let inner = blocks(item, width.saturating_sub(w).max(4), base, false);
                out.extend(prefixed(inner, TSpan::styled(bullet, DIM), " ".repeat(w)));
            }
        }
        Block::Quote(bs) => {
            let inner = blocks(
                bs,
                width.saturating_sub(2).max(4),
                base.fg(Color::Gray),
                true,
            );
            out.extend(prefixed(inner, TSpan::styled("▎ ", DIM), "▎ ".to_owned()));
        }
        Block::Table(rows) => table(out, rows, width, base),
        Block::Rule => out.push(Line::styled("─".repeat(width.min(40)), DIM)),
    }
}

/// `first` before the first line, `rest` (dim) before the others; an empty
/// block still gets its first prefix.
fn prefixed(lines: Vec<Line<'static>>, first: TSpan<'static>, rest: String) -> Vec<Line<'static>> {
    if lines.is_empty() {
        return vec![Line::from(first)];
    }
    lines
        .into_iter()
        .enumerate()
        .map(|(i, mut l)| {
            let p = if i == 0 {
                first.clone()
            } else {
                TSpan::styled(rest.clone(), DIM)
            };
            l.spans.insert(0, p);
            l
        })
        .collect()
}

/// A paragraph's spans as styled pieces; a link's address follows its text
/// when the text does not show it (a terminal cannot click it).
fn inline(spans: &[Span], base: Style) -> Vec<(String, Style)> {
    let mut out = Vec::new();
    for (k, s) in spans.iter().enumerate() {
        let mut style = base;
        if s.marks.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        if s.marks.italic {
            style = style.add_modifier(Modifier::ITALIC);
        }
        if s.marks.strike {
            style = style.add_modifier(Modifier::CROSSED_OUT);
        }
        if s.marks.code {
            style = style.fg(Color::Yellow);
        }
        if s.link.is_some() {
            style = style.fg(Color::Blue).add_modifier(Modifier::UNDERLINED);
        }
        out.push((s.text.clone(), style));
        if let Some(url) = &s.link {
            let run_ends = spans.get(k + 1).and_then(|n| n.link.as_ref()) != Some(url);
            let text: String = spans[..=k]
                .iter()
                .rev()
                .take_while(|p| p.link.as_ref() == Some(url))
                .map(|p| p.text.as_str())
                .collect();
            if run_ends && !text.contains(url.trim_start_matches("mailto:")) {
                out.push((format!(" ({url})"), DIM));
            }
        }
    }
    out
}

fn width_of(s: &str) -> usize {
    TSpan::raw(s).width()
}

/// Styled pieces as lines at most `width` wide: at word boundaries when
/// `words` (spaces at a line's start dropped), else at any character.
fn lines(pieces: &[(String, Style)], width: usize, words: bool) -> Vec<Line<'static>> {
    let mut done: Vec<Line<'static>> = Vec::new();
    let mut cur: Vec<TSpan<'static>> = Vec::new();
    let mut col = 0;
    let flush = |done: &mut Vec<Line<'static>>, cur: &mut Vec<TSpan<'static>>, col: &mut usize| {
        if words && let Some(last) = cur.last_mut() {
            let trimmed = last.content.trim_end().len();
            last.content.to_mut().truncate(trimmed);
        }
        done.push(Line::from(std::mem::take(cur)));
        *col = 0;
    };
    let add = |cur: &mut Vec<TSpan<'static>>, s: &str, style: Style| match cur.last_mut() {
        Some(last) if last.style == style => last.content.to_mut().push_str(s),
        _ => cur.push(TSpan::styled(s.to_owned(), style)),
    };
    for (text, style) in pieces {
        for (n, part) in text.split('\n').enumerate() {
            if n > 0 {
                flush(&mut done, &mut cur, &mut col);
            }
            for tok in tokens(part, words) {
                let w = width_of(tok);
                if words && tok.starts_with(char::is_whitespace) {
                    if col == 0 {
                        continue;
                    }
                    if col + w > width {
                        flush(&mut done, &mut cur, &mut col);
                        continue;
                    }
                } else if col > 0 && col + w > width && w <= width {
                    flush(&mut done, &mut cur, &mut col);
                }
                if col + w <= width {
                    add(&mut cur, tok, *style);
                    col += w;
                    continue;
                }
                // Wider than a line: split it by characters.
                let mut buf = [0u8; 4];
                for ch in tok.chars() {
                    let s = ch.encode_utf8(&mut buf);
                    let cw = width_of(s);
                    if col > 0 && col + cw > width {
                        flush(&mut done, &mut cur, &mut col);
                    }
                    add(&mut cur, s, *style);
                    col += cw;
                }
            }
        }
    }
    if !cur.is_empty() || done.is_empty() {
        done.push(Line::from(cur));
    }
    done
}

/// Runs of spaces and of other characters (`words`), or the whole text.
fn tokens(s: &str, words: bool) -> Vec<&str> {
    if !words {
        return vec![s];
    }
    let mut out = Vec::new();
    let mut start = 0;
    let mut space = None;
    for (i, c) in s.char_indices() {
        let is = c.is_whitespace();
        if space.is_some_and(|sp| sp != is) {
            out.push(&s[start..i]);
            start = i;
        }
        space = Some(is);
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

fn code(out: &mut Vec<Line<'static>>, lang: &str, text: &str, width: usize) {
    let label = if lang.is_empty() { "code" } else { lang };
    out.push(Line::styled(format!("╭─ {label}"), DIM));
    let body = code_lines(lang, text, width.saturating_sub(2));
    out.extend(
        prefixed(body, TSpan::styled("│ ", DIM), "│ ".to_owned())
            .into_iter()
            .skip(
                // An empty block has no lines: no `│` either.
                usize::from(text.is_empty()),
            ),
    );
    out.push(Line::styled("╰─", DIM));
}

/// `text` coloured as `lang` (see [`highlight::lines`]), wrapped at any
/// character to `width`: code blocks, and tool input and output.
pub fn code_lines(lang: &str, text: &str, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for spans in highlight::lines(lang, text) {
        let pieces: Vec<(String, Style)> = spans
            .into_iter()
            .map(|(k, s)| (s.replace('\t', "    "), code_style(k)))
            .collect();
        out.extend(lines(&pieces, width.max(4), false));
    }
    out
}

fn clip(s: &str, max: usize) -> String {
    if width_of(s) <= max {
        return format!("{s}{}", " ".repeat(max - width_of(s)));
    }
    let mut out = String::new();
    for c in s.chars() {
        if width_of(&out) + width_of(c.encode_utf8(&mut [0u8; 4])) + 1 > max {
            break;
        }
        out.push(c);
    }
    out.push('…');
    format!("{out}{}", " ".repeat(max.saturating_sub(width_of(&out))))
}

fn table(out: &mut Vec<Line<'static>>, rows: &[Vec<Vec<Span>>], width: usize, base: Style) {
    let texts: Vec<Vec<String>> = rows
        .iter()
        .map(|r| r.iter().map(|c| super::plain(c)).collect())
        .collect();
    let cols = texts.iter().map(Vec::len).max().unwrap_or(0);
    if cols == 0 {
        return;
    }
    let mut widths = vec![1; cols];
    for r in &texts {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(width_of(c));
        }
    }
    let seps = 3 * (cols - 1);
    while widths.iter().sum::<usize>() + seps > width {
        let Some((i, w)) = widths.iter().copied().enumerate().max_by_key(|(_, w)| *w) else {
            break;
        };
        if w <= 3 {
            break;
        }
        widths[i] -= 1;
    }
    for (r, row) in texts.iter().enumerate() {
        let style = if r == 0 {
            base.add_modifier(Modifier::BOLD)
        } else {
            base
        };
        let mut spans = Vec::new();
        for (i, w) in widths.iter().enumerate() {
            if i > 0 {
                spans.push(TSpan::styled(" │ ", DIM));
            }
            let cell = row.get(i).map_or("", String::as_str);
            spans.push(TSpan::styled(clip(cell, *w), style));
        }
        out.push(Line::from(spans));
        if r == 0 && texts.len() > 1 {
            let rule: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
            out.push(Line::styled(rule.join("─┼─"), DIM));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn paragraphs_wrap_at_words_and_keep_their_marks() {
        let got = text_lines(
            "Use **cargo check** often, see [docs](https://x.dev).",
            20,
            Style::new(),
        );
        assert_eq!(
            plain(&got),
            ["Use cargo check", "often, see docs", "(https://x.dev)."]
        );
        assert!(
            got[0].spans.iter().any(
                |s| s.content == "cargo check" && s.style.add_modifier.contains(Modifier::BOLD)
            )
        );
        assert!(got.iter().all(|l| l.width() <= 20));
    }

    #[test]
    fn code_is_boxed_and_coloured_and_long_lines_wrap() {
        let got = text_lines(
            "```rust\nlet x = \"a long string here\";\n```",
            20,
            Style::new(),
        );
        let text = plain(&got);
        assert_eq!(text[0], "╭─ rust");
        assert_eq!(text[1], "│ let x = \"a long st");
        assert_eq!(text[2], "│ ring here\";");
        assert_eq!(text.last().map(String::as_str), Some("╰─"));
        assert!(
            got[1]
                .spans
                .iter()
                .any(|s| s.content == "let" && s.style == code_style(highlight::Kind::Keyword))
        );
    }

    #[test]
    fn headings_lists_quotes_tables_and_rules() {
        let md = "# Plan\n\n1. one\n2. two that wraps\n   - nested\n\n> quoted\n\n| name | n |\n|---|---|\n| pdh | 1 |\n\n---";
        let text = plain(&text_lines(md, 14, Style::new()));
        assert_eq!(
            text,
            [
                "Plan",
                "",
                "1. one",
                "2. two that",
                "   wraps",
                "   • nested",
                "",
                "▎ quoted",
                "",
                "name │ n",
                "─────┼──",
                "pdh  │ 1",
                "",
                "──────────────",
            ]
        );
    }
}
