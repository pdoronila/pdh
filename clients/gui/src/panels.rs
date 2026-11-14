//! UI plugin views (the declarative view tree), drawn natively: the same
//! trees the TUI's Panels tab draws.

use gpui::{AnyElement, Context, Hsla, SharedString, div, prelude::*, px};
use pdh_client::Region;
use pdh_client::pdh_protocol::view::Node;
use pdh_client::view_model::{self, Action, Block};

use crate::markdown;
use crate::theme;
use crate::window::{Root, button};

impl Root {
    /// The views of `region`, in draw order: (plugin, view, title).
    pub(crate) fn region_views(&self, region: Region) -> Vec<(String, String, String)> {
        let Some(t) = self.transcript() else {
            return Vec::new();
        };
        t.views
            .keys()
            .filter_map(|key| {
                let meta = t.view_meta.get(key);
                (meta.map(|m| m.region).unwrap_or_default() == region).then(|| {
                    let title = meta
                        .map(|m| m.title.clone())
                        .unwrap_or_else(|| key.1.clone());
                    (key.0.clone(), key.1.clone(), title)
                })
            })
            .collect()
    }

    /// One view's tree, its buttons numbered as `view_model::actions`
    /// numbers them across every view.
    fn view_body(&self, plugin: &str, view: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = self.transcript()?;
        let tree = t.views.get(&(plugin.to_owned(), view.to_owned()))?;
        let actions = view_model::actions(&t.views);
        let mut index = actions
            .iter()
            .position(|a| a.plugin == plugin && a.view == view)
            .unwrap_or(actions.len());
        Some(render_node(tree, &actions, &mut index, cx))
    }

    /// Tabs over `views`; the chosen one (or the first) is `Some`.
    fn tabs(
        &self,
        region: Region,
        views: &[(String, String, String)],
        cx: &mut Context<Self>,
    ) -> (AnyElement, Option<(String, String)>) {
        let chosen = self
            .panel_tabs
            .get(&region)
            .filter(|k| views.iter().any(|(p, v, _)| (p, v) == (&k.0, &k.1)))
            .cloned()
            .or_else(|| views.first().map(|(p, v, _)| (p.clone(), v.clone())));
        let bar =
            div()
                .flex()
                .gap_1()
                .children(views.iter().enumerate().map(|(i, (p, v, title))| {
                    let key = (p.clone(), v.clone());
                    let on = chosen.as_ref() == Some(&key);
                    div()
                        .id(SharedString::from(format!("tab-{region:?}-{i}")))
                        .px_2()
                        .py_px()
                        .rounded_md()
                        .text_xs()
                        .cursor_pointer()
                        .bg(if on { theme::raised() } else { theme::bg() })
                        .text_color(if on { theme::fg() } else { theme::dim() })
                        .hover(|s| s.text_color(theme::fg()))
                        .child(title.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.panel_tabs.insert(region, key.clone());
                            cx.notify();
                        }))
                }));
        (bar.into_any_element(), chosen)
    }

    /// The side panel: `right` views as tabs.
    pub(crate) fn panels_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let views = self.region_views(Region::Right);
        let (bar, chosen) = self.tabs(Region::Right, &views, cx);
        div()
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
            .border_color(theme::border())
            .when(views.len() > 1, |d| d.child(bar))
            .children(chosen.and_then(|(p, v)| self.view_body(&p, &v, cx)))
    }

    /// `bottom` views under the transcript, as tabs.
    pub(crate) fn bottom_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let views = self.region_views(Region::Bottom);
        if views.is_empty() || !self.ui.panels_open {
            return None;
        }
        let (bar, chosen) = self.tabs(Region::Bottom, &views, cx);
        Some(
            div()
                .id("bottom-panel")
                .flex_none()
                .max_h(px(260.))
                .overflow_y_scroll()
                .mx_3()
                .mb_2()
                .p_2()
                .rounded_md()
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .flex()
                .flex_col()
                .gap_2()
                .child(bar)
                .children(chosen.and_then(|(p, v)| self.view_body(&p, &v, cx)))
                .into_any_element(),
        )
    }

    /// `status` views as compact items in the header.
    pub(crate) fn status_items(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        self.region_views(Region::Status)
            .into_iter()
            .filter_map(|(p, v, _)| {
                self.view_body(&p, &v, cx).map(|body| {
                    div()
                        .text_xs()
                        .max_w(px(260.))
                        .truncate()
                        .child(body)
                        .into_any_element()
                })
            })
            .collect()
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
