//! The Automations page (ADR 0041): the global host's `pdh.automations`
//! view — agents started on a cron schedule or when a todo is proposed —
//! drawn full-width in place of the chat, opened from the sidebar's
//! "⏱ Automations" button. Like Tasks, Settings and Archive it has no
//! composer; Esc, Close or switching to a session leaves it.

use gpui::{AnyElement, Context, div, prelude::*, px};

use crate::theme;
use crate::window::{Root, button, toned_button};

/// The global view the page shows.
pub(crate) const AUTOMATIONS_PLUGIN: &str = "pdh.automations";
pub(crate) const AUTOMATIONS_VIEW: &str = "automations";

/// The Automations page's state.
#[derive(Default)]
pub(crate) struct AutomationsState {
    /// The page is showing (in place of the chat).
    pub open: bool,
}

impl Root {
    pub(crate) fn open_automations(&mut self, cx: &mut Context<Self>) {
        self.automations.open = true;
        self.attach_global();
        if self.prefs.open {
            self.close_settings(cx);
        }
        self.archive.open = false;
        self.tasks.open = false;
        self.main_tab = None;
        cx.notify();
    }

    pub(crate) fn close_automations(&mut self, cx: &mut Context<Self>) {
        self.automations.open = false;
        cx.notify();
    }

    pub(crate) fn automations_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let body = self.view_body_with(AUTOMATIONS_PLUGIN, AUTOMATIONS_VIEW, true, true, cx);
        let content = match (body, &self.global.error) {
            (None, Some(error)) => div()
                .debug_selector(|| "automations-error".into())
                .flex_1()
                .flex()
                .flex_col()
                .gap_2()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_color(theme::dim())
                        .child(format!("The automations could not load: {error}")),
                )
                .child(
                    button("automations-retry", "Retry", theme::dim())
                        .debug_selector(|| "automations-retry".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.attach_global();
                            cx.notify();
                        })),
                )
                .into_any_element(),
            (Some(body), _) => div()
                .id("automations-body")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .child(div().w_full().max_w(px(880.)).mx_auto().pb_6().child(body))
                .into_any_element(),
            (None, None) => div()
                .debug_selector(|| "automations-empty".into())
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme::dim())
                .child("Loading automations…")
                .into_any_element(),
        };
        div()
            .id("automations-page")
            .debug_selector(|| "automations-page".into())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .px_6()
            .py_4()
            .child(
                div()
                    .w_full()
                    .max_w(px(880.))
                    .mx_auto()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_lg().child("Automations"))
                    .child(
                        toned_button("automations-close", "Close", "quiet")
                            .debug_selector(|| "automations-close".into())
                            .on_click(cx.listener(|this, _, _, cx| this.close_automations(cx))),
                    ),
            )
            .child(content)
            .into_any_element()
    }
}
