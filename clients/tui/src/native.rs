//! The panes the GUI draws itself rather than as view trees (ADR 0044):
//! the daemon (the GUI's connection light and its popover) and Settings
//! (the GUI's Settings page, Cmd-,). Rows are built here from the daemon's
//! answers so the drawing in `ui.rs` and the keys in `app.rs` stay small.

use pdh_client::health::{self, Health};
use serde_json::Value;

/// The Daemon pane: the last `daemon.info`, its round trip, and whether
/// Restart was pressed once (a second press restarts).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct DaemonPane {
    pub info: health::Daemon,
    pub armed: bool,
}

impl DaemonPane {
    pub fn health(&self, connected: bool) -> (Health, Vec<String>) {
        self.info.health(connected, "this TUI", None)
    }

    /// The detail rows: `(label, value)`.
    pub fn rows(&self) -> Vec<(&'static str, String)> {
        let mut out = self.info.rows();
        out.push(("This TUI", env!("CARGO_PKG_VERSION").to_owned()));
        out
    }
}

/// One line of the Settings section drawn here: a provider and whether its
/// key is saved.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyRow {
    pub label: String,
    pub value: &'static str,
    pub note: String,
}

/// Providers & keys from a `settings.get` page: what is saved, and how to
/// save one. Keys go straight to the keychain, so they are typed into
/// `pdh auth` or the GUI, not a view (ADR 0045, decision 4).
pub fn key_rows(page: &Value) -> Vec<KeyRow> {
    let list = |k: &str| page[k].as_array().cloned().unwrap_or_default();
    let text = |v: &Value| v.as_str().unwrap_or("?").to_owned();
    let row = |label: String, stored: bool, add: &str| KeyRow {
        label,
        value: if stored { "key saved" } else { "no key" },
        note: if stored {
            String::new()
        } else {
            format!("pdh auth add {add}")
        },
    };
    let mut out: Vec<KeyRow> = list("providers")
        .iter()
        .map(|p| {
            let title = p["title"].as_str().or(p["id"].as_str()).unwrap_or("?");
            row(title.to_owned(), p["stored"] == true, &text(&p["id"]))
        })
        .collect();
    for c in list("custom_providers") {
        out.push(row(text(&c["name"]), c["stored"] == true, &text(&c["env"])));
    }
    for c in list("credentials") {
        // A provider above has its own row.
        if list("providers").iter().all(|p| p["env"] != c["env"]) {
            out.push(row(
                text(&c["provider"]),
                c["stored"] == true,
                &text(&c["provider"]),
            ));
        }
    }
    out
}
