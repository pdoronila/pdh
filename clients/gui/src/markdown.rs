//! Markdown for assistant text and `markdown` view nodes: parsed with
//! pulldown-cmark into [`Block`]s (pure, tested), then drawn with GPUI
//! styled text. Code blocks get a copy button; links open in the browser.

use std::ops::Range;

use gpui::{
    AnyElement, ClipboardItem, FontStyle, FontWeight, HighlightStyle, InteractiveText,
    SharedString, StyledText, UnderlineStyle, div, prelude::*, px,
};
use pdh_client::markdown::{Block, Span, parse};

use crate::theme;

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

/// A code block with its language and a copy button, coloured by
/// `pdh_client::highlight`.
pub fn code_block(lang: &str, text: &str, key: &str) -> AnyElement {
    code_block_as(lang, lang, text, key)
}

/// A code block headed `label`, coloured as `lang` (tool input and output:
/// labelled by what they are, coloured by what they hold).
pub fn code_block_as(label: &str, lang: &str, text: &str, key: &str) -> AnyElement {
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
                .child(if label.is_empty() {
                    "code".to_owned()
                } else {
                    label.to_owned()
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
                .child(highlighted(lang, text)),
        )
        .into_any_element()
}

/// `text` as one styled text, coloured as `lang`.
pub fn highlighted(lang: &str, text: &str) -> StyledText {
    use pdh_client::highlight::{self, Kind};
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let mut at = 0;
    for (line, spans) in text.split('\n').zip(
        highlight::lines(lang, text)
            .into_iter()
            .chain(std::iter::repeat_with(Vec::new)),
    ) {
        let mut pos = at;
        for (kind, s) in spans {
            if kind != Kind::Plain {
                let mut h = HighlightStyle {
                    color: Some(theme::code(kind)),
                    ..HighlightStyle::default()
                };
                if kind == Kind::Comment {
                    h.font_style = Some(FontStyle::Italic);
                }
                highlights.push((pos..pos + s.len(), h));
            }
            pos += s.len();
        }
        at += line.len() + 1;
    }
    StyledText::new(text.to_owned()).with_highlights(highlights)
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
