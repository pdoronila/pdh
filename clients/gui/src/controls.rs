//! The controls a form is made of, in every view and on the Settings page:
//! a switch, a number with − and +, a drop-down, and the Settings page's
//! row (what it is on the left, the control on the right).

use gpui::{AnyElement, Context, Div, FontWeight, SharedString, Stateful, div, prelude::*, px};

use crate::theme;
use crate::window::Root;

/// Width of a control that holds text, on the right of a row.
pub const CONTROL: f32 = 250.;

/// A switch: the knob is on the right, and coloured, when on.
pub fn switch(id: &str, on: bool, enabled: bool) -> Stateful<Div> {
    let key = id.to_owned();
    div()
        .id(SharedString::from(id.to_owned()))
        .debug_selector(move || key)
        .flex_none()
        .w(px(34.))
        .h(px(20.))
        .p(px(2.))
        .rounded_full()
        .border_1()
        .flex()
        .items_center()
        .map(|d| {
            if on {
                d.justify_end()
                    .bg(theme::switch_on())
                    .border_color(theme::switch_on())
            } else {
                d.justify_start()
                    .bg(theme::raised())
                    .border_color(theme::border())
            }
        })
        .when(enabled, |d| d.cursor_pointer())
        .when(!enabled, |d| d.opacity(0.45))
        .child(
            div()
                .size(px(14.))
                .rounded_full()
                .bg(if on { theme::fg() } else { theme::dim() }),
        )
}

/// The frame of a text field.
pub fn field_box(error: bool) -> Div {
    div()
        .px_2()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(if error { theme::red() } else { theme::border() })
        .bg(theme::bg())
}

/// A number's − or +.
pub fn step_button(id: &str, up: bool, enabled: bool) -> Stateful<Div> {
    let key = id.to_owned();
    div()
        .id(SharedString::from(id.to_owned()))
        .debug_selector(move || key)
        .flex_none()
        .w(px(28.))
        .h(px(28.))
        .flex()
        .items_center()
        .justify_center()
        .text_sm()
        .line_height(px(20.))
        .text_color(theme::dim())
        .map(|d| if up { d.border_l_1() } else { d.border_r_1() })
        .border_color(theme::border())
        .when(enabled, |d| {
            d.cursor_pointer()
                .hover(|s| s.bg(theme::raised()).text_color(theme::fg()))
        })
        .child(if up { "+" } else { "−" })
}

/// `[ − │ 14 │ + ]`.
pub fn stepper(
    down: Stateful<Div>,
    input: impl IntoElement,
    up: Stateful<Div>,
    error: bool,
) -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .rounded_md()
        .border_1()
        .border_color(if error { theme::red() } else { theme::border() })
        .bg(theme::bg())
        .overflow_hidden()
        .child(down)
        .child(
            div()
                .w(px(130.))
                .h(px(28.))
                .px_2()
                // An input's text sits high in its line: level with − and +.
                .pt(px(6.))
                .text_sm()
                .line_height(px(20.))
                .overflow_hidden()
                .child(input),
        )
        .child(up)
}

/// The closed drop-down: the choice and an arrow.
pub fn dropdown(id: &str, label: &str, open: bool, enabled: bool) -> Stateful<Div> {
    let key = id.to_owned();
    div()
        .id(SharedString::from(id.to_owned()))
        .debug_selector(move || key)
        .flex_none()
        .max_w(px(CONTROL + 60.))
        .px_2()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(if open {
            theme::accent()
        } else {
            theme::border()
        })
        .bg(theme::bg())
        .flex()
        .items_center()
        .gap_2()
        .text_sm()
        .when(enabled, |d| {
            d.cursor_pointer().hover(|s| s.bg(theme::raised()))
        })
        .child(div().min_w_0().truncate().child(label.to_owned()))
        .child(
            div()
                .flex_none()
                .text_xs()
                .text_color(theme::dim())
                .child("▾"),
        )
}

/// One setting: its name over what it does on the left, its control on the
/// right, a line under it. `below` takes the full width under both.
pub fn row(
    label: &str,
    help: &str,
    error: &str,
    control: Option<AnyElement>,
    below: Option<AnyElement>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .py_3()
        .border_b_1()
        .border_color(theme::line())
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_6()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(div().text_sm().child(label.to_owned()))
                        .when(!help.is_empty(), |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .line_clamp(2)
                                    .text_color(theme::dim())
                                    .child(short(help)),
                            )
                        })
                        .when(!error.is_empty(), |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .text_color(theme::red())
                                    .child(error.to_owned()),
                            )
                        }),
                )
                .children(control),
        )
        .children(below)
}

/// What a setting does, cut to about two lines (a skill's can be a
/// paragraph).
fn short(help: &str) -> String {
    const MAX: usize = 150;
    if help.chars().count() <= MAX {
        return help.to_owned();
    }
    let cut: String = help.chars().take(MAX).collect();
    let end = cut.rfind(' ').unwrap_or(cut.len());
    format!("{}…", cut[..end].trim_end_matches([',', '.', ' ']))
}

/// A group's name over its rows.
pub fn group(title: &str) -> Div {
    div()
        .pb_1p5()
        .border_b_1()
        .border_color(theme::border())
        .font_family("Menlo")
        .text_xs()
        .text_color(theme::dim())
        .child(title.to_owned())
}

/// The page's own name.
pub fn page_title(title: &str) -> Div {
    div()
        .text_lg()
        .font_weight(FontWeight::MEDIUM)
        .child(title.to_owned())
}

impl Root {
    /// Opens the drop-down `key`, or closes it.
    pub(crate) fn toggle_menu(&mut self, key: &str, cx: &mut Context<Self>) {
        let open = self.open_menu.as_deref() == Some(key);
        // Its own button closed it with the mouse going down.
        let closed = self.menu_left.take().as_deref() == Some(key);
        self.open_menu = (!open && !closed).then(|| key.to_owned());
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::short;

    #[test]
    fn a_long_help_is_cut_between_words() {
        assert_eq!(short("Does the work."), "Does the work.");
        let cut = short(&"word ".repeat(60));
        assert!(
            cut.ends_with("word…") && cut.chars().count() <= 151,
            "{cut}"
        );
    }
}
