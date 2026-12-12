//! ADR 0045 decision 6: what keeps the GUI and the TUI from drifting apart
//! fails here instead of being noticed later. Reads their sources.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Requests a client still makes itself. It may only get shorter: new ones
/// go in `pdh_client::app` (an `Intent` and a `Request`), or need no client
/// code at all as a view tree.
const GUI_CALLS: &[&str] = &[
    "AgentList",
    "CommandComplete",
    "CommandList",
    "CommandRun",
    "DaemonInfo",
    "ModelList",
    "ProfileList",
    "SessionAttach",
    "SessionConfigure",
    "SessionGlobal",
    "SessionList",
    "SettingsBudgets",
    "SettingsCheck",
    "SettingsCredential",
    "SettingsCustomProvider",
    "SettingsGeneral",
    "SettingsGet",
    "SettingsModels",
    "SettingsPatch",
    "SettingsPick",
    "SettingsPlugin",
    "SettingsTest",
    "SpendSummaryParams",
    "TerminalRun",
    "UiCaptureDone",
    "UiCaptureServe",
    "UiCommand",
    "UiResync",
];
const TUI_CALLS: &[&str] = &[
    "AgentList",
    "CommandRun",
    "DaemonInfo",
    "ModelList",
    "PluginConfigSet",
    "PluginList",
    "PluginLoad",
    "PluginUnload",
    "SessionGlobal",
    "SessionList",
    "SettingsGeneral",
    "SettingsGet",
    "SettingsPatch",
    "SettingsPlugin",
    "UiCommand",
    "UiGroupJoin",
    "UiGroupSelect",
    "UiResync",
];

/// Intents one client offers no way to, and why.
const NOT_IN_GUI: &[(&str, &str)] = &[
    (
        "Defer",
        "its approvals sit above the composer, in nobody's way",
    ),
    ("Stop", "a session that should rest is archived"),
];
const NOT_IN_TUI: &[(&str, &str)] = &[(
    "CycleMode",
    "`/mode` without a mode does it, through the controller",
)];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A client's sources without its tests.
fn sources(client: &str) -> String {
    let dir = root().join("clients").join(client).join("src");
    let mut out = String::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("tests.rs") {
            let text = std::fs::read_to_string(&path).unwrap();
            let code = text.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
            out.push_str(code);
        }
    }
    out
}

/// The words that follow `prefix` in `text`.
fn after(text: &str, prefix: &str) -> BTreeSet<String> {
    text.split(prefix)
        .skip(1)
        .map(|rest| {
            rest.trim_start()
                .chars()
                .take_while(|c| c.is_alphanumeric())
                .collect()
        })
        .collect()
}

/// The daemon's methods, by their request type.
fn methods() -> BTreeSet<String> {
    let path = root().join("crates/pdh-protocol/src/lib.rs");
    after(&std::fs::read_to_string(path).unwrap(), "method!(")
}

#[test]
fn clients_make_no_new_daemon_calls_of_their_own() {
    for (client, allowed) in [("gui", GUI_CALLS), ("tui", TUI_CALLS)] {
        let calls: BTreeSet<String> = after(&sources(client), "proto::")
            .intersection(&methods())
            .cloned()
            .collect();
        let allowed: BTreeSet<String> = allowed.iter().map(|s| (*s).to_owned()).collect();
        let new: Vec<_> = calls.difference(&allowed).collect();
        assert!(
            new.is_empty(),
            "clients/{client} asks the daemon itself: {new:?}. Make it an `Intent` and a \
             `Request` in pdh_client::app, for both clients (ADR 0045)."
        );
        let moved: Vec<_> = allowed.difference(&calls).collect();
        assert!(
            moved.is_empty(),
            "clients/{client} no longer makes these calls, take them off the list: {moved:?}"
        );
    }
}

/// The variants of `pub enum Intent`.
fn intents() -> BTreeSet<String> {
    let text = std::fs::read_to_string(root().join("crates/pdh-client/src/app/mod.rs")).unwrap();
    let body = text.split("pub enum Intent {").nth(1).unwrap();
    body.lines()
        .take_while(|l| *l != "}")
        // Variants are indented once; their fields and docs are not names.
        .filter_map(|l| l.strip_prefix("    "))
        .filter(|l| l.starts_with(|c: char| c.is_ascii_uppercase()))
        .map(|l| l.chars().take_while(|c| c.is_alphanumeric()).collect())
        .collect()
}

#[test]
fn both_clients_offer_every_intent() {
    let all = intents();
    assert!(all.len() > 20, "{all:?}");
    for (client, missing) in [("gui", NOT_IN_GUI), ("tui", NOT_IN_TUI)] {
        let used = after(&sources(client), "Intent::");
        let excused: BTreeSet<String> = missing.iter().map(|(i, _)| (*i).to_owned()).collect();
        let absent: BTreeSet<String> = all.difference(&used).cloned().collect();
        assert_eq!(
            absent, excused,
            "clients/{client}: the intents it has no key, button or command for (left) must be \
             the ones with a reason (right)"
        );
    }
}
