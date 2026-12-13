//! The Settings page (ADR 0024): ⚙ in the footer or Cmd-,. Its sections are
//! the daemon's views (ADR 0045, decision 4: `pdh.settings` on the global
//! host), drawn like any other. Here are the list of them and the one
//! section drawn by hand: what only this window keeps.

use gpui::{AnyElement, Context, SharedString, div, prelude::*, px};
use pdh_client::pdh_protocol as proto;
use pdh_client::settings;
use serde_json::{Value, json};

use crate::bridge::Cmd;
use crate::controls;
use crate::theme;
use crate::window::{Root, button, toned_button};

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
        // An older daemon has no such plugin: the page says so.
        let has = self.global.transcript.views.keys();
        if !has
            .into_iter()
            .any(|(plugin, _)| plugin == settings::PLUGIN)
        {
            return;
        }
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
        self.open_menu = None;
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
            .w(px(210.))
            .flex_none()
            .flex()
            .flex_col()
            .gap_0p5()
            .px_3()
            .py_4()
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
                    .text_sm()
                    .cursor_pointer()
                    .when(i == at, |d| d.bg(theme::raised()).text_color(theme::fg()))
                    .when(i != at, |d| d.text_color(theme::dim()))
                    .hover(|s| s.bg(theme::raised()))
                    .child(name)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.prefs.section = Some(id.clone());
                        this.open_menu = None;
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
                .gap_4()
                .child(controls::page_title(&title))
                .children(self.view_body_with(plugin, view, true, true, cx))
                .into_any_element()
        };
        // Without the daemon's views: why, and what still works. Not while
        // the first attach is still on its way.
        let answered = self.global.attached || self.global.error.is_some();
        let ours = |(id, _): &(String, String)| id.starts_with(settings::PLUGIN);
        let missing = answered && !sections.iter().any(ours);
        let body = div()
            .w_full()
            .max_w(px(820.))
            .flex()
            .flex_col()
            .gap_5()
            .when(missing, |d| d.child(self.missing_pages(cx)))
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
                        .px_8()
                        .py_6()
                        .child(body),
                ),
            )
            .into_any_element()
    }

    /// Said in place of the sections a running daemon doesn't have.
    fn missing_pages(&self, cx: &mut Context<Self>) -> gpui::Div {
        let (title, text) = match &self.global.error {
            Some(e) => ("The daemon's settings pages didn't load", e.clone()),
            None => (
                "This daemon is older than this window",
                "It has no pages for most settings. Restarting it brings them in: running turns stop, and sessions resume.".to_owned(),
            ),
        };
        div()
            .p_3()
            .rounded_md()
            .border_1()
            .border_color(theme::yellow())
            .flex()
            .items_center()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_sm().child(title))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::dim())
                            .child(format!("{text} {}", settings::WAY_BACK)),
                    ),
            )
            .child(
                toned_button("settings-restart-daemon", "Restart the daemon", "")
                    .debug_selector(|| "settings-restart-daemon".into())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.send(Cmd::RestartDaemon);
                        cx.notify();
                    })),
            )
    }

    /// What only this window keeps (gui.json).
    fn window_section(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let notify = controls::switch("toggle-notify", self.ui.notify, true).on_click(cx.listener(
            |this, _, _, cx| {
                this.ui.notify = !this.ui.notify;
                this.save_ui();
                cx.notify();
            },
        ));
        let restart = controls::switch("toggle-auto-restart", self.ui.auto_restart, true).on_click(
            cx.listener(|this, _, _, cx| {
                this.ui.auto_restart = !this.ui.auto_restart;
                this.auto_restart = this.ui.auto_restart;
                this.save_ui();
                cx.notify();
            }),
        );
        let row = |label, help, el: gpui::Stateful<gpui::Div>| {
            controls::row(label, help, "", Some(el.into_any_element()), None)
        };
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(controls::page_title("This window"))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(row(
                        "Notifications",
                        "When an agent finishes or waits for you.",
                        notify,
                    ))
                    .child(row(
                        "Restart into new builds",
                        "By itself, once nothing is running or being typed.",
                        restart,
                    )),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme::dim())
                    .child("Kept in gui.json, for this Mac only."),
            )
            .into_any_element()
    }
}
