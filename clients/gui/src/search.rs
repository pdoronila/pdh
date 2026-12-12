//! Search (Cmd-F, or ⌕ in the sidebar): every session by title, folder or
//! what was said, archived ones too. Enter searches, then opens the chosen
//! row; ↑↓ choose. What it finds and how it opens is `pdh_client::app`'s.

use gpui::{
    AnyElement, Context, Entity, Focusable, MouseButton, SharedString, Subscription, Window, div,
    prelude::*, px,
};
use pdh_client::app::{Found, Intent};

use crate::input::{InputEvent, TextInput};
use crate::theme;
use crate::window::Root;

pub(crate) struct SearchDialog {
    pub input: Entity<TextInput>,
    pub selected: usize,
    _subscription: Subscription,
}

impl Root {
    pub(crate) fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search.is_none() {
            let input = cx.new(|cx| TextInput::new("Titles, folders, what was said", false, cx));
            // What it found last is still there.
            let last = self.ctl.search.query.clone();
            input.update(cx, |i, cx| i.set_text(&last, cx));
            let sub = cx.subscribe_in(&input, window, |this, _, e: &InputEvent, window, cx| {
                let last = this.ctl.search.found.len().saturating_sub(1);
                let Some(d) = this.search.as_mut() else {
                    return;
                };
                match e {
                    InputEvent::Submit => return this.search_entered(window, cx),
                    InputEvent::HistoryNext => d.selected = (d.selected + 1).min(last),
                    InputEvent::HistoryPrev => d.selected = d.selected.saturating_sub(1),
                    _ => {}
                }
                cx.notify();
            });
            self.search = Some(SearchDialog {
                input,
                selected: 0,
                _subscription: sub,
            });
        }
        if let Some(d) = &self.search {
            d.input.read(cx).focus_handle(cx).focus(window);
        }
        cx.notify();
    }

    /// Enter: searches for what is typed, or opens the chosen row once that
    /// was searched for.
    fn search_entered(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.search.as_mut() else {
            return;
        };
        let query = d.input.read(cx).text().trim().to_owned();
        if query == self.ctl.search.query && !self.ctl.search.found.is_empty() {
            let at = d.selected;
            return self.open_found(at, window, cx);
        }
        d.selected = 0;
        self.intent(Intent::Search(query), cx);
        cx.notify();
    }

    fn open_found(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.ctl.search.found.get(at).map(|f| f.session.clone()) else {
            return;
        };
        self.search = None;
        self.focus_composer(window, cx);
        self.intent(Intent::Show(id), cx);
        cx.notify();
    }

    fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search = None;
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(crate) fn search_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let d = self.search.as_ref()?;
        let search = &self.ctl.search;
        let hint = if search.running {
            "searching…".into()
        } else if search.query.is_empty() {
            "Enter searches every session, archived ones too.".to_owned()
        } else {
            match search.found.len() {
                0 => format!("Nothing found for “{}”.", search.query),
                1 => "1 session · Enter opens it".into(),
                n => format!("{n} sessions · ↑↓ choose · Enter opens"),
            }
        };
        let mut rows = div()
            .id("search-found")
            .flex()
            .flex_col()
            .gap_px()
            .max_h(px(420.))
            .overflow_y_scroll();
        for (i, f) in search.found.iter().enumerate() {
            rows = rows.child(found_row(i, f, i == d.selected, cx));
        }
        let card = div()
            .id("search")
            .debug_selector(|| "search-dialog".into())
            .w(px(640.))
            .p_4()
            .rounded_lg()
            .bg(theme::surface())
            .border_1()
            .border_color(theme::border())
            .flex()
            .flex_col()
            .gap_3()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(theme::bg())
                    .border_1()
                    .border_color(theme::border())
                    .child(d.input.clone()),
            )
            .child(div().text_xs().text_color(theme::dim()).child(hint))
            .child(rows);
        Some(
            div()
                .absolute()
                .inset_0()
                .bg(theme::scrim())
                .flex()
                .justify_center()
                .items_start()
                .pt(px(90.))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.close_search(window, cx)),
                )
                .child(card)
                .into_any_element(),
        )
    }
}

fn found_row(i: usize, f: &Found, selected: bool, cx: &mut Context<Root>) -> impl IntoElement {
    let meta = [
        f.archived.then(|| "archived".to_owned()),
        f.folder.clone(),
        f.updated.as_deref().and_then(crate::sidebar::ago),
        (f.hits.len() > 1).then(|| format!("{} matches", f.hits.len())),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    div()
        .id(SharedString::from(format!("found-{i}")))
        .debug_selector(move || format!("found-{i}"))
        .px_2()
        .py_1()
        .rounded_md()
        .cursor_pointer()
        .when(selected, |d| d.bg(theme::raised()))
        .hover(|s| s.bg(theme::raised()))
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .gap_2()
                .child(div().flex_1().min_w_0().truncate().child(f.title.clone()))
                .child(div().text_xs().text_color(theme::dim()).child(meta)),
        )
        .children(f.hits.first().map(|h| {
            div()
                .text_xs()
                .truncate()
                .text_color(theme::dim())
                .child(format!("“{}”", h.snippet.trim().replace('\n', " ")))
        }))
        .on_click(cx.listener(move |this, _, window, cx| this.open_found(i, window, cx)))
}
