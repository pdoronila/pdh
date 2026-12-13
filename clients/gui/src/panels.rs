//! UI plugin views (the declarative view tree), drawn natively: the same
//! trees the TUI's Panels tab draws.

use std::collections::BTreeSet;

use gpui::{AnyElement, Context, Hsla, SharedString, div, prelude::*, px, relative};
use pdh_client::Region;
use pdh_client::app::Request;
use pdh_client::pdh_protocol::view::{
    Cell, Field, FieldKind, Node, NodeKind, Paging, SubmitOn, sort_rows,
};
use pdh_client::view_model::{self, Action, Block};

use crate::controls;
use crate::input::InputEvent;
use crate::markdown;
use crate::theme;
use crate::window::{Root, button, toned_button};

impl Root {
    /// The views of `region`, in draw order: (plugin, view, title). The
    /// `global` and `settings` ones are the global host's (ADR 0038, ADR
    /// 0042 decision 9), never a session's.
    pub(crate) fn region_views(&self, region: Region) -> Vec<(String, String, String)> {
        let t = if matches!(region, Region::Global | Region::Settings) {
            if self.global.id.is_none() {
                return Vec::new();
            }
            &self.global.transcript
        } else {
            match self.transcript() {
                Some(t) => t,
                None => return Vec::new(),
            }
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

    /// The transcript `plugin`'s `view` is drawn from: the global host's
    /// for its `global` views (ADR 0038), else the open session's.
    pub(crate) fn view_transcript(
        &self,
        plugin: &str,
        view: &str,
    ) -> Option<&pdh_client::Transcript> {
        if self.global.has_view(plugin, view) {
            return Some(&self.global.transcript);
        }
        self.transcript()
    }

    /// One view's tree, its buttons numbered as `view_model::actions`
    /// numbers them across every view.
    fn view_body(&self, plugin: &str, view: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.view_body_with(plugin, view, false, plugin == PLAN_PLUGIN, cx)
    }

    pub(crate) fn view_body_with(
        &self,
        plugin: &str,
        view: &str,
        wrap: bool,
        page: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let t = self.view_transcript(plugin, view)?;
        let tree = t.views.get(&(plugin.to_owned(), view.to_owned()))?;
        let actions = view_model::actions(&t.views);
        let index = actions
            .iter()
            .position(|a| a.plugin == plugin && a.view == view)
            .unwrap_or(actions.len());
        let mut draw = Draw {
            actions: &actions,
            index,
            expanded: &self.expanded,
            view: format!("{plugin}/{view}"),
            entries: 0,
            wrap,
            inputs: &self.form_inputs,
            page,
            depth: 0,
            armed: self.armed.clone(),
            values: &self.form_values,
            drawn: &self.form_drawn,
            own: self.global.has_view(plugin, view),
            rows: page && self.in_settings(plugin, view),
            menu: self.open_menu.clone(),
            local: &self.view_local,
        };
        Some(render_node(tree, &mut draw, cx))
    }

    /// Whether the view is a section of the Settings page.
    fn in_settings(&self, plugin: &str, view: &str) -> bool {
        let key = (plugin.to_owned(), view.to_owned());
        let meta = self.global.transcript.view_meta.get(&key);
        self.prefs.open && meta.is_some_and(|m| m.region == Region::Settings)
    }

    /// A capture's tree (ADR 0042, previews layer 3), drawn as a view on
    /// its own: its actions are its own, its form values and open parts
    /// keyed apart from any live view.
    pub(crate) fn capture_body(
        &self,
        plugin: &str,
        view: &str,
        tree: &Node,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let views = std::collections::BTreeMap::from([(
            (plugin.to_owned(), view.to_owned()),
            tree.clone(),
        )]);
        let actions = view_model::actions(&views);
        let mut draw = Draw {
            actions: &actions,
            index: 0,
            expanded: &self.expanded,
            view: format!("capture:{plugin}/{view}"),
            entries: 0,
            wrap: true,
            inputs: &self.form_inputs,
            page: false,
            depth: 0,
            armed: None,
            values: &self.form_values,
            drawn: &self.form_drawn,
            own: false,
            rows: false,
            menu: None,
            local: &self.view_local,
        };
        render_node(tree, &mut draw, cx)
    }

    /// The session area's views after Chat (ADR 0034 decision 3): Trajectory
    /// and the rest, then Plan, which shows only when there is a plan (its
    /// tree has buttons; the "No plan yet" note has none).
    pub(crate) fn main_views(&self) -> Vec<(String, String, String)> {
        let Some(t) = self.transcript() else {
            return Vec::new();
        };
        let mut views: Vec<(String, String, String)> = self
            .region_views(Region::Main)
            .into_iter()
            .filter(|(p, v, _)| {
                p != PLAN_PLUGIN || t.views.get(&(p.clone(), v.clone())).is_some_and(has_button)
            })
            .collect();
        views.sort_by_key(|(p, _, _)| p == PLAN_PLUGIN);
        views
    }

    /// The `main` view shown instead of the transcript, if one is chosen
    /// (and still exists); `None` is the Chat tab.
    pub(crate) fn main_chosen(&self) -> Option<(String, String)> {
        let chosen = self.main_tab.as_ref()?;
        self.main_views()
            .into_iter()
            .find(|(p, v, _)| (p, v) == (&chosen.0, &chosen.1))
            .map(|(p, v, _)| (p, v))
    }

    /// Chooses a tab of the centre column: 0 is Chat, then `main` views.
    pub(crate) fn choose_main_tab(&mut self, tab: usize) {
        self.main_tab = tab
            .checked_sub(1)
            .and_then(|i| self.main_views().into_iter().nth(i).map(|(p, v, _)| (p, v)));
    }

    /// Tabs over the centre column ("Chat", then each `main` view); none
    /// when there are no `main` views.
    pub(crate) fn main_tab_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let views = self.main_views();
        if views.is_empty() {
            return None;
        }
        let chosen = self.main_chosen();
        let titles = std::iter::once(("Chat".to_owned(), chosen.is_none())).chain(
            views.iter().map(|(p, v, title)| {
                (
                    title.clone(),
                    chosen.as_ref() == Some(&(p.clone(), v.clone())),
                )
            }),
        );
        let bar = div()
            .flex_none()
            .flex()
            .gap_1()
            .px_6()
            .pt_2()
            .pb_1()
            .border_b_1()
            .border_color(theme::border())
            .children(titles.enumerate().map(|(i, (title, on))| {
                let id = format!("main-tab-{i}");
                div()
                    .id(SharedString::from(id.clone()))
                    .debug_selector(move || id)
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .text_xs()
                    .cursor_pointer()
                    .bg(if on { theme::raised() } else { theme::bg() })
                    .text_color(if on { theme::fg() } else { theme::dim() })
                    .hover(|s| s.text_color(theme::fg()))
                    .child(title)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.choose_main_tab(i);
                        cx.notify();
                    }))
            }));
        Some(bar.into_any_element())
    }

    /// A `main` view, full size in place of the transcript. A view whose
    /// panel has a `scroll` child (ADR 0033) keeps what comes before it
    /// fixed at the top and scrolls the region on its own.
    pub(crate) fn main_view(&self, plugin: &str, view: &str, cx: &mut Context<Self>) -> AnyElement {
        if let Some(el) = self.split_view(plugin, view, cx) {
            return el;
        }
        div()
            .id("main-view")
            .debug_selector(|| "main-view".into())
            .size_full()
            .min_h_0()
            .overflow_y_scroll()
            .px_6()
            .py_4()
            .flex()
            .flex_col()
            .children(self.working_line())
            .children(self.view_body(plugin, view, cx))
            .into_any_element()
    }

    /// `main_view` for a panel with a scroll region: the fixed header, the
    /// region with its own scroll handle (following the end while `follow`,
    /// with "↓ Latest" when not), then what comes after it.
    fn split_view(&self, plugin: &str, view: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = self.view_transcript(plugin, view)?;
        let tree = t.views.get(&(plugin.to_owned(), view.to_owned()))?;
        let split = scroll_split(tree)?;
        let actions = view_model::actions(&t.views);
        let index = actions
            .iter()
            .position(|a| a.plugin == plugin && a.view == view)
            .unwrap_or(actions.len());
        let mut draw = Draw {
            actions: &actions,
            index,
            expanded: &self.expanded,
            view: format!("{plugin}/{view}"),
            entries: 0,
            wrap: false,
            inputs: &self.form_inputs,
            page: plugin == PLAN_PLUGIN,
            // The split's nodes are the top-level panel's children.
            depth: 1,
            armed: self.armed.clone(),
            values: &self.form_values,
            drawn: &self.form_drawn,
            own: false,
            rows: false,
            menu: None,
            local: &self.view_local,
        };
        let key = view_scroll_key(
            self.current.as_deref().unwrap_or(""),
            plugin,
            view,
            split.id,
        );
        let (handle, follow) = {
            let mut all = self.view_scroll.borrow_mut();
            let state = all
                .entry(key.clone())
                .or_insert_with(|| ViewScroll::new(split.follow));
            // A handed-over position, once the region is long enough.
            if let Some(y) = state.pending {
                let max: f32 = state.handle.max_offset().height.into();
                if max >= -y {
                    state.handle.set_offset(gpui::point(px(0.), px(y)));
                    state.pending = None;
                }
            }
            // Back at the bottom after scrolling up: follow again.
            if split.follow
                && !state.follow
                && state.pending.is_none()
                && crate::window::at_bottom(&state.handle)
            {
                state.follow = true;
            }
            if state.follow {
                state.handle.scroll_to_bottom();
            }
            (state.handle.clone(), state.follow)
        };
        let mut header = div().flex_none().flex().flex_col().gap_2().pb_2();
        if !split.title.is_empty() && !draw.page {
            header = header.child(
                div()
                    .text_color(theme::accent())
                    .child(split.title.to_owned()),
            );
        }
        header = header.children(render_blocks(split.before, &mut draw, cx));
        let mut region = div()
            .id(SharedString::from(format!("view-scroll-{}", split.id)))
            .debug_selector({
                let id = split.id.to_owned();
                move || format!("view-scroll-{id}")
            })
            .track_scroll(&handle)
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .on_scroll_wheel(cx.listener({
                let key = key.clone();
                move |this, e: &gpui::ScrollWheelEvent, _, cx| {
                    // Scrolling up stops following; reaching the end resumes it.
                    if e.delta.pixel_delta(px(16.)).y > px(0.)
                        && let Some(s) = this.view_scroll.borrow_mut().get_mut(&key)
                        && s.follow
                    {
                        s.follow = false;
                        cx.notify();
                    }
                }
            }));
        region = region.children(render_blocks(split.children, &mut draw, cx));
        region = region.children(more_button(
            split.paging,
            split.children.len(),
            &mut draw,
            cx,
        ));
        let body =
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(region)
                .when(split.follow && !follow, |d| {
                    let key = key.clone();
                    d.child(
                        div()
                            .absolute()
                            .bottom(px(12.))
                            .w_full()
                            .flex()
                            .justify_center()
                            .child(
                                crate::window::button("view-latest", "↓ Latest", theme::accent())
                                    .debug_selector(|| "view-latest".into())
                                    .bg(theme::surface())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(s) = this.view_scroll.borrow_mut().get_mut(&key)
                                        {
                                            s.follow = true;
                                            s.handle.scroll_to_bottom();
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                });
        let mut footer = div().flex_none().flex().flex_col().gap_2();
        footer = footer.children(render_blocks(split.after, &mut draw, cx));
        Some(
            div()
                .id("main-view")
                .debug_selector(|| "main-view".into())
                .size_full()
                .min_h_0()
                .px_6()
                .py_4()
                .flex()
                .flex_col()
                .children(self.working_line())
                .child(header)
                .child(body)
                .child(footer)
                .into_any_element(),
        )
    }

    /// The context ring (ADR 0035): the first `gauge` of a `prompt`-region
    /// view, as an outlined circle filled clockwise by `value / max`, its
    /// detail as a tooltip. A click opens the plugin's `right` view of the
    /// same plugin (the Context tab) in the side panel.
    pub(crate) fn context_ring(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let g = self.context_gauge()?;
        let color = if g.tone.is_empty() || g.tone == "ok" {
            theme::dim()
        } else {
            theme::tone(&g.tone)
        };
        let (share, target) = (g.share, g.target.clone());
        let tip = crate::dialog::Tip {
            text: g.title.into(),
            detail: Some(g.detail.into()),
        };
        Some(
            div()
                .id("context-ring")
                .debug_selector(|| "context-ring".into())
                .size(px(18.))
                .flex_none()
                .cursor_pointer()
                .child(ring(share, color))
                .tooltip(move |_, cx| cx.new(|_| tip.clone()).into())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(key) = &target {
                        this.show_side_tab(key);
                    }
                    cx.notify();
                }))
                .into_any_element(),
        )
    }

    /// What the context ring shows, from the session's `prompt` gauge.
    pub(crate) fn context_gauge(&self) -> Option<RingState> {
        let t = self.transcript()?;
        let (plugin, view, _) = self.region_views(Region::Prompt).into_iter().next()?;
        let node = t.views.get(&(plugin.clone(), view))?;
        let tone = node.attrs.tone.clone();
        let NodeKind::Gauge {
            value,
            max,
            label,
            detail,
        } = node.kind.clone()
        else {
            return None;
        };
        if max == 0 {
            return None;
        }
        let target = self
            .region_views(Region::Right)
            .into_iter()
            .find(|(p, _, _)| *p == plugin)
            .map(|(p, v, _)| format!("{p}/{v}"));
        Some(RingState {
            share: (value as f32 / max as f32).clamp(0., 1.),
            tone,
            title: format!("Context {label}"),
            detail,
            target,
        })
    }

    /// Over a `main` view while the open session runs: a spinner, the
    /// session's total time from its start (its `session.started`, else its
    /// first loaded turn), and the running turn's.
    fn working_line(&self) -> Option<AnyElement> {
        let t = self.transcript().filter(|t| t.running())?;
        let turn = t.turns.last()?;
        let first = t.turns.iter().find(|t| t.number > 0).unwrap_or(turn);
        let now = chrono::Utc::now();
        let since =
            |at: chrono::DateTime<chrono::Utc>| crate::activity::elapsed((now - at).num_seconds());
        Some(
            div()
                .id("main-working")
                .debug_selector(|| "main-working".into())
                .flex()
                .gap_2()
                .mb_2()
                .text_xs()
                .text_color(theme::dim())
                .child(
                    div()
                        .text_color(theme::green())
                        .child(crate::activity::spinner()),
                )
                .child(format!(
                    "working · {} total · turn {} {}",
                    since(t.started.map_or(first.started, |s| s.min(first.started))),
                    turn.number,
                    since(turn.started)
                ))
                .into_any_element(),
        )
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

    /// The `global` views of the side panel (pipelines, ADR 0027). The
    /// task list (ADR 0022) is not one: it is the Tasks page (ADR 0037);
    /// nor are the automations (the Automations page, ADR 0041).
    pub(crate) fn global_views(&self) -> Vec<(String, String, String)> {
        let mut views = self.region_views(Region::Global);
        views.retain(|(p, _, _)| {
            p != crate::tasks_page::TASKS_PLUGIN && p != crate::automations_page::AUTOMATIONS_PLUGIN
        });
        views
    }

    /// `bottom` views under the transcript, as tabs.
    pub(crate) fn bottom_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let views = self.region_views(Region::Bottom);
        if views.is_empty() {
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

/// The plan plugin (ADR 0018), whose tab comes last and only with a plan.
pub const PLAN_PLUGIN: &str = "pdh.plan";

/// Whether a view tree has a button anywhere.
pub fn has_button(tree: &Node) -> bool {
    let mut found = false;
    tree.walk(&mut |n| found |= matches!(n.kind, NodeKind::Button { .. }));
    found
}

/// What drawing a view needs besides its nodes.
/// The context ring's state (ADR 0035).
#[derive(Debug, Clone, PartialEq)]
pub struct RingState {
    /// 0–1, how much of the ring is filled.
    pub share: f32,
    pub tone: String,
    pub title: String,
    pub detail: String,
    /// The side-panel tab a click opens (`plugin/view`).
    pub target: Option<String>,
}

/// An 18px ring: the outline, then an arc from 12 o'clock clockwise over
/// `share` of the circle (ADR 0035).
pub fn ring(share: f32, color: Hsla) -> impl IntoElement {
    gpui::canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let c = bounds.center();
            let r = (f32::from(bounds.size.width.min(bounds.size.height)) / 2.) - 2.;
            let at = |turn: f32| {
                let a = turn * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
                gpui::point(c.x + px(r * a.cos()), c.y + px(r * a.sin()))
            };
            let arc = |from: f32, to: f32, width: f32| {
                let steps = (((to - from) * 64.).ceil() as usize).max(1);
                let mut b = gpui::PathBuilder::stroke(px(width));
                b.move_to(at(from));
                for i in 1..=steps {
                    b.line_to(at(from + (to - from) * i as f32 / steps as f32));
                }
                b.build().ok()
            };
            if let Some(p) = arc(0., 1., 1.5) {
                window.paint_path(p, theme::border());
            }
            if share > 0.
                && let Some(p) = arc(0., share.max(0.02), 2.5)
            {
                window.paint_path(p, color);
            }
        },
    )
    .size_full()
}

/// A view's scroll region state (ADR 0033): its handle and whether it
/// follows the end.
#[derive(Clone)]
pub struct ViewScroll {
    pub handle: gpui::ScrollHandle,
    pub follow: bool,
    /// A handed-over offset, applied once there is enough to scroll.
    pub pending: Option<f32>,
}

impl ViewScroll {
    pub fn new(follow: bool) -> Self {
        Self {
            handle: gpui::ScrollHandle::new(),
            follow,
            pending: None,
        }
    }

    /// One restored from a handoff.
    pub fn restored(state: crate::persist::ViewScrollState) -> Self {
        Self {
            handle: gpui::ScrollHandle::new(),
            follow: state.follow,
            pending: (!state.follow).then_some(state.scroll_y),
        }
    }
}

/// `view_scroll`'s key.
pub fn view_scroll_key(session: &str, plugin: &str, view: &str, id: &str) -> String {
    format!("{session}/{plugin}/{view}#{id}")
}

/// A top-level panel with a `scroll` child, in parts.
pub struct Split<'a> {
    pub title: &'a str,
    pub before: &'a [Node],
    pub id: &'a str,
    pub follow: bool,
    pub children: &'a [Node],
    pub paging: &'a Paging,
    pub after: &'a [Node],
}

/// `tree` split around its first `scroll` child, if it is a panel with one.
pub fn scroll_split(tree: &Node) -> Option<Split<'_>> {
    let NodeKind::Panel { title, children } = &tree.kind else {
        return None;
    };
    let at = children
        .iter()
        .position(|c| matches!(c.kind, NodeKind::Scroll { .. }))?;
    let scroll = &children[at];
    let NodeKind::Scroll {
        follow,
        children: inner,
        paging,
    } = &scroll.kind
    else {
        return None;
    };
    Some(Split {
        title,
        before: &children[..at],
        id: &scroll.attrs.id,
        follow: *follow == pdh_client::pdh_protocol::view::Follow::End,
        children: inner,
        paging,
        after: &children[at + 1..],
    })
}

pub struct Draw<'a> {
    /// Every view's actions; `index` walks them in the order
    /// `view_model::actions` lists them, so each button runs its own command.
    pub actions: &'a [Action],
    pub index: usize,
    /// Expanded rows (`entry:` keys in `Root::expanded`).
    pub expanded: &'a BTreeSet<String>,
    /// `plugin/view`, to key the view's rows.
    pub view: String,
    /// Entries drawn so far (unique element ids).
    pub entries: usize,
    /// Wrap entry rows instead of cutting them to one line (the Tasks
    /// panel); log-like views keep one line per row.
    pub wrap: bool,
    /// Form fields' inputs (`Root::form_inputs`).
    pub inputs: &'a std::cell::RefCell<
        std::collections::HashMap<String, gpui::Entity<crate::input::TextInput>>,
    >,
    /// A full page (the Tasks page, the Plan tab): the top-level panel
    /// draws no box, titled panels inside it are section headings, the
    /// rest are cards with edges. Other views keep plain panels.
    pub page: bool,
    /// Panels entered so far (0: the view's top-level node).
    pub depth: usize,
    /// The action key armed by a first click on a `confirm` action.
    pub armed: Option<String>,
    /// Toggle and select fields' chosen values (`Root::form_values`).
    pub values: &'a std::cell::RefCell<std::collections::HashMap<String, String>>,
    /// Each field's value as the view last drew it (`Root::form_drawn`).
    pub drawn: &'a std::cell::RefCell<std::collections::HashMap<String, String>>,
    /// The view is the global host's: its key fields can be filled in.
    pub own: bool,
    /// A section of the Settings page: a row per setting, groups under a
    /// name instead of boxes, and Save only once something is typed.
    pub rows: bool,
    /// The open drop-down, by its field's key (`Root::open_menu`).
    pub menu: Option<String>,
    /// Open `details`, chosen tabs, sorts (`Root::view_local`).
    pub local: &'a view_model::Local,
}

/// A panel's children, consecutive stats as one row of tiles and
/// consecutive buttons as one row (`quiet` ones on the right).
pub fn render_blocks(
    children: &[Node],
    d: &mut Draw<'_>,
    cx: &mut Context<Root>,
) -> Vec<AnyElement> {
    let mut out = Vec::new();
    for b in view_model::blocks(children) {
        out.push(match b {
            Block::Stats(row) => div()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(row.into_iter().map(|(label, value)| {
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
                }))
                .into_any_element(),
            Block::Buttons(row) => {
                let mut el = div().flex().flex_wrap().gap_2().items_center();
                if d.rows {
                    el = el.py_2();
                }
                let mut spaced = false;
                for n in row {
                    let n = n.drawable();
                    let tone = n.attrs.tone.as_str();
                    if tone == "quiet" && !spaced && !d.rows {
                        el = el.child(div().flex_1());
                        spaced = true;
                    }
                    if let NodeKind::Button { label, .. } = &n.kind {
                        el = el.child(action_button(label, tone, d, cx));
                    }
                }
                el.into_any_element()
            }
            Block::Node(c) => render_node(c, d, cx),
        });
    }
    out
}

/// One view button, wired to the next action in `d`.
fn action_button(
    label: &str,
    tone: &str,
    d: &mut Draw<'_>,
    cx: &mut Context<Root>,
) -> gpui::Stateful<gpui::Div> {
    let i = d.index;
    d.index += 1;
    let armed = is_armed(d, i);
    let (label, tone) = match d.actions.get(i) {
        Some(a) if armed => (a.confirm.as_str(), "danger"),
        _ => (label, tone),
    };
    let el = if armed {
        button(&format!("action-{i}"), label, theme::red())
    } else if d.page {
        toned_button(&format!("action-{i}"), label, tone)
    } else {
        button(&format!("action-{i}"), label, theme::accent())
    }
    .debug_selector(move || format!("action-{i}"));
    wire(el, i, d, cx)
}

/// The key `Root::armed` holds for action `i` of `d`'s view.
fn armed_key(d: &Draw<'_>, i: usize) -> String {
    format!("{}#{i}", d.view)
}

fn is_armed(d: &Draw<'_>, i: usize) -> bool {
    d.armed.as_deref() == Some(armed_key(d, i).as_str())
}

/// Wires an element to action `i` of `d` (ADR 0042): its tooltip on hover;
/// a disabled one dims and does nothing; a `confirm` one arms on the first
/// click (showing its question) and runs on the second.
fn wire(
    mut el: gpui::Stateful<gpui::Div>,
    i: usize,
    d: &Draw<'_>,
    cx: &mut Context<Root>,
) -> gpui::Stateful<gpui::Div> {
    let Some(action) = d.actions.get(i).cloned() else {
        return el;
    };
    if !action.tooltip.is_empty() {
        let tip = crate::dialog::Tip {
            text: action.tooltip.clone().into(),
            detail: None,
        };
        el = el.tooltip(move |_, cx| cx.new(|_| tip.clone()).into());
    }
    if !action.enabled() {
        return el.opacity(0.45).cursor_default();
    }
    let key = armed_key(d, i);
    el.on_click(cx.listener(move |this, _e, _w, cx| {
        if !action.confirm.is_empty() && this.armed.as_deref() != Some(key.as_str()) {
            this.armed = Some(key.clone());
            this.status = format!("{} (click again to confirm)", action.confirm);
        } else {
            this.armed = None;
            this.run_view_action(&action, cx);
        }
        cx.notify();
    }))
}

/// The `Root::expanded` key of an entry row: the view and the row's tag and
/// text, so it survives re-renders that add rows.
pub fn entry_key(view: &str, tag: &str, text: &str) -> String {
    format!("entry:{view}:{tag}:{text}")
}

/// A view tree as GPUI elements.
pub fn render_node(n: &Node, d: &mut Draw<'_>, cx: &mut Context<Root>) -> AnyElement {
    let n = n.drawable();
    let el = render_kind(n, d, cx);
    // A tooltip on a non-action node (actions wire their own).
    if n.attrs.tooltip.is_empty() || is_action(n) {
        return el;
    }
    let tip = crate::dialog::Tip {
        text: n.attrs.tooltip.clone().into(),
        detail: None,
    };
    d.entries += 1;
    div()
        .id(SharedString::from(format!("tip-{}-{}", d.view, d.entries)))
        .child(el)
        .tooltip(move |_, cx| cx.new(|_| tip.clone()).into())
        .into_any_element()
}

/// Whether `n` is drawn as a clickable action.
fn is_action(n: &Node) -> bool {
    match &n.kind {
        NodeKind::Button { .. } | NodeKind::Form { .. } | NodeKind::Toolbar { .. } => true,
        NodeKind::Entry { command, open, .. } => !command.is_empty() || open.is_some(),
        _ => false,
    }
}

fn render_kind(n: &Node, d: &mut Draw<'_>, cx: &mut Context<Root>) -> AnyElement {
    let tone = n.attrs.tone.as_str();
    match &n.kind {
        NodeKind::Panel { title, children } => {
            let depth = d.depth;
            let mut el = div().flex().flex_col();
            if !d.page {
                el = el.gap_2().p_3().rounded_md().bg(theme::surface());
                if !title.is_empty() {
                    el = el.child(
                        div()
                            .text_color(theme::accent())
                            .child(with_icon(&n.attrs.icon, title)),
                    );
                }
            } else if d.rows && depth > 0 {
                // A group of settings: its name over its rows, no box.
                el = el
                    .when(depth > 1, |e| e.pt_2())
                    .when(!title.is_empty() && depth == 1, |e| {
                        e.child(controls::group(title))
                    })
                    .when(!title.is_empty() && depth > 1, |e| {
                        e.child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .child(title.clone()),
                        )
                    });
            } else if depth == 0 {
                // The page itself: no box, no title (the page names it).
                el = el.gap_5();
            } else if depth == 1 && !title.is_empty() {
                // A section: a small heading over its cards.
                el = el.gap_2().child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme::dim())
                        .child(title.clone()),
                );
            } else {
                el = el
                    .gap_1p5()
                    .p_3()
                    .rounded_lg()
                    .bg(theme::surface())
                    .border_1()
                    .border_color(theme::border());
                if !title.is_empty() {
                    el = el.child(
                        div()
                            .text_color(theme::fg())
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .child(title.clone()),
                    );
                }
            }
            d.depth = depth + 1;
            let kids = render_blocks(children, d, cx);
            d.depth = depth;
            el.children(kids).into_any_element()
        }
        // On the Settings page text explains a setting, or is a state.
        NodeKind::Text { text } if d.rows => div()
            .py_1()
            .text_sm()
            .text_color(if tone.is_empty() {
                theme::dim()
            } else {
                theme::tone(tone)
            })
            .child(text.clone())
            .into_any_element(),
        NodeKind::Text { text } => div().child(text.clone()).into_any_element(),
        NodeKind::Markdown { text } => {
            markdown::render(text, &format!("view-md-{}", d.index)).into_any_element()
        }
        NodeKind::Stat { label, value } => div()
            .flex()
            .gap_2()
            .child(
                div()
                    .text_color(theme::dim())
                    .child(with_icon(&n.attrs.icon, label)),
            )
            .child(value.clone())
            .into_any_element(),
        NodeKind::List { items, paging } => {
            let rows: Vec<_> = items
                .iter()
                .map(|i| {
                    div()
                        .flex()
                        .gap_1()
                        .child("•")
                        .child(div().flex_1().min_w_0().child(render_node(i, d, cx)))
                })
                .collect();
            div()
                .flex()
                .flex_col()
                .children(rows)
                .children(more_button(paging, items.len(), d, cx))
                .into_any_element()
        }
        NodeKind::Table {
            columns,
            rows,
            sortable,
            paging,
        } => render_table(n, columns, rows, *sortable, paging, d, cx),
        NodeKind::Row {
            children,
            align,
            wrap,
        } => {
            let mut el = div().flex().items_center().gap_2();
            if *wrap {
                el = el.flex_wrap();
            }
            el = match align.as_str() {
                "center" => el.justify_center(),
                "end" => el.justify_end(),
                "between" => el.justify_between(),
                _ => el,
            };
            for c in children {
                el = el.child(render_node(c, d, cx));
            }
            el.into_any_element()
        }
        // Side by side, each at least 240px wide, so a narrow panel wraps
        // them into a stack (ADR 0042: ~480px for two).
        NodeKind::Columns { children, weights } => {
            let key = view_model::local_key(&d.view, n);
            let mut el = div().flex().flex_wrap().gap_3().w_full();
            for (i, c) in children.iter().enumerate() {
                let w = weights.get(i).copied().unwrap_or(1).max(1) as f32;
                let sel = format!("col-{key}-{i}");
                el = el.child(
                    div()
                        .debug_selector(move || sel)
                        .flex_grow()
                        .flex_basis(px(240. * w))
                        .min_w(px(240.))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(render_node(c, d, cx)),
                );
            }
            el.into_any_element()
        }
        NodeKind::Details {
            summary,
            open,
            children,
        } => {
            let key = view_model::local_key(&d.view, n);
            let shown = d.local.is_open(&key, *open);
            let i = d.index;
            d.index += 1;
            let head = div()
                .id(SharedString::from(format!("action-{i}")))
                .debug_selector(move || format!("action-{i}"))
                .flex()
                .gap_1()
                .items_center()
                .cursor_pointer()
                .text_color(theme::fg())
                .when(d.rows, |h| h.text_sm().py_1())
                .hover(|s| s.text_color(theme::accent()))
                .child(
                    div()
                        .text_color(theme::dim())
                        .child(if shown { "▾" } else { "▸" }),
                )
                .child(summary.clone());
            let mut el = div().flex().flex_col().gap_2().child(wire(head, i, d, cx));
            for c in children {
                if shown {
                    el = el.child(div().pl_4().child(render_node(c, d, cx)));
                } else {
                    d.index += view_model::count(c);
                }
            }
            el.into_any_element()
        }
        NodeKind::Tabs { tabs, selected } => {
            let key = view_model::local_key(&d.view, n);
            let chosen = d.local.tab(&key, *selected, tabs.len());
            let mut bar = div()
                .flex()
                .gap_1()
                .border_b_1()
                .border_color(theme::border());
            for (t, tab) in tabs.iter().enumerate() {
                let i = d.index;
                d.index += 1;
                let on = t == chosen;
                let mut label = tab.label.clone();
                if !tab.badge.is_empty() {
                    label.push_str(&format!(" · {}", tab.badge));
                }
                let chip = div()
                    .id(SharedString::from(format!("action-{i}")))
                    .debug_selector(move || format!("action-{i}"))
                    .px_2()
                    .py_1()
                    .text_xs()
                    .cursor_pointer()
                    .when(on, |c| c.border_b_2().border_color(theme::accent()))
                    .text_color(if on { theme::fg() } else { theme::dim() })
                    .hover(|s| s.text_color(theme::fg()))
                    .child(label);
                bar = bar.child(wire(chip, i, d, cx));
            }
            let mut el = div().flex().flex_col().gap_2().child(bar);
            for (t, tab) in tabs.iter().enumerate() {
                for c in &tab.children {
                    if t == chosen {
                        el = el.child(render_node(c, d, cx));
                    } else {
                        d.index += view_model::count(c);
                    }
                }
            }
            el.into_any_element()
        }
        NodeKind::Diff {
            text,
            path,
            hunk_actions,
        } => render_diff(text, path, hunk_actions, d, cx),
        NodeKind::Code {
            lang,
            text,
            path,
            start_line,
        } => render_code(lang, text, path, *start_line, d, cx),
        NodeKind::Chart {
            kind,
            series,
            x_label,
            y_label,
            stacked,
        } => render_chart(*kind, series, *stacked, x_label, y_label, d),
        NodeKind::Icon { name } => div()
            .text_color(if tone.is_empty() {
                theme::fg()
            } else {
                theme::tone(tone)
            })
            .child(pdh_client::pdh_protocol::view::icon(name))
            .into_any_element(),
        NodeKind::Terminal { stream, text } => div()
            .p_2()
            .rounded_md()
            .bg(theme::code_bg())
            .font_family("Menlo")
            .text_xs()
            .child(div().text_color(theme::dim()).child(stream.clone()))
            .child(strip_ansi(text))
            .into_any_element(),
        NodeKind::Form {
            fields,
            submit_label,
            submit_on,
            ..
        } => render_form(fields, submit_label, *submit_on, d, cx),
        NodeKind::Button { label, .. } => {
            let el = action_button(&with_icon(&n.attrs.icon, label), tone, d, cx);
            div().flex().child(el).into_any_element()
        }
        NodeKind::Timeline { lanes, total_ms } => {
            let total = (*total_ms).max(1) as f32;
            div()
                .flex()
                .flex_col()
                .gap_1()
                .text_xs()
                .children(lanes.iter().map(|lane| {
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .w(px(52.))
                                .flex_none()
                                .text_color(theme::dim())
                                .truncate()
                                .child(lane.label.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .h(px(12.))
                                .relative()
                                .rounded_sm()
                                .bg(theme::bg())
                                .children(lane.spans.iter().map(|s| {
                                    let start = (s.start_ms as f32 / total).clamp(0., 1.);
                                    let width = (s.end_ms.saturating_sub(s.start_ms) as f32
                                        / total)
                                        .clamp(0., 1. - start);
                                    div()
                                        .absolute()
                                        .top_0()
                                        .bottom_0()
                                        .left(relative(start))
                                        .w(relative(width))
                                        .min_w(px(2.))
                                        .rounded_sm()
                                        .bg(theme::tone(&s.tone))
                                })),
                        )
                }))
                .child(
                    div()
                        .ml(px(60.))
                        .flex()
                        .justify_between()
                        .text_color(theme::dim())
                        .child("0")
                        .child(duration(*total_ms)),
                )
                .into_any_element()
        }
        NodeKind::Entry {
            tag,
            text,
            detail,
            indent,
            marker,
            meta,
            command,
            open: target,
            actions,
            ..
        } => {
            let action = (!command.is_empty() || target.is_some()).then(|| {
                let i = d.index;
                d.index += 1;
                i
            });
            let key = entry_key(&d.view, tag, text);
            let open = !detail.is_empty() && d.expanded.contains(&key);
            let color = theme::tone(tone);
            d.entries += 1;
            let wrap = d.wrap;
            let mut row = div()
                .id(SharedString::from(format!(
                    "entry-{}-{}",
                    d.view, d.entries
                )))
                .flex()
                .when(wrap, |r| r.items_start())
                .when(!wrap, |r| r.items_center())
                .gap_2()
                .px_1()
                .rounded_sm()
                .text_xs()
                // The marker gutter, unless wrapped rows have no marker.
                .when(!wrap || !marker.is_empty(), |r| {
                    r.child(
                        div()
                            .w(px(52.))
                            .flex_none()
                            .text_color(theme::accent())
                            .truncate()
                            .child(marker.clone()),
                    )
                })
                .child(div().flex_none().w(px(f32::from((*indent).min(3)) * 14.)))
                .child(
                    div()
                        .flex_none()
                        .px_1()
                        .rounded_sm()
                        .border_1()
                        .border_color(color)
                        .text_color(color)
                        .child(tag.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .when(!wrap, |t| t.truncate())
                        .child(with_icon(&n.attrs.icon, text)),
                )
                .when(!meta.is_empty(), |r| {
                    r.child(
                        div()
                            .flex_none()
                            .text_color(theme::dim())
                            .child(meta.clone()),
                    )
                });
            if let Some(i) = action {
                // The row runs its action; a chevron expands its detail.
                if !detail.is_empty() {
                    let chevron = div()
                        .id(SharedString::from(format!(
                            "entry-more-{}-{}",
                            d.view, d.entries
                        )))
                        .flex_none()
                        .px_1()
                        .cursor_pointer()
                        .text_color(theme::dim())
                        .child(if open { "▾" } else { "▸" })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if !this.expanded.remove(&key) {
                                this.expanded.insert(key.clone());
                            }
                            cx.notify();
                        }));
                    row = row.child(chevron);
                }
                row = wire(
                    row.cursor_pointer().hover(|s| s.bg(theme::raised())),
                    i,
                    d,
                    cx,
                )
                .debug_selector(move || format!("action-{i}"));
            } else if !detail.is_empty() {
                row = row
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::raised()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.expanded.remove(&key) {
                            this.expanded.insert(key.clone());
                        }
                        cx.notify();
                    }));
            }
            if n.attrs.disabled {
                row = row.opacity(0.45);
            }
            // The ⋯ actions (ADR 0042), small and quiet, under the row.
            let mut menu = Vec::new();
            for a in actions {
                let i = d.index;
                d.index += 1;
                let armed = is_armed(d, i);
                let label = if armed {
                    a.confirm.clone()
                } else {
                    a.label.clone()
                };
                let chip = div()
                    .id(SharedString::from(format!("action-{i}")))
                    .debug_selector(move || format!("action-{i}"))
                    .px_1p5()
                    .rounded_sm()
                    .text_xs()
                    .cursor_pointer()
                    .text_color(if armed {
                        theme::red()
                    } else if a.tone.is_empty() {
                        theme::dim()
                    } else {
                        theme::tone(&a.tone)
                    })
                    .hover(|s| s.bg(theme::raised()).text_color(theme::fg()))
                    .child(label);
                menu.push(wire(chip, i, d, cx));
            }
            div()
                .flex()
                .flex_col()
                .child(row)
                .when(!menu.is_empty(), |el| {
                    el.child(
                        div()
                            .ml(px(66.))
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .items_center()
                            .child(div().text_xs().text_color(theme::dim()).child("⋯"))
                            .children(menu),
                    )
                })
                .when(open, |el| {
                    el.child(
                        div()
                            .ml(px(66.))
                            .p_2()
                            .rounded_md()
                            .bg(theme::code_bg())
                            .font_family("Menlo")
                            .text_xs()
                            .flex()
                            .flex_col()
                            .children(detail.lines().map(|l| div().child(l.to_owned()))),
                    )
                })
                .into_any_element()
        }
        NodeKind::Gauge {
            value,
            max,
            label,
            detail,
        } => {
            let share = if *max > 0 {
                (*value as f32 / *max as f32).min(1.0)
            } else {
                0.0
            };
            let color = theme::tone(tone);
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .text_xs()
                        .child(label.clone())
                        .child(div().text_color(theme::dim()).child(detail.clone())),
                )
                .child(
                    div()
                        .h(px(6.))
                        .w_full()
                        .rounded_full()
                        .bg(theme::raised())
                        .child(div().h_full().w(relative(share)).rounded_full().bg(color)),
                )
                .into_any_element()
        }
        // Not at a view's top level (where `main_view` splits it out): the
        // rows inline.
        NodeKind::Scroll {
            children, paging, ..
        } => {
            let mut el = div().flex().flex_col().gap_2();
            for c in children {
                el = el.child(render_node(c, d, cx));
            }
            el.children(more_button(paging, children.len(), d, cx))
                .into_any_element()
        }
        NodeKind::Badges { items } => div()
            .flex()
            .flex_wrap()
            .gap_1()
            .children(items.iter().map(|b| {
                let color = theme::tone(&b.tone);
                div()
                    .px_2()
                    .py_px()
                    .rounded_full()
                    .text_xs()
                    .border_1()
                    .border_color(color)
                    .text_color(color)
                    .child(b.label.clone())
            }))
            .into_any_element(),
        NodeKind::Toolbar { items } => {
            let mut chips = Vec::with_capacity(items.len());
            for item in items {
                let i = d.index;
                d.index += 1;
                let mut chip = div()
                    .id(SharedString::from(format!("action-{i}")))
                    .px_2()
                    .py_px()
                    .rounded_md()
                    .text_xs()
                    .cursor_pointer()
                    .border_1()
                    .border_color(if item.on {
                        theme::accent()
                    } else {
                        theme::border()
                    })
                    .bg(if item.on {
                        theme::raised()
                    } else {
                        theme::bg()
                    })
                    .text_color(if item.on { theme::fg() } else { theme::dim() })
                    .hover(|s| s.text_color(theme::fg()))
                    .child(item.label.clone());
                if is_armed(d, i)
                    && let Some(a) = d.actions.get(i)
                {
                    chip = chip
                        .text_color(theme::red())
                        .child(format!(" · {}", a.confirm));
                }
                chips.push(wire(chip, i, d, cx));
            }
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(chips)
                .into_any_element()
        }
        NodeKind::Unsupported { kind } => div()
            .text_color(theme::dim())
            .child(format!("[unsupported view node: {kind}]"))
            .into_any_element(),
    }
}

/// A paged node's "N more" button (ADR 0042).
fn more_button(
    paging: &Paging,
    shown: usize,
    d: &mut Draw<'_>,
    cx: &mut Context<Root>,
) -> Option<AnyElement> {
    if paging.more.is_some() {
        let label = view_model::more_label(paging, shown);
        let i = d.index;
        d.index += 1;
        let el = button(&format!("action-{i}"), &label, theme::dim())
            .debug_selector(move || format!("action-{i}"));
        return Some(div().flex().child(wire(el, i, d, cx)).into_any_element());
    }
    paging.hidden(shown).map(|n| {
        div()
            .text_xs()
            .text_color(theme::dim())
            .child(format!("… {n} more"))
            .into_any_element()
    })
}

/// `label` with its icon's glyph before it (ADR 0042), if it names one.
fn with_icon(icon: &str, label: &str) -> String {
    match pdh_client::pdh_protocol::view::icon(icon) {
        "" => label.to_owned(),
        g => format!("{g} {label}"),
    }
}

fn diff_color(l: &str) -> Hsla {
    if l.starts_with('+') && !l.starts_with("+++") {
        theme::green()
    } else if l.starts_with('-') && !l.starts_with("---") {
        theme::red()
    } else if l.starts_with("@@") {
        theme::accent()
    } else {
        theme::fg()
    }
}

/// A unified diff (ADR 0042): its path, then each hunk with its actions
/// (numbered hunk by hunk, as `view_model` numbers them).
fn render_diff(
    text: &str,
    path: &str,
    hunk_actions: &[pdh_client::pdh_protocol::view::HunkAction],
    d: &mut Draw<'_>,
    cx: &mut Context<Root>,
) -> AnyElement {
    let (head, hunks) = pdh_client::pdh_protocol::view::diff_hunks(text);
    let mut col = div()
        .flex()
        .flex_col()
        .p_2()
        .rounded_md()
        .bg(theme::code_bg())
        .font_family("Menlo")
        .text_xs();
    if !path.is_empty() {
        col = col.child(div().text_color(theme::fg()).child(path.to_owned()));
    }
    for l in head {
        col = col.child(div().text_color(diff_color(l)).child(l.to_owned()));
    }
    for h in hunks {
        col = col.child(
            div()
                .text_color(diff_color(h.header))
                .child(h.header.to_owned()),
        );
        for l in h.lines {
            col = col.child(div().text_color(diff_color(l)).child(l.to_owned()));
        }
        if !hunk_actions.is_empty() {
            let mut row = div().flex().gap_1().py_1();
            for a in hunk_actions {
                row = row.child(action_button(&a.label, &a.tone, d, cx));
            }
            col = col.child(row);
        }
    }
    col.into_any_element()
}

/// Source code (ADR 0042), highlighted; with a `path`, its header opens
/// the file and each line opens it at that line.
fn render_code(
    lang: &str,
    text: &str,
    path: &str,
    start_line: u32,
    d: &mut Draw<'_>,
    cx: &mut Context<Root>,
) -> AnyElement {
    use pdh_client::highlight::{self, Kind};
    let lang = if lang.is_empty() {
        highlight::lang_of_path(path)
    } else {
        lang
    };
    let action = (!path.is_empty()).then(|| {
        let i = d.index;
        d.index += 1;
        i
    });
    let mut col = div()
        .flex()
        .flex_col()
        .p_2()
        .rounded_md()
        .bg(theme::code_bg())
        .font_family("Menlo")
        .text_xs();
    if let Some(i) = action {
        let label = if start_line > 1 {
            format!("{path}:{start_line} ↗")
        } else {
            format!("{path} ↗")
        };
        let el = div()
            .id(SharedString::from(format!("action-{i}")))
            .debug_selector(move || format!("action-{i}"))
            .cursor_pointer()
            .text_color(theme::accent())
            .child(label);
        col = col.child(wire(el, i, d, cx));
    }
    let first = start_line.max(1) as usize;
    let lines: Vec<&str> = text.lines().collect();
    let digits = (first + lines.len()).to_string().len();
    for (n, l) in lines.iter().enumerate() {
        let number = first + n;
        let mut row = div()
            .id(SharedString::from(format!(
                "code-{}-{}-{n}",
                d.view, d.index
            )))
            .flex()
            .child(
                div()
                    .text_color(theme::dim())
                    .child(format!("{number:>digits$}  ")),
            );
        for (kind, s) in highlight::line(lang, l) {
            let color = match kind {
                Kind::Plain => theme::fg(),
                Kind::Keyword => theme::purple(),
                Kind::String => theme::green(),
                Kind::Number => theme::yellow(),
                Kind::Comment => theme::dim(),
            };
            row = row.child(div().text_color(color).child(s.to_owned()));
        }
        if let Some(a) = action
            .and_then(|i| d.actions.get(i))
            .filter(|a| a.enabled())
        {
            let mut a = a.clone();
            if let Some(o) = a.open.as_mut() {
                o.line = Some(number as u64);
            }
            row = row
                .debug_selector(move || format!("code-line-{number}"))
                .cursor_pointer()
                .hover(|s| s.bg(theme::raised()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.run_view_action(&a, cx);
                    cx.notify();
                }));
        }
        col = col.child(row);
    }
    col.into_any_element()
}

/// A chart (ADR 0042): bars (stacked or side by side) or lines, drawn as
/// boxes; a sparkline is a row of thin bars. No axes beyond the labels.
fn render_chart(
    kind: pdh_client::pdh_protocol::view::ChartKind,
    series: &[pdh_client::pdh_protocol::view::Series],
    stacked: bool,
    x_label: &str,
    y_label: &str,
    d: &Draw<'_>,
) -> AnyElement {
    use pdh_client::pdh_protocol::view::ChartKind;
    let color = |i: usize, tone: &str| {
        if tone.is_empty() {
            theme::series(i)
        } else {
            theme::tone(tone)
        }
    };
    let mut xs: Vec<&str> = Vec::new();
    for s in series {
        for p in &s.points {
            if !xs.contains(&p.x.as_str()) {
                xs.push(&p.x);
            }
        }
    }
    let y = |s: &pdh_client::pdh_protocol::view::Series, x: &str| {
        s.points
            .iter()
            .filter(|p| p.x == x)
            .map(|p| p.y.max(0.0))
            .sum::<f64>()
    };
    let height = if kind == ChartKind::Sparkline {
        24.
    } else {
        90.
    };
    let together = stacked || kind != ChartKind::Bar;
    let max = xs
        .iter()
        .map(|x| {
            if stacked {
                series.iter().map(|s| y(s, x)).sum::<f64>()
            } else {
                series.iter().map(|s| y(s, x)).fold(0.0, f64::max)
            }
        })
        .fold(0.0, f64::max);
    let scale = |v: f64| {
        if max > 0.0 {
            (v / max * height) as f32
        } else {
            0.
        }
    };
    let mut bars = div().flex().items_end().gap_1().h(px(height as f32));
    for x in &xs {
        let mut group = div().flex().items_end().gap_px().h_full();
        if together && kind == ChartKind::Bar {
            // One stacked column: the first series at the bottom.
            let mut column = div().flex().flex_col_reverse().w(px(14.));
            for (i, s) in series.iter().enumerate() {
                column = column.child(div().w_full().h(px(scale(y(s, x)))).bg(color(i, &s.tone)));
            }
            group = group.child(column);
        } else {
            for (i, s) in series.iter().enumerate() {
                let w = if kind == ChartKind::Bar { 10. } else { 4. };
                group = group.child(
                    div()
                        .w(px(w))
                        .h(px(scale(y(s, x)).max(1.)))
                        .bg(color(i, &s.tone)),
                );
            }
        }
        bars = bars.child(group);
    }
    let mut col = div()
        .debug_selector({
            let v = d.view.clone();
            move || format!("chart-{v}")
        })
        .flex()
        .flex_col()
        .gap_1()
        .text_xs();
    if !y_label.is_empty() {
        col = col.child(div().text_color(theme::dim()).child(y_label.to_owned()));
    }
    col = col.child(bars);
    if kind != ChartKind::Sparkline {
        col = col.child(
            div().flex().gap_1().text_color(theme::dim()).children(
                xs.iter()
                    .map(|x| div().w(px(14.)).truncate().child((*x).to_owned())),
            ),
        );
        if series.len() > 1 || series.iter().any(|s| !s.label.is_empty()) {
            col = col.child(div().flex().gap_3().children(series.iter().enumerate().map(
                |(i, s)| {
                    div()
                        .flex()
                        .gap_1()
                        .items_center()
                        .child(div().size(px(8.)).bg(color(i, &s.tone)))
                        .child(s.label.clone())
                },
            )));
        }
    }
    if !x_label.is_empty() {
        col = col.child(div().text_color(theme::dim()).child(x_label.to_owned()));
    }
    col.into_any_element()
}

/// A table (ADR 0042): object rows are clickable, cells may be nodes, a
/// `sortable` one sorts by a clicked header, and `more` pages.
#[allow(clippy::too_many_arguments)]
fn render_table(
    n: &Node,
    columns: &[String],
    rows: &[pdh_client::pdh_protocol::view::Row],
    sortable: bool,
    paging: &Paging,
    d: &mut Draw<'_>,
    cx: &mut Context<Root>,
) -> AnyElement {
    let key = view_model::local_key(&d.view, n);
    let sort = d.local.sorts.get(&key).copied();
    let mut head = div().flex().gap_2().text_color(theme::accent());
    for (c, name) in columns.iter().enumerate() {
        let mut label = name.clone();
        if let Some((col, desc)) = sort
            && col == c
        {
            label.push_str(if desc { " ▼" } else { " ▲" });
        }
        let mut cell = div()
            .id(SharedString::from(format!("sort-{}-{c}", key)))
            .debug_selector({
                let k = format!("sort-{key}-{c}");
                move || k
            })
            .flex_1()
            .min_w_0()
            .truncate()
            .child(label);
        if sortable {
            let key = key.clone();
            cell = cell
                .cursor_pointer()
                .hover(|s| s.text_color(theme::fg()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.view_local.sort(&key, c);
                    cx.notify();
                }));
        }
        head = head.child(cell);
    }
    // Indexes in the rows' own order, whatever the sort.
    let mut first = Vec::with_capacity(rows.len());
    let mut at = d.index;
    for r in rows {
        first.push(at);
        at += usize::from(r.is_action())
            + r.cells
                .iter()
                .map(|c| match c {
                    Cell::Node(c) => view_model::count(c),
                    Cell::Text(_) => 0,
                })
                .sum::<usize>();
    }
    let order = match sort.filter(|_| sortable) {
        Some((c, desc)) => sort_rows(rows, c, desc),
        None => (0..rows.len()).collect(),
    };
    let mut body = Vec::with_capacity(rows.len());
    for r in order {
        let row = &rows[r];
        d.index = first[r];
        let action = row.is_action().then(|| {
            let i = d.index;
            d.index += 1;
            i
        });
        let sel = format!("row-{key}-{r}");
        let mut el = div()
            .id(SharedString::from(format!("row-{}-{r}", key)))
            .flex()
            .gap_2()
            .items_center()
            .px_1()
            .rounded_sm()
            .text_color(if row.tone.is_empty() {
                theme::fg()
            } else {
                theme::tone(&row.tone)
            });
        for c in &row.cells {
            el = el.child(div().flex_1().min_w_0().truncate().child(match c {
                Cell::Text(t) => div().child(t.clone()).into_any_element(),
                Cell::Node(c) => render_node(c, d, cx),
            }));
        }
        if let Some(i) = action {
            el = wire(
                el.cursor_pointer().hover(|s| s.bg(theme::raised())),
                i,
                d,
                cx,
            )
            .debug_selector(move || format!("action-{i}"));
        }
        body.push(div().debug_selector(move || sel).child(el));
    }
    d.index = at;
    div()
        .flex()
        .flex_col()
        .gap_px()
        .text_xs()
        .child(head)
        .children(body)
        .children(more_button(paging, rows.len(), d, cx))
        .into_any_element()
}

/// A form's input: a text input for text-like fields, else the field
/// itself (toggles and selects keep their value in `Root::form_values`).
type FormInput = (Field, Option<gpui::Entity<crate::input::TextInput>>);

/// A form (ADR 0042): a typed input per field, its help and error, and a
/// submit button (none when `submit_on: change` has no text field: toggles
/// and selects submit as they change).
fn render_form(
    fields: &[Field],
    submit_label: &str,
    submit_on: SubmitOn,
    d: &mut Draw<'_>,
    cx: &mut Context<Root>,
) -> AnyElement {
    let i = d.index;
    d.index += 1;
    let action = d.actions.get(i).cloned();
    let disabled = action.as_ref().is_some_and(|a| !a.enabled());
    let mut inputs: Vec<FormInput> = Vec::new();
    for f in fields {
        let key = f.key(&d.view);
        // The view drew another value than last time (it was saved, or
        // changed elsewhere): that one shows, not what was here before.
        let changed = d.drawn.borrow().get(&key) != Some(&f.value);
        if changed {
            d.drawn.borrow_mut().insert(key.clone(), f.value.clone());
        }
        let entity = match f.kind {
            FieldKind::Toggle | FieldKind::Select => {
                let mut values = d.values.borrow_mut();
                if changed || !values.contains_key(&key) {
                    values.insert(key, f.value.clone());
                }
                None
            }
            _ => {
                let known = d.inputs.borrow().get(&key).cloned();
                Some(match known {
                    Some(input) => {
                        if !f.placeholder.is_empty() {
                            input.update(cx, |t, _| t.set_placeholder(&f.placeholder));
                        }
                        if changed {
                            input.update(cx, |t, cx| t.set_text(&f.value, cx));
                        }
                        input
                    }
                    None => {
                        let input = cx.new(|cx| {
                            // A row has its label beside it.
                            let hint = if f.placeholder.is_empty() && !d.rows {
                                &f.label
                            } else {
                                &f.placeholder
                            };
                            let mut t = match f.kind {
                                FieldKind::Secret => crate::input::TextInput::secret(hint, cx),
                                FieldKind::Multiline => {
                                    crate::input::TextInput::new(hint, true, cx)
                                }
                                _ => crate::input::TextInput::new(hint, false, cx),
                            };
                            t.set_text(&f.value, cx);
                            t
                        });
                        // Enter saves its form, or starts a line.
                        let (field, lines) = (key.clone(), f.kind == FieldKind::Multiline);
                        cx.subscribe(&input, move |root, input, e: &InputEvent, cx| match e {
                            InputEvent::Submit if lines => {
                                input.update(cx, |t, cx| t.insert_newline(cx));
                            }
                            InputEvent::Submit => root.enter_in_form(&field, cx),
                            InputEvent::Changed => cx.notify(),
                            _ => {}
                        })
                        .detach();
                        d.inputs.borrow_mut().insert(key, input.clone());
                        input
                    }
                })
            }
        };
        inputs.push((f.clone(), entity));
    }
    let live = submit_on == SubmitOn::Change;
    let mut col = div().flex().flex_col();
    if !d.rows {
        col = col.gap_2();
    }
    if disabled {
        col = col.opacity(0.45);
    }
    for (n, (f, entity)) in inputs.iter().enumerate() {
        let mut label = if f.label.is_empty() {
            f.name.clone()
        } else {
            f.label.clone()
        };
        if f.required {
            label.push_str(" *");
        }
        let key = f.key(&d.view);
        let value = d.values.borrow().get(&key).cloned().unwrap_or_default();
        let control: AnyElement = match (f.kind, entity) {
            (FieldKind::Toggle, _) => {
                let on = f.typed(&value) == serde_json::Value::Bool(true);
                let mut chip = controls::switch(&format!("field-{key}"), on, !disabled);
                if !disabled {
                    let (k, all, a) = (key.clone(), inputs.clone(), action.clone());
                    chip = chip.on_click(cx.listener(move |this, _, _, cx| {
                        let next = if on { "false" } else { "true" };
                        this.form_values
                            .borrow_mut()
                            .insert(k.clone(), next.to_owned());
                        if live && let Some(a) = &a {
                            this.submit_form(a, &all, cx);
                        }
                        cx.notify();
                    }));
                }
                chip.into_any_element()
            }
            (FieldKind::Select, _) if d.rows => render_dropdown(
                f,
                &key,
                &value,
                disabled,
                &inputs,
                action.as_ref(),
                live,
                d,
                cx,
            ),
            (FieldKind::Select, _) => {
                let mut row = div().flex().flex_wrap().gap_1();
                for (m, o) in f.options.iter().enumerate() {
                    let chosen = o.value == value;
                    let mut chip = div()
                        .id(SharedString::from(format!("field-{i}-{n}-{m}")))
                        .debug_selector({
                            let k = format!("{key}={}", o.value);
                            move || format!("field-{k}")
                        })
                        .px_2()
                        .py_px()
                        .rounded_md()
                        .text_xs()
                        .cursor_pointer()
                        .border_1()
                        .border_color(if chosen {
                            theme::accent()
                        } else {
                            theme::border()
                        })
                        .bg(if chosen { theme::raised() } else { theme::bg() })
                        .text_color(if chosen { theme::fg() } else { theme::dim() })
                        .child(Field::option_label(o).to_owned());
                    if !disabled {
                        let (k, v, all, a) =
                            (key.clone(), o.value.clone(), inputs.clone(), action.clone());
                        chip = chip.on_click(cx.listener(move |this, _, _, cx| {
                            this.form_values.borrow_mut().insert(k.clone(), v.clone());
                            if live && let Some(a) = &a {
                                this.submit_form(a, &all, cx);
                            }
                            cx.notify();
                        }));
                    }
                    row = row.child(chip);
                }
                row.into_any_element()
            }
            _ if !f.credential.is_empty() && !d.own => div()
                .text_xs()
                .text_color(theme::dim())
                .child(view_model::NOT_OWN)
                .into_any_element(),
            (FieldKind::Number, Some(entity)) => {
                let step = |up: bool| {
                    let id = format!("field-{key}-{}", if up { "up" } else { "down" });
                    let b = controls::step_button(&id, up, !disabled);
                    if disabled {
                        return b;
                    }
                    let (f, entity) = (f.clone(), entity.clone());
                    b.on_click(move |_, _, cx| {
                        let next = f.stepped(entity.read(cx).text(), up);
                        entity.update(cx, |t, cx| t.set_text(&next, cx));
                    })
                };
                div()
                    .flex()
                    .child(controls::stepper(
                        step(false),
                        entity.clone(),
                        step(true),
                        !f.error.is_empty(),
                    ))
                    .into_any_element()
            }
            (_, Some(entity)) => controls::field_box(!f.error.is_empty())
                .when(d.rows && f.kind != FieldKind::Multiline, |e| {
                    e.w(px(controls::CONTROL)).flex_none().text_sm()
                })
                .when(f.kind == FieldKind::Path, |e| e.font_family("Menlo"))
                .child(entity.clone())
                .into_any_element(),
            (_, None) => div().into_any_element(),
        };
        if d.rows {
            let wide = f.kind == FieldKind::Multiline;
            let (control, below) = if wide {
                (None, Some(control))
            } else {
                (Some(control), None)
            };
            col = col.child(controls::row(&label, &f.help, &f.error, control, below));
            continue;
        }
        // A switch reads as one line: its state, its name, what it does.
        if f.kind == FieldKind::Toggle {
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .child(div().flex_none().w(px(42.)).child(control))
                    .child(div().flex_none().child(label))
                    .when(!f.help.is_empty(), |e| {
                        e.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(theme::dim())
                                .child(f.help.clone()),
                        )
                    })
                    .when(!f.error.is_empty(), |e| {
                        e.child(div().text_color(theme::red()).child(f.error.clone()))
                    }),
            );
            continue;
        }
        col = col.child(
            div()
                .flex()
                .flex_col()
                .gap_px()
                .child(div().text_xs().text_color(theme::dim()).child(label))
                .child(control)
                .when(!f.help.is_empty(), |e| {
                    e.child(
                        div()
                            .text_xs()
                            .text_color(theme::dim())
                            .child(f.help.clone()),
                    )
                })
                .when(!f.error.is_empty(), |e| {
                    e.child(
                        div()
                            .text_xs()
                            .text_color(theme::red())
                            .child(f.error.clone()),
                    )
                }),
        );
    }
    // Settings ask to be saved only once something is typed.
    let typed = inputs.iter().any(|(f, e)| {
        e.as_ref()
            .is_some_and(|e| e.read(cx).text().trim() != f.value.trim())
    });
    if !view_model::has_submit(fields, submit_on) || (d.rows && !typed) {
        return col.into_any_element();
    }
    let armed = is_armed(d, i);
    let label = match &action {
        Some(a) if armed => a.confirm.clone(),
        _ => submit_label.to_owned(),
    };
    let mut el = button(
        &format!("action-{i}"),
        &label,
        if armed { theme::red() } else { theme::accent() },
    )
    .debug_selector(move || format!("action-{i}"));
    if let Some(action) = action {
        if !action.tooltip.is_empty() {
            let tip = crate::dialog::Tip {
                text: action.tooltip.clone().into(),
                detail: None,
            };
            el = el.tooltip(move |_, cx| cx.new(|_| tip.clone()).into());
        }
        if disabled {
            el = el.cursor_default();
        } else {
            let key = armed_key(d, i);
            el = el.on_click(cx.listener(move |this, _e, _w, cx| {
                if !action.confirm.is_empty() && this.armed.as_deref() != Some(key.as_str()) {
                    this.armed = Some(key.clone());
                    this.status = format!("{} (click again to confirm)", action.confirm);
                } else {
                    this.armed = None;
                    this.submit_form(&action, &inputs, cx);
                }
                cx.notify();
            }));
        }
    }
    col.child(div().flex().when(d.rows, |e| e.py_2()).child(el))
        .into_any_element()
}

/// A select on the Settings page: a drop-down with its choices in a menu.
#[allow(clippy::too_many_arguments)]
fn render_dropdown(
    f: &Field,
    key: &str,
    value: &str,
    disabled: bool,
    inputs: &[FormInput],
    action: Option<&Action>,
    live: bool,
    d: &Draw<'_>,
    cx: &mut Context<Root>,
) -> AnyElement {
    let open = d.menu.as_deref() == Some(key);
    let shown = f
        .options
        .iter()
        .find(|o| o.value == value)
        .map_or(value, Field::option_label);
    let mut head = controls::dropdown(&format!("field-{key}"), shown, open, !disabled);
    if !disabled {
        let k = key.to_owned();
        head = head.on_click(cx.listener(move |this, _, _, cx| this.toggle_menu(&k, cx)));
    }
    let mut el = div().relative().flex_none().child(head);
    if open {
        let k = key.to_owned();
        let mut menu = div()
            .id(SharedString::from(format!("menu-{key}")))
            .occlude()
            .mt_1()
            .p_1()
            .min_w(px(160.))
            .max_h(px(320.))
            .overflow_y_scroll()
            .rounded_md()
            .border_1()
            .border_color(theme::border())
            .bg(theme::surface())
            .shadow_lg()
            .flex()
            .flex_col()
            // A click beside it closes it; one on its button does already.
            .on_mouse_down_out(cx.listener(move |this, _, _, cx| {
                if this.open_menu.as_deref() == Some(k.as_str()) {
                    this.menu_left = this.open_menu.take();
                    cx.notify();
                }
            }));
        for o in &f.options {
            let chosen = o.value == value;
            let (k, v) = (key.to_owned(), o.value.clone());
            let (all, a) = (inputs.to_vec(), action.cloned());
            menu = menu.child(
                div()
                    .id(SharedString::from(format!("field-{key}={}", o.value)))
                    .debug_selector({
                        let s = format!("field-{key}={}", o.value);
                        move || s
                    })
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .text_sm()
                    .cursor_pointer()
                    .text_color(if chosen { theme::accent() } else { theme::fg() })
                    .hover(|s| s.bg(theme::raised()))
                    .child(Field::option_label(o).to_owned())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_menu = None;
                        this.form_values.borrow_mut().insert(k.clone(), v.clone());
                        if live && let Some(a) = &a {
                            this.submit_form(a, &all, cx);
                        }
                        cx.notify();
                    })),
            );
        }
        el = el.child(
            div().absolute().top_full().right_0().child(
                gpui::deferred(
                    gpui::anchored()
                        .anchor(gpui::Corner::TopRight)
                        .snap_to_window()
                        .child(menu),
                )
                .with_priority(1),
            ),
        );
    }
    el.into_any_element()
}

impl Root {
    /// Enter in a form's text field saves the form.
    fn enter_in_form(&mut self, key: &str, cx: &mut Context<Self>) {
        let mut all = view_model::actions(&self.global.transcript.views);
        if let Some(t) = self.transcript() {
            all.extend(view_model::actions(&t.views));
        }
        let holds = |a: &Action| {
            let view = format!("{}/{}", a.plugin, a.view);
            a.fields.iter().any(|f| f.key(&view) == key)
        };
        // One that asks first is for its button.
        let Some(a) = all
            .into_iter()
            .find(|a| holds(a) && a.enabled() && a.confirm.is_empty())
        else {
            return;
        };
        let view = format!("{}/{}", a.plugin, a.view);
        let inputs: Vec<FormInput> = {
            let known = self.form_inputs.borrow();
            let input = |f: &Field| known.get(&f.key(&view)).cloned();
            a.fields.iter().map(|f| (f.clone(), input(f))).collect()
        };
        self.submit_form(&a, &inputs, cx);
        cx.notify();
    }

    /// Submits a form: each field's typed value (ADR 0042), unless a
    /// required one is empty; then fields that started empty clear.
    fn submit_form(&mut self, action: &Action, inputs: &[FormInput], cx: &mut Context<Self>) {
        let current = |f: &Field| -> String {
            match inputs.iter().find(|(g, _)| g.name == f.name) {
                Some((_, Some(entity))) => entity.read(cx).text().to_owned(),
                _ => self
                    .form_values
                    .borrow()
                    .get(&f.key(&format!("{}/{}", action.plugin, action.view)))
                    .cloned()
                    .unwrap_or_else(|| f.value.clone()),
            }
        };
        let fields: Vec<Field> = inputs.iter().map(|(f, _)| f.clone()).collect();
        let missing = view_model::missing_required(&fields, current);
        if !missing.is_empty() {
            self.status = format!("fill in: {}", missing.join(", "));
            return;
        }
        let mut a = action.clone();
        a.args = view_model::form_args(&fields, current);
        // Keys go to the keychain, ahead of the form they were typed in.
        let own = self.global.has_view(&action.plugin, &action.view);
        for key in view_model::form_keys(&fields, own, current) {
            self.send(crate::bridge::Cmd::Daemon(Request::Credential(key)));
        }
        self.run_view_action(&a, cx);
        for (f, entity) in inputs {
            if let Some(entity) = entity
                && f.value.is_empty()
            {
                entity.update(cx, |t, cx| t.set_text("", cx));
            }
        }
    }
}

fn duration(ms: u64) -> String {
    match ms {
        0..1_000 => format!("{ms}ms"),
        1_000..60_000 => format!("{:.1}s", ms as f64 / 1_000.0),
        _ => format!("{}m {:02}s", ms / 60_000, (ms % 60_000) / 1_000),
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
