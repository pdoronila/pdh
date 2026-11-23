//! Markdown for assistant text and `markdown` view nodes: parsed with
//! pulldown-cmark into [`Block`]s (pure, tested), then drawn with GPUI
//! styled text. Code blocks get a copy button; links open in the browser.

use std::ops::Range;

use gpui::{
    AnyElement, ClipboardItem, FontStyle, FontWeight, HighlightStyle, InteractiveText,
    SharedString, StyledText, UnderlineStyle, div, prelude::*, px,
};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::theme;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Marks {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub marks: Marks,
    pub link: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Heading(u8, Vec<Span>),
    Paragraph(Vec<Span>),
    Code {
        lang: String,
        text: String,
    },
    List {
        start: Option<u64>,
        items: Vec<Vec<Block>>,
    },
    Quote(Vec<Block>),
    Table(Vec<Vec<Vec<Span>>>),
    Rule,
}

/// Parses markdown into blocks.
pub fn parse(md: &str) -> Vec<Block> {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut p = Builder::default();
    for event in Parser::new_ext(md, opts) {
        p.event(event);
    }
    p.finish()
}

/// Containers being filled, innermost last.
#[derive(Debug)]
enum Frame {
    Root(Vec<Block>),
    List(Option<u64>, Vec<Vec<Block>>),
    Item(Vec<Block>),
    Quote(Vec<Block>),
}

#[derive(Debug)]
struct Builder {
    stack: Vec<Frame>,
    /// Inline spans of the current paragraph, heading or table cell.
    spans: Vec<Span>,
    marks: Marks,
    link: Option<String>,
    heading: Option<u8>,
    code: Option<(String, String)>,
    table: Option<Vec<Vec<Vec<Span>>>>,
    row: Vec<Vec<Span>>,
}

impl Default for Builder {
    fn default() -> Self {
        Self {
            stack: vec![Frame::Root(Vec::new())],
            spans: Vec::new(),
            marks: Marks::default(),
            link: None,
            heading: None,
            code: None,
            table: None,
            row: Vec::new(),
        }
    }
}

impl Builder {
    fn push_block(&mut self, b: Block) {
        match self.stack.last_mut() {
            Some(Frame::Root(v) | Frame::Item(v) | Frame::Quote(v)) => v.push(b),
            Some(Frame::List(_, items)) => {
                // Tight list items have inline text with no paragraph.
                match items.last_mut() {
                    Some(item) => item.push(b),
                    None => items.push(vec![b]),
                }
            }
            None => {}
        }
    }

    fn flush_spans(&mut self) {
        if !self.spans.is_empty() {
            let spans = std::mem::take(&mut self.spans);
            self.push_block(Block::Paragraph(spans));
        }
    }

    fn text(&mut self, text: &str) {
        if let Some((_, code)) = self.code.as_mut() {
            code.push_str(text);
            return;
        }
        let span = Span {
            text: text.to_owned(),
            marks: self.marks,
            link: self.link.clone(),
        };
        match self.spans.last_mut() {
            Some(last) if last.marks == span.marks && last.link == span.link => {
                last.text.push_str(text)
            }
            _ => self.spans.push(span),
        }
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => self.flush_spans(),
                Tag::Heading { level, .. } => {
                    self.flush_spans();
                    self.heading = Some(match level {
                        HeadingLevel::H1 => 1,
                        HeadingLevel::H2 => 2,
                        HeadingLevel::H3 => 3,
                        _ => 4,
                    });
                }
                Tag::CodeBlock(kind) => {
                    self.flush_spans();
                    let lang = match kind {
                        CodeBlockKind::Fenced(l) => {
                            l.split_whitespace().next().unwrap_or("").to_owned()
                        }
                        CodeBlockKind::Indented => String::new(),
                    };
                    self.code = Some((lang, String::new()));
                }
                Tag::List(start) => {
                    self.flush_spans();
                    self.stack.push(Frame::List(start, Vec::new()));
                }
                Tag::Item => {
                    self.flush_spans();
                    self.stack.push(Frame::Item(Vec::new()));
                }
                Tag::BlockQuote(_) => {
                    self.flush_spans();
                    self.stack.push(Frame::Quote(Vec::new()));
                }
                Tag::Table(_) => {
                    self.flush_spans();
                    self.table = Some(Vec::new());
                }
                Tag::TableHead | Tag::TableRow => self.row.clear(),
                Tag::TableCell => self.spans.clear(),
                Tag::Emphasis => self.marks.italic = true,
                Tag::Strong => self.marks.bold = true,
                Tag::Strikethrough => self.marks.strike = true,
                Tag::Link { dest_url, .. } => self.link = Some(dest_url.to_string()),
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph => self.flush_spans(),
                TagEnd::Heading(_) => {
                    let spans = std::mem::take(&mut self.spans);
                    let level = self.heading.take().unwrap_or(1);
                    self.push_block(Block::Heading(level, spans));
                }
                TagEnd::CodeBlock => {
                    if let Some((lang, mut text)) = self.code.take() {
                        if text.ends_with('\n') {
                            text.pop();
                        }
                        self.push_block(Block::Code { lang, text });
                    }
                }
                TagEnd::Item => {
                    self.flush_spans();
                    if let Some(Frame::Item(blocks)) = self.stack.pop()
                        && let Some(Frame::List(_, items)) = self.stack.last_mut()
                    {
                        items.push(blocks);
                    }
                }
                TagEnd::List(_) => {
                    if let Some(Frame::List(start, items)) = self.stack.pop() {
                        self.push_block(Block::List { start, items });
                    }
                }
                TagEnd::BlockQuote(_) => {
                    self.flush_spans();
                    if let Some(Frame::Quote(blocks)) = self.stack.pop() {
                        self.push_block(Block::Quote(blocks));
                    }
                }
                TagEnd::TableCell => {
                    let cell = std::mem::take(&mut self.spans);
                    self.row.push(cell);
                }
                TagEnd::TableHead | TagEnd::TableRow => {
                    let row = std::mem::take(&mut self.row);
                    if let Some(t) = self.table.as_mut() {
                        t.push(row);
                    }
                }
                TagEnd::Table => {
                    if let Some(t) = self.table.take() {
                        self.push_block(Block::Table(t));
                    }
                }
                TagEnd::Emphasis => self.marks.italic = false,
                TagEnd::Strong => self.marks.bold = false,
                TagEnd::Strikethrough => self.marks.strike = false,
                TagEnd::Link => self.link = None,
                _ => {}
            },
            Event::Text(t) => self.text(&t),
            Event::Code(t) => {
                let saved = self.marks;
                self.marks.code = true;
                self.text(&t);
                self.marks = saved;
            }
            Event::SoftBreak => self.text(" "),
            Event::HardBreak => self.text("\n"),
            Event::Rule => {
                self.flush_spans();
                self.push_block(Block::Rule);
            }
            Event::TaskListMarker(done) => self.text(if done { "☑ " } else { "☐ " }),
            Event::Html(t) | Event::InlineHtml(t) => self.text(&t),
            _ => {}
        }
    }

    fn finish(mut self) -> Vec<Block> {
        self.flush_spans();
        if let Some((lang, text)) = self.code.take() {
            // An unclosed fence while streaming.
            self.push_block(Block::Code { lang, text });
        }
        while self.stack.len() > 1 {
            match self.stack.pop() {
                Some(Frame::Item(blocks)) => {
                    if let Some(Frame::List(_, items)) = self.stack.last_mut() {
                        items.push(blocks);
                    }
                }
                Some(Frame::List(start, items)) => self.push_block(Block::List { start, items }),
                Some(Frame::Quote(blocks)) => self.push_block(Block::Quote(blocks)),
                _ => {}
            }
        }
        match self.stack.pop() {
            Some(Frame::Root(blocks)) => blocks,
            _ => Vec::new(),
        }
    }
}

/// Plain text of spans.
#[cfg(test)]
pub fn plain(spans: &[Span]) -> String {
    spans.iter().map(|s| s.text.as_str()).collect()
}

// ---- drawing ------------------------------------------------------------------

/// Draws markdown. `id` must be unique in the window (it keys the copy
/// buttons and links).
pub fn render(md: &str, id: &str) -> AnyElement {
    let blocks = parse(md);
    let mut n = 0;
    div()
        .flex()
        .flex_col()
        .gap_2()
        .children(blocks.iter().map(|b| block(b, id, &mut n)))
        .into_any_element()
}

fn block(b: &Block, id: &str, n: &mut usize) -> AnyElement {
    *n += 1;
    let key = format!("{id}-{n}");
    match b {
        Block::Heading(level, spans) => {
            let el = div()
                .child(inline(spans, &key))
                .font_weight(FontWeight::BOLD);
            match level {
                1 => el.text_xl(),
                2 => el.text_lg(),
                _ => el.text_base(),
            }
            .into_any_element()
        }
        Block::Paragraph(spans) => div().child(inline(spans, &key)).into_any_element(),
        Block::Code { lang, text } => code_block(lang, text, &key),
        Block::List { start, items } => div()
            .flex()
            .flex_col()
            .gap_1()
            .children(items.iter().enumerate().map(|(i, item)| {
                let bullet = match start {
                    Some(s) => format!("{}.", s + i as u64),
                    None => "•".to_owned(),
                };
                div()
                    .flex()
                    .gap_2()
                    .child(div().text_color(theme::dim()).child(bullet))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .children(item.iter().map(|b| block(b, id, n))),
                    )
            }))
            .into_any_element(),
        Block::Quote(blocks) => div()
            .pl_3()
            .border_l_2()
            .border_color(theme::border())
            .text_color(theme::dim())
            .flex()
            .flex_col()
            .gap_1()
            .children(blocks.iter().map(|b| block(b, id, n)))
            .into_any_element(),
        Block::Table(rows) => div()
            .flex()
            .flex_col()
            .text_xs()
            .border_1()
            .border_color(theme::border())
            .rounded_md()
            .children(rows.iter().enumerate().map(|(r, row)| {
                div()
                    .flex()
                    .when(r == 0, |d| {
                        d.bg(theme::surface()).font_weight(FontWeight::BOLD)
                    })
                    .children(row.iter().enumerate().map(|(c, cell)| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .py_1()
                            .child(inline(cell, &format!("{key}-{r}-{c}")))
                    }))
            }))
            .into_any_element(),
        Block::Rule => div().h(px(1.)).bg(theme::border()).into_any_element(),
    }
}

/// A code block with its language and a copy button.
pub fn code_block(lang: &str, text: &str, key: &str) -> AnyElement {
    let copy = text.to_owned();
    div()
        .id(SharedString::from(format!("code-{key}")))
        .debug_selector({
            let key = key.to_owned();
            move || format!("code-{key}")
        })
        .flex()
        .flex_col()
        .rounded_md()
        .bg(theme::code_bg())
        .border_1()
        .border_color(theme::border())
        .child(
            div()
                .flex()
                .justify_between()
                .px_2()
                .py_1()
                .text_xs()
                .text_color(theme::dim())
                .child(if lang.is_empty() {
                    "code".to_owned()
                } else {
                    lang.to_owned()
                })
                .child(
                    div()
                        .id(SharedString::from(format!("copy-{key}")))
                        .cursor_pointer()
                        .hover(|s| s.text_color(theme::fg()))
                        .child("Copy")
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                        }),
                ),
        )
        .child(
            div()
                .px_3()
                .pb_2()
                .font_family("Menlo")
                .text_xs()
                .child(text.to_owned()),
        )
        .into_any_element()
}

/// Spans as one styled text; links are clickable.
fn inline(spans: &[Span], key: &str) -> AnyElement {
    let mut text = String::new();
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let mut links: Vec<(Range<usize>, String)> = Vec::new();
    for s in spans {
        let start = text.len();
        text.push_str(&s.text);
        let range = start..text.len();
        let mut h = HighlightStyle::default();
        let mut styled = false;
        if s.marks.bold {
            h.font_weight = Some(FontWeight::BOLD);
            styled = true;
        }
        if s.marks.italic {
            h.font_style = Some(FontStyle::Italic);
            styled = true;
        }
        if s.marks.code {
            h.color = Some(theme::yellow());
            h.background_color = Some(theme::code_bg());
            styled = true;
        }
        if s.marks.strike {
            h.strikethrough = Some(gpui::StrikethroughStyle {
                thickness: px(1.),
                color: None,
            });
            styled = true;
        }
        if let Some(url) = &s.link {
            h.color = Some(theme::accent());
            h.underline = Some(UnderlineStyle {
                thickness: px(1.),
                color: None,
                wavy: false,
            });
            styled = true;
            links.push((range.clone(), url.clone()));
        }
        if styled && !range.is_empty() {
            highlights.push((range, h));
        }
    }
    let styled = StyledText::new(text).with_highlights(highlights);
    if links.is_empty() {
        return styled.into_any_element();
    }
    let (ranges, urls): (Vec<_>, Vec<_>) = links.into_iter().unzip();
    InteractiveText::new(SharedString::from(format!("md-{key}")), styled)
        .on_click(ranges, move |i, _, cx| {
            if let Some(url) = urls.get(i) {
                cx.open_url(url);
            }
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(text: &str) -> Span {
        Span {
            text: text.into(),
            ..Span::default()
        }
    }

    #[test]
    fn paragraphs_marks_and_links() {
        let blocks = parse("Use **cargo** `check`, see [docs](https://x.dev).\n\nNext.");
        let Block::Paragraph(spans) = &blocks[0] else {
            panic!("{blocks:?}")
        };
        assert_eq!(plain(spans), "Use cargo check, see docs.");
        assert!(spans.iter().any(|s| s.text == "cargo" && s.marks.bold));
        assert!(spans.iter().any(|s| s.text == "check" && s.marks.code));
        assert!(
            spans
                .iter()
                .any(|s| s.text == "docs" && s.link.as_deref() == Some("https://x.dev"))
        );
        assert_eq!(blocks[1], Block::Paragraph(vec![span("Next.")]));
    }

    #[test]
    fn code_lists_quotes_and_tables() {
        let md = "# Plan\n\n```rust\nfn main() {}\n```\n\n1. one\n2. two\n   - nested\n\n> quoted\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n---\n";
        let blocks = parse(md);
        assert_eq!(blocks[0], Block::Heading(1, vec![span("Plan")]));
        assert_eq!(
            blocks[1],
            Block::Code {
                lang: "rust".into(),
                text: "fn main() {}".into()
            }
        );
        let Block::List { start, items } = &blocks[2] else {
            panic!("{blocks:?}")
        };
        assert_eq!(*start, Some(1));
        assert_eq!(items.len(), 2);
        assert!(matches!(
            items[1].last(),
            Some(Block::List { start: None, .. })
        ));
        assert!(matches!(blocks[3], Block::Quote(_)));
        let Block::Table(rows) = &blocks[4] else {
            panic!("{blocks:?}")
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(plain(&rows[1][1]), "2");
        assert_eq!(blocks[5], Block::Rule);
    }

    #[test]
    fn an_unclosed_fence_while_streaming_is_still_code() {
        let blocks = parse("Here:\n\n```sh\ncargo test");
        assert_eq!(
            blocks[1],
            Block::Code {
                lang: "sh".into(),
                text: "cargo test".into()
            }
        );
    }
}
