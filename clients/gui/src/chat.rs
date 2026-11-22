//! The chat as a view of its own, so the window can repaint without laying
//! the whole conversation out again.
//!
//! GPUI rebuilds and lays out the window's whole element tree on every
//! repaint. With a long chat that took ~390 ms (debug build, 40 turns) per
//! repaint, so each `terminal.output` event (every echoed keystroke) waited
//! on it. [`ChatPane`] is drawn as a cached view: GPUI reuses its last
//! layout and paint until it is notified. It is notified whenever [`Root`]
//! is (it observes it), and terminal output repaints through [`Tick`]
//! instead of notifying `Root`, so it leaves the chat alone.

use gpui::{
    AnyView, Context, Entity, IntoElement, Render, StyleRefinement, Subscription, WeakEntity,
    Window, div,
};

use crate::window::Root;

pub(crate) struct ChatPane {
    root: WeakEntity<Root>,
    /// How many times the chat was laid out (tests count repaints).
    pub(crate) renders: usize,
    _observe: Subscription,
}

impl ChatPane {
    pub(crate) fn new(root: &Entity<Root>, cx: &mut Context<Self>) -> Self {
        Self {
            root: root.downgrade(),
            renders: 0,
            _observe: cx.observe(root, |_, _, cx| cx.notify()),
        }
    }

    /// The pane as an element the window reuses while nothing changed.
    pub(crate) fn element(pane: &Entity<Self>) -> AnyView {
        // The same box `transcript_view` asks for.
        let style = StyleRefinement {
            flex_grow: Some(1.),
            flex_shrink: Some(1.),
            flex_basis: Some(gpui::relative(0.).into()),
            min_size: gpui::SizeRefinement {
                width: None,
                height: Some(gpui::px(0.).into()),
            },
            ..Default::default()
        };
        AnyView::from(pane.clone()).cached(style)
    }
}

impl Render for ChatPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        self.root
            .update(cx, |root, cx| root.transcript_view(cx).into_any_element())
            .unwrap_or_else(|_| div().into_any_element())
    }
}

/// An empty view inside the terminal panel. Notifying it repaints the
/// window (it is a child of [`Root`]) without notifying `Root`, so the
/// cached [`ChatPane`] is not laid out again.
pub(crate) struct Tick;

impl Render for Tick {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}
