//! UI plugin views (the declarative view tree), drawn natively: the same
//! trees the TUI's Panels tab draws.

use gpui::{AnyElement, Context, Hsla, div, prelude::*, px};
use pdh_client::pdh_protocol::view::Node;
use pdh_client::view_model::{self, Action, Block};

use crate::markdown;
use crate::theme;
use crate::window::{Root, button};

impl Root {
    pub(crate) fn panels_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut col = div()
            .id("panels")
            .w(px(self.ui.panels_width))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .p_3()
            .flex()
            .flex_col()
            .gap_3()
            .bg(theme::bg())
            .border_l_1()
            .border_color(theme::border());
        let Some(t) = self.transcript() else {
            return col;
        };
        let actions = view_model::actions(&t.views);
        let mut index = 0usize;
        for v in view_model::views(&t.views) {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(theme::dim())
                    .child(format!("{} · {}", v.plugin, v.view)),
            );
            col = col.child(render_node(v.tree, &actions, &mut index, cx));
        }
        col
    }
}

/// A view tree as GPUI elements. `index` walks `actions` in the same order
/// `view_model::actions` lists them, so each button runs its own command.
pub fn render_node(
    n: &Node,
    actions: &[Action],
    index: &mut usize,
    cx: &mut Context<Root>,
) -> AnyElement {
    match n {
        Node::Panel { title, children } => {
            let mut el = div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded_md()
                .bg(theme::surface());
            if !title.is_empty() {
                el = el.child(div().text_color(theme::accent()).child(title.clone()));
            }
            for b in view_model::blocks(children) {
                el = match b {
                    Block::Stats(row) => el.child(div().flex().flex_wrap().gap_2().children(
                        row.into_iter().map(|(label, value)| {
                            div()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .bg(theme::bg())
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::dim())
                                        .child(label.to_owned()),
                                )
                                .child(div().child(value.to_owned()))
                        }),
                    )),
                    Block::Node(c) => el.child(render_node(c, actions, index, cx)),
                };
            }
            el.into_any_element()
        }
        Node::Text { text } => div().child(text.clone()).into_any_element(),
        Node::Markdown { text } => {
            markdown::render(text, &format!("view-md-{}", *index)).into_any_element()
        }
        Node::Stat { label, value } => div()
            .flex()
            .gap_2()
            .child(div().text_color(theme::dim()).child(label.clone()))
            .child(value.clone())
            .into_any_element(),
        Node::List { items } => div()
            .flex()
            .flex_col()
            .children(
                items
                    .iter()
                    .map(|i| {
                        div()
                            .flex()
                            .gap_1()
                            .child("•")
                            .child(render_node(i, actions, index, cx))
                    })
                    .collect::<Vec<_>>(),
            )
            .into_any_element(),
        Node::Table { columns, rows } => {
            let row = |cells: &[String], color: Hsla| {
                div().flex().gap_2().text_color(color).children(
                    cells
                        .iter()
                        .map(|c| div().flex_1().min_w_0().truncate().child(c.clone())),
                )
            };
            div()
                .flex()
                .flex_col()
                .text_xs()
                .child(row(columns, theme::accent()))
                .children(rows.iter().map(|r| row(r, theme::fg())))
                .into_any_element()
        }
        Node::Diff { text } => div()
            .flex()
            .flex_col()
            .font_family("Menlo")
            .text_xs()
            .children(text.lines().map(|l| {
                let color = if l.starts_with('+') {
                    theme::green()
                } else if l.starts_with('-') {
                    theme::red()
                } else {
                    theme::fg()
                };
                div().text_color(color).child(l.to_owned())
            }))
            .into_any_element(),
        Node::Terminal { stream, text } => div()
            .p_2()
            .rounded_md()
            .bg(theme::code_bg())
            .font_family("Menlo")
            .text_xs()
            .child(div().text_color(theme::dim()).child(stream.clone()))
            .child(strip_ansi(text))
            .into_any_element(),
        Node::Button { label, .. }
        | Node::Form {
            submit_label: label,
            ..
        } => {
            let i = *index;
            *index += 1;
            let action = actions.get(i).cloned();
            let mut el = button(&format!("action-{i}"), label, theme::accent());
            if let Some(action) = action {
                el = el.on_click(cx.listener(move |this, _e, _w, cx| {
                    this.run_action(&action);
                    cx.notify();
                }));
            }
            div().flex().child(el).into_any_element()
        }
        Node::Unsupported { kind } => div()
            .text_color(theme::dim())
            .child(format!("[unsupported view node: {kind}]"))
            .into_any_element(),
    }
}

/// Drops ANSI escape sequences (the GUI shows plain output).
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}
