//! The Settings page (ADR 0024): ⚙ in the header or Cmd-,. Agent CLIs
//! (installed, logged in, Log in in a terminal tab), providers and keys
//! (saved to the keychain, never shown again; Test lists the models a key
//! reaches), plugins and patches for new sessions, budgets, and general
//! choices. Everything but the window's own choices lives in the daemon
//! (`settings.*`), which answers with the whole page after each change.

use std::collections::HashMap;

use gpui::{AnyElement, Context, Entity, SharedString, div, prelude::*, px};
use pdh_client::pdh_protocol as proto;
use serde_json::{Value, json};

use crate::bridge::Cmd;
use crate::input::TextInput;
use crate::theme;
use crate::window::{Root, button};

/// The page's sections, in order.
pub const SECTIONS: [&str; 5] = [
    "Agent CLIs",
    "Providers & keys",
    "Plugins",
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
}

/// The fields each provider card has: `(key, env or general key, label,
/// secret)`.
fn provider_fields(id: &str) -> Vec<(&'static str, &'static str, bool)> {
    match id {
        "bedrock" => vec![
            ("AWS_ACCESS_KEY_ID", "Access key ID", true),
            ("AWS_SECRET_ACCESS_KEY", "Secret access key", true),
            (
                "AWS_SESSION_TOKEN",
                "Session token (temporary keys only)",
                true,
            ),
            ("aws.region", "Region (e.g. us-east-1)", false),
            ("aws.profile", "or an AWS profile from ~/.aws", false),
        ],
        "openrouter" => vec![("OPENROUTER_API_KEY", "API key", true)],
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
            } else if let Some(k) = key.strip_prefix("aws.") {
                let aws = general.entry("aws").or_insert_with(|| json!({}));
                aws[k] = json!(value);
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
    pub(crate) fn settings_login(&mut self, cmd: &str, cx: &mut Context<Self>) {
        let Some(session) = self.main_id().or_else(|| self.current.clone()) else {
            self.status = "open a session first (or Main), then Log in".into();
            cx.notify();
            return;
        };
        self.close_settings(cx);
        self.switch_to(&session, cx);
        self.ui.terminal_open = true;
        self.save_ui();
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
                2 => self.plugins_section(&page, cx),
                3 => self.budgets_section(&page, cx),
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
                            ),
                    ),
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
                    .strip_prefix("aws.")
                    .and_then(|k| page["general"]["aws"][k].as_str())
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
        // Every other key: search, fetch, GitHub, …
        let mut others = card("Other keys");
        for k in page["credentials"].as_array().cloned().unwrap_or_default() {
            let env = k["env"].as_str().unwrap_or_default().to_owned();
            if provider_envs.contains(&env) {
                continue;
            }
            let stored = k["stored"] == true;
            let field = self.field(&format!("key:{env}"), &env, true, cx);
            let (save, remove) = (env.clone(), env.clone());
            others = others.child(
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
                                button(&format!("save-key-{env}"), "Save", theme::accent())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(v) = this.take_field(&format!("key:{save}"), cx)
                                        {
                                            this.send(Cmd::SettingsCredential(
                                                proto::SettingsCredential {
                                                    name: save.clone(),
                                                    value: Some(v),
                                                },
                                            ));
                                        }
                                        cx.notify();
                                    })),
                            )
                            .when(stored, |d| {
                                d.child(
                                    button(&format!("remove-key-{env}"), "Remove", theme::red())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.send(Cmd::SettingsCredential(
                                                proto::SettingsCredential {
                                                    name: remove.clone(),
                                                    value: None,
                                                },
                                            ));
                                            cx.notify();
                                        })),
                                )
                            }),
                    ),
            );
        }
        col.child(others).into_any_element()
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
