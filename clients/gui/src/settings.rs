//! The Settings page (ADR 0024): ⚙ in the header or Cmd-,. Agent CLIs
//! (installed, logged in, Log in in a terminal tab), providers and keys
//! (saved to the keychain, never shown again; Test lists the models a key
//! reaches), plugins and patches for new sessions, budgets, and general
//! choices. Everything but the window's own choices lives in the daemon
//! (`settings.*`), which answers with the whole page after each change.
//! Models (ADR 0025): each provider's Models button lists what it reaches;
//! ticked models are all the model pickers show, and the Models section
//! holds codemax's card (`settings/codemax.rs`): its models, stages,
//! limits, friction rules and handback stats (ADR 0029).

use std::collections::HashMap;

use gpui::{AnyElement, Context, Entity, SharedString, div, prelude::*, px};
use pdh_client::pdh_protocol as proto;
use serde_json::{Value, json};

use crate::bridge::Cmd;
use crate::input::TextInput;
use crate::theme;
use crate::window::{Root, button};

mod codemax;

/// The page's sections, in order.
pub const SECTIONS: [&str; 7] = [
    "Agent CLIs",
    "Providers & keys",
    "Models",
    "Plugins",
    "Skills",
    "Budgets",
    "General",
];

/// The window's Settings state.
#[derive(Default)]
pub struct SettingsState {
    pub open: bool,
    pub section: usize,
    /// The page as the daemon last answered (`settings.get`).
    pub page: Option<Value>,
    /// Checks and tests: `cli:<name>` and `test:<provider>`.
    pub results: HashMap<String, Value>,
    /// Text fields by key, made when first drawn.
    pub inputs: HashMap<String, Entity<TextInput>>,
    /// The provider whose model list is open under its card.
    pub models_open: Option<String>,
    /// Codemax's per-signal thresholds are shown.
    pub codemax_advanced: bool,
    /// Model rows the custom-provider editor shows.
    pub custom_rows: usize,
}

/// The credential presets of web search and fetch (their own section).
const WEB_PROVIDERS: [&str; 4] = ["tavily", "exa", "jina", "firecrawl"];

/// `Work Router!` → `work-router`, as the daemon names a custom provider.
fn custom_slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_owned()
}

/// The fields each provider card has: `(key, env or general key, label,
/// secret)`.
fn provider_fields(id: &str) -> Vec<(&'static str, &'static str, bool)> {
    match id {
        "local" => vec![
            (
                "local.base_url",
                "Server address (e.g. http://127.0.0.1:8080/v1, or another machine's)",
                false,
            ),
            (
                "local.model",
                "Model id (Models lists what the server has)",
                false,
            ),
            (
                "local.context_window",
                "Context window in tokens (e.g. 128000)",
                false,
            ),
            (
                "LOCAL_API_KEY",
                "API key (if the server asks for one)",
                true,
            ),
        ],
        "local-anthropic" => vec![
            (
                "local_anthropic.base_url",
                "Server address (e.g. http://127.0.0.1:8080, with or without /v1)",
                false,
            ),
            (
                "local_anthropic.model",
                "Model id (Models lists what the server has)",
                false,
            ),
            (
                "local_anthropic.context_window",
                "Context window in tokens (e.g. 128000)",
                false,
            ),
            (
                "ANTHROPIC_LOCAL_API_KEY",
                "API key (if the server asks for one)",
                true,
            ),
        ],
        "commandcode" => vec![("COMMAND_CODE_API_KEY", "Provider API key", true)],
        "anthropic" => vec![("ANTHROPIC_API_KEY", "Console API key", true)],
        "anthropic-oauth" => vec![(
            "CLAUDE_CODE_OAUTH_TOKEN",
            "Token from `claude setup-token` (bills Extra Usage)",
            true,
        )],
        _ => Vec::new(),
    }
}

impl Root {
    pub(crate) fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.prefs.open = true;
        self.archive.open = false;
        self.tasks.open = false;
        self.automations.open = false;
        self.send(Cmd::SettingsGet);
        cx.notify();
    }

    pub(crate) fn close_settings(&mut self, cx: &mut Context<Self>) {
        self.prefs.open = false;
        // Nothing typed into a key field outlives the page.
        self.prefs.inputs.clear();
        cx.notify();
    }

    /// A text field for `key`, made on first use.
    fn field(
        &mut self,
        key: &str,
        placeholder: &str,
        secret: bool,
        cx: &mut Context<Self>,
    ) -> Entity<TextInput> {
        self.prefs
            .inputs
            .entry(key.to_owned())
            .or_insert_with(|| {
                cx.new(|cx| {
                    if secret {
                        TextInput::secret(placeholder, cx)
                    } else {
                        TextInput::new(placeholder, false, cx)
                    }
                })
            })
            .clone()
    }

    /// A filter field: the page redraws as it is typed into.
    fn filter_field(&mut self, key: &str, cx: &mut Context<Self>) -> Entity<TextInput> {
        if let Some(f) = self.prefs.inputs.get(key) {
            return f.clone();
        }
        let input = cx.new(|cx| TextInput::new("filter", false, cx));
        cx.observe(&input, |_, _, cx| cx.notify()).detach();
        self.prefs.inputs.insert(key.to_owned(), input.clone());
        input
    }

    /// Opens (asking the daemon) or closes `provider`'s model list.
    pub(crate) fn toggle_models(&mut self, provider: &str, cx: &mut Context<Self>) {
        if self.prefs.models_open.as_deref() == Some(provider) {
            self.prefs.models_open = None;
        } else {
            self.prefs.models_open = Some(provider.to_owned());
            self.prefs
                .results
                .insert(format!("models:{provider}"), json!({ "pending": true }));
            self.send(Cmd::SettingsModels(provider.to_owned()));
        }
        cx.notify();
    }

    /// The open model list under `provider`'s card: filter, tick all or
    /// none (of the shown), and a tick per model.
    fn models_list(
        &mut self,
        provider: &str,
        page: &Value,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        if self.prefs.models_open.as_deref() != Some(provider) {
            return None;
        }
        let result = self
            .prefs
            .results
            .get(&format!("models:{provider}"))?
            .clone();
        if result["pending"] == true {
            return Some(dim("listing models…"));
        }
        if result["ok"] != true {
            return Some(line(&format!(
                "✗ {}",
                result["error"].as_str().unwrap_or("failed")
            )));
        }
        let filter = self.filter_field(&format!("filter:{provider}"), cx);
        let needle = filter.read(cx).text().trim().to_lowercase();
        let ticked = picked_ids(page);
        let shown: Vec<Value> = result["models"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|m| {
                needle.is_empty()
                    || m["id"]
                        .as_str()
                        .is_some_and(|id| id.to_lowercase().contains(&needle))
            })
            .collect();
        let ids: Vec<String> = shown
            .iter()
            .filter_map(|m| m["id"].as_str().map(str::to_owned))
            .collect();
        let (all, none) = (ids.clone(), ids);
        let mut list = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(input_box(filter)))
                    .child(
                        button(&format!("tick-all-{provider}"), "Tick all", theme::accent())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send(Cmd::SettingsPick {
                                    ids: all.clone(),
                                    on: true,
                                });
                                cx.notify();
                            })),
                    )
                    .child(
                        button(
                            &format!("untick-all-{provider}"),
                            "Untick all",
                            theme::dim(),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.send(Cmd::SettingsPick {
                                ids: none.clone(),
                                on: false,
                            });
                            cx.notify();
                        })),
                    ),
            )
            .child(dim(&format!(
                "{} shown · ticked models are all the model pickers show (none ticked: all)",
                shown.len()
            )));
        for m in shown {
            let id = m["id"].as_str().unwrap_or_default().to_owned();
            let on = ticked.contains(&id);
            let pick = id.clone();
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        toggle(&format!("pick-{id}"), on, true).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.send(Cmd::SettingsPick {
                                    ids: vec![pick.clone()],
                                    on: !on,
                                });
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .child(id.clone()),
                    )
                    .child(dim(&model_facts(&m))),
            );
        }
        Some(list)
    }

    /// A Models button for `provider`'s card.
    fn models_button(
        &mut self,
        provider: &str,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let open = self.prefs.models_open.as_deref() == Some(provider);
        let p = provider.to_owned();
        button(
            &format!("models-{provider}"),
            if open { "Hide models" } else { "Models" },
            theme::accent(),
        )
        .debug_selector({
            let p = provider.to_owned();
            move || format!("models-{p}")
        })
        .on_click(cx.listener(move |this, _, _, cx| this.toggle_models(&p, cx)))
    }

    /// What `key`'s field holds, then clears it.
    fn take_field(&mut self, key: &str, cx: &mut Context<Self>) -> Option<String> {
        let input = self.prefs.inputs.get(key)?.clone();
        let text = input.read(cx).text().trim().to_owned();
        input.update(cx, |i, cx| i.set_text("", cx));
        (!text.is_empty()).then_some(text)
    }

    /// Settings → General → Archive: the days typed, as a number.
    pub(crate) fn save_archive_days(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self.take_field("archive-after-days", cx) else {
            return;
        };
        match text.trim_end_matches("days").trim().parse::<u64>() {
            Ok(days) => self.send(Cmd::SettingsGeneral(json!({ "archive_after_days": days }))),
            Err(_) => {
                self.note = Some(format!(
                    "Archive after: {text:?} is not a number of days (0 never)"
                ));
            }
        }
        cx.notify();
    }

    /// Saves a provider card's fields: keys to the keychain, region and
    /// profile to the settings file.
    pub(crate) fn save_provider(&mut self, id: &str, cx: &mut Context<Self>) {
        let mut general = serde_json::Map::new();
        for (key, _, secret) in provider_fields(id) {
            let Some(value) = self.take_field(&format!("{id}:{key}"), cx) else {
                continue;
            };
            if secret {
                self.send(Cmd::SettingsCredential(proto::SettingsCredential {
                    name: key.into(),
                    value: Some(value),
                }));
            } else if let Some((table, k)) = key.split_once('.') {
                // `aws.region`, `local.base_url`, …: general settings.
                let t = general.entry(table).or_insert_with(|| json!({}));
                t[k] = json!(value);
            }
        }
        if !general.is_empty() {
            self.send(Cmd::SettingsGeneral(Value::Object(general)));
        }
        self.status = "saved".into();
        cx.notify();
    }

    /// Saves the compaction limit typed for `id` (ADR 0031 decision 3);
    /// an empty field clears it back to the default.
    pub(crate) fn save_context_limit(&mut self, id: &str, cx: &mut Context<Self>) {
        let value = self
            .take_field(&format!("limit:{id}"), cx)
            .map_or(Value::Null, |t| json!(t));
        self.send(Cmd::SettingsGeneral(
            json!({ "context_limits": { id: value } }),
        ));
        self.status = "saved".into();
        cx.notify();
    }

    /// Removes a provider's saved keys.
    pub(crate) fn remove_provider(&mut self, id: &str, cx: &mut Context<Self>) {
        for (key, _, secret) in provider_fields(id) {
            if secret {
                self.send(Cmd::SettingsCredential(proto::SettingsCredential {
                    name: key.into(),
                    value: None,
                }));
            }
        }
        cx.notify();
    }

    /// Opens a CLI's login in a terminal tab: the main session's, or the
    /// open session's when there is no main session yet.
    pub(crate) fn settings_login(&mut self, cmd: &str, cx: &mut Context<Self>) {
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
        let section = self.prefs.section;
        let nav = div()
            .w(px(190.))
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .p_3()
            .border_r_1()
            .border_color(theme::border())
            .children(SECTIONS.iter().enumerate().map(|(i, name)| {
                div()
                    .id(SharedString::from(format!("settings-nav-{i}")))
                    .debug_selector(move || format!("settings-nav-{i}"))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .when(i == section, |d| {
                        d.bg(theme::raised()).text_color(theme::fg())
                    })
                    .when(i != section, |d| d.text_color(theme::dim()))
                    .hover(|s| s.bg(theme::raised()))
                    .child(*name)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.prefs.section = i;
                        cx.notify();
                    }))
            }));
        let body = match self.prefs.page.clone() {
            None => div()
                .text_color(theme::dim())
                .child("Loading settings…")
                .into_any_element(),
            Some(page) => match section {
                0 => self.clis_section(&page, cx),
                1 => self.providers_section(&page, cx),
                2 => self.models_section(&page, cx),
                3 => self.plugins_section(&page, cx),
                4 => self.skills_section(&page, cx),
                5 => self.budgets_section(&page, cx),
                _ => self.general_section(&page, cx),
            },
        };
        let sessions: Vec<String> = self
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

    fn clis_section(&mut self, page: &Value, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div().flex().flex_col().gap_3().child(heading(
            "Agent CLIs",
            "The command-line agents PDH drives. Log in opens the CLI's own sign-in in a terminal tab.",
        ));
        for cli in page["clis"].as_array().cloned().unwrap_or_default() {
            let name = cli["name"].as_str().unwrap_or_default().to_owned();
            let cli = self
                .prefs
                .results
                .get(&format!("cli:{name}"))
                .cloned()
                .unwrap_or(cli);
            let installed = cli["installed"] == true;
            let login = match cli["logged_in"].as_bool() {
                Some(true) => format!(
                    "✓ logged in{}",
                    cli["login_detail"]
                        .as_str()
                        .map(|d| format!(" ({d})"))
                        .unwrap_or_default()
                ),
                Some(false) => "✗ not logged in".into(),
                None if installed => "? can't tell if it is logged in".into(),
                None => String::new(),
            };
            let status = if installed {
                format!(
                    "✓ {}{}",
                    cli["version"].as_str().unwrap_or("installed"),
                    if login.is_empty() {
                        String::new()
                    } else {
                        format!(" · {login}")
                    }
                )
            } else {
                format!(
                    "not installed · {}",
                    cli["install"].as_str().unwrap_or_default()
                )
            };
            let cmd = cli["login_cmd"].as_str().unwrap_or_default().to_owned();
            let check = name.clone();
            // Claude Code on your plan is a model provider too (claude-plan).
            let models = (name == "claude").then(|| self.models_button("claude-plan", cx));
            let list = if name == "claude" {
                self.models_list("claude-plan", page, cx)
            } else {
                None
            };
            col = col.child(
                card(cli["title"].as_str().unwrap_or(&name))
                    .child(line(&status))
                    .child(dim(cli["used_by"].as_str().unwrap_or_default()))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .when(installed, |d| {
                                d.child(
                                    button(&format!("login-{name}"), "Log in", theme::accent())
                                        .debug_selector({
                                            let n = name.clone();
                                            move || format!("login-{n}")
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.settings_login(&cmd, cx)
                                        })),
                                )
                            })
                            .child(
                                button(&format!("check-{name}"), "Check again", theme::dim())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.send(Cmd::SettingsCheck(check.clone()));
                                        cx.notify();
                                    })),
                            )
                            .children(models),
                    )
                    .children(list),
            );
        }
        col.into_any_element()
    }

    fn providers_section(&mut self, page: &Value, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div().flex().flex_col().gap_3().child(heading(
            "Providers & keys",
            "Keys go to your macOS keychain and are never shown again. Test lists the models a key reaches.",
        ));
        if page["keychain"] != true {
            col = col.child(line(
                "This daemon has no keychain: keys can't be saved here.",
            ));
        }
        let mut provider_envs: Vec<String> = Vec::new();
        for p in page["providers"].as_array().cloned().unwrap_or_default() {
            let id = p["id"].as_str().unwrap_or_default().to_owned();
            let stored = p["stored"] == true;
            let mut c = card(p["title"].as_str().unwrap_or(&id)).child(dim(if stored {
                "✓ a key is saved"
            } else {
                "no key saved"
            }));
            for (key, label, secret) in provider_fields(&id) {
                provider_envs.push(key.to_owned());
                let field = self.field(&format!("{id}:{key}"), label, secret, cx);
                let current = key
                    .split_once('.')
                    .and_then(|(t, k)| match &page["general"][t][k] {
                        Value::String(v) => Some(v.clone()),
                        Value::Number(n) => Some(n.to_string()),
                        _ => None,
                    })
                    .map(|v| format!("now: {v}"));
                c = c.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_px()
                        .child(dim(&current.map_or_else(
                            || label.to_owned(),
                            |n| format!("{label} · {n}"),
                        )))
                        .child(input_box(field)),
                );
            }
            if let Some(result) = self.prefs.results.get(&format!("test:{id}")) {
                c = c.child(line(&test_line(result)));
            }
            let (save, remove, test) = (id.clone(), id.clone(), id.clone());
            let models = self.models_button(&id, cx);
            let list = self.models_list(&id, page, cx);
            c = c.child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        button(&format!("save-{id}"), "Save", theme::accent())
                            .debug_selector({
                                let id = id.clone();
                                move || format!("save-{id}")
                            })
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.save_provider(&save, cx)),
                            ),
                    )
                    .child(
                        button(&format!("test-{id}"), "Test", theme::accent())
                            .debug_selector({
                                let id = id.clone();
                                move || format!("test-{id}")
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.prefs
                                    .results
                                    .insert(format!("test:{test}"), json!({ "pending": true }));
                                this.send(Cmd::SettingsTest(test.clone()));
                                cx.notify();
                            })),
                    )
                    .child(models)
                    .when(stored, |d| {
                        d.child(
                            button(&format!("remove-{id}"), "Remove", theme::red()).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.remove_provider(&remove, cx)
                                }),
                            ),
                        )
                    }),
            );
            col = col.child(c.children(list));
        }
        col = col.child(self.custom_providers_card(page, cx));
        let web_shown = crate::WEB_ENABLED && page["web"] != "compiled-out";
        let is_web = |k: &Value| {
            k["provider"]
                .as_str()
                .is_some_and(|p| WEB_PROVIDERS.contains(&p))
        };
        let creds = page["credentials"].as_array().cloned().unwrap_or_default();
        if web_shown {
            let on = page["web"] != false;
            let mut web = card("Web search & fetch").child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        toggle("web", on, true).on_click(cx.listener(move |this, _, _, cx| {
                            this.send(Cmd::SettingsGeneral(json!({ "web": !on })));
                            cx.notify();
                        })),
                    )
                    .child(dim(if on {
                        "New sessions can search and fetch the web."
                    } else {
                        "Off: new sessions have no web search or fetch."
                    })),
            );
            for k in creds.iter().filter(|k| is_web(k)) {
                web = web.child(self.key_row(k, cx));
            }
            col = col.child(web);
        }
        // Every other key: GitHub, …
        let mut others = card("Other keys");
        for k in creds.iter().filter(|k| !is_web(k)) {
            let env = k["env"].as_str().unwrap_or_default();
            if provider_envs.iter().any(|e| e == env) {
                continue;
            }
            others = others.child(self.key_row(k, cx));
        }
        col.child(others).into_any_element()
    }

    /// One saved-or-not key of the credential list: its field, Save and
    /// Remove.
    fn key_row(&mut self, k: &Value, cx: &mut Context<Self>) -> gpui::Div {
        let env = k["env"].as_str().unwrap_or_default().to_owned();
        let stored = k["stored"] == true;
        let field = self.field(&format!("key:{env}"), &env, true, cx);
        let (save, remove) = (env.clone(), env.clone());
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(line(&format!(
                "{} · {}{}",
                k["provider"].as_str().unwrap_or_default(),
                env,
                if stored { " · ✓ saved" } else { "" }
            )))
            .child(dim(k["help"].as_str().unwrap_or_default()))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(div().flex_1().child(input_box(field)))
                    .child(
                        button(&format!("save-key-{env}"), "Save", theme::accent()).on_click(
                            cx.listener(move |this, _, _, cx| {
                                if let Some(v) = this.take_field(&format!("key:{save}"), cx) {
                                    this.send(Cmd::SettingsCredential(proto::SettingsCredential {
                                        name: save.clone(),
                                        value: Some(v),
                                    }));
                                }
                                cx.notify();
                            }),
                        ),
                    )
                    .when(stored, |d| {
                        d.child(
                            button(&format!("remove-key-{env}"), "Remove", theme::red()).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.send(Cmd::SettingsCredential(proto::SettingsCredential {
                                        name: remove.clone(),
                                        value: None,
                                    }));
                                    cx.notify();
                                }),
                            ),
                        )
                    }),
            )
    }

    /// What `key`'s field holds, kept in the field.
    fn peek_field(&self, key: &str, cx: &Context<Self>) -> String {
        self.prefs
            .inputs
            .get(key)
            .map(|i| i.read(cx).text().trim().to_owned())
            .unwrap_or_default()
    }

    /// The custom provider the editor describes (key not included).
    fn custom_request(&self, cx: &Context<Self>) -> proto::SettingsCustomProvider {
        let models = (0..self.prefs.custom_rows)
            .map(|i| {
                json!({ "id": self.peek_field(&format!("cp:model-id:{i}"), cx),
                        "name": self.peek_field(&format!("cp:model-name:{i}"), cx) })
            })
            .filter(|m| m["id"] != "")
            .collect();
        proto::SettingsCustomProvider {
            name: self.peek_field("cp:name", cx),
            base_url: self.peek_field("cp:base_url", cx),
            models,
            context_window: self
                .peek_field("cp:context", cx)
                .replace(['_', ','], "")
                .parse()
                .ok(),
            api_key: None,
            remove: false,
        }
    }

    /// Custom providers, Save, Test and Remove act on the one the editor
    /// holds; the list above it loads one into the editor.
    pub(crate) fn custom_save(&mut self, cx: &mut Context<Self>) {
        let mut req = self.custom_request(cx);
        if req.name.is_empty() || req.base_url.is_empty() {
            self.note = Some("A custom provider needs a name and a base URL".into());
            cx.notify();
            return;
        }
        req.api_key = self.take_field("cp:key", cx);
        self.send(Cmd::SettingsCustomProvider(req));
        self.status = "saved".into();
        cx.notify();
    }

    pub(crate) fn custom_remove(&mut self, cx: &mut Context<Self>) {
        let mut req = self.custom_request(cx);
        if req.name.is_empty() {
            return;
        }
        req.remove = true;
        self.send(Cmd::SettingsCustomProvider(req));
        self.custom_load(None, cx);
    }

    pub(crate) fn custom_test(&mut self, cx: &mut Context<Self>) {
        let slot = custom_slug(&self.peek_field("cp:name", cx));
        if slot.is_empty() {
            return;
        }
        let provider = format!("custom:{slot}");
        self.prefs
            .results
            .insert(format!("test:{provider}"), json!({ "pending": true }));
        self.send(Cmd::SettingsTest(provider));
        cx.notify();
    }

    /// Fills the editor from a saved provider (`None`: empties it).
    pub(crate) fn custom_load(&mut self, saved: Option<&Value>, cx: &mut Context<Self>) {
        let models = saved
            .and_then(|s| s["models"].as_array().cloned())
            .unwrap_or_default();
        self.prefs.custom_rows = models.len().max(1);
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let set = |this: &mut Self, key: &str, value: String, cx: &mut Context<Self>| {
            let secret = key == "cp:key";
            let input = this.field(key, "", secret, cx);
            input.update(cx, |i, cx| i.set_text(&value, cx));
        };
        let empty = Value::Null;
        let s = saved.unwrap_or(&empty);
        set(self, "cp:name", text(&s["name"]), cx);
        set(self, "cp:base_url", text(&s["base_url"]), cx);
        set(
            self,
            "cp:context",
            s["context_window"]
                .as_u64()
                .map(|n| n.to_string())
                .unwrap_or_default(),
            cx,
        );
        set(self, "cp:key", String::new(), cx);
        for i in 0..self.prefs.custom_rows.max(models.len()) {
            let m = models.get(i).unwrap_or(&empty);
            set(self, &format!("cp:model-id:{i}"), text(&m["id"]), cx);
            set(self, &format!("cp:model-name:{i}"), text(&m["name"]), cx);
        }
        cx.notify();
    }

    fn custom_providers_card(&mut self, page: &Value, cx: &mut Context<Self>) -> gpui::Div {
        let mut c = card("Custom providers").child(dim(
            "Any endpoint that speaks the Anthropic Messages API with a bearer key. Models you list here appear in the pickers as <name>/<model id>.",
        ));
        for (i, p) in page["custom_providers"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .enumerate()
        {
            let name = p["name"].as_str().unwrap_or_default().to_owned();
            let models = p["models"].as_array().map_or(0, Vec::len);
            let slot = p["slot"].as_str().unwrap_or_default().to_owned();
            let saved = p.clone();
            let mut row = div().flex().flex_col().gap_1().child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(format!(
                        "{name} · {} · {models} model(s){}",
                        p["base_url"].as_str().unwrap_or_default(),
                        if p["stored"] == true {
                            " · ✓ key saved"
                        } else {
                            ""
                        }
                    )))
                    .child(
                        button(&format!("custom-edit-{i}"), "Edit", theme::accent())
                            .debug_selector(move || format!("custom-edit-{i}"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.custom_load(Some(&saved), cx)
                            })),
                    ),
            );
            if let Some(r) = self.prefs.results.get(&format!("test:custom:{slot}")) {
                row = row.child(line(&test_line(r)));
            }
            c = c.child(row);
        }
        let rows = self.prefs.custom_rows.max(1);
        c = c.child(dim("Add or edit one:"));
        for (key, label, secret) in [
            ("cp:name", "Name (e.g. Work router)", false),
            (
                "cp:base_url",
                "Base URL (e.g. https://router.example.com, with or without /v1)",
                false,
            ),
            (
                "cp:key",
                "API key (bearer; empty keeps the saved one)",
                true,
            ),
            ("cp:context", "Context window in tokens (optional)", false),
        ] {
            let field = self.field(key, label, secret, cx);
            c = c.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_px()
                    .child(dim(label))
                    .child(input_box(field)),
            );
        }
        c = c.child(dim("Models (id, then the name the pickers show):"));
        for i in 0..rows {
            let id = self.field(&format!("cp:model-id:{i}"), "model id", false, cx);
            let name = self.field(&format!("cp:model-name:{i}"), "display name", false, cx);
            c = c.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(input_box(id)))
                    .child(div().flex_1().child(input_box(name)))
                    .child(
                        button(&format!("custom-del-model-{i}"), "✕", theme::red())
                            .debug_selector(move || format!("custom-del-model-{i}"))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.custom_drop_model(i, cx)),
                            ),
                    ),
            );
        }
        if let Some(r) = self.prefs.results.get(&format!(
            "test:custom:{}",
            custom_slug(&self.peek_field("cp:name", cx))
        )) {
            c = c.child(line(&test_line(r)));
        }
        c.child(
            div()
                .flex()
                .gap_2()
                .child(
                    button("custom-add-model", "Add model", theme::dim())
                        .debug_selector(|| "custom-add-model".to_owned())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.prefs.custom_rows = this.prefs.custom_rows.max(1) + 1;
                            cx.notify();
                        })),
                )
                .child(
                    button("custom-save", "Save", theme::accent())
                        .debug_selector(|| "custom-save".to_owned())
                        .on_click(cx.listener(|this, _, _, cx| this.custom_save(cx))),
                )
                .child(
                    button("custom-test", "Test", theme::accent())
                        .debug_selector(|| "custom-test".to_owned())
                        .on_click(cx.listener(|this, _, _, cx| this.custom_test(cx))),
                )
                .child(
                    button("custom-remove", "Remove", theme::red())
                        .debug_selector(|| "custom-remove".to_owned())
                        .on_click(cx.listener(|this, _, _, cx| this.custom_remove(cx))),
                ),
        )
    }

    /// Drops model row `i`, moving the rows below it up.
    pub(crate) fn custom_drop_model(&mut self, i: usize, cx: &mut Context<Self>) {
        let rows = self.prefs.custom_rows.max(1);
        for j in i..rows {
            for kind in ["id", "name"] {
                let next = if j + 1 < rows {
                    self.peek_field(&format!("cp:model-{kind}:{}", j + 1), cx)
                } else {
                    String::new()
                };
                let input = self.field(&format!("cp:model-{kind}:{j}"), "", false, cx);
                input.update(cx, |t, cx| t.set_text(&next, cx));
            }
        }
        self.prefs.custom_rows = rows.saturating_sub(1).max(1);
        cx.notify();
    }

    fn models_section(&mut self, page: &Value, cx: &mut Context<Self>) -> AnyElement {
        let ticked = picked_ids(page);
        let mut list = card("Models the pickers show").child(dim(if ticked.is_empty() {
            "None ticked, so pickers show every model. Tick models from a provider's Models button (Providers & keys, or Claude Code under Agent CLIs)."
        } else {
            "Untick one to hide it. A ticked model whose provider a profile lacks brings that provider into new sessions when its key is saved."
        }));
        let default_limit = page["context_limit_default"].as_u64().unwrap_or(512_000);
        for id in &ticked {
            let un = id.clone();
            let limit = page["context_limits"][id.as_str()].as_u64();
            let hint = match limit {
                Some(n) => format!("compacts at {n}"),
                None => format!("compacts at {default_limit} (default)"),
            };
            let field = self.field(&format!("limit:{id}"), &hint, false, cx);
            field.update(cx, |f, _| f.set_placeholder(&hint));
            let set = id.clone();
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .child(id.clone()),
                    )
                    .child(div().w(px(220.)).child(input_box(field)))
                    .child(
                        button(&format!("limit-{id}"), "Set", theme::accent())
                            .debug_selector({
                                let id = id.clone();
                                move || format!("limit-{id}")
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.save_context_limit(&set, cx);
                            })),
                    )
                    .child(
                        button(&format!("untick-{id}"), "Untick", theme::dim()).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.send(Cmd::SettingsPick {
                                    ids: vec![un.clone()],
                                    on: false,
                                });
                                cx.notify();
                            }),
                        ),
                    ),
            );
        }
        let cm = &page["codemax"];
        let choices = codemax_choices(
            &ticked,
            &[
                cm["plan"].as_str().unwrap_or_default(),
                cm["implement"].as_str().unwrap_or_default(),
                cm["review_model"].as_str().unwrap_or_default(),
            ],
        );
        let codemax = self.codemax_card(page, &choices, cx);
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(heading(
                "Models",
                "Which models the model pickers show, when each compacts its context (Set; empty: the default), and codemax's models.",
            ))
            .child(list)
            .child(codemax)
            .into_any_element()
    }

    /// Settings → Skills (ADR 0035): which skills the prompt's index lists.
    /// The profile's own are always listed; others only when ticked.
    /// `load_skill` still loads any skill by name.
    fn skills_section(&mut self, page: &Value, cx: &mut Context<Self>) -> AnyElement {
        let skills = &page["skills"];
        let listed = skills["listed_tokens"].as_u64().unwrap_or(0);
        let all = skills["all_tokens"].as_u64().unwrap_or(0);
        let mut col = div().flex().flex_col().gap_3().child(heading(
            "Skills",
            "Which skills the prompt lists by name and description. PDH's own are always listed; tick others to list them too. An agent can still load any skill by name.",
        ));
        let mut list = card("Skills in the prompt").child(
            div()
                .debug_selector(|| "skills-total".into())
                .text_xs()
                .text_color(theme::dim())
                .child(format!(
                    "about {listed} tokens per request now · {all} with every skill listed"
                )),
        );
        for s in skills["skills"].as_array().cloned().unwrap_or_default() {
            let name = s["name"].as_str().unwrap_or_default().to_owned();
            let on = s["on"] == true;
            let builtin = s["builtin"] == true;
            let folder = s["folder"].as_str().unwrap_or_default();
            let where_ = if builtin {
                "PDH".to_owned()
            } else {
                folder
                    .rsplit('/')
                    .nth(1)
                    .map_or_else(|| folder.to_owned(), |p| format!("~/{p}/skills"))
            };
            let n = name.clone();
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().w(px(200.)).truncate().child(name.clone()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(theme::dim())
                            .child(format!(
                                "{where_} · {} tokens · {}",
                                s["tokens"].as_u64().unwrap_or(0),
                                s["description"].as_str().unwrap_or_default()
                            )),
                    )
                    .child(
                        toggle(&format!("skill-{name}"), on, !builtin).when(!builtin, |d| {
                            d.on_click(cx.listener(move |this, _, _, cx| {
                                this.send(Cmd::SettingsGeneral(
                                    json!({ "skills": { n.clone(): !on } }),
                                ));
                                cx.notify();
                            }))
                        }),
                    ),
            );
        }
        col = col.child(list);
        col.into_any_element()
    }

    fn plugins_section(&mut self, page: &Value, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div().flex().flex_col().gap_3().child(heading(
            "Plugins",
            &format!(
                "The {} profile's plugins and patches, for every new session.",
                page["general"]["default_profile"]
                    .as_str()
                    .unwrap_or("default")
            ),
        ));
        let mut plugins = card("Plugins");
        for p in page["plugins"].as_array().cloned().unwrap_or_default() {
            let slot = p["slot"].as_str().unwrap_or_default().to_owned();
            let on = p["enabled"] == true;
            let required = p["required"] == true;
            let s = slot.clone();
            plugins = plugins.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().w(px(150.)).truncate().child(slot.clone()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(theme::dim())
                            .child(if required {
                                format!(
                                    "{} · needed by every session",
                                    p["source"].as_str().unwrap_or_default()
                                )
                            } else {
                                p["source"].as_str().unwrap_or_default().to_owned()
                            }),
                    )
                    .child(
                        toggle(&format!("plugin-{slot}"), on, !required).when(!required, |d| {
                            d.on_click(cx.listener(move |this, _, _, cx| {
                                this.send(Cmd::SettingsPlugin {
                                    slot: s.clone(),
                                    enabled: !on,
                                });
                                cx.notify();
                            }))
                        }),
                    ),
            );
        }
        let mut patches = card("Patches every new session starts with");
        for p in page["patches"].as_array().cloned().unwrap_or_default() {
            let name = p["name"].as_str().unwrap_or_default().to_owned();
            let on = p["on"] == true;
            let n = name.clone();
            patches = patches.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().w(px(150.)).truncate().child(name.clone()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(theme::dim())
                            .child(p["about"].as_str().unwrap_or_default().to_owned()),
                    )
                    .child(
                        toggle(&format!("patch-{name}"), on, true).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.send(Cmd::SettingsPatch {
                                    name: n.clone(),
                                    on: !on,
                                });
                                cx.notify();
                            },
                        )),
                    ),
            );
        }
        col = col.child(plugins).child(patches);
        col.into_any_element()
    }

    fn budgets_section(&mut self, page: &Value, cx: &mut Context<Self>) -> AnyElement {
        let b = &page["budgets"];
        let mut c = card("Budgets for new sessions").child(dim(
            "Empty means no limit. When a per-session or per-agent budget is spent, PDH asks you before going on; the daily one is a hard stop.",
        ));
        for (key, title) in [
            ("daily_budget", "Per day"),
            ("session_budget", "Per session"),
            ("budget", "Per agent run"),
        ] {
            let tokens = self.field(&format!("budget:{key}:tokens"), "tokens", false, cx);
            let dollars = self.field(&format!("budget:{key}:dollars"), "dollars", false, cx);
            let now = [
                b[key]["tokens"].as_u64().map(|t| format!("{t} tokens")),
                b[key]["dollars"].as_f64().map(|d| format!("${d}")),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
            c = c.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().w(px(130.)).child(title))
                    .child(div().w(px(140.)).child(input_box(tokens)))
                    .child(div().w(px(110.)).child(input_box(dollars)))
                    .child(dim(if now.is_empty() { "no limit" } else { &now })),
            );
        }
        let ask = b["ask_to_extend"].as_bool().unwrap_or(true);
        c = c
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(toggle("budget-ask", ask, true).on_click(cx.listener(move |this, _, _, cx| {
                        this.send(Cmd::SettingsBudgets(json!({ "ask_to_extend": !ask })));
                        cx.notify();
                    })))
                    .child(line("Ask me to extend a spent budget")),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        button("budgets-save", "Save", theme::accent())
                            .debug_selector(|| "budgets-save".into())
                            .on_click(cx.listener(|this, _, _, cx| this.save_budgets(cx))),
                    )
                    .child(
                        button("budgets-clear", "Clear all", theme::red()).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.send(Cmd::SettingsBudgets(json!({
                                    "daily_budget": null, "session_budget": null, "budget": null })));
                                cx.notify();
                            },
                        )),
                    ),
            );
        c.into_any_element()
    }

    /// Saves the budget fields that were filled in.
    pub(crate) fn save_budgets(&mut self, cx: &mut Context<Self>) {
        let mut out = serde_json::Map::new();
        for key in ["daily_budget", "session_budget", "budget"] {
            let tokens = self
                .take_field(&format!("budget:{key}:tokens"), cx)
                .and_then(|t| t.replace(['_', ','], "").parse::<u64>().ok());
            let dollars = self
                .take_field(&format!("budget:{key}:dollars"), cx)
                .and_then(|d| d.trim_start_matches('$').parse::<f64>().ok());
            if tokens.is_some() || dollars.is_some() {
                let mut b = serde_json::Map::new();
                if let Some(t) = tokens {
                    b.insert("tokens".into(), json!(t));
                }
                if let Some(d) = dollars {
                    b.insert("dollars".into(), json!(d));
                }
                out.insert(key.into(), Value::Object(b));
            }
        }
        if !out.is_empty() {
            self.send(Cmd::SettingsBudgets(Value::Object(out)));
        }
        cx.notify();
    }

    fn general_section(&mut self, page: &Value, cx: &mut Context<Self>) -> AnyElement {
        let chosen = page["general"]["default_profile"]
            .as_str()
            .unwrap_or("coding")
            .to_owned();
        let mut profiles = card("Default profile for new sessions").child(dim(
            "Also what the New session dialog picks first, and the profile Plugins shows.",
        ));
        let mut row = div().flex().flex_wrap().gap_2();
        for name in page["general"]["profiles"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|p| p.as_str().map(str::to_owned))
        {
            let on = name == chosen;
            let n = name.clone();
            row = row.child(
                button(
                    &format!("profile-{name}"),
                    &name,
                    if on { theme::accent() } else { theme::dim() },
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.send(Cmd::SettingsGeneral(json!({ "default_profile": n })));
                    if let Some(p) = this.profiles.iter().find(|p| p.name == n) {
                        this.ui.last_profile = Some(p.path.clone());
                        this.save_ui();
                    }
                    cx.notify();
                })),
            );
        }
        profiles = profiles.child(row);
        // Code mode (ADR 0030): new sessions start with it; the header's
        // chip and `/codemode` switch one session.
        let code_mode = page["general"]["code_mode"] == true;
        let code = card("Code mode").child(dim(
            "The agent batches tool calls in one code.run script instead of calling them one by one. Switch it per session with the header's Code mode chip or /codemode.",
        )).child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(toggle("code-mode-default", code_mode, true).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.send(Cmd::SettingsGeneral(json!({ "code_mode": !code_mode })));
                        cx.notify();
                    },
                )))
                .child(line("Code mode for new sessions")),
        );
        // Automations (ADR 0041): may they approve their own merges?
        let auto_merge = page["general"]["automation_auto_merge"] == true;
        let automations = card("Automations").child(dim(
            "When on, an automation with Auto-merge on approves its own self.merge / task.merge once checks, eval and review pass. self.upgrade, pushes, promotes and budget extensions still ask you.",
        )).child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(toggle("automation-auto-merge", auto_merge, true).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.send(Cmd::SettingsGeneral(json!({ "automation_auto_merge": !auto_merge })));
                        cx.notify();
                    },
                )))
                .child(line("Auto-approve merges in automations")),
        );
        let hint = page["general"]["agent_step_limit"].as_u64().map_or_else(
            || "Use profile or agent default".to_owned(),
            |n| format!("{n} steps"),
        );
        let field = self.field("agent-step-limit", &hint, false, cx);
        field.update(cx, |f, _| f.set_placeholder(&hint));
        let steps = card("Agent step limit")
            .child(dim("Steps per turn before asking to continue. Applies to new sessions and when you refresh a session. Leave blank to use profile or agent defaults."))
            .child(
                div().flex().items_center().gap_2()
                    .child(div().w(px(240.)).child(input_box(field)))
                    .child(button("save-agent-step-limit", "Set", theme::accent()).on_click(
                        cx.listener(|this, _, _, cx| {
                            let value = this.take_field("agent-step-limit", cx).map_or(Value::Null, |v| json!(v));
                            this.send(Cmd::SettingsGeneral(json!({ "agent_step_limit": value })));
                            cx.notify();
                        }),
                    )),
            );
        // Archive (ADR 0036): days without activity before a session
        // archives itself.
        let days = page["general"]["archive_after_days"].as_u64().unwrap_or(14);
        let hint = if days == 0 {
            "Never".to_owned()
        } else {
            format!("{days} days")
        };
        let field = self.field("archive-after-days", &hint, false, cx);
        field.update(cx, |f, _| f.set_placeholder(&hint));
        let archive = card("Archive")
            .child(dim("Sessions without activity for this many days leave the sidebar for the Archive (never one that is working or waiting); 0 never. They stay on disk: the sidebar's Archive finds, opens and restores them."))
            .child(
                div().flex().items_center().gap_2()
                    .child(div().w(px(240.)).child(input_box(field)))
                    .child(button("save-archive-after-days", "Set", theme::accent())
                        .debug_selector(|| "save-archive-after-days".into())
                        .on_click(cx.listener(|this, _, _, cx| this.save_archive_days(cx))))
                    .child(button("open-archive-settings", "Open the Archive", theme::dim())
                        .on_click(cx.listener(|this, _, _, cx| this.open_archive(cx)))),
            );
        let notify = self.ui.notify;
        let restart = self.ui.auto_restart;
        let window = card("This window")
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(toggle("notify", notify, true).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.ui.notify = !this.ui.notify;
                            this.save_ui();
                            cx.notify();
                        },
                    )))
                    .child(line("Notify me when an agent finishes or waits for me")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(toggle("auto-restart", restart, true).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.ui.auto_restart = !this.ui.auto_restart;
                            this.auto_restart = this.ui.auto_restart;
                            this.save_ui();
                            cx.notify();
                        },
                    )))
                    .child(line("Restart into a new build by itself when idle")),
            );
        let file = card("Where these live").child(dim(&format!(
            "{} (plugins, patches, budgets, profile) · keys in the keychain · this window's choices in gui.json",
            page["file"].as_str().unwrap_or("settings.toml")
        )));
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(profiles)
            .child(code)
            .child(automations)
            .child(steps)
            .child(archive)
            .child(window)
            .child(file)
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

fn input_box(input: Entity<TextInput>) -> gpui::Div {
    div()
        .px_2()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(theme::border())
        .bg(theme::bg())
        .child(input)
}

/// On / Off, greyed out when it can't change.
fn toggle(id: &str, on: bool, enabled: bool) -> gpui::Stateful<gpui::Div> {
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
        .when(enabled, |d| d.cursor_pointer())
        .when(!enabled, |d| d.opacity(0.5))
        .child(if on { "On" } else { "Off" })
}

/// The model ids ticked in Settings.
fn picked_ids(page: &Value) -> Vec<String> {
    page["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m.as_str().map(str::to_owned))
        .collect()
}

/// What codemax's pickers offer: the ticked models (or Claude's on the
/// plan when none are), plus the current choices.
fn codemax_choices(ticked: &[String], current: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = if ticked.is_empty() {
        [
            "claude-plan/claude-opus-5-5",
            "claude-plan/claude-sonnet-5-5",
            "claude-plan/claude-haiku-5-5",
        ]
        .map(str::to_owned)
        .to_vec()
    } else {
        ticked.to_vec()
    };
    for &c in current {
        if !c.is_empty() && !out.iter().any(|o| o == c) {
            out.push(c.to_owned());
        }
    }
    out
}

/// A model's context and prices, as a short line.
fn model_facts(m: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(c) = m["context_window"].as_u64() {
        parts.push(format!("{}k ctx", c / 1000));
    }
    if let (Some(i), Some(o)) = (m["input"].as_f64(), m["output"].as_f64()) {
        parts.push(format!("${i}/${o} per M"));
    }
    parts.join(" · ")
}

/// A test's answer as one line.
fn test_line(r: &Value) -> String {
    if r["pending"] == true {
        return "testing…".into();
    }
    if r["ok"] == true {
        let sample: Vec<&str> = r["sample"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        format!(
            "✓ {} models ({}{})",
            r["count"],
            sample.join(", "),
            if r["count"].as_u64().unwrap_or(0) > sample.len() as u64 {
                ", …"
            } else {
                ""
            }
        )
    } else {
        format!("✗ {}", r["error"].as_str().unwrap_or("failed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_answers_read_as_one_line() {
        assert_eq!(
            test_line(&json!({ "ok": true, "count": 3, "sample": ["a", "b"] })),
            "✓ 3 models (a, b, …)"
        );
        assert_eq!(
            test_line(&json!({ "ok": false, "error": "HTTP 401 invalid key" })),
            "✗ HTTP 401 invalid key"
        );
        assert_eq!(test_line(&json!({ "pending": true })), "testing…");
    }

    #[test]
    fn codemax_offers_the_ticked_models_and_the_current_choices() {
        assert_eq!(
            codemax_choices(&[], &["claude-plan/claude-opus-5-5", "openrouter/x", ""]),
            [
                "claude-plan/claude-opus-5-5",
                "claude-plan/claude-sonnet-5-5",
                "claude-plan/claude-haiku-5-5",
                "openrouter/x"
            ]
        );
        assert_eq!(
            codemax_choices(&["a/1".into()], &["a/1", "b/2"]),
            ["a/1", "b/2"]
        );
        assert_eq!(
            model_facts(&json!({ "context_window": 200000, "input": 3.0, "output": 15.0 })),
            "200k ctx · $3/$15 per M"
        );
    }
}
