//! The New workspace dialog (ADR 0039): a folder (typed or chosen) and a
//! name that follows the folder's directory name until you type in it.

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, Context, Entity, Focusable, MouseButton, PathPromptOptions, Subscription,
    Window, div, prelude::*, px,
};

use crate::bridge::Cmd;
use crate::input::{InputEvent, TextInput};
use crate::theme;
use crate::window::{Root, button};

pub struct NewWorkspace {
    pub folder: Entity<TextInput>,
    pub name: Entity<TextInput>,
    /// The name the dialog put there itself; the name stops following the
    /// folder once it differs from this.
    auto_name: String,
    touched: bool,
    _subscriptions: Vec<Subscription>,
}

/// The directory's own name, the default for a workspace.
pub fn dir_name(folder: &str) -> String {
    Path::new(folder.trim())
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl NewWorkspace {
    pub fn new(window: &mut Window, cx: &mut Context<Root>) -> Self {
        let folder = cx.new(|cx| TextInput::new("/path/to/your/project", false, cx));
        let name = cx.new(|cx| TextInput::new("Name", false, cx));
        let subs = vec![
            cx.subscribe_in(
                &folder,
                window,
                |this, input, e: &InputEvent, window, cx| match e {
                    InputEvent::Submit => this.add_workspace(window, cx),
                    InputEvent::Changed => {
                        let text = input.read(cx).text().to_owned();
                        this.follow_folder(&text, cx);
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &name,
                window,
                |this, input, e: &InputEvent, window, cx| match e {
                    InputEvent::Submit => this.add_workspace(window, cx),
                    InputEvent::Changed => {
                        let text = input.read(cx).text().to_owned();
                        if let Some(d) = this.ws_dialog.as_mut()
                            && text != d.auto_name
                        {
                            d.touched = true;
                        }
                    }
                    _ => {}
                },
            ),
        ];
        folder.read(cx).focus_handle(cx).focus(window);
        Self {
            folder,
            name,
            auto_name: String::new(),
            touched: false,
            _subscriptions: subs,
        }
    }

    /// The `workspace.add` this dialog describes, if the folder exists.
    pub fn add(&self, cx: &App) -> Option<Cmd> {
        let path = PathBuf::from(self.folder.read(cx).text().trim());
        if !path.is_dir() {
            return None;
        }
        let path = std::path::absolute(&path).unwrap_or(path);
        let name = self.name.read(cx).text().trim().to_owned();
        Some(Cmd::AddWorkspace {
            path,
            name: (!name.is_empty()).then_some(name),
        })
    }
}

impl Root {
    pub(crate) fn open_new_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ws_dialog.is_none() {
            self.ws_dialog = Some(NewWorkspace::new(window, cx));
            self.send(Cmd::ListWorkspaces);
        }
        cx.notify();
    }

    /// The folder changed: the name follows its directory name unless the
    /// user typed one.
    fn follow_folder(&mut self, folder: &str, cx: &mut Context<Self>) {
        let Some(d) = self.ws_dialog.as_mut() else {
            return;
        };
        if d.touched {
            return;
        }
        let auto = dir_name(folder);
        d.auto_name = auto.clone();
        d.name.update(cx, |i, cx| i.set_text(&auto, cx));
    }

    pub(crate) fn add_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cmd) = self.ws_dialog.as_ref().and_then(|d| d.add(cx)) else {
            self.status = "pick an existing folder".into();
            cx.notify();
            return;
        };
        self.send(cmd);
        self.ws_dialog = None;
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(crate) fn workspace_dialog_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let d = self.ws_dialog.as_ref()?;
        let typed = d.folder.read(cx).text().trim().to_owned();
        let valid = Path::new(&typed).is_dir();
        let field = |label: &'static str, input: Entity<TextInput>| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_xs().text_color(theme::dim()).child(label))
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
        let mut add = button(
            "workspace-add",
            "Add ↵",
            if valid { theme::accent() } else { theme::dim() },
        );
        if valid {
            add = add.on_click(cx.listener(|this, _, window, cx| this.add_workspace(window, cx)));
        }
        let card = div()
            .id("new-workspace")
            .debug_selector(|| "new-workspace-dialog".into())
            .w(px(520.))
            .p_4()
            .rounded_lg()
            .bg(theme::surface())
            .border_1()
            .border_color(theme::border())
            .flex()
            .flex_col()
            .gap_3()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(div().text_lg().child("New workspace"))
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap_2()
                    .child(div().flex_1().child(field("Folder", d.folder.clone())))
                    .child(
                        button("workspace-choose", "Choose…", theme::accent()).on_click(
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
                                        if let Some(d) = this.ws_dialog.as_ref() {
                                            let text = path.display().to_string();
                                            d.folder.update(cx, |i, cx| i.set_text(&text, cx));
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
            .child(field("Name", d.name.clone()))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(button("workspace-cancel", "Cancel", theme::dim()).on_click(
                        cx.listener(|this, _, window, cx| {
                            this.ws_dialog = None;
                            this.focus_composer(window, cx);
                            cx.notify();
                        }),
                    ))
                    .child(add),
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
                        this.ws_dialog = None;
                        this.focus_composer(window, cx);
                        cx.notify();
                    }),
                )
                .child(card)
                .into_any_element(),
        )
    }
}
