//! The Settings page (ADR 0024): ⚙ in the footer or Cmd-,. Its sections are
//! the daemon's views (ADR 0045, decision 4: `pdh.settings` on the global
//! host), drawn like any other. Here are the list of them and the one
//! section drawn by hand: what only this window keeps.

use gpui::{AnyElement, Context, SharedString, div, prelude::*, px};
use pdh_client::pdh_protocol as proto;
use pdh_client::settings;
use serde_json::{Value, json};

use crate::bridge::Cmd;
use crate::theme;
use crate::window::{Root, button};

/// This window's own section, after the shared ones
/// ([`settings::sections`]).
const WINDOW: (&str, &str) = ("window", "This window");

/// The window's Settings state.
#[derive(Default)]
pub struct SettingsState {
    pub open: bool,
    /// The chosen section ([`Section::id`], or [`WINDOW`]'s).
    pub section: Option<String>,
    /// The page as the daemon last answered (`settings.get`).
    pub page: Option<Value>,
}

impl Root {
    pub(crate) fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.prefs.open = true;
        self.archive.open = false;
        self.tasks.open = false;
        self.automations.open = false;
        // Its plugin sections are the global host's views (ADR 0042).
        self.attach_global();
        self.send(Cmd::SettingsGet);
        self.refresh_settings_views();
        cx.notify();
    }

    /// The views read what isn't in settings.toml again (logins, …).
    fn refresh_settings_views(&mut self) {
        if let Some(session) = self.global.id.clone() {
            self.send(Cmd::UiCommand {
                session,
                plugin: settings::PLUGIN.into(),
                command: settings::REFRESH.into(),
                args: json!({}),
            });
        }
    }

    /// The sections in order: (id, title).
    fn settings_sections(&self) -> Vec<(String, String)> {
        let global = self.global.id.is_some().then_some(&self.global.transcript);
        settings::sections(global)
            .iter()
            .map(|s| (s.id(), s.title.clone()))
            .chain([(WINDOW.0.to_owned(), WINDOW.1.to_owned())])
            .collect()
    }

    pub(crate) fn close_settings(&mut self, cx: &mut Context<Self>) {
        self.prefs.open = false;
        // Nothing typed into a key field outlives the page.
        self.form_inputs
            .borrow_mut()
            .retain(|_, input| !input.read(cx).is_masked());
        cx.notify();
    }

    /// Opens a CLI's login in a terminal tab: the main session's, or the
    /// open session's when there is no main session yet.
    pub(crate) fn settings_login(&mut self, cli: &str, cx: &mut Context<Self>) {
        let Some(cmd) = settings::login_command(cli) else {
            self.status = format!("no login for {cli}");
            return;
        };
        let Some(session) = self.main_id().or_else(|| self.current.clone()) else {
            self.status = "open a session first (or Main), then Log in".into();
            cx.notify();
            return;
        };
        self.close_settings(cx);
        self.switch_to(&session, cx);
        self.ui.terminal_open = true;
        self.show_side_tab(crate::layout::TERMINAL_TAB);
        self.send(Cmd::TerminalRun {
            session,
            cmd: cmd.to_owned(),
        });
        self.status = format!("running `{cmd}` in the terminal panel");
        cx.notify();
    }

    pub(crate) fn settings_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let sections = self.settings_sections();
        let chosen = self.prefs.section.as_deref();
        let at = sections
            .iter()
            .position(|(id, _)| Some(id.as_str()) == chosen)
            .unwrap_or(0);
        let nav = div()
            .w(px(190.))
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .p_3()
            .border_r_1()
            .border_color(theme::border())
            .children(sections.iter().enumerate().map(|(i, (id, title))| {
                let (id, key, name) = (id.clone(), id.clone(), title.clone());
                div()
                    .id(SharedString::from(format!("settings-nav-{i}")))
                    .debug_selector(move || format!("settings-nav-{key}"))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .when(i == at, |d| d.bg(theme::raised()).text_color(theme::fg()))
                    .when(i != at, |d| d.text_color(theme::dim()))
                    .hover(|s| s.bg(theme::raised()))
                    .child(name)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.prefs.section = Some(id.clone());
                        cx.notify();
                    }))
            }));
        let (id, title) = sections.get(at).cloned().unwrap_or_default();
        let body = if id == WINDOW.0 {
            self.window_section(cx)
        } else {
            let (plugin, view) = id.split_once('/').unwrap_or((&id, ""));
            div()
                .debug_selector(|| "settings-plugin-section".into())
                .flex()
                .flex_col()
                .gap_3()
                .child(heading(&title, ""))
                .children(self.view_body_with(plugin, view, true, true, cx))
                .into_any_element()
        };
        // Without the daemon's views: why, and what still works.
        // Not while the first attach is still on its way.
        let answered = self.global.attached || self.global.error.is_some();
        let no_views = answered && !sections.iter().any(|(id, _)| id.contains('/'));
        let body = div()
            .flex()
            .flex_col()
            .gap_3()
            .when(no_views, |d| {
                let why = self.global.error.clone();
                d.child(
                    card("The daemon's settings pages are not here")
                        .children(why.map(|e| line(&e)))
                        .child(dim(settings::WAY_BACK)),
                )
            })
            .child(body);
        let sessions: Vec<String> = self
            .ctl
            .sessions
            .iter()
            .filter(|s| s.state != proto::SessionState::Stopped)
            .map(|s| s.session_id.clone())
            .collect();
        div()
            .id("settings-page")
            .debug_selector(|| "settings-page".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(theme::border())
                    .child(div().text_color(theme::fg()).child("Settings"))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::dim())
                                    .child("Changes apply to new sessions"),
                            )
                            .child(
                                button("settings-apply", "Apply to open sessions", theme::accent())
                                    .debug_selector(|| "settings-apply".into())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.send(Cmd::RefreshAll(sessions.clone()));
                                        cx.notify();
                                    })),
                            )
                            .child(
                                button("settings-close", "Close", theme::dim())
                                    .debug_selector(|| "settings-close".into())
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.close_settings(cx)),
                                    ),
                            ),
                    ),
            )
            .child(
                div().flex_1().min_h_0().flex().child(nav).child(
                    div()
                        .id("settings-body")
                        .flex_1()
                        .min_w_0()
                        .overflow_y_scroll()
                        .p_4()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(body),
                ),
            )
            .into_any_element()
    }

    /// What only this window keeps (gui.json).
    fn window_section(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let notify = self.ui.notify;
        let restart = self.ui.auto_restart;
        let window = card("Notifications and updates")
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        toggle("notify", notify).on_click(cx.listener(|this, _, _, cx| {
                            this.ui.notify = !this.ui.notify;
                            this.save_ui();
                            cx.notify();
                        })),
                    )
                    .child(line("Notify me when an agent finishes or waits for me")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(toggle("auto-restart", restart).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.ui.auto_restart = !this.ui.auto_restart;
                            this.auto_restart = this.ui.auto_restart;
                            this.save_ui();
                            cx.notify();
                        },
                    )))
                    .child(line("Restart into a new build by itself when idle")),
            );
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(heading(
                "This window",
                "Kept in gui.json, for this Mac only.",
            ))
            .child(window)
            .into_any_element()
    }
}

fn heading(title: &str, about: &str) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_color(theme::fg()).child(title.to_owned()))
        .child(dim(about))
}

fn card(title: &str) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(theme::border())
        .bg(theme::surface())
        .child(div().text_color(theme::fg()).child(title.to_owned()))
}

fn line(text: &str) -> gpui::Div {
    div().text_sm().child(text.to_owned())
}

fn dim(text: &str) -> gpui::Div {
    div()
        .text_xs()
        .text_color(theme::dim())
        .child(text.to_owned())
}

/// On / Off.
fn toggle(id: &str, on: bool) -> gpui::Stateful<gpui::Div> {
    let key = id.to_owned();
    div()
        .id(SharedString::from(format!("toggle-{id}")))
        .debug_selector(move || format!("toggle-{key}"))
        .flex_none()
        .w(px(44.))
        .px_1()
        .rounded_md()
        .text_xs()
        .text_center()
        .border_1()
        .border_color(theme::border())
        .when(on, |d| d.bg(theme::accent()).text_color(theme::bg()))
        .when(!on, |d| d.text_color(theme::dim()))
        .cursor_pointer()
        .child(if on { "On" } else { "Off" })
}
