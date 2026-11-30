//! The window's areas (ADR 0034): the header (sidebar toggle, spend chip,
//! New, launchers), the side panel (Tasks, Pipelines, Terminal and
//! `right` views as tabs), the footer (Settings, status, daemon light), the
//! status drawer and the spend popup; and the slides and pops that move
//! them.

use std::time::Instant;

use gpui::{AnyElement, Context, MouseButton, SharedString, Window, div, prelude::*, px};
use pdh_client::Region;
use pdh_client::pdh_protocol as proto;

use crate::bridge::Cmd;
use crate::motion::{self, Motion};
use crate::theme;
use crate::window::{Root, button, icon_button};

pub const HEADER_H: f32 = 40.;
pub const FOOTER_H: f32 = 28.;
/// Status changes the drawer keeps.
pub const STATUS_KEPT: usize = 8;
/// The side panel's tab key for the terminal.
pub const TERMINAL_TAB: &str = "terminal";

/// The spend chart's range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpendRange {
    #[default]
    Daily,
    Weekly,
    Monthly,
}

/// Every animated area.
#[derive(Debug, Clone, Copy)]
pub struct Motions {
    pub sidebar: Motion,
    pub side: Motion,
    pub drawer: Motion,
    pub spend: Motion,
    pub daemon: Motion,
    pub picker: Motion,
    pub dialog: Motion,
}

impl Motions {
    pub fn new(sidebar: bool, side: bool) -> Self {
        Self {
            sidebar: Motion::new(sidebar, motion::SLIDE),
            side: Motion::new(side, motion::SLIDE),
            drawer: Motion::new(false, motion::SLIDE),
            spend: Motion::new(false, motion::POP),
            daemon: Motion::new(false, motion::POP),
            picker: Motion::new(false, motion::POP),
            dialog: Motion::new(false, motion::POP),
        }
    }

    /// No transitions: everything jumps (tests).
    #[cfg(test)]
    pub fn still(self) -> Self {
        let z = |m: Motion| m.with_duration(std::time::Duration::ZERO);
        Self {
            sidebar: z(self.sidebar),
            side: z(self.side),
            drawer: z(self.drawer),
            spend: z(self.spend),
            daemon: z(self.daemon),
            picker: z(self.picker),
            dialog: z(self.dialog),
        }
    }

    fn all(&mut self) -> [&mut Motion; 7] {
        [
            &mut self.sidebar,
            &mut self.side,
            &mut self.drawer,
            &mut self.spend,
            &mut self.daemon,
            &mut self.picker,
            &mut self.dialog,
        ]
    }

    /// Whether any is moving; finished ones are settled.
    pub fn step(&mut self, now: Instant) -> bool {
        let mut moving = false;
        for m in self.all() {
            m.settle(now);
            moving |= m.moving(now);
        }
        moving
    }
}

/// A panel sliding in from its edge (`from_right`), `p` of the way open:
/// an overlay of `width × p` showing the panel's leading part.
pub fn slide(el: AnyElement, width: f32, p: f32, from_right: bool) -> AnyElement {
    let inner = div().absolute().top_0().bottom_0().w(px(width)).child(el);
    div()
        .absolute()
        .top_0()
        .bottom_0()
        .w(px(width * p))
        .overflow_hidden()
        .map(|d| if from_right { d.right_0() } else { d.left_0() })
        .child(if from_right {
            inner.left_0()
        } else {
            inner.right_0()
        })
        .into_any_element()
}

/// Dollars for a chip or a chart: "$0.00", "$12.30", "$1.2k".
pub fn money(d: f64) -> String {
    if d >= 10_000. {
        format!("${:.1}k", d / 1000.)
    } else {
        format!("${d:.2}")
    }
}

/// Tokens for a line of UI: "950", "12.3k", "4.1M".
pub fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// "n unpriced" for calls no catalog layer could price, when there are any.
pub fn unpriced(n: u64) -> Option<String> {
    (n > 0).then(|| format!("{n} unpriced"))
}

impl Root {
    // ---- status ------------------------------------------------------------

    /// Records `status` if it changed (newest first, [`STATUS_KEPT`]).
    pub(crate) fn log_status(&mut self) {
        let s = self.status.trim();
        if s.is_empty() || self.status_log.front().is_some_and(|(t, _)| t == s) {
            return;
        }
        self.status_log
            .push_front((s.to_owned(), chrono::Local::now()));
        self.status_log.truncate(STATUS_KEPT);
    }

    // ---- side panel --------------------------------------------------------

    /// The side panel's tabs: (key, title). Tasks and Pipelines, then the
    /// terminal (once opened), then `right` views. Views are keyed
    /// `plugin/view`.
    pub(crate) fn side_tabs(&self) -> Vec<(String, String)> {
        let mut tabs: Vec<(String, String)> = self
            .global_views()
            .into_iter()
            .map(|(p, v, t)| (format!("{p}/{v}"), t))
            .collect();
        if self.ui.terminal_open && self.current.is_some() {
            tabs.push((TERMINAL_TAB.into(), "Terminal".into()));
        }
        tabs.extend(
            self.region_views(Region::Right)
                .into_iter()
                .map(|(p, v, t)| (format!("{p}/{v}"), t)),
        );
        tabs
    }

    /// The chosen tab (or the first).
    pub(crate) fn side_chosen(&self) -> Option<String> {
        let tabs = self.side_tabs();
        self.ui
            .side_tab
            .clone()
            .filter(|k| tabs.iter().any(|(t, _)| t == k))
            .or_else(|| tabs.first().map(|(k, _)| k.clone()))
    }

    /// The panel is open and has something to show.
    pub(crate) fn side_shown(&self) -> bool {
        self.ui.panels_open && !self.side_tabs().is_empty()
    }

    /// The terminal is the panel's shown tab.
    pub(crate) fn terminal_shown(&self) -> bool {
        self.side_shown() && self.side_chosen().as_deref() == Some(TERMINAL_TAB)
    }

    /// Shows the panel on `key`.
    pub(crate) fn show_side_tab(&mut self, key: &str) {
        self.ui.panels_open = true;
        self.ui.side_tab = Some(key.to_owned());
        self.save_ui();
    }

    /// The header's Tasks · Pipelines button: the panel on the task list,
    /// or closed if a global tab is showing.
    pub(crate) fn toggle_global(&mut self) {
        let globals: Vec<String> = self
            .global_views()
            .into_iter()
            .map(|(p, v, _)| format!("{p}/{v}"))
            .collect();
        let showing = self.side_shown() && self.side_chosen().is_some_and(|c| globals.contains(&c));
        if showing {
            self.ui.panels_open = false;
            self.save_ui();
        } else if let Some(first) = globals.first() {
            self.show_side_tab(first);
        }
    }

    /// The panel: its tabs and the chosen one's body.
    pub(crate) fn side_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let tabs = self.side_tabs();
        let chosen = self.side_chosen();
        let width = self.ui.panels_width;
        let body: AnyElement = match chosen.as_deref() {
            Some(TERMINAL_TAB) => self.terminal_view(width, window, cx),
            Some(key) => {
                let (plugin, view) = key.split_once('/').unwrap_or((key, ""));
                let global = self
                    .global_views()
                    .iter()
                    .any(|(p, v, _)| p == plugin && v == view);
                let id = if global { "global-panel" } else { "panels" };
                div()
                    .id(id)
                    .debug_selector(move || id.into())
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(self.view_body_with(plugin, view, global, cx))
                    .into_any_element()
            }
            None => div().into_any_element(),
        };
        let bar = div()
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .h(px(32.))
            .border_b_1()
            .border_color(theme::border())
            .bg(theme::surface())
            .children(tabs.iter().enumerate().map(|(i, (key, title))| {
                let on = chosen.as_deref() == Some(key.as_str());
                let key = key.clone();
                let id = format!("side-tab-{i}");
                div()
                    .id(SharedString::from(id.clone()))
                    .debug_selector(move || id)
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .text_xs()
                    .cursor_pointer()
                    .bg(if on {
                        theme::raised()
                    } else {
                        theme::surface()
                    })
                    .text_color(if on { theme::fg() } else { theme::dim() })
                    .hover(|s| s.text_color(theme::fg()))
                    .child(title.clone())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.show_side_tab(&key);
                        if key == TERMINAL_TAB {
                            this.terminal_focus.focus(window);
                            this.ensure_terminal();
                        }
                        cx.notify();
                    }))
            }))
            .child(div().flex_1())
            .child(
                icon_button("side-close", "✕", "Close the panel")
                    .debug_selector(|| "side-close".into())
                    .text_xs()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.ui.panels_open = false;
                        this.save_ui();
                        cx.notify();
                    })),
            );
        div()
            .id("side-panel")
            .debug_selector(|| "side-panel".into())
            .w(px(width))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme::bg())
            .border_l_1()
            .border_color(theme::border())
            .child(bar)
            .child(body)
            .into_any_element()
    }

    // ---- header ------------------------------------------------------------

    pub(crate) fn header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // Shown with a session even before the panel has tabs, so the
        // header doesn't shift when one arrives.
        let side_tabs = self.current.is_some() || !self.side_tabs().is_empty();
        div()
            .id("header")
            .debug_selector(|| "header".into())
            .h(px(HEADER_H))
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .border_b_1()
            .border_color(theme::border())
            .bg(theme::surface())
            .child(
                icon_button("toggle-sidebar", "☰", "Sidebar (Cmd-B)")
                    .debug_selector(|| "toggle-sidebar".into())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.ui.sidebar_open = !this.ui.sidebar_open;
                        this.save_ui();
                        cx.notify();
                    })),
            )
            .child(self.spend_chip(cx))
            .child(
                button("new-session", "+ New", theme::accent())
                    .debug_selector(|| "new-session".into())
                    .on_click(cx.listener(|this, _, window, cx| this.open_new_session(window, cx))),
            )
            .child(div().flex_1())
            .children(self.status_items(cx))
            .when_some(self.new_build.clone(), |d, (gui, daemon)| {
                d.child(
                    button("restart-new-build", "New build · Restart", theme::accent()).on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.restart_into(&gui, &daemon, window, cx)
                        }),
                    ),
                )
            })
            .children(self.global_buttons(cx))
            .when(self.current.is_some(), |d| {
                d.child(
                    icon_button("toggle-terminal", ">_", "Terminal (Cmd-J)")
                        .debug_selector(|| "toggle-terminal".into())
                        .when(self.terminal_shown(), |b| b.text_color(theme::accent()))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.toggle_terminal(window, cx)),
                        ),
                )
            })
            .when(side_tabs, |d| {
                d.child(
                    icon_button("toggle-panels", "◧", "Side panel (Cmd-Alt-B)")
                        .debug_selector(|| "toggle-panels".into())
                        .when(self.side_shown(), |b| b.text_color(theme::accent()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.ui.panels_open = !this.ui.panels_open;
                            this.save_ui();
                            cx.notify();
                        })),
                )
            })
    }

    // ---- footer and the status drawer -------------------------------------

    pub(crate) fn footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("footer")
            .debug_selector(|| "footer".into())
            .h(px(FOOTER_H))
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .border_t_1()
            .border_color(theme::border())
            .bg(theme::surface())
            .child(
                icon_button("open-settings", "⚙ Settings", "Settings (Cmd-,)")
                    .debug_selector(|| "open-settings".into())
                    .text_xs()
                    .when(self.prefs.open, |b| b.text_color(theme::accent()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.prefs.open {
                            this.close_settings(cx);
                        } else {
                            this.open_settings(cx);
                        }
                    })),
            )
            .child(
                div()
                    .id("status-text")
                    .debug_selector(|| "status-text".into())
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .justify_end()
                    .px_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::raised()))
                    .child(
                        div()
                            .text_xs()
                            .truncate()
                            .text_color(if self.connected {
                                theme::dim()
                            } else {
                                theme::red()
                            })
                            .child(self.status.clone()),
                    )
                    // Not a click outside the drawer: this toggles it.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.drawer_open = !this.drawer_open;
                        cx.notify();
                    })),
            )
            .child(self.daemon_light(cx))
    }

    /// The last status changes, newest first, sliding up from the footer.
    pub(crate) fn status_drawer(&self, p: f32, cx: &mut Context<Self>) -> AnyElement {
        const ROW: f32 = 22.;
        let height = 40. + ROW * STATUS_KEPT.min(self.status_log.len().max(1)) as f32;
        let mut list = div()
            .id("status-drawer-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col();
        if self.status_log.is_empty() {
            list = list.child(
                div()
                    .text_xs()
                    .text_color(theme::dim())
                    .child("Nothing yet."),
            );
        }
        for (i, (text, at)) in self.status_log.iter().enumerate() {
            let id = format!("status-row-{i}");
            list = list.child(
                div()
                    .id(SharedString::from(id.clone()))
                    .debug_selector(move || id)
                    .h(px(ROW))
                    .flex()
                    .items_center()
                    .gap_3()
                    .text_xs()
                    .child(
                        div()
                            .w(px(64.))
                            .flex_none()
                            .text_color(theme::dim())
                            .child(at.format("%H:%M:%S").to_string()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(if i == 0 { theme::fg() } else { theme::dim() })
                            .child(text.clone()),
                    ),
            );
        }
        let card = div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(height))
            .px_3()
            .py_2()
            .flex()
            .flex_col()
            .gap_1()
            .bg(theme::surface())
            .border_t_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex()
                    .items_center()
                    .text_xs()
                    .text_color(theme::dim())
                    .child(div().flex_1().child("Recent status"))
                    .child(
                        icon_button("status-drawer-close", "✕", "Close")
                            .text_xs()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.drawer_open = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(list);
        div()
            .id("status-drawer")
            .debug_selector(|| "status-drawer".into())
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(FOOTER_H))
            .h(px(height * p))
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(card)
            .into_any_element()
    }

    // ---- spend ---------------------------------------------------------------

    fn spend_chip(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let label = match &self.spend {
            Some(Ok(s)) => format!("{} Today", money(s.today.dollars)),
            _ => "$— Today".into(),
        };
        div()
            .id("spend-chip")
            .debug_selector(|| "spend-chip".into())
            .flex_none()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(if self.spend_open {
                theme::border()
            } else {
                theme::raised()
            })
            .text_xs()
            .cursor_pointer()
            .hover(|s| s.bg(theme::border()))
            .child(label)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                this.spend_open = !this.spend_open;
                if this.spend_open {
                    this.send(Cmd::Spend);
                }
                cx.notify();
            }))
    }

    /// The spend popup: averages, the range switch, one bar chart and the
    /// picked period's spend by model.
    pub(crate) fn spend_popup(&self, p: f32, cx: &mut Context<Self>) -> AnyElement {
        const WIDTH: f32 = 380.;
        const CHART: f32 = 110.;
        let (opacity, scale, rise) = motion::pop(p);
        // Under the chip, right of the sidebar toggle.
        let left = 44.;
        let mut card = div()
            .id("spend-popup")
            .debug_selector(|| "spend-popup".into())
            .absolute()
            .top(px(HEADER_H + 4. + rise))
            .left(px(left + WIDTH * (1. - scale) / 2.))
            .w(px(WIDTH * scale))
            .max_h(px(620.))
            .overflow_y_scroll()
            .opacity(opacity)
            .p_3()
            .rounded_lg()
            .bg(theme::raised())
            .border_1()
            .border_color(theme::border())
            .flex()
            .flex_col()
            .gap_3()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .child(div().child("Spend"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::dim())
                            .child("at API rates · all sessions · local time"),
                    ),
            );
        let s = match &self.spend {
            None => {
                return card
                    .child(div().text_xs().text_color(theme::dim()).child("loading…"))
                    .into_any_element();
            }
            Some(Err(e)) => {
                return card
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::dim())
                            .child(format!("Spend needs a newer daemon ({e}). Restart the daemon from the light in the footer.")),
                    )
                    .into_any_element();
            }
            Some(Ok(s)) => s,
        };
        let tile = |id: &'static str, label: &str, value: f64| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .flex_1()
                .p_2()
                .rounded_md()
                .bg(theme::surface())
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::dim())
                        .child(label.to_owned()),
                )
                .child(div().text_lg().child(money(value)))
        };
        card = card
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(tile("spend-avg-day", "Avg / day", s.avg_day))
                    .child(tile("spend-avg-week", "Avg / week", s.avg_week))
                    .child(tile("spend-avg-month", "Avg / month", s.avg_month)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme::dim())
                    .child(match &s.since {
                        Some(d) => format!(
                            "Averaged since {d}. Today: {} · {} tokens · {} calls.",
                            money(s.today.dollars),
                            tokens(s.today.tokens),
                            s.today.calls
                        ),
                        None => "No priced model calls in the last 90 days.".into(),
                    }),
            );
        if s.today.unpriced > 0 {
            card = card.child(
                div()
                    .id("spend-unpriced-today")
                    .debug_selector(|| "spend-unpriced-today".into())
                    .text_xs()
                    .text_color(theme::dim())
                    .child(format!(
                        "{} today: no price in the catalog (counted as $0).",
                        unpriced(s.today.unpriced).unwrap_or_default()
                    )),
            );
        }
        let switch = div()
            .flex()
            .gap_1()
            .p_px()
            .rounded_md()
            .bg(theme::surface())
            .children(
                [
                    (SpendRange::Daily, "Daily", "spend-range-daily"),
                    (SpendRange::Weekly, "Weekly", "spend-range-weekly"),
                    (SpendRange::Monthly, "Monthly", "spend-range-monthly"),
                ]
                .into_iter()
                .map(|(range, label, id)| {
                    let on = self.spend_range == range;
                    div()
                        .id(id)
                        .debug_selector(move || id.into())
                        .flex_1()
                        .flex()
                        .justify_center()
                        .py_0p5()
                        .rounded_md()
                        .text_xs()
                        .cursor_pointer()
                        .bg(if on {
                            theme::raised()
                        } else {
                            theme::surface()
                        })
                        .text_color(if on { theme::fg() } else { theme::dim() })
                        .child(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.spend_range = range;
                            this.spend_pick = None;
                            cx.notify();
                        }))
                }),
            );
        let bars: &[proto::SpendBucket] = match self.spend_range {
            SpendRange::Daily => &s.days,
            SpendRange::Weekly => &s.weeks,
            SpendRange::Monthly => &s.months,
        };
        let max = bars.iter().map(|b| b.dollars).fold(0., f64::max);
        let range_name = match self.spend_range {
            SpendRange::Daily => "daily",
            SpendRange::Weekly => "weekly",
            SpendRange::Monthly => "monthly",
        };
        // The picked bar, or the current period (the last bar).
        let picked = self
            .spend_pick
            .filter(|i| *i < bars.len())
            .unwrap_or(bars.len().saturating_sub(1));
        let chart = div()
            .id("spend-chart")
            .debug_selector(|| "spend-chart".into())
            .flex()
            .items_end()
            .gap_2()
            .h(px(CHART + 36.))
            .children(bars.iter().enumerate().map(|(i, b)| {
                let share = if max > 0. {
                    (b.dollars / max) as f32
                } else {
                    0.
                };
                let last = i == picked;
                let id = format!("spend-bar-{}-{i}", range_name);
                div()
                    .id(SharedString::from(id.clone()))
                    .debug_selector(move || id)
                    .cursor_pointer()
                    .flex_1()
                    .h_full()
                    .flex()
                    .flex_col()
                    .justify_end()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::dim())
                            .child(money(b.dollars)),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px((CHART - 18.) * share).max(px(2.)))
                            .rounded_sm()
                            .bg(if last {
                                theme::accent()
                            } else {
                                theme::border()
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if last { theme::fg() } else { theme::dim() })
                            .child(b.label.clone()),
                    )
                    .children(unpriced(b.unpriced).map(|u| {
                        let id = format!("spend-unpriced-{}-{i}", range_name);
                        div()
                            .debug_selector(move || id)
                            .text_xs()
                            .text_color(theme::dim())
                            .child(u)
                    }))
                    .tooltip({
                        let tip = crate::dialog::Tip {
                            text: format!("{} from {}", money(b.dollars), b.start).into(),
                            detail: Some(
                                format!(
                                    "{} tokens · {} calls{}",
                                    tokens(b.tokens),
                                    b.calls,
                                    unpriced(b.unpriced)
                                        .map(|u| format!(" · {u}"))
                                        .unwrap_or_default()
                                )
                                .into(),
                            ),
                        };
                        move |_, cx| cx.new(|_| tip.clone()).into()
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.spend_pick = if i == picked { None } else { Some(i) };
                        cx.notify();
                    }))
            }));
        let models = bars.get(picked).map(|b| {
            let label = if self.spend_pick.is_some_and(|i| i < bars.len()) {
                b.label.clone()
            } else {
                match self.spend_range {
                    SpendRange::Daily => "today",
                    SpendRange::Weekly => "this week",
                    SpendRange::Monthly => "this month",
                }
                .to_owned()
            };
            model_breakdown(b, &label)
        });
        card.child(switch)
            .child(chart)
            .children(models)
            .into_any_element()
    }
}

/// Each model's share of `b`: by dollars, or by tokens when the period
/// cost $0 (then evenly when it had no tokens either).
fn model_shares(b: &proto::SpendBucket) -> Vec<f32> {
    let dollars: f64 = b.models.iter().map(|m| m.dollars).sum();
    let tokens: u64 = b.models.iter().map(|m| m.tokens).sum();
    b.models
        .iter()
        .map(|m| {
            if dollars > 0. {
                (m.dollars / dollars) as f32
            } else if tokens > 0 {
                m.tokens as f32 / tokens as f32
            } else {
                1. / b.models.len() as f32
            }
        })
        .collect()
}

/// The popup's section under the chart: a stacked share bar and one row
/// per model, coloured by rank.
fn model_breakdown(b: &proto::SpendBucket, label: &str) -> AnyElement {
    let section = div()
        .id("spend-models")
        .debug_selector(|| "spend-models".into())
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_xs()
                .text_color(theme::dim())
                .child(format!("Models · {label}")),
        );
    if b.models.is_empty() {
        return section
            .child(
                div()
                    .text_xs()
                    .text_color(theme::dim())
                    .child("No model calls in this period."),
            )
            .into_any_element();
    }
    let shares = model_shares(b);
    let bar = div()
        .id("spend-models-bar")
        .debug_selector(|| "spend-models-bar".into())
        .flex()
        .w_full()
        .h(px(8.))
        .rounded_sm()
        .overflow_hidden()
        .bg(theme::surface())
        .children(shares.iter().enumerate().map(|(i, s)| {
            let id = format!("spend-model-seg-{i}");
            div()
                .debug_selector(move || id)
                .flex_none()
                .h_full()
                .w(gpui::relative(*s))
                .bg(theme::series(i))
        }));
    let rows = b.models.iter().zip(&shares).enumerate().map(|(i, (m, s))| {
        let id = format!("spend-model-{i}");
        let tip = crate::dialog::Tip {
            text: m.model.clone().into(),
            detail: Some(
                format!(
                    "{} · {} tokens · {} calls",
                    m.provider,
                    tokens(m.tokens),
                    m.calls
                )
                .into(),
            ),
        };
        div()
            .id(SharedString::from(id.clone()))
            .debug_selector(move || id)
            .flex()
            .items_center()
            .gap_2()
            .text_xs()
            .child(div().size(px(8.)).rounded_full().bg(theme::series(i)))
            .child(div().flex_1().truncate().child(m.model.clone()))
            .child(
                div()
                    .text_color(theme::dim())
                    .child(format!("{:.0}%", s * 100.)),
            )
            .child(
                div()
                    .w(px(56.))
                    .flex()
                    .justify_end()
                    .child(money(m.dollars)),
            )
            .tooltip(move |_, cx| cx.new(|_| tip.clone()).into())
    });
    section.child(bar).children(rows).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_and_tokens_read_short() {
        assert_eq!(money(0.), "$0.00");
        assert_eq!(money(12.345), "$12.35");
        assert_eq!(money(12_345.), "$12.3k");
        assert_eq!(tokens(950), "950");
        assert_eq!(tokens(12_300), "12.3k");
        assert_eq!(tokens(4_100_000), "4.1M");
    }

    #[test]
    fn spend_unpriced_shows_only_when_some_calls_have_no_price() {
        assert_eq!(unpriced(0), None);
        assert_eq!(unpriced(3).as_deref(), Some("3 unpriced"));
    }
}
