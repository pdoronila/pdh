//! The window: sessions, transcript, approvals, composer, and UI plugin
//! panels drawn from the same view trees as the TUI.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use gpui::{
    AnyElement, App, Application, Bounds, Context, FocusHandle, Hsla, KeyDownEvent, SharedString,
    Window, WindowBounds, WindowOptions, div, prelude::*, px, rgb, size,
};
use pdh_client::pdh_protocol::view::Node;
use pdh_client::pdh_protocol::{self as proto};
use pdh_client::view_model::{self, Action, Block};
use pdh_client::{Endpoint, Item, ToolCall, Transcript, TurnStatus};
use tokio::sync::mpsc;

use crate::bridge::{self, Cmd, Update};

fn bg() -> Hsla {
    rgb(0x1e1f22).into()
}
fn surface() -> Hsla {
    rgb(0x2b2d31).into()
}
fn fg() -> Hsla {
    rgb(0xdcdfe4).into()
}
fn dim() -> Hsla {
    rgb(0x8a8f98).into()
}
fn accent() -> Hsla {
    rgb(0x56b6c2).into()
}
fn green() -> Hsla {
    rgb(0x98c379).into()
}
fn red() -> Hsla {
    rgb(0xe06c75).into()
}
fn yellow() -> Hsla {
    rgb(0xe5c07b).into()
}

pub fn run() {
    let home = std::env::var_os("PDH_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".pdh")))
        .unwrap_or_else(|| PathBuf::from(".pdh"));
    let mut endpoint = Endpoint::new(home, "pdh-gui");
    endpoint.pdh_bin = std::env::var_os("PDH_BIN").map(PathBuf::from).or_else(|| {
        std::env::current_exe()
            .ok()
            .map(|e| e.with_file_name("pdh"))
            .filter(|p| p.is_file())
    });
    let (cmds, updates) = bridge::start(endpoint);
    Application::new().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| Root::new(cmds, updates, window, cx)),
        );
        if let Err(e) = opened {
            eprintln!("could not open a window: {e}");
            cx.quit();
            return;
        }
        cx.on_window_closed(|cx| cx.quit()).detach();
        cx.activate(true);
    });
}

pub struct Root {
    cmds: mpsc::UnboundedSender<Cmd>,
    sessions: Vec<proto::SessionInfo>,
    transcripts: HashMap<String, Transcript>,
    current: Option<String>,
    composer: String,
    status: String,
    connected: bool,
    expanded: BTreeSet<String>,
    focus: FocusHandle,
}

impl Root {
    fn new(
        cmds: mpsc::UnboundedSender<Cmd>,
        mut updates: mpsc::UnboundedReceiver<Update>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.spawn(async move |this, cx| {
            while let Some(update) = updates.recv().await {
                let alive = this.update(cx, |this, cx| {
                    this.apply(update);
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        let focus = cx.focus_handle();
        focus.focus(window);
        Self {
            cmds,
            sessions: Vec::new(),
            transcripts: HashMap::new(),
            current: None,
            composer: String::new(),
            status: "connecting to the daemon…".into(),
            connected: false,
            expanded: BTreeSet::new(),
            focus,
        }
    }

    /// For tests: a window with no daemon.
    #[cfg(test)]
    pub fn detached(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (cmds, _rx) = mpsc::unbounded_channel();
        let (_tx, updates) = mpsc::unbounded_channel();
        Self::new(cmds, updates, window, cx)
    }

    pub fn apply(&mut self, update: Update) {
        match update {
            Update::Connected(version) => {
                self.connected = true;
                self.status = format!("connected to daemon {version}");
            }
            Update::Disconnected(why) => {
                self.connected = false;
                self.status = why;
            }
            Update::Sessions(list) => {
                if self.current.is_none() {
                    self.current = list
                        .iter()
                        .find(|s| s.state != proto::SessionState::Stopped)
                        .map(|s| s.session_id.clone());
                }
                self.sessions = list;
            }
            Update::Event(session, event) => {
                self.transcripts.entry(session).or_default().apply(&event);
            }
            Update::Created(id) => {
                self.current = Some(id);
                self.status = "session started".into();
            }
            Update::Status(s) => self.status = s,
        }
    }

    fn transcript(&self) -> Option<&Transcript> {
        self.transcripts.get(self.current.as_deref()?)
    }

    fn send(&self, cmd: Cmd) {
        let _ = self.cmds.send(cmd);
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let k = &event.keystroke;
        if k.modifiers.platform || k.modifiers.control {
            if k.modifiers.control
                && k.key == "c"
                && let Some(id) = self.current.clone()
            {
                self.send(Cmd::Cancel(id));
            }
            return;
        }
        match k.key.as_str() {
            "enter" if k.modifiers.shift => self.composer.push('\n'),
            "enter" => self.submit(),
            "backspace" => {
                self.composer.pop();
            }
            "escape" => self.composer.clear(),
            _ => {
                if let Some(ch) = &k.key_char {
                    self.composer.push_str(ch);
                }
            }
        }
        cx.notify();
    }

    fn submit(&mut self) {
        let text = self.composer.trim().to_owned();
        if text.is_empty() {
            return;
        }
        match self.current.clone() {
            Some(session) => {
                self.send(Cmd::Submit { session, text });
                self.composer.clear();
            }
            None => {
                // No session yet: start one with the mock profile in the cwd,
                // a sensible default for trying the client.
                let cwd = std::env::current_dir().unwrap_or_default();
                let profile = std::env::var_os("PDH_PROFILE")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| cwd.join("profiles/minimal.toml"));
                self.send(Cmd::Create {
                    profile,
                    workspace: cwd,
                });
                self.status = "starting a session; send again once it is up".into();
            }
        }
    }

    fn run_action(&mut self, action: &Action) {
        if let Some(session) = self.current.clone() {
            self.status = format!("{} → {}", action.label, action.command);
            self.send(Cmd::UiCommand {
                session,
                plugin: action.plugin.clone(),
                command: action.command.clone(),
                args: action.args.clone(),
            });
        }
    }
}

impl Render for Root {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .bg(bg())
            .text_color(fg())
            .text_sm()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, _w, cx| this.on_key(e, cx)))
            .child(self.sidebar(cx))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .child(
                        div()
                            .px_3()
                            .py_2()
                            .text_color(if self.connected { dim() } else { red() })
                            .child(self.status.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .min_h_0()
                            .child(self.transcript_view(cx))
                            .child(self.panels_view(cx)),
                    )
                    .children(self.approval_bar(cx))
                    .child(self.composer_view()),
            )
    }
}

impl Root {
    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list = div()
            .w(px(240.))
            .h_full()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .bg(surface())
            .child(div().text_color(accent()).pb_2().child("Sessions"));
        for s in &self.sessions {
            let id = s.session_id.clone();
            let (mark, color) = match s.state {
                proto::SessionState::Running => ("●", green()),
                proto::SessionState::Waiting => ("?", yellow()),
                proto::SessionState::Idle => ("○", accent()),
                proto::SessionState::Stopped => ("·", dim()),
            };
            let current = self.current.as_deref() == Some(id.as_str());
            let title = s.title.clone().unwrap_or_else(|| "(new session)".into());
            list = list.child(
                div()
                    .id(SharedString::from(format!("session-{id}")))
                    .flex()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .when(current, |d| d.bg(bg()))
                    .child(div().text_color(color).child(mark))
                    .child(div().truncate().child(title))
                    .on_click(cx.listener(move |this, _e, _w, cx| {
                        this.current = Some(id.clone());
                        this.send(Cmd::Attach(id.clone()));
                        cx.notify();
                    })),
            );
        }
        list
    }

    fn transcript_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut col = div()
            .id("transcript")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .p_3()
            .flex()
            .flex_col()
            .gap_2();
        let Some(t) = self.transcript() else {
            return col.child(div().text_color(dim()).child(
                "No session. Start one with `pdh tui` or type a message to start one here.",
            ));
        };
        for turn in t.turns.iter().filter(|t| t.number > 0) {
            col = col.child(div().text_color(accent()).child(format!("› {}", turn.user)));
            for item in &turn.items {
                col = match item {
                    Item::Text {
                        text, streaming, ..
                    } => col
                        .child(div().child(format!("{text}{}", if *streaming { "▍" } else { "" }))),
                    Item::Tool(call) => col.child(self.tool_view(call, cx)),
                    Item::Note(n) => col.child(div().text_color(dim()).child(n.clone())),
                };
            }
            let footer = match &turn.status {
                TurnStatus::Running => None,
                TurnStatus::Finished => Some((format!("── turn {} ──", turn.number), dim())),
                TurnStatus::Failed(e) => {
                    Some((format!("── turn {} failed: {e} ──", turn.number), red()))
                }
                TurnStatus::Cancelled => {
                    Some((format!("── turn {} cancelled ──", turn.number), yellow()))
                }
            };
            if let Some((text, color)) = footer {
                col = col.child(div().text_color(color).child(text));
            }
        }
        col
    }

    fn tool_view(&self, call: &ToolCall, cx: &mut Context<Self>) -> AnyElement {
        let open = self.expanded.contains(&call.call_id);
        let (mark, color) = match call.status.as_deref() {
            None if call.approval.as_ref().is_some_and(|a| a.approved.is_none()) => ("?", yellow()),
            None => ("…", accent()),
            Some("ok") => ("✓", green()),
            Some("cancelled") => ("⊘", yellow()),
            Some(_) => ("✗", red()),
        };
        let id = call.call_id.clone();
        let mut el = div()
            .flex()
            .flex_col()
            .pl_2()
            .border_l_1()
            .border_color(surface())
            .child(
                div()
                    .id(SharedString::from(format!("call-{id}")))
                    .flex()
                    .gap_2()
                    .child(div().text_color(dim()).child(if open { "▾" } else { "▸" }))
                    .child(div().text_color(rgb(0xc678dd)).child(call.name.clone()))
                    .child(div().truncate().child(call.summary()))
                    .child(div().text_color(color).child(mark))
                    .on_click(cx.listener(move |this, _e, _w, cx| {
                        if !this.expanded.remove(&id) {
                            this.expanded.insert(id.clone());
                        }
                        cx.notify();
                    })),
            );
        if open {
            if let Some((decision, reason)) = &call.policy {
                el = el.child(div().text_color(dim()).child(format!(
                    "policy: {decision}{}",
                    reason.as_deref().map(|r| format!(" — {r}")).unwrap_or_default()
                )));
            }
            let output = if call.output.is_empty() {
                match &call.result {
                    serde_json::Value::Null => String::new(),
                    serde_json::Value::String(s) => s.clone(),
                    v => serde_json::to_string_pretty(v).unwrap_or_default(),
                }
            } else {
                strip_ansi(&call.output)
            };
            if !output.is_empty() {
                el = el.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .bg(surface())
                        .font_family("Menlo")
                        .text_xs()
                        .child(output),
                );
            }
        }
        el.into_any_element()
    }

    fn approval_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.current.clone()?;
        let a = self.transcript()?.pending.values().next()?.clone();
        let (yes, no) = (a.call_id.clone(), a.call_id.clone());
        let (s1, s2) = (session.clone(), session);
        Some(
            div()
                .mx_3()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(yellow())
                .flex()
                .flex_col()
                .gap_2()
                .child(format!("Approve {} {}?", a.name, a.input))
                .children(
                    a.reason
                        .clone()
                        .map(|r| div().text_color(dim()).child(format!("policy: {r}"))),
                )
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(button("approve", "Approve", green()).on_click(cx.listener(
                            move |this, _e, _w, _cx| {
                                this.send(Cmd::Approve {
                                    session: s1.clone(),
                                    call_id: yes.clone(),
                                    approved: true,
                                })
                            },
                        )))
                        .child(button("deny", "Deny", red()).on_click(cx.listener(
                            move |this, _e, _w, _cx| {
                                this.send(Cmd::Approve {
                                    session: s2.clone(),
                                    call_id: no.clone(),
                                    approved: false,
                                })
                            },
                        ))),
                )
                .into_any_element(),
        )
    }

    fn composer_view(&self) -> impl IntoElement {
        let empty = self.composer.is_empty();
        div()
            .m_3()
            .p_3()
            .rounded_md()
            .bg(surface())
            .min_h(px(48.))
            .text_color(if empty { dim() } else { fg() })
            .child(if empty {
                "Type a message · Enter send · Shift-Enter newline · Ctrl-C cancel".to_owned()
            } else {
                format!("{}▍", self.composer)
            })
    }

    fn panels_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut col = div()
            .id("panels")
            .w(px(380.))
            .h_full()
            .overflow_y_scroll()
            .p_3()
            .flex()
            .flex_col()
            .gap_3()
            .border_l_1()
            .border_color(surface());
        let Some(t) = self.transcript() else {
            return col;
        };
        let actions = view_model::actions(&t.views);
        let mut index = 0usize;
        for v in view_model::views(&t.views) {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(dim())
                    .child(format!("{} · {}", v.plugin, v.view)),
            );
            col = col.child(render_node(v.tree, &actions, &mut index, cx));
        }
        col
    }
}

fn button(id: &str, label: &str, color: Hsla) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(id.to_owned()))
        .px_3()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(color)
        .text_color(color)
        .child(label.to_owned())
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
                .bg(surface());
            if !title.is_empty() {
                el = el.child(div().text_color(accent()).child(title.clone()));
            }
            for b in view_model::blocks(children) {
                el = match b {
                    Block::Stats(row) => el.child(div().flex().flex_wrap().gap_2().children(
                        row.into_iter().map(|(label, value)| {
                            div()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .bg(bg())
                                .flex()
                                .flex_col()
                                .child(div().text_xs().text_color(dim()).child(label.to_owned()))
                                .child(div().child(value.to_owned()))
                        }),
                    )),
                    Block::Node(c) => el.child(render_node(c, actions, index, cx)),
                };
            }
            el.into_any_element()
        }
        Node::Text { text } | Node::Markdown { text } => {
            div().child(text.clone()).into_any_element()
        }
        Node::Stat { label, value } => div()
            .flex()
            .gap_2()
            .child(div().text_color(dim()).child(label.clone()))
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
                        .map(|c| div().w(px(72.)).truncate().child(c.clone())),
                )
            };
            div()
                .flex()
                .flex_col()
                .text_xs()
                .child(row(columns, accent()))
                .children(rows.iter().map(|r| row(r, fg())))
                .into_any_element()
        }
        Node::Diff { text } => div()
            .flex()
            .flex_col()
            .font_family("Menlo")
            .text_xs()
            .children(text.lines().map(|l| {
                let color = if l.starts_with('+') {
                    green()
                } else if l.starts_with('-') {
                    red()
                } else {
                    fg()
                };
                div().text_color(color).child(l.to_owned())
            }))
            .into_any_element(),
        Node::Terminal { stream, text } => div()
            .p_2()
            .rounded_md()
            .bg(bg())
            .font_family("Menlo")
            .text_xs()
            .child(div().text_color(dim()).child(stream.clone()))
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
            let mut el = button(&format!("action-{i}"), label, accent());
            if let Some(action) = action {
                el = el.on_click(cx.listener(move |this, _e, _w, cx| {
                    this.run_action(&action);
                    cx.notify();
                }));
            }
            div().flex().child(el).into_any_element()
        }
        Node::Unsupported { kind } => div()
            .text_color(dim())
            .child(format!("[unsupported view node: {kind}]"))
            .into_any_element(),
    }
}

/// Drops ANSI escape sequences (the GUI shows plain output).
fn strip_ansi(s: &str) -> String {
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use gpui::TestAppContext;

    use super::*;

    fn golden() -> pdh_client::pdh_protocol::Event {
        let line = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/sessions/phase3-mock/session.jsonl"),
        )
        .unwrap();
        let mut e: pdh_client::pdh_protocol::Event =
            serde_json::from_str(line.lines().next().unwrap()).unwrap();
        e.seq = 1_000;
        e.topic = "ui.view.updated".into();
        e.payload = serde_json::from_str(
            &std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../fixtures/views/cost-panel.json"),
            )
            .unwrap(),
        )
        .unwrap();
        e
    }

    /// Acceptance (GPUI half): the cost-panel tree the TUI test renders is
    /// laid out and painted by the native client without changes.
    #[gpui::test]
    fn the_cost_panel_view_renders_in_the_native_client(cx: &mut TestAppContext) {
        let (root, cx) = cx.add_window_view(Root::detached);
        root.update(cx, |root, cx| {
            root.current = Some("s".into());
            root.apply(Update::Event("s".into(), Box::new(golden())));
            let t = root.transcript().unwrap();
            assert_eq!(view_model::actions(&t.views)[0].command, "reset");
            cx.notify();
        });
        // Lays out and paints the whole window, panels included.
        cx.run_until_parked();
        cx.update(|window, _cx| window.refresh());
        cx.run_until_parked();
    }
}
