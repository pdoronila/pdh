//! The conversation: your messages, the model's answers as markdown,
//! collapsible thinking and tool calls, and a footer per turn. Follows the
//! newest output unless you scroll up ("Jump to latest" brings it back).

use gpui::{AnyElement, ClipboardItem, Context, SharedString, div, prelude::*, px};
use pdh_client::{Item, ToolCall, Turn, TurnStatus};

use pdh_client::app::Intent;

use crate::markdown;
use crate::theme;
use crate::window::{Root, button};

impl Root {
    /// Above the composer while a turn runs or messages wait: how Enter
    /// and Cmd-Enter send, and each queued message with Steer now / Send
    /// and ✕ (ADR 0021).
    pub(crate) fn queue_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.current.clone()?;
        let queued = self
            .transcript()
            .map(|t| t.queued.clone())
            .unwrap_or_default();
        let running = self.running();
        if !running && queued.is_empty() {
            return None;
        }
        let mut col = div().mx_3().mb_1().flex().flex_col().gap_1();
        if running {
            col = col.child(
                div()
                    .id("queue-hint")
                    .debug_selector(|| "queue-hint".into())
                    .text_xs()
                    .text_color(theme::dim())
                    .child("Enter steers this turn · Cmd-Enter queues for the next · Esc stops"),
            );
        }
        for (i, (id, text)) in queued.into_iter().enumerate() {
            let one_line: String = text
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(120)
                .collect();
            let (send_id, drop_id) = (id.clone(), id.clone());
            let (s1, s2) = (session.clone(), session.clone());
            col = col.child(
                div()
                    .id(SharedString::from(format!("queued-{i}")))
                    .debug_selector(move || format!("queued-{i}"))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(theme::surface())
                    .border_1()
                    .border_color(theme::border())
                    .child(div().text_xs().text_color(theme::dim()).child("queued"))
                    .child(div().flex_1().min_w_0().truncate().child(one_line))
                    .child(
                        button(
                            &format!("queued-send-{i}"),
                            if running { "Steer now" } else { "Send" },
                            theme::accent(),
                        )
                        .debug_selector(move || format!("queued-send-{i}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.intent(
                                Intent::Unqueue {
                                    session: s1.clone(),
                                    id: send_id.clone(),
                                    send: true,
                                },
                                cx,
                            );
                            cx.notify();
                        })),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("queued-drop-{i}")))
                            .debug_selector(move || format!("queued-drop-{i}"))
                            .text_color(theme::dim())
                            .cursor_pointer()
                            .child("✕")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.intent(
                                    Intent::Unqueue {
                                        session: s2.clone(),
                                        id: drop_id.clone(),
                                        send: false,
                                    },
                                    cx,
                                );
                                cx.notify();
                            })),
                    ),
            );
        }
        Some(col.into_any_element())
    }

    pub(crate) fn transcript_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut col = div()
            .id("transcript")
            .debug_selector(|| "transcript".into())
            .track_scroll(&self.scroll)
            .size_full()
            .overflow_y_scroll()
            .px_6()
            .py_4()
            .flex()
            .flex_col()
            .gap_3()
            .on_scroll_wheel(cx.listener(|this, e: &gpui::ScrollWheelEvent, _, cx| {
                // Your own scrolling wins over a handed-over position.
                this.pending_scroll = None;
                // Scrolling up stops following; reaching the end resumes it.
                if e.delta.pixel_delta(px(16.)).y > px(0.) {
                    this.follow = false;
                    cx.notify();
                }
            }));
        match self.transcript() {
            None => {
                col = col.child(empty_state(self.current.is_some(), cx));
            }
            Some(t) => {
                if let Some(from) = &t.forked_from {
                    col = col.child(
                        div()
                            .text_xs()
                            .text_color(theme::dim())
                            .child(format!("Forked from {}", pdh_client::sessions::short(from))),
                    );
                }
                let turns: Vec<&Turn> = t.turns.iter().filter(|t| t.number > 0).collect();
                if turns.is_empty() {
                    col = col.child(
                        div()
                            .text_color(theme::dim())
                            .child("Send a message to start."),
                    );
                }
                let budget = self
                    .current
                    .as_ref()
                    .and_then(|id| self.shown_steps.get(id))
                    .copied()
                    .unwrap_or(WINDOW);
                let (from, skip, hidden) = window(&turns, budget);
                if hidden > 0 {
                    col = col.child(self.show_earlier(hidden, budget, cx));
                }
                for (i, turn) in turns.iter().enumerate().skip(from) {
                    let skip = if i == from { skip } else { 0 };
                    col = col.child(self.turn_view(turn, skip, cx));
                }
            }
        }
        div()
            .relative()
            .size_full()
            .flex_1()
            .min_h_0()
            .child(col)
            .when(!self.follow, |d| {
                d.child(
                    div()
                        .absolute()
                        .bottom(px(12.))
                        .w_full()
                        .flex()
                        .justify_center()
                        .child(
                            button("jump", "↓ Jump to latest", theme::accent())
                                .bg(theme::surface())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.follow = true;
                                    this.scroll.scroll_to_bottom();
                                    cx.notify();
                                })),
                        ),
                )
            })
    }

    /// The row above a windowed chat: how much is not drawn, and a button
    /// that draws [`WINDOW`] more.
    fn show_earlier(&self, hidden: usize, budget: usize, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .justify_center()
            .child(
                button(
                    "show-earlier",
                    &format!("Show earlier ({hidden} more steps)"),
                    theme::accent(),
                )
                .debug_selector(|| "show-earlier".into())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(id) = this.current.clone() {
                        this.shown_steps.insert(id, budget + WINDOW);
                        this.follow = false;
                        cx.notify();
                    }
                })),
            )
            .into_any_element()
    }

    /// One turn; `skip` of its first items are not drawn (a note says so).
    fn turn_view(&self, turn: &Turn, skip: usize, cx: &mut Context<Self>) -> AnyElement {
        let key = format!("{}-{}", self.current.as_deref().unwrap_or(""), turn.number);
        let user = turn.user.clone();
        // A delegated session's answer handed back to the main session
        // (ADR 0023): from that session, not from you.
        let handed_back = user.starts_with("↩ [Session ");
        let mut col = div().flex().flex_col().gap_2().child(
            // A column, not a row: in a row the bubble's height comes from its
            // text unwrapped, and the wrapped lines spill over what follows.
            div()
                .flex()
                .flex_col()
                .when(!handed_back, |d| d.items_end())
                .child(
                    div()
                        .id(SharedString::from(format!("user-{key}")))
                        .debug_selector({
                            let k = key.clone();
                            move || format!("user-{k}")
                        })
                        .max_w(px(720.))
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(theme::raised())
                        .when(handed_back, |d| {
                            d.border_l_2().border_color(theme::accent())
                        })
                        .flex()
                        .flex_col()
                        .gap_1()
                        .when(handed_back, |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .text_color(theme::accent())
                                    .child("↩ from a session"),
                            )
                        })
                        .child(match user.strip_prefix("↩ ").filter(|_| handed_back) {
                            // An agent's answer: Markdown, like the agent's own.
                            Some(rest) => markdown::render(rest, &format!("handed-{key}")),
                            None => div().w_full().child(user.clone()).into_any_element(),
                        })
                        .when(turn.images > 0, |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .text_color(theme::dim())
                                    .child(format!("🖼 {} image(s)", turn.images)),
                            )
                        })
                        .child(copy_link(&format!("copy-user-{key}"), user)),
                ),
        );
        if skip > 0 {
            col = col.child(
                div()
                    .debug_selector(|| "steps-hidden".into())
                    .text_xs()
                    .text_color(theme::dim())
                    .child(format!("{skip} earlier steps of this turn are not shown")),
            );
        }
        for (i, item) in turn.items.iter().enumerate().skip(skip) {
            let item_key = format!("{key}-{i}");
            col = match item {
                Item::Text {
                    text,
                    thinking,
                    streaming,
                    ..
                } => {
                    let mut el = div().flex().flex_col().gap_1();
                    if !thinking.is_empty() {
                        el = el.child(self.thinking_view(thinking, &item_key, cx));
                    }
                    if !text.is_empty() {
                        el = el.child(markdown::render(text, &item_key));
                    }
                    if *streaming {
                        el = el.child(div().text_color(theme::accent()).child("▍"));
                    } else if !text.is_empty() {
                        el = el.child(copy_link(&format!("copy-{item_key}"), text.clone()));
                    }
                    col.child(el)
                }
                Item::Tool(call) => col.child(self.tool_view(call, cx)),
                Item::Note(n) => {
                    col.child(div().text_xs().text_color(theme::dim()).child(n.clone()))
                }
                // Codemax (ADR 0029): a rule with the handback, delegation
                // or verdict on it.
                Item::Codemax(text) => col.child(
                    div()
                        .id(SharedString::from(format!("codemax-{item_key}")))
                        .debug_selector({
                            let k = item_key.clone();
                            move || format!("codemax-{k}")
                        })
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .text_color(theme::yellow())
                        .child(div().h(px(1.)).w(px(24.)).flex_none().bg(theme::border()))
                        .child(div().flex_none().max_w(px(720.)).child(text.clone()))
                        .child(div().h(px(1.)).flex_1().bg(theme::border())),
                ),
                // Sent while the turn ran: your message, marked as a steer.
                Item::Steer(text) => col.child(
                    div().flex().flex_col().items_end().child(
                        div()
                            .id(SharedString::from(format!("steer-{item_key}")))
                            .debug_selector({
                                let k = item_key.clone();
                                move || format!("steer-{k}")
                            })
                            .max_w(px(720.))
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .bg(theme::raised())
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::dim())
                                    .child("↪ sent while it worked"),
                            )
                            .child(div().w_full().child(text.clone())),
                    ),
                ),
            };
        }
        let took = turn
            .finished
            .map(|f| (f - turn.started).num_seconds())
            .map(|s| {
                if s >= 60 {
                    format!(" · {}m {}s", s / 60, s % 60)
                } else {
                    format!(" · {s}s")
                }
            })
            .unwrap_or_default();
        // Something always moves while the turn runs: a running tool and
        // streaming text show their own marks, anything else this line.
        let moving = match turn.items.last() {
            Some(Item::Tool(c)) => c.status.is_none(),
            Some(Item::Text { streaming, .. }) => *streaming,
            _ => false,
        };
        if turn.status == TurnStatus::Running && !moving {
            let secs = (chrono::Utc::now() - turn.started).num_seconds();
            col = col.child(
                div()
                    .id(SharedString::from(format!("working-{key}")))
                    .debug_selector(|| "turn-working".into())
                    .text_xs()
                    .font_family("Menlo")
                    .text_color(theme::dim())
                    .child(format!(
                        "working {} {}",
                        crate::activity::dots(),
                        crate::activity::elapsed(secs)
                    )),
            );
        }
        let footer = match &turn.status {
            TurnStatus::Running => None,
            TurnStatus::Finished => Some((format!("turn {}{took}", turn.number), theme::dim())),
            TurnStatus::Incomplete(message) => Some((
                format!("turn {} incomplete{took}: {message}", turn.number),
                theme::yellow(),
            )),
            TurnStatus::Failed(e) => Some((
                format!("turn {} failed{took}: {e}", turn.number),
                theme::red(),
            )),
            TurnStatus::Cancelled => Some((
                format!("turn {} stopped{took}", turn.number),
                theme::yellow(),
            )),
        };
        if let Some((text, color)) = footer {
            col = col.child(div().text_xs().text_color(color).child(text));
        }
        col.into_any_element()
    }

    fn thinking_view(&self, thinking: &str, key: &str, cx: &mut Context<Self>) -> AnyElement {
        let id = format!("thinking-{key}");
        let open = self.expanded.contains(&id);
        let toggle = id.clone();
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(SharedString::from(id))
                    .text_xs()
                    .text_color(theme::dim())
                    .cursor_pointer()
                    .child(if open { "▾ Thinking" } else { "▸ Thinking" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.expanded.remove(&toggle) {
                            this.expanded.insert(toggle.clone());
                        }
                        cx.notify();
                    })),
            )
            .when(open, |d| {
                d.child(
                    div()
                        .pl_3()
                        .border_l_2()
                        .border_color(theme::border())
                        .text_xs()
                        .text_color(theme::dim())
                        .italic()
                        .child(thinking.to_owned()),
                )
            })
            .into_any_element()
    }

    fn tool_view(&self, call: &ToolCall, cx: &mut Context<Self>) -> AnyElement {
        let open = self.expanded.contains(&call.call_id);
        let (mark, color) = match call.status.as_deref() {
            None if call.approval.as_ref().is_some_and(|a| a.approved.is_none()) => {
                ("?", theme::yellow())
            }
            None => (crate::activity::dots(), theme::accent()),
            Some("ok") => ("✓", theme::green()),
            Some("cancelled") => ("⊘", theme::yellow()),
            Some(_) => ("✗", theme::red()),
        };
        let took = call.duration_ms().map(short_ms).unwrap_or_default();
        let hooks = call.hooks_ms.map(|ms| format!("hooks {}", short_ms(ms)));
        let id = call.call_id.clone();
        let script = call.script();
        let summary = if script.is_some() {
            call.calls_label()
        } else {
            call.summary()
        };
        let selector = format!("call-{id}");
        let mut el = div()
            .flex()
            .flex_col()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_color(theme::border())
            .child(
                div()
                    .id(SharedString::from(format!("call-{id}")))
                    .debug_selector(move || selector)
                    .flex()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::surface()))
                    .child(
                        div()
                            .text_color(theme::dim())
                            .child(if open { "▾" } else { "▸" }),
                    )
                    .child(div().text_color(theme::purple()).child(call.name.clone()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme::dim())
                            .when(script.is_some(), |d| {
                                let selector = format!("calls-{id}");
                                d.debug_selector(move || selector)
                            })
                            .child(summary),
                    )
                    .child(div().text_xs().text_color(theme::dim()).child(took))
                    .children(hooks.map(|hooks| {
                        let selector = format!("hooks-{id}");
                        div()
                            .debug_selector(move || selector)
                            .text_xs()
                            .text_color(theme::dim())
                            .child(hooks)
                    }))
                    .child(div().font_family("Menlo").text_color(color).child(mark))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.expanded.remove(&id) {
                            this.expanded.insert(id.clone());
                        }
                        cx.notify();
                    })),
            );
        if let Some(live) = self.live_output(call) {
            el = el.child(live);
        }
        if open {
            let mut body = div().px_2().pb_2().flex().flex_col().gap_2();
            if let Some((decision, reason)) = &call.policy {
                body = body.child(div().text_xs().text_color(theme::dim()).child(format!(
                    "policy: {decision}{}",
                    reason.as_deref().map(|r| format!(" — {r}")).unwrap_or_default()
                )));
            }
            match script {
                // A script call: its script, then each call it made
                // (indented, each one collapsible), then its result.
                Some(script) => {
                    body = body.child(markdown::code_block(
                        "js",
                        script,
                        &format!("in-{}", call.call_id),
                    ));
                    if !call.children.is_empty() {
                        body = body.child(
                            div()
                                .pl_4()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .children(call.children.iter().map(|c| self.tool_view(c, cx))),
                        );
                    }
                }
                None => {
                    let input = serde_json::to_string_pretty(&call.input).unwrap_or_default();
                    body = body.child(markdown::code_block_as(
                        "input",
                        "json",
                        &input,
                        &format!("in-{}", call.call_id),
                    ));
                }
            }
            let output = if call.output.is_empty() {
                match &call.result {
                    serde_json::Value::Null => String::new(),
                    serde_json::Value::String(s) => s.clone(),
                    v => serde_json::to_string_pretty(v).unwrap_or_default(),
                }
            } else {
                crate::panels::strip_ansi(&call.output)
            };
            if !output.is_empty() {
                let shown = tail(&output, 20_000);
                body = body.child(markdown::code_block_as(
                    "output",
                    pdh_client::highlight::guess(&shown),
                    &shown,
                    &format!("out-{}", call.call_id),
                ));
            }
            el = el.child(body);
        }
        el.into_any_element()
    }
}

impl Root {
    /// Under a running call, even collapsed: the newest lines of its
    /// streamed output, 5 lines high, following the end unless you scroll
    /// up in it. Gone (and its scroll handle with it) once the call ends.
    fn live_output(&self, call: &ToolCall) -> Option<AnyElement> {
        let waiting = call.approval.as_ref().is_some_and(|a| a.approved.is_none());
        if call.status.is_some() || waiting || call.output.is_empty() {
            self.live_scroll.borrow_mut().remove(&call.call_id);
            return None;
        }
        const LINE: f32 = 16.;
        let text = crate::panels::strip_ansi(crate::activity::tail(
            crate::activity::tail_bytes(&call.output, 64 * 1024),
            200,
        ));
        let lines: Vec<String> = crate::activity::last_lines(&text, 200)
            .into_iter()
            .map(str::to_owned)
            .collect();
        let scroll = self
            .live_scroll
            .borrow_mut()
            .entry(call.call_id.clone())
            .or_default()
            .clone();
        if crate::window::at_bottom(&scroll) {
            scroll.scroll_to_bottom();
        }
        let id = format!("live-{}", call.call_id);
        Some(
            div()
                .id(SharedString::from(id.clone()))
                .debug_selector(move || id.clone())
                .track_scroll(&scroll)
                .overflow_y_scroll()
                .mx_2()
                .mb_2()
                .px_2()
                .py_1()
                .h(px(LINE * 5. + 8.))
                .rounded_md()
                .bg(theme::code_bg())
                .font_family("Menlo")
                .text_xs()
                .line_height(px(LINE))
                .text_color(theme::dim())
                .flex()
                .flex_col()
                .children(
                    lines
                        .into_iter()
                        .map(|l| div().flex_none().h(px(LINE)).truncate().child(l)),
                )
                .into_any_element(),
        )
    }
}

/// Steps a chat draws at first, and how many more each "Show earlier"
/// adds (ADR 0036): laying out every step of a long session took most of a
/// frame, and the chat lays out again with each streamed event.
pub(crate) const WINDOW: usize = 80;

/// Which of `turns` to draw within `budget` steps (a turn's message and
/// each of its items is one), newest first: the first turn drawn, how many
/// of its items to skip, and how many steps are not drawn.
pub(crate) fn window(turns: &[&Turn], budget: usize) -> (usize, usize, usize) {
    let cost = |t: &Turn| 1 + t.items.len();
    let total: usize = turns.iter().map(|t| cost(t)).sum();
    if total <= budget {
        return (0, 0, 0);
    }
    let mut left = budget;
    for (i, turn) in turns.iter().enumerate().rev() {
        let c = cost(turn);
        if c > left {
            // This turn is cut: its message and its newest items (at least
            // one, so the newest turn always shows something).
            let items = left
                .saturating_sub(1)
                .max(usize::from(i + 1 == turns.len()));
            let skip = turn.items.len().saturating_sub(items);
            let drawn = budget - left + 1 + (turn.items.len() - skip);
            return (i, skip, total.saturating_sub(drawn));
        }
        left -= c;
    }
    (0, 0, 0)
}

fn empty_state(has_session: bool, cx: &mut Context<Root>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap_3()
        .pt(px(120.))
        .text_color(theme::dim())
        .child(div().text_lg().child(if has_session {
            "Loading the session…"
        } else {
            "Start a session"
        }))
        .when(!has_session, |d| {
            d.child("Pick a workspace and a profile, then type your first message.")
                .child(
                    button("empty-new", "+ New session (Cmd-N)", theme::accent()).on_click(
                        cx.listener(|this, _, window, cx| this.open_new_session(window, cx)),
                    ),
                )
        })
        .into_any_element()
}

fn copy_link(id: &str, text: String) -> impl IntoElement {
    div()
        .id(SharedString::from(id.to_owned()))
        .text_xs()
        .text_color(theme::dim())
        .cursor_pointer()
        .hover(|s| s.text_color(theme::fg()))
        .child("Copy")
        .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(text.clone())))
}

/// `850ms`, `2.5s`: a tool call's duration (or its hooks') in its row.
pub(crate) fn short_ms(ms: i64) -> String {
    if ms >= 1000 {
        format!("{:.1}s", ms as f64 / 1000.)
    } else {
        format!("{ms}ms")
    }
}

/// The last `max` bytes of `s` (on a char boundary), marked when cut.
fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("… ({} bytes above)\n{}", start, &s[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(number: usize, items: usize) -> Turn {
        Turn {
            number,
            user: String::new(),
            images: 0,
            items: (0..items).map(|i| Item::Note(i.to_string())).collect(),
            status: TurnStatus::Finished,
            started: chrono::Utc::now(),
            finished: None,
            seq: 0,
        }
    }

    #[test]
    fn the_window_keeps_the_newest_steps() {
        let turns = [turn(1, 9), turn(2, 4), turn(3, 4)];
        let refs: Vec<&Turn> = turns.iter().collect();
        // 20 steps in all: everything fits in 20.
        assert_eq!(window(&refs, 20), (0, 0, 0));
        // 12: the last two turns (10) and turn 1's message and newest item.
        assert_eq!(window(&refs, 12), (0, 8, 8));
        // 3: the newest turn's message and its two newest items.
        assert_eq!(window(&refs, 3), (2, 2, 17));
        // 1: the newest turn still shows one item.
        assert_eq!(window(&refs, 1), (2, 3, 18));
    }
}
