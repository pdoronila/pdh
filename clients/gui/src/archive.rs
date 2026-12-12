//! The Archive (ADR 0036): sessions archived by hand (⊟ on a sidebar row)
//! or after Settings' days without activity. The page (sidebar "Archive")
//! lists them, newest activity first, searched by title, folder or what
//! was said; Open shows one read-only in the chat (folded from its log,
//! nothing resumed), Restore lists it again so it continues as before.

use gpui::{AnyElement, Context, Entity, SharedString, Subscription, div, prelude::*, px};
use pdh_client::app::Intent;
use pdh_client::pdh_protocol as proto;

use crate::input::{InputEvent, TextInput};
use crate::theme;
use crate::window::{Root, button};

/// The Archive page's state.
#[derive(Default)]
pub(crate) struct ArchiveState {
    /// The page is showing (in place of the chat, like Settings).
    pub open: bool,
    pub search: Option<(Entity<TextInput>, Subscription)>,
}

impl Root {
    pub(crate) fn open_archive(&mut self, cx: &mut Context<Self>) {
        self.archive.open = true;
        self.tasks.open = false;
        self.automations.open = false;
        if self.prefs.open {
            self.close_settings(cx);
        }
        if self.archive.search.is_none() {
            let input =
                cx.new(|cx| TextInput::new("Search titles, folders, what was said", false, cx));
            let sub = cx.subscribe(&input, |this, input, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Submit | InputEvent::Changed) {
                    let query = input.read(cx).text().trim().to_owned();
                    this.intent(Intent::ListArchive(query), cx);
                }
            });
            self.archive.search = Some((input, sub));
        }
        let query = self.archive_query(cx);
        self.intent(Intent::ListArchive(query), cx);
        cx.notify();
    }

    pub(crate) fn close_archive(&mut self, cx: &mut Context<Self>) {
        self.archive.open = false;
        cx.notify();
    }

    fn archive_query(&self, cx: &Context<Self>) -> String {
        self.archive
            .search
            .as_ref()
            .map(|(i, _)| i.read(cx).text().trim().to_owned())
            .unwrap_or_default()
    }

    /// The bar in place of the composer while an archived session is read.
    pub(crate) fn archived_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = self.ctl.archive.reading.clone()?;
        if self.current.as_deref() != Some(id.as_str()) {
            return None;
        }
        Some(
            div()
                .debug_selector(|| "archived-bar".into())
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .px_6()
                .py_3()
                .border_t_1()
                .border_color(theme::border())
                .child(
                    div()
                        .text_color(theme::dim())
                        .child("Archived: read-only. Restore it to continue."),
                )
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            button("archived-back", "Archive", theme::dim())
                                .on_click(cx.listener(|this, _, _, cx| this.open_archive(cx))),
                        )
                        .child(
                            button("archived-restore", "Restore", theme::accent())
                                .debug_selector(|| "archived-restore".into())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.intent(Intent::Restore(id.clone()), cx)
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    /// The Archive page.
    pub(crate) fn archive_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut rows = div()
            .id("archive-list")
            .debug_selector(|| "archive-list".into())
            .flex()
            .flex_col()
            .gap_1()
            .overflow_y_scroll()
            .flex_1()
            .min_h_0();
        if self.ctl.archive.list.is_empty() {
            let empty = if !self.ctl.archive.loaded {
                "loading…"
            } else if self.ctl.archive.query.is_empty() {
                "Nothing archived. Sessions idle past Settings → General's days archive themselves; ⊟ on a sidebar row archives one now."
            } else {
                "No archived session matches."
            };
            rows = rows.child(div().text_color(theme::dim()).child(empty));
        }
        for (i, a) in self.ctl.archive.list.iter().enumerate() {
            rows = rows.child(self.archive_row(i, a, cx));
        }
        div()
            .id("archive-page")
            .debug_selector(|| "archive-page".into())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .px_6()
            .py_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_lg().child("Archived sessions"))
                    .child(
                        button("archive-close", "Close", theme::dim())
                            .on_click(cx.listener(|this, _, _, cx| this.close_archive(cx))),
                    ),
            )
            .children(
                self.archive
                    .search
                    .as_ref()
                    .map(|(input, _)| div().max_w(px(560.)).child(input.clone())),
            )
            .child(rows)
            .into_any_element()
    }

    fn archive_row(
        &self,
        i: usize,
        a: &proto::ArchivedSession,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = &a.info;
        let title = s.title.clone().unwrap_or_else(|| "(untitled)".into());
        let meta = [
            s.workspace
                .as_ref()
                .map(|w| w.to_string_lossy().into_owned()),
            s.updated
                .as_deref()
                .and_then(crate::sidebar::ago)
                .map(|t| format!("active {t}")),
            Some(format!("{} turn(s)", s.turns)),
            crate::sidebar::ago(&a.archived_at).map(|t| {
                let how = if a.by == "auto" { "expired" } else { "by you" };
                format!("archived {t} ({how})")
            }),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let (open_id, restore_id) = (s.session_id.clone(), s.session_id.clone());
        div()
            .id(SharedString::from(format!("archived-{i}")))
            .debug_selector(move || format!("archived-{i}"))
            .flex()
            .gap_3()
            .items_start()
            .px_3()
            .py_2()
            .rounded_md()
            .hover(|st| st.bg(theme::raised()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().truncate().child(title))
                    .child(
                        div()
                            .text_xs()
                            .truncate()
                            .text_color(theme::dim())
                            .child(meta),
                    )
                    .children(a.hits.iter().take(2).map(|h| {
                        div()
                            .text_xs()
                            .truncate()
                            .text_color(theme::dim())
                            .child(format!("“{}”", h.snippet.trim()))
                    })),
            )
            .child(
                button(&format!("archived-open-{i}"), "Open", theme::fg())
                    .debug_selector(move || format!("archived-open-{i}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.intent(Intent::Show(open_id.clone()), cx)
                    })),
            )
            .child(
                button(&format!("archived-restore-{i}"), "Restore", theme::accent())
                    .debug_selector(move || format!("archived-restore-{i}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.intent(Intent::Restore(restore_id.clone()), cx)
                    })),
            )
            .into_any_element()
    }
}
