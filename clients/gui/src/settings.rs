//! The Settings page (ADR 0024): ⚙ in the footer or Cmd-,. Its sections are
//! the daemon's views (ADR 0045, decision 4: `pdh.settings` on the global
//! host), drawn like any other. Here are the list of sections and the two
//! drawn by hand: Providers & keys, so that a key goes straight to the
//! keychain, and what only this window keeps.

use std::collections::HashMap;

use gpui::{AnyElement, Context, Entity, SharedString, div, prelude::*, px};
use pdh_client::pdh_protocol as proto;
use pdh_client::settings;
use serde_json::{Value, json};

use crate::bridge::Cmd;
use crate::input::TextInput;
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
    /// Tests of a key: `test:<provider>`.
    pub results: HashMap<String, Value>,
    /// Text fields by key, made when first drawn.
    pub inputs: HashMap<String, Entity<TextInput>>,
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
                "Model id (Settings → Models lists what the server has)",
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
                "Model id (Settings → Models lists what the server has)",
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
            .map(|s| (s.id(), s.title().to_owned()))
            .chain([(WINDOW.0.to_owned(), WINDOW.1.to_owned())])
            .collect()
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

    /// What `key`'s field holds, then clears it.
    fn take_field(&mut self, key: &str, cx: &mut Context<Self>) -> Option<String> {
        let input = self.prefs.inputs.get(key)?.clone();
        let text = input.read(cx).text().trim().to_owned();
        input.update(cx, |i, cx| i.set_text("", cx));
        (!text.is_empty()).then_some(text)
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
        let body = match (id.as_str(), self.prefs.page.clone()) {
            ("window", _) => self.window_section(cx),
            ("keys", None) => div()
                .text_color(theme::dim())
                .child("Loading settings…")
                .into_any_element(),
            ("keys", Some(page)) => self.providers_section(&page, cx),
            (id, _) => {
                let (plugin, view) = id.split_once('/').unwrap_or((id, ""));
                div()
                    .debug_selector(|| "settings-plugin-section".into())
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(heading(&title, ""))
                    .children(self.view_body_with(plugin, view, true, true, cx))
                    .into_any_element()
            }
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
            col = col.child(c);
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
            let mut web = card("Web search & fetch").child(dim(if page["web"] != false {
                "New sessions can search and fetch the web (General switches it)."
            } else {
                "Switched off in General: new sessions have no web search or fetch."
            }));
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
}
