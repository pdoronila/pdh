//! Markdown for assistant text and `markdown` view nodes (ADR 0045): parsed
//! with pulldown-cmark into [`Block`]s here, once for both clients. The GUI
//! draws the blocks with GPUI (clients/gui/src/markdown.rs); [`text_lines`]
//! draws them as terminal lines for the TUI and the text render. Code blocks
//! are coloured by [`crate::highlight`].

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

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
pub fn plain(spans: &[Span]) -> String {
    spans.iter().map(|s| s.text.as_str()).collect()
}

#[cfg(feature = "text")]
mod text;
#[cfg(feature = "text")]
pub use text::{code_lines, text_lines};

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
