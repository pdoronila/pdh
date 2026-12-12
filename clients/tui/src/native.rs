//! The panes the GUI draws itself rather than as view trees (ADR 0044):
//! the daemon (the GUI's connection light and its popover) and Settings
//! (the GUI's Settings page, Cmd-,). Rows are built here from the daemon's
//! answers so the drawing in `ui.rs` and the keys in `app.rs` stay small.

use pdh_client::pdh_protocol as proto;
use serde_json::{Value, json};

/// A `daemon.info` answer slower than this is a warning (the GUI's too).
pub const SLOW_MS: u64 = 1500;

/// The Daemon pane: the last `daemon.info`, its round trip, and whether
/// Restart was pressed once (a second press restarts).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct DaemonPane {
    pub status: Option<proto::DaemonStatus>,
    pub latency_ms: Option<u64>,
    pub armed: bool,
}

/// The light: up and well, up with warnings, or down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Ok,
    Warn,
    Down,
}

impl Health {
    pub fn label(self) -> &'static str {
        match self {
            Health::Ok => "Daemon running",
            Health::Warn => "Daemon running, with warnings",
            Health::Down => "Daemon not reachable",
        }
    }
}

impl DaemonPane {
    /// The light and what is off, as the GUI's `health()` reads it.
    pub fn health(&self, connected: bool) -> (Health, Vec<String>) {
        if !connected {
            return (Health::Down, vec!["not connected".into()]);
        }
        let mut off = Vec::new();
        if let Some(ms) = self.latency_ms.filter(|ms| *ms > SLOW_MS) {
            off.push(format!("the daemon is slow to answer ({ms} ms)"));
        }
        match &self.status {
            None => off.push("waiting for the daemon's details".into()),
            Some(d) => {
                if d.upgrading {
                    off.push("the daemon is upgrading".into());
                }
                if d.protocol != proto::PROTOCOL_VERSION {
                    off.push(format!(
                        "protocol {} (this TUI speaks {})",
                        d.protocol,
                        proto::PROTOCOL_VERSION
                    ));
                }
            }
        }
        if off.is_empty() {
            (Health::Ok, off)
        } else {
            (Health::Warn, off)
        }
    }

    /// The detail rows: `(label, value)`.
    pub fn rows(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if let Some(d) = &self.status {
            out.push(("Version", d.version.clone()));
            out.push(("Protocol", d.protocol.to_string()));
            out.push(("Pid", d.pid.to_string()));
            out.push(("Started", d.started.clone()));
            out.push(("Sessions", format!("{} loaded", d.sessions)));
            if let Some(b) = &d.binary {
                out.push(("Binary", b.display().to_string()));
            }
            if let Some(h) = &d.binary_hash {
                out.push(("Build", h.chars().take(12).collect()));
            }
            if let Some(from) = &d.upgraded_from {
                let v = from["version"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| from.to_string());
                out.push(("Upgraded from", v));
            }
        }
        if let Some(ms) = self.latency_ms {
            out.push(("Answers in", format!("{ms} ms")));
        }
        out.push(("This TUI", env!("CARGO_PKG_VERSION").to_owned()));
        out
    }
}

/// What Enter does on a Settings row.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsAct {
    /// `settings.plugin {slot, enabled}`.
    Plugin { slot: String, enabled: bool },
    /// `settings.patch {name, on}`.
    Patch { name: String, on: bool },
    /// `settings.general {general}` with these keys.
    General(Value),
    /// Opens a pane (`/pane`'s words), e.g. a Settings section drawn as a
    /// view on the global host.
    Pane(String),
}

/// One line of the Settings pane: a section heading, or a setting.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsRow {
    pub section: &'static str,
    pub label: String,
    pub value: String,
    /// A hint under the value (a patch's about, how to log in).
    pub note: Option<String>,
    pub act: Option<SettingsAct>,
}

fn row(section: &'static str, label: impl Into<String>, value: impl Into<String>) -> SettingsRow {
    SettingsRow {
        section,
        label: label.into(),
        value: value.into(),
        note: None,
        act: None,
    }
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// The Settings pane's rows from a `settings.get` page, in the GUI's order:
/// General, Agent CLIs, Providers & keys, Models, Plugins, Patches, then
/// the sections drawn as views. Enter changes a row with an `act`.
pub fn settings_rows(page: &Value) -> Vec<SettingsRow> {
    let list = |k: &str| page[k].as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();

    const GENERAL: &str = "General";
    let g = &page["general"];
    out.push(row(
        GENERAL,
        "Default profile",
        g["default_profile"].as_str().unwrap_or("coding"),
    ));
    let mode = g["default_mode"].as_str().unwrap_or("ask");
    out.push(SettingsRow {
        act: Some(SettingsAct::General(json!({
            "default_mode": if mode == "auto" { "ask" } else { "auto" }
        }))),
        note: Some("every session's ask/auto (plan stays per session)".into()),
        ..row(GENERAL, "Default mode", mode)
    });
    for (key, label, note) in [
        (
            "code_mode",
            "Code mode for new sessions",
            "code.run scripts (ADR 0030)",
        ),
        (
            "automation_auto_merge",
            "Auto-approve merges in automations",
            "with an automation's Auto-merge chip on (ADR 0041)",
        ),
    ] {
        let on = g[key].as_bool().unwrap_or(false);
        out.push(SettingsRow {
            act: Some(SettingsAct::General(json!({ key: !on }))),
            note: Some(note.into()),
            ..row(GENERAL, label, on_off(on))
        });
    }
    let days = g["archive_after_days"].as_u64().unwrap_or(14);
    out.push(row(
        GENERAL,
        "Archive after",
        if days == 0 {
            "never".to_owned()
        } else {
            format!("{days} days")
        },
    ));
    if let Some(limit) = g["agent_step_limit"].as_u64() {
        out.push(row(GENERAL, "Agent step limit", limit.to_string()));
    }

    const CLIS: &str = "Agent CLIs";
    for c in list("clis") {
        let name = c["name"].as_str().unwrap_or("?").to_owned();
        let (state, note) = match (c["installed"].as_bool(), c["logged_in"].as_bool()) {
            (Some(false), _) => ("not installed", None),
            (_, Some(true)) => ("logged in", None),
            (_, Some(false)) => (
                "not logged in",
                Some(match name.as_str() {
                    "claude" => "log in: claude auth login (in /pane shell)".to_owned(),
                    "codex" => "log in: codex login (in /pane shell)".to_owned(),
                    other => format!("log in with {other}'s own command"),
                }),
            ),
            _ => ("installed", None),
        };
        out.push(SettingsRow {
            note,
            ..row(CLIS, name, state)
        });
    }

    const KEYS: &str = "Providers & keys";
    for p in list("providers") {
        let stored = p["stored"] == true;
        out.push(SettingsRow {
            note: (!stored).then(|| {
                format!(
                    "pdh auth add {} (or Settings in the GUI)",
                    p["id"].as_str().unwrap_or("?")
                )
            }),
            ..row(
                KEYS,
                p["title"].as_str().or(p["id"].as_str()).unwrap_or("?"),
                if stored { "key saved" } else { "no key" },
            )
        });
    }
    for c in list("custom_providers") {
        out.push(row(
            KEYS,
            c["name"].as_str().unwrap_or("?"),
            if c["stored"] == true {
                "custom · key saved"
            } else {
                "custom · no key"
            },
        ));
    }
    let web = match &page["web"] {
        Value::Bool(on) => on_off(*on).to_owned(),
        other => other.as_str().unwrap_or("?").to_owned(),
    };
    out.push(SettingsRow {
        act: page["web"]
            .as_bool()
            .map(|on| SettingsAct::General(json!({ "web": !on }))),
        ..row(KEYS, "Web search & fetch", web)
    });

    const MODELS: &str = "Models";
    let cm = &page["codemax"];
    out.push(row(
        MODELS,
        "Codemax",
        format!(
            "{} → {}{}",
            cm["plan"].as_str().unwrap_or("?"),
            cm["implement"].as_str().unwrap_or("?"),
            if cm["on_by_default"] == true {
                " (on by default)"
            } else {
                ""
            }
        ),
    ));
    let ticked = list("models").len();
    out.push(row(
        MODELS,
        "Models in pickers",
        if ticked == 0 {
            "all".to_owned()
        } else {
            ticked.to_string()
        },
    ));

    const PLUGINS: &str = "Plugins";
    for p in list("plugins") {
        if let Some(e) = p["error"].as_str() {
            out.push(row(PLUGINS, "profile", format!("unreadable: {e}")));
            continue;
        }
        let slot = p["slot"].as_str().unwrap_or("?").to_owned();
        let enabled = p["enabled"] != false;
        let required = p["required"] == true;
        out.push(SettingsRow {
            note: p["source"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            act: (!required).then(|| SettingsAct::Plugin {
                slot: slot.clone(),
                enabled: !enabled,
            }),
            ..row(
                PLUGINS,
                slot,
                if required {
                    "on (required)"
                } else {
                    on_off(enabled)
                },
            )
        });
    }

    const PATCHES: &str = "Patches";
    for p in list("patches") {
        let name = p["name"].as_str().unwrap_or("?").to_owned();
        let on = p["on"] == true;
        out.push(SettingsRow {
            note: p["about"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            act: Some(SettingsAct::Patch {
                name: name.clone(),
                on: !on,
            }),
            ..row(PATCHES, name, on_off(on))
        });
    }

    const VIEWS: &str = "More";
    out.push(SettingsRow {
        act: Some(SettingsAct::Pane("pdh.settings.skills global".into())),
        note: Some("which skills the index lists (a view on the global host)".into()),
        ..row(VIEWS, "Skills", "open →")
    });
    out.push(SettingsRow {
        act: Some(SettingsAct::Pane("spend".into())),
        ..row(VIEWS, "Spend", "open →")
    });
    if let Some(file) = page["file"].as_str() {
        out.push(row(VIEWS, "File", file));
    }
    out
}

/// What the status line says after `act` went through.
pub fn settings_done(act: &SettingsAct) -> String {
    match act {
        SettingsAct::Plugin { slot, enabled } => format!(
            "{slot} {} for new sessions (/refresh applies it to one)",
            if *enabled { "on" } else { "off" }
        ),
        SettingsAct::Patch { name, on } => format!(
            "patch {name} {} for new sessions",
            if *on { "on" } else { "off" }
        ),
        SettingsAct::General(v) => {
            let changes: Vec<String> = v
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| format!("{k} = {v}"))
                .collect();
            format!("saved: {}", changes.join(", "))
        }
        SettingsAct::Pane(p) => format!("opened {p}"),
    }
}
