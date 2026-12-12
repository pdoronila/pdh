//! The sidebar (ADR 0023): ◆ Main (the main session) on top, the Archive
//! and Tasks page buttons (ADR 0036, 0037), then two sections that fold:
//! Workspaces (ADR 0039: a foldable group per workspace, then Other;
//! subagents nested under their parents, activity, unread marks and age; hover to rename and delete, ✕ asks "Delete?" first) and Agents (everything working now, with what it
//! is doing, and what finished in the last 10 minutes).

use chrono::Utc;
use gpui::{Context, Focusable, Hsla, SharedString, div, prelude::*, px, relative};
use pdh_client::agents::{AgentRow, State};
use pdh_client::app::Request;
use pdh_client::pdh_protocol::SessionInfo;
use pdh_client::sessions::{self, Activity};

use crate::bridge::Cmd;
use crate::input::{InputEvent, TextInput};
use crate::theme;
use crate::window::Root;

impl Root {
    pub(crate) fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let main_id = self.main_id();
        let listed: Vec<SessionInfo> = self
            .sessions
            .iter()
            .filter(|s| Some(s.session_id.as_str()) != main_id.as_deref())
            .filter(|s| !sessions::folded_away(&self.sessions, s, &self.ui.open_sessions))
            .cloned()
            .collect();
        let agents = pdh_client::agents::agents(&self.sessions, &self.ctl.transcripts, Utc::now());
        let working = agents
            .iter()
            .filter(|a| matches!(a.state, State::Working | State::Waiting))
            .count();
        let (sessions_open, agents_open) = (!self.ui.sessions_collapsed, !self.ui.agents_collapsed);
        // Each section scrolls on its own, so Agents stays in view however
        // long the session list is: Sessions takes what is left, Agents up
        // to 40% (all of it when Sessions is folded).
        let mut sessions_box = div()
            .id("sessions-list")
            .debug_selector(|| "sessions-list".into())
            .flex()
            .flex_col()
            .gap_px()
            .overflow_y_scroll()
            .flex_1()
            .min_h_0();
        let groups = sessions::by_workspace(&listed, &self.workspaces);
        if groups.is_empty() {
            sessions_box = sessions_box.child(
                div()
                    .px_2()
                    .pb_1()
                    .text_xs()
                    .text_color(theme::dim())
                    .child(
                        "No workspaces yet. + adds a folder, Cmd-N starts a session, or ask Main.",
                    ),
            );
        }
        for (i, (w, rows)) in groups.into_iter().enumerate() {
            let key = w.as_ref().map(|w| w.path.clone()).unwrap_or_default();
            let folded = self.ui.collapsed_workspaces.contains(&key);
            sessions_box = sessions_box.child(self.workspace_header(i, w, rows.len(), folded, cx));
            if folded {
                continue;
            }
            if rows.is_empty() {
                sessions_box = sessions_box.child(
                    div()
                        .px_2()
                        .pb_1()
                        .text_xs()
                        .text_color(theme::dim())
                        .child("No sessions yet. + starts one."),
                );
            }
            for s in &rows {
                sessions_box = sessions_box.child(self.row(s, cx));
            }
        }
        let mut agents_box = div()
            .id("agents-list")
            .debug_selector(|| "agents-list".into())
            .flex()
            .flex_col()
            .gap_px()
            .overflow_y_scroll()
            .min_h_0()
            .when(sessions_open, |d| d.flex_none().max_h(relative(0.4)))
            .when(!sessions_open, |d| d.flex_1());
        if agents.is_empty() {
            agents_box = agents_box.child(
                div()
                    .px_2()
                    .text_xs()
                    .text_color(theme::dim())
                    .child("Nothing working right now."),
            );
        }
        for a in agents {
            agents_box = agents_box.child(self.agent_row(a, cx));
        }
        div()
            .id("sidebar")
            .w(px(self.ui.sidebar_width))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .p_2()
            .bg(theme::surface())
            .child(self.main_row(cx))
            .child(self.page_buttons(cx))
            .child(self.section_header(
                "sessions",
                "Workspaces",
                self.ui.sessions_collapsed,
                None,
                true,
                cx,
            ))
            .when(sessions_open, |d| d.child(sessions_box))
            .child(self.section_header(
                "agents",
                "Agents",
                self.ui.agents_collapsed,
                (working > 0).then(|| working.to_string()),
                false,
                cx,
            ))
            .when(agents_open, |d| d.child(agents_box))
    }

    /// Under Main: the Archive (ADR 0036) and Tasks (ADR 0037) pages, one
    /// small button each; Tasks carries the list's count ("Tasks 3").
    fn page_buttons(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let title = self.tasks_title();
        let busy = title.chars().any(|c| c.is_ascii_digit());
        let small = |id: &'static str, label: String, on: bool, busy: bool| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .px_2()
                .py_0p5()
                .rounded_md()
                .cursor_pointer()
                .text_xs()
                .text_color(if busy { theme::accent() } else { theme::dim() })
                .when(on, |d| d.bg(theme::raised()).text_color(theme::fg()))
                .hover(|s| s.bg(theme::raised()).text_color(theme::fg()))
                .child(label)
        };
        div()
            .debug_selector(|| "page-buttons".into())
            .flex()
            .items_center()
            .gap_1()
            .px_1()
            .py_1()
            .child(
                small("open-archive", "⊟ Archive".into(), self.archive.open, false).on_click(
                    cx.listener(|this, _, window, cx| {
                        this.open_archive(cx);
                        this.focus_root(window);
                    }),
                ),
            )
            .child(
                small(
                    "open-automations",
                    "⏱ Automations".into(),
                    self.automations.open,
                    false,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_automations(cx);
                    this.focus_root(window);
                })),
            )
            .child(
                small("open-tasks", format!("☑ {title}"), self.tasks.open, busy).on_click(
                    cx.listener(|this, _, window, cx| {
                        this.open_tasks(cx);
                        this.focus_root(window);
                    }),
                ),
            )
    }

    /// The main session's id, once the session list has it.
    pub(crate) fn main_id(&self) -> Option<String> {
        self.sessions
            .iter()
            .find(|s| s.role.as_deref() == Some("main"))
            .map(|s| s.session_id.clone())
    }

    /// Opens the main session, asking the daemon for it (created on first
    /// use) unless the list already has it.
    pub(crate) fn open_main(&mut self, cx: &mut Context<Self>) {
        match self.main_id() {
            Some(id) => self.switch_to(&id, cx),
            None => {
                let profile = self.main_profile();
                self.status = "starting the main session…".into();
                self.send(Cmd::OpenMain { profile });
                cx.notify();
            }
        }
    }

    /// The `main` profile's path, if the window knows it.
    fn main_profile(&self) -> Option<std::path::PathBuf> {
        self.profiles
            .iter()
            .find(|p| p.name == "main")
            .map(|p| p.path.clone())
    }

    /// ↻ on ◆ Main asks first; "Start fresh" sends [`Cmd::NewMain`].
    pub(crate) fn new_main_clicked(&mut self, cx: &mut Context<Self>) {
        self.confirm_new_main = true;
        cx.notify();
    }

    /// The answer to "Start a fresh Main?".
    pub(crate) fn new_main_answered(&mut self, start: bool, cx: &mut Context<Self>) {
        self.confirm_new_main = false;
        if start {
            self.status = "starting a fresh main session…".into();
            self.send(Cmd::NewMain {
                profile: self.main_profile(),
            });
        }
        cx.notify();
    }

    /// ◆ Main: the main session, with its activity and unread mark; ↻
    /// starts a fresh one (asking first).
    fn main_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let id = self.main_id();
        let current = id.is_some() && self.current == id;
        let (mark, color) = match id.as_deref() {
            Some(id) => mark_of(sessions::activity(
                &self.sessions,
                &self.ctl.transcripts,
                id,
            )),
            None => ("◆", theme::accent()),
        };
        let doing = id.as_deref().and_then(|id| {
            self.sessions
                .iter()
                .find(|s| s.session_id == id)
                .and_then(|s| s.doing.clone())
        });
        let unread = id.as_deref().and_then(|id| self.unread.get(id).copied());
        let exists = id.is_some();
        let confirming = exists && self.confirm_new_main;
        let card = div()
            .id("main-session")
            .debug_selector(|| "main-session".into())
            .flex()
            .gap_2()
            .px_2()
            .py_2()
            .mb_2()
            .rounded_md()
            .cursor_pointer()
            .border_1()
            .border_color(theme::border())
            .when(current, |d| d.bg(theme::raised()))
            .hover(|st| st.bg(theme::raised()))
            .on_click(cx.listener(|this, _, _, cx| this.open_main(cx)))
            .child(div().text_color(color).child(mark))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().text_color(theme::fg()).child("Main"))
                    .child(div().text_xs().truncate().text_color(theme::dim()).child(
                        doing.unwrap_or_else(|| "start and follow work across projects".into()),
                    )),
            )
            .children(unread.map(|failed| {
                div()
                    .text_color(if failed {
                        theme::red()
                    } else {
                        theme::accent()
                    })
                    .child("•")
            }))
            .when(exists, |d| {
                d.child(
                    div()
                        .id("main-new")
                        .debug_selector(|| "main-new".into())
                        .flex_none()
                        .px_1()
                        .rounded_md()
                        .text_color(theme::dim())
                        .hover(|s| s.text_color(theme::fg()).bg(theme::surface()))
                        .tooltip(|_, cx| {
                            cx.new(|_| crate::dialog::Tip {
                                text: "New main session".into(),
                                detail: None,
                            })
                            .into()
                        })
                        .child("↻")
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.new_main_clicked(cx);
                        })),
                )
            });
        let button = |key: &'static str, label: &'static str, start: bool| {
            div()
                .id(key)
                .debug_selector(move || key.into())
                .px_2()
                .py_0p5()
                .rounded_md()
                .cursor_pointer()
                .text_xs()
                .bg(theme::raised())
                .text_color(if start { theme::accent() } else { theme::dim() })
                .hover(|s| s.text_color(theme::fg()))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.new_main_answered(start, cx);
                }))
        };
        div().flex().flex_col().child(card).when(confirming, |d| {
            d.child(
                div()
                    .debug_selector(|| "main-new-confirm".into())
                    .flex()
                    .flex_col()
                    .gap_1()
                    .px_2()
                    .pb_2()
                    .mb_2()
                    .text_xs()
                    .text_color(theme::fg())
                    .child(
                        "Start a fresh Main? The current one moves to the Archive with a short handoff.",
                    )
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(button("main-new-start", "Start fresh", true))
                            .child(button("main-new-cancel", "Cancel", false)),
                    ),
            )
        })
    }

    /// "▾ Sessions  +" / "▸ Agents 2": a click on the title folds it.
    fn section_header(
        &self,
        key: &'static str,
        title: &'static str,
        collapsed: bool,
        count: Option<String>,
        plus: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .justify_between()
            .items_center()
            .px_2()
            .pt_2()
            .pb_1()
            .child(
                div()
                    .id(SharedString::from(format!("section-{key}")))
                    .debug_selector(move || format!("section-{key}"))
                    .flex()
                    .gap_1()
                    .cursor_pointer()
                    .text_color(theme::accent())
                    .child(if collapsed { "▸" } else { "▾" })
                    .child(title)
                    .children(
                        count.map(|n| div().text_xs().text_color(theme::dim()).pt(px(1.)).child(n)),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match key {
                            "sessions" => this.ui.sessions_collapsed = !this.ui.sessions_collapsed,
                            _ => this.ui.agents_collapsed = !this.ui.agents_collapsed,
                        }
                        this.save_ui();
                        cx.notify();
                    })),
            )
            .when(plus, |d| {
                d.child(
                    div()
                        .id("sidebar-new")
                        .debug_selector(|| "sidebar-new".into())
                        .px_2()
                        .rounded_md()
                        .text_color(theme::dim())
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::raised()).text_color(theme::fg()))
                        .child("+")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.open_new_workspace(window, cx)),
                        ),
                )
            })
    }

    /// A workspace's sub-header: "▾ name  3" (a click folds it), and on
    /// hover ✎ rename and ✕ remove (asks first); + starts a session in its
    /// folder. `None` is the Other group (sessions in no listed folder).
    fn workspace_header(
        &self,
        index: usize,
        w: Option<pdh_client::pdh_protocol::WorkspaceInfo>,
        count: usize,
        folded: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let path = w.as_ref().map(|w| w.path.clone());
        let key = path.clone().unwrap_or_default();
        let name = w
            .as_ref()
            .map(|w| w.name.clone())
            .unwrap_or_else(|| "Other".into());
        let hovered = path.is_some() && self.hovered_ws.as_ref() == path.as_ref();
        let renaming = self
            .renaming_ws
            .as_ref()
            .filter(|(p, _, _)| Some(p) == path.as_ref())
            .map(|(_, input, _)| input.clone());
        let confirming = path.is_some() && self.confirm_remove_ws.as_ref() == path.as_ref();
        let sel = name.clone();
        let fold_key = key.clone();
        let hover_path = path.clone();
        div()
            .id(SharedString::from(format!("workspace-row-{index}")))
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .pt_1()
            .on_hover(cx.listener(move |this, h: &bool, _, cx| {
                if *h {
                    this.hovered_ws = hover_path.clone();
                } else {
                    if this.hovered_ws == hover_path {
                        this.hovered_ws = None;
                    }
                    if this.confirm_remove_ws == hover_path {
                        this.confirm_remove_ws = None;
                    }
                }
                cx.notify();
            }))
            .child(
                div()
                    .id(SharedString::from(format!("workspace-fold-{index}")))
                    .debug_selector(move || format!("workspace-{sel}"))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .gap_1()
                    .cursor_pointer()
                    .text_sm()
                    .text_color(theme::fg())
                    .child(
                        div()
                            .text_color(theme::dim())
                            .child(if folded { "▸" } else { "▾" }),
                    )
                    .child(match renaming {
                        Some(input) => div().flex_1().child(input).into_any_element(),
                        None => div().truncate().child(name.clone()).into_any_element(),
                    })
                    .when(count > 0, |d| {
                        d.child(
                            div()
                                .text_xs()
                                .pt(px(1.))
                                .text_color(theme::dim())
                                .child(count.to_string()),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.ui.collapsed_workspaces.remove(&fold_key) {
                            this.ui.collapsed_workspaces.insert(fold_key.clone());
                        }
                        this.save_ui();
                        cx.notify();
                    })),
            )
            .when_some(
                path.clone()
                    .filter(|_| hovered && self.renaming_ws.is_none()),
                |d, p| {
                    let (rename_path, remove_path) = (p.clone(), p);
                    d.child(
                        div()
                            .id(SharedString::from(format!("workspace-rename-{index}")))
                            .text_color(theme::dim())
                            .hover(|s| s.text_color(theme::fg()))
                            .child("✎")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.start_rename_workspace(&rename_path, window, cx);
                            })),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("workspace-remove-{index}")))
                            .debug_selector(move || format!("workspace-remove-{index}"))
                            .when(confirming, |d| d.text_color(theme::red()).child("Remove?"))
                            .when(!confirming, |d| {
                                d.text_color(theme::dim())
                                    .hover(|s| s.text_color(theme::red()))
                                    .child("✕")
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_workspace_clicked(&remove_path, cx);
                            })),
                    )
                },
            )
            .when_some(path, |d, p| {
                d.child(
                    div()
                        .id(SharedString::from(format!("workspace-new-{index}")))
                        .debug_selector({
                            let name = name.clone();
                            move || format!("workspace-new-{name}")
                        })
                        .px_1()
                        .rounded_md()
                        .text_color(theme::dim())
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::raised()).text_color(theme::fg()))
                        .child("+")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_new_session_in(Some(p.clone()), window, cx);
                        })),
                )
            })
    }

    /// ✕ asks first; clicking "Remove?" takes the folder off the list
    /// (its sessions stay, under Other).
    fn remove_workspace_clicked(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        if self.confirm_remove_ws.as_deref() == Some(path) {
            self.confirm_remove_ws = None;
            self.hovered_ws = None;
            self.workspaces.retain(|w| w.path != path);
            self.send(Cmd::RemoveWorkspace {
                path: path.to_owned(),
            });
        } else {
            self.confirm_remove_ws = Some(path.to_owned());
        }
        cx.notify();
    }

    fn start_rename_workspace(
        &mut self,
        path: &std::path::Path,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let name = self
            .workspaces
            .iter()
            .find(|w| w.path == path)
            .map(|w| w.name.clone())
            .unwrap_or_default();
        let input = cx.new(|cx| {
            let mut i = TextInput::new("Name", false, cx);
            i.set_text(&name, cx);
            i
        });
        let target = path.to_owned();
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this, input, e: &InputEvent, window, cx| {
                if let InputEvent::Submit = e {
                    let name = input.read(cx).text().trim().to_owned();
                    if !name.is_empty() {
                        this.send(Cmd::RenameWorkspace {
                            path: target.clone(),
                            name,
                        });
                    }
                    this.renaming_ws = None;
                    this.focus_composer(window, cx);
                    cx.notify();
                }
            },
        );
        input.read(cx).focus_handle(cx).focus(window);
        self.renaming_ws = Some((path.to_owned(), input, sub));
        cx.notify();
    }

    /// One agent: its state, title, where it came from, what it is doing
    /// and for how long; a click opens its session.
    fn agent_row(&self, a: AgentRow, cx: &mut Context<Self>) -> impl IntoElement {
        let (mark, color) = match a.state {
            State::Working => (crate::activity::spinner(), theme::green()),
            State::Waiting => ("?", theme::yellow()),
            State::Done => ("✓", theme::accent()),
            State::Failed => ("✗", theme::red()),
        };
        let now = Utc::now();
        let detail = [
            a.from.map(|f| format!("from {f}")),
            a.doing.clone(),
            a.since.map(|t| match a.state {
                State::Working | State::Waiting => pdh_client::agents::age(t, now),
                _ => format!("{} ago", pdh_client::agents::age(t, now)),
            }),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let current = self.current.as_deref() == Some(a.session_id.as_str());
        let id = a.session_id.clone();
        div()
            .id(SharedString::from(format!("agent-{}", a.session_id)))
            .debug_selector({
                let id = a.session_id.clone();
                move || format!("agent-{id}")
            })
            .flex()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .when(current, |d| d.bg(theme::raised()))
            .hover(|st| st.bg(theme::raised()))
            .on_click(cx.listener(move |this, _, _, cx| this.switch_to(&id, cx)))
            .child(div().pt(px(1.)).text_color(color).child(mark))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().truncate().child(a.title))
                    .when(!detail.is_empty(), |d| {
                        d.child(
                            div()
                                .text_xs()
                                .truncate()
                                .text_color(theme::dim())
                                .child(detail),
                        )
                    }),
            )
    }

    fn row(
        &self,
        s: &pdh_client::pdh_protocol::SessionInfo,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = s.session_id.clone();
        let depth = sessions::depth(&self.sessions, s);
        let activity = sessions::activity(&self.sessions, &self.ctl.transcripts, &id);
        let (mark, color) = mark_of(activity);
        let current = self.current.as_deref() == Some(id.as_str());
        let hovered = self.hovered_row.as_deref() == Some(id.as_str());
        let title = s.title.clone().unwrap_or_else(|| "(new session)".into());
        let meta = [
            s.updated.as_deref().and_then(ago),
            s.forked_from.as_ref().map(|_| "fork".to_owned()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let unread = self.unread.get(&id).copied();
        let renaming = self
            .renaming
            .as_ref()
            .filter(|(r, _, _)| *r == id)
            .map(|(_, input, _)| input.clone());
        let (hover_id, click_id) = (id.clone(), id.clone());
        div()
            .id(SharedString::from(format!("session-{id}")))
            .debug_selector({
                let id = id.clone();
                move || format!("session-{id}")
            })
            .flex()
            .gap_2()
            .pl(px(8. + 14. * depth as f32))
            .pr_2()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .when(current, |d| d.bg(theme::raised()))
            .hover(|st| st.bg(theme::raised()))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.hovered_row = Some(hover_id.clone());
                } else {
                    if this.hovered_row.as_deref() == Some(hover_id.as_str()) {
                        this.hovered_row = None;
                    }
                    if this.confirm_delete.as_deref() == Some(hover_id.as_str()) {
                        this.confirm_delete = None;
                    }
                }
                cx.notify();
            }))
            .on_click(cx.listener(move |this, _, _, cx| this.switch_to(&click_id, cx)))
            .children(self.fold_toggle(&id, cx))
            .child(div().pt(px(1.)).text_color(color).child(mark))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(match renaming {
                        Some(input) => div().child(input).into_any_element(),
                        None => div()
                            .truncate()
                            .when(depth > 0, |d| d.text_color(theme::dim()))
                            .child(title)
                            .into_any_element(),
                    })
                    .when(!meta.is_empty(), |d| {
                        d.child(
                            div()
                                .text_xs()
                                .truncate()
                                .text_color(theme::dim())
                                .child(meta),
                        )
                    }),
            )
            .children(unread.map(|failed| {
                div()
                    .pt(px(1.))
                    .text_color(if failed {
                        theme::red()
                    } else {
                        theme::accent()
                    })
                    .child("•")
            }))
            .when(hovered && self.renaming.is_none(), |d| {
                let (rename_id, delete_id, archive_id) = (id.clone(), id.clone(), id.clone());
                let confirming = self.confirm_delete.as_deref() == Some(id.as_str());
                d.child(
                    div()
                        .id(SharedString::from(format!("rename-{id}")))
                        .text_color(theme::dim())
                        .hover(|s| s.text_color(theme::fg()))
                        .child("✎")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.start_rename(&rename_id, window, cx);
                        })),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("archive-{id}")))
                        .debug_selector({
                            let id = id.clone();
                            move || format!("archive-{id}")
                        })
                        .text_color(theme::dim())
                        .hover(|s| s.text_color(theme::fg()))
                        .child("⊟")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.archive_session(&archive_id, cx);
                        })),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("delete-{id}")))
                        .when(confirming, |d| d.text_color(theme::red()).child("Delete?"))
                        .when(!confirming, |d| {
                            d.text_color(theme::dim())
                                .hover(|s| s.text_color(theme::red()))
                                .child("✕")
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.delete_clicked(&delete_id, cx);
                        })),
                )
            })
    }

    /// ▸ 3 / ▾ 3 on a session with subagents: shows or hides them.
    fn fold_toggle(&self, id: &str, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let n = sessions::descendants(&self.sessions, id);
        if n == 0 {
            return None;
        }
        let open = self.ui.open_sessions.contains(id);
        let key = id.to_owned();
        Some(
            div()
                .id(SharedString::from(format!("fold-{id}")))
                .debug_selector({
                    let id = id.to_owned();
                    move || format!("fold-{id}")
                })
                .flex_none()
                .pt(px(1.))
                .text_xs()
                .text_color(theme::dim())
                .hover(|s| s.text_color(theme::fg()))
                .child(format!("{} {n}", if open { "▾" } else { "▸" }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if !this.ui.open_sessions.remove(&key) {
                        this.ui.open_sessions.insert(key.clone());
                    }
                    this.save_ui();
                    cx.notify();
                }))
                .into_any_element(),
        )
    }

    /// ✕ asks first; clicking "Delete?" deletes.
    pub(crate) fn delete_clicked(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.confirm_delete.as_deref() == Some(id) {
            self.confirm_delete = None;
            self.delete_session(id, cx);
        } else {
            self.confirm_delete = Some(id.to_owned());
            cx.notify();
        }
    }

    /// Deletes a session on the daemon and drops it (and its subagents)
    /// from the list right away, without waiting for the refresh.
    pub(crate) fn delete_session(&mut self, id: &str, cx: &mut Context<Self>) {
        self.send(Cmd::Delete(id.to_owned()));
        let removed = remove_with_subagents(&mut self.sessions, id);
        for gone in &removed {
            self.unread.remove(gone);
            self.ctl.forget(gone);
            self.drafts.remove(gone);
            if self.ui.last_session.as_deref() == Some(gone.as_str()) {
                self.ui.last_session = None;
            }
        }
        if self.hovered_row.as_deref() == Some(id) {
            self.hovered_row = None;
        }
        let was_current = self.current.as_ref().is_some_and(|c| removed.contains(c));
        if was_current {
            // Live boxes belong to the deleted session.
            self.live_scroll.borrow_mut().clear();
            self.current = None;
            let next = self
                .sessions
                .iter()
                .find(|s| s.parent.is_none())
                .map(|s| s.session_id.clone());
            match next {
                Some(next) => self.switch_to(&next, cx),
                None => self.composer.update(cx, |c, cx| c.set_text("", cx)),
            }
        }
        self.save_ui();
        self.status = "session deleted".into();
        cx.notify();
    }

    fn start_rename(&mut self, id: &str, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let title = sessions::title_of(&self.sessions, id);
        let input = cx.new(|cx| {
            let mut i = TextInput::new("Title", false, cx);
            i.set_text(&title, cx);
            i
        });
        let session = id.to_owned();
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this, input, e: &InputEvent, window, cx| {
                if let InputEvent::Submit = e {
                    let title = input.read(cx).text().trim().to_owned();
                    this.send(Cmd::Daemon(Request::Rename {
                        session: session.clone(),
                        title,
                    }));
                    this.renaming = None;
                    this.focus_composer(window, cx);
                    cx.notify();
                }
            },
        );
        input.read(cx).focus_handle(cx).focus(window);
        self.renaming = Some((id.to_owned(), input, sub));
        cx.notify();
    }
}

/// Removes `id` and its subagent sessions (any depth) from `list`; the ids
/// removed, `id` first if it was there.
pub(crate) fn remove_with_subagents(list: &mut Vec<SessionInfo>, id: &str) -> Vec<String> {
    let doomed: Vec<String> = list
        .iter()
        .filter(|s| s.session_id == id || sessions::descends_from(list, &s.session_id, id))
        .map(|s| s.session_id.clone())
        .collect();
    list.retain(|s| !doomed.contains(&s.session_id));
    doomed
}

/// "3m", "2h", "5d" since an RFC 3339 time.
pub(crate) fn ago(ts: &str) -> Option<String> {
    let then = chrono::DateTime::parse_from_rfc3339(ts).ok()?;
    let secs = (chrono::Utc::now() - then.with_timezone(&chrono::Utc))
        .num_seconds()
        .max(0);
    Some(match secs {
        0..60 => "now".into(),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    })
}

/// An activity's mark and color (a spinner while it runs).
fn mark_of(activity: Activity) -> (&'static str, Hsla) {
    match activity {
        Activity::Running => (crate::activity::spinner(), theme::green()),
        Activity::Waiting => ("?", theme::yellow()),
        Activity::Failed => ("✗", theme::red()),
        Activity::Idle => ("○", theme::accent()),
        Activity::Stopped => ("·", theme::dim()),
    }
}

#[cfg(test)]
mod tests {
    use super::{ago, remove_with_subagents};
    use pdh_client::pdh_protocol::{SessionInfo, SessionState};

    fn info(id: &str, parent: Option<&str>) -> SessionInfo {
        SessionInfo {
            session_id: id.into(),
            title: None,
            profile: None,
            workspace: None,
            state: SessionState::Stopped,
            head: None,
            updated: None,
            turns: 0,
            forked_from: None,
            parent: parent.map(str::to_owned),
            doing: None,
            ended: None,
            outcome: None,
            role: None,
            delegated_by: None,
        }
    }

    #[test]
    fn deleting_a_session_drops_its_subagents_too() {
        let mut list = vec![
            info("a", None),
            info("a1", Some("a")),
            info("a11", Some("a1")),
            info("b", None),
            info("b1", Some("b")),
        ];
        let removed = remove_with_subagents(&mut list, "a");
        assert_eq!(removed, ["a", "a1", "a11"]);
        let left: Vec<_> = list.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(left, ["b", "b1"]);
        // A subagent alone leaves its parent; an unknown id changes nothing.
        assert_eq!(remove_with_subagents(&mut list, "b1"), ["b1"]);
        assert!(remove_with_subagents(&mut list, "zz").is_empty());
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn ages_are_short() {
        let now = chrono::Utc::now();
        assert_eq!(ago(&now.to_rfc3339()).as_deref(), Some("now"));
        let earlier = now - chrono::Duration::minutes(90);
        assert_eq!(ago(&earlier.to_rfc3339()).as_deref(), Some("1h"));
        assert_eq!(ago("not a time"), None);
    }
}
