//! The new-session dialog: workspace (typed, chosen, or recent), profile
//! (`profile.list` for that workspace), agent (optional), profile patches
//! (optional, any number), codemax (ADR 0025) and title.

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, Context, Entity, Focusable, MouseButton, PathPromptOptions, SharedString,
    Subscription, Window, div, prelude::*, px,
};
use pdh_client::pdh_protocol as proto;

use crate::bridge::Cmd;
use crate::input::{InputEvent, TextInput};
use crate::patches::PatchInfo;
use crate::persist::{DialogState, GuiState};
use crate::theme;
use crate::window::{Root, button};

pub struct NewSession {
    pub workspace: Entity<TextInput>,
    pub title: Entity<TextInput>,
    pub profile: Option<PathBuf>,
    pub agent: Option<String>,
    /// Selected patches, in the order they are listed (and applied).
    pub patches: Vec<PathBuf>,
    /// Start in plan mode on the plan model, implement on the implement
    /// model; Settings' default first.
    pub codemax: bool,
    _subscriptions: Vec<Subscription>,
}

impl NewSession {
    pub fn new(
        workspace: Option<&Path>,
        ui: &GuiState,
        profiles: &[proto::ProfileInfo],
        window: &mut Window,
        cx: &mut Context<Root>,
    ) -> Self {
        let ws = cx.new(|cx| {
            let mut i = TextInput::new("/path/to/your/project", false, cx);
            if let Some(w) = workspace {
                i.set_text(&w.display().to_string(), cx);
            }
            i
        });
        let title =
            cx.new(|cx| TextInput::new("Optional; defaults to your first message", false, cx));
        let subs = vec![
            cx.subscribe_in(
                &ws,
                window,
                |this, input, e: &InputEvent, window, cx| match e {
                    InputEvent::Submit => this.start_session(window, cx),
                    InputEvent::Changed => {
                        let path = PathBuf::from(input.read(cx).text().trim());
                        if path.is_dir() {
                            this.send(Cmd::ListProfiles {
                                workspace: Some(path),
                            });
                        }
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(&title, window, |this, _, e: &InputEvent, window, cx| {
                if let InputEvent::Submit = e {
                    this.start_session(window, cx);
                }
            }),
        ];
        ws.read(cx).focus_handle(cx).focus(window);
        let mut dialog = Self {
            workspace: ws,
            title,
            profile: None,
            agent: ui.last_agent.clone(),
            patches: Vec::new(),
            codemax: ui.codemax_default,
            _subscriptions: subs,
        };
        dialog.profiles_loaded(profiles, ui);
        dialog
    }

    /// Picks a default profile once the list is known: the last one used,
    /// else `coding`, else `minimal`, else the first.
    pub fn profiles_loaded(&mut self, list: &[proto::ProfileInfo], ui: &GuiState) {
        if self
            .profile
            .as_ref()
            .is_some_and(|p| list.iter().any(|x| &x.path == p))
        {
            return;
        }
        let by_name = |n: &str| list.iter().find(|p| p.name == n).map(|p| p.path.clone());
        self.profile = ui
            .last_profile
            .as_ref()
            .filter(|p| list.iter().any(|x| &x.path == *p))
            .cloned()
            .or_else(|| by_name("coding"))
            .or_else(|| by_name("minimal"))
            .or_else(|| list.first().map(|p| p.path.clone()));
    }

    /// Selects or deselects `path`, keeping the selection in `all`'s order.
    pub fn toggle_patch(&mut self, path: &Path, all: &[PatchInfo]) {
        let on = !self.patches.iter().any(|p| p == path);
        let mut chosen = std::mem::take(&mut self.patches);
        chosen.retain(|p| p != path);
        if on {
            chosen.push(path.to_path_buf());
        }
        self.patches = all
            .iter()
            .filter(|p| chosen.contains(&p.path))
            .map(|p| p.path.clone())
            .collect();
    }

    /// Drops selected patches that are no longer listed.
    pub fn patches_loaded(&mut self, all: &[PatchInfo]) {
        self.patches.retain(|p| all.iter().any(|x| &x.path == p));
    }

    /// The fields as typed and chosen, for a restart's handoff.
    pub fn snapshot(&self, cx: &App) -> DialogState {
        DialogState {
            workspace: self.workspace.read(cx).text().to_owned(),
            title: self.title.read(cx).text().to_owned(),
            profile: self.profile.clone(),
            agent: self.agent.clone(),
            patches: self.patches.clone(),
            codemax: self.codemax,
        }
    }

    /// Puts back the fields of a [`NewSession::snapshot`].
    pub fn restore(&mut self, s: DialogState, cx: &mut App) {
        self.workspace
            .update(cx, |i, cx| i.set_text(&s.workspace, cx));
        self.title.update(cx, |i, cx| i.set_text(&s.title, cx));
        self.profile = s.profile.or(self.profile.take());
        self.agent = s.agent;
        self.patches = s.patches;
        self.codemax = s.codemax;
    }

    /// The `session.create` this dialog describes, if it is complete.
    pub fn create(&self, cx: &App) -> Option<Cmd> {
        let workspace = PathBuf::from(self.workspace.read(cx).text().trim());
        if !workspace.is_dir() {
            return None;
        }
        let workspace = std::path::absolute(&workspace).unwrap_or(workspace);
        let title = self.title.read(cx).text().trim().to_owned();
        Some(Cmd::Create {
            profile: self.profile.clone()?,
            workspace,
            agent: self.agent.clone(),
            title: (!title.is_empty()).then_some(title),
            patches: self.patches.clone(),
            codemax: Some(self.codemax),
            code_mode: None,
        })
    }
}

impl Root {
    pub(crate) fn dialog_view(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let d = self.dialog.as_ref()?;
        let typed = d.workspace.read(cx).text().trim().to_owned();
        let valid = Path::new(&typed).is_dir();
        let recent: Vec<PathBuf> = self
            .ui
            .recent_workspaces
            .iter()
            .filter(|w| w.display().to_string() != typed)
            .take(5)
            .cloned()
            .collect();
        let mut profiles = div().flex().flex_col().gap_px();
        if self.profiles.is_empty() {
            profiles = profiles.child(
                div()
                    .text_xs()
                    .text_color(theme::dim())
                    .child("loading profiles…"),
            );
        }
        for (i, p) in self.profiles.iter().enumerate() {
            let selected = d.profile.as_ref() == Some(&p.path);
            let path = p.path.clone();
            profiles = profiles.child(
                div()
                    .id(SharedString::from(format!("profile-{i}")))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |s| {
                        s.bg(theme::raised())
                            .border_1()
                            .border_color(theme::accent())
                    })
                    .hover(|s| s.bg(theme::raised()))
                    .child(div().child(p.name.clone()))
                    .when(!p.description.is_empty(), |s| {
                        s.child(
                            div()
                                .text_xs()
                                .text_color(theme::dim())
                                .truncate()
                                .child(p.description.clone()),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(d) = this.dialog.as_mut() {
                            d.profile = Some(path.clone());
                        }
                        cx.notify();
                    })),
            );
        }
        let mut agents = div().flex().flex_wrap().gap_1();
        let names = std::iter::once(None).chain(
            self.agents
                .iter()
                .filter(|a| a.name != "default")
                .map(|a| Some(a.name.clone())),
        );
        for (i, name) in names.enumerate() {
            let selected = d.agent == name;
            let label = name.clone().unwrap_or_else(|| "profile default".into());
            agents = agents.child(
                div()
                    .id(SharedString::from(format!("agent-{i}")))
                    .px_2()
                    .py_px()
                    .rounded_md()
                    .text_xs()
                    .cursor_pointer()
                    .bg(if selected {
                        theme::accent()
                    } else {
                        theme::raised()
                    })
                    .text_color(if selected { theme::bg() } else { theme::fg() })
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(d) = this.dialog.as_mut() {
                            d.agent = name.clone();
                        }
                        cx.notify();
                    })),
            );
        }
        let mut patches = div().flex().flex_wrap().gap_1();
        for (i, p) in self.patches.iter().enumerate() {
            let selected = d.patches.contains(&p.path);
            let path = p.path.clone();
            let tip = (!p.summary.is_empty()).then(|| Tip {
                text: p.summary.clone().into(),
                detail: Some(p.path.display().to_string().into()),
            });
            patches = patches.child(
                div()
                    .id(SharedString::from(format!("patch-{i}")))
                    .px_2()
                    .py_px()
                    .rounded_md()
                    .text_xs()
                    .cursor_pointer()
                    .bg(if selected {
                        theme::accent()
                    } else {
                        theme::raised()
                    })
                    .text_color(if selected { theme::bg() } else { theme::fg() })
                    .child(p.name.clone())
                    .when_some(tip, |s, tip| {
                        s.tooltip(move |_, cx| cx.new(|_| tip.clone()).into())
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(d) = this.dialog.as_mut() {
                            d.toggle_patch(&path, &this.patches);
                        }
                        cx.notify();
                    })),
            );
        }
        let field = |label: &str, input: Entity<TextInput>| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::dim())
                        .child(label.to_owned()),
                )
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(theme::bg())
                        .border_1()
                        .border_color(theme::border())
                        .child(input),
                )
        };
        let card =
            div()
                .id("new-session")
                .w(px(600.))
                .max_h(px(720.))
                .overflow_y_scroll()
                .p_4()
                .rounded_lg()
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .flex()
                .flex_col()
                .gap_3()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(div().text_lg().child("New session"))
                .child(
                    div()
                        .flex()
                        .items_end()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .child(field("Workspace", d.workspace.clone())),
                        )
                        .child(
                            button("choose-folder", "Choose…", theme::accent()).on_click(
                                cx.listener(|_, _, window, cx| {
                                    let paths = cx.prompt_for_paths(PathPromptOptions {
                                        files: false,
                                        directories: true,
                                        multiple: false,
                                        prompt: Some("Use as workspace".into()),
                                    });
                                    cx.spawn_in(window, async move |this, cx| {
                                        let Ok(Ok(Some(paths))) = paths.await else {
                                            return;
                                        };
                                        let Some(path) = paths.into_iter().next() else {
                                            return;
                                        };
                                        let _ = this.update_in(cx, |this, _, cx| {
                                            if let Some(d) = this.dialog.as_ref() {
                                                let text = path.display().to_string();
                                                d.workspace
                                                    .update(cx, |i, cx| i.set_text(&text, cx));
                                            }
                                        });
                                    })
                                    .detach();
                                }),
                            ),
                        ),
                )
                .when(!valid && !typed.is_empty(), |c| {
                    c.child(
                        div()
                            .text_xs()
                            .text_color(theme::red())
                            .child("Not a folder."),
                    )
                })
                .when(!recent.is_empty(), |c| {
                    c.child(div().flex().flex_wrap().gap_1().children(
                        recent.into_iter().enumerate().map(|(i, w)| {
                            let text = w.display().to_string();
                            let label = w
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| text.clone());
                            div()
                                .id(SharedString::from(format!("recent-{i}")))
                                .px_2()
                                .py_px()
                                .rounded_md()
                                .text_xs()
                                .bg(theme::raised())
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::border()))
                                .child(label)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(d) = this.dialog.as_ref() {
                                        d.workspace.update(cx, |i, cx| i.set_text(&text, cx));
                                    }
                                }))
                        }),
                    ))
                })
                .child(div().text_xs().text_color(theme::dim()).child("Profile"))
                .child(
                    div()
                        .id("profiles")
                        .max_h(px(240.))
                        .overflow_y_scroll()
                        .child(profiles),
                )
                .child(div().text_xs().text_color(theme::dim()).child("Agent"))
                .child(agents)
                .when(!self.patches.is_empty(), |c| {
                    c.child(div().text_xs().text_color(theme::dim()).child("Patches"))
                        .child(patches)
                })
                .child(
                    div()
                        .id("dialog-codemax")
                        .debug_selector(|| "dialog-codemax".into())
                        .flex()
                        .items_center()
                        .gap_2()
                        .cursor_pointer()
                        .child(
                            div()
                                .w(px(16.))
                                .h(px(16.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_sm()
                                .border_1()
                                .border_color(theme::border())
                                .text_xs()
                                .when(d.codemax, |b| {
                                    b.bg(theme::accent()).text_color(theme::bg()).child("✓")
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(div().text_sm().child("Codemaxing"))
                                .child(div().text_xs().text_color(theme::dim()).child(
                                    if d.codemax {
                                        format!(
                                            "starts in plan mode on {}, implements on {}",
                                            self.codemax_models.0, self.codemax_models.1
                                        )
                                    } else {
                                        "plan with a bigger model, implement with a cheaper one"
                                            .into()
                                    },
                                )),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(d) = this.dialog.as_mut() {
                                d.codemax = !d.codemax;
                            }
                            cx.notify();
                        })),
                )
                .child(field("Title", d.title.clone()))
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(button("dialog-cancel", "Cancel", theme::dim()).on_click(
                            cx.listener(|this, _, window, cx| {
                                this.dialog = None;
                                this.focus_composer(window, cx);
                                cx.notify();
                            }),
                        ))
                        .child(
                            button("dialog-start", "Start session ↵", theme::accent()).on_click(
                                cx.listener(|this, _, window, cx| this.start_session(window, cx)),
                            ),
                        ),
                );
        Some(
            div()
                .absolute()
                .inset_0()
                .bg(theme::scrim())
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        this.dialog = None;
                        this.focus_composer(window, cx);
                        cx.notify();
                    }),
                )
                .child(card)
                .into_any_element(),
        )
    }
}

/// A hover tooltip: a line of text and an optional dim second line.
#[derive(Clone)]
pub struct Tip {
    pub text: SharedString,
    pub detail: Option<SharedString>,
}

impl Render for Tip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(px(420.))
            .px_2()
            .py_1()
            .rounded_md()
            .bg(theme::raised())
            .border_1()
            .border_color(theme::border())
            .text_xs()
            .text_color(theme::fg())
            .child(self.text.clone())
            .when_some(self.detail.clone(), |s, d| {
                s.child(div().text_color(theme::dim()).child(d))
            })
    }
}
