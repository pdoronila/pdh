//! `pdh-gui`: the native PDH client on GPUI (docs/adr/0008-native-client.md).
//!
//! A client of the daemon like the TUI: sessions, a transcript built from
//! the same `pdh_client::Transcript`, approvals, a composer, and the same
//! UI plugin panels, drawn from the same view trees. macOS only for now.

/// False in a `no-web` build (mirrors `pdh_daemon::WEB_ENABLED`): Settings
/// draws no web section.
#[allow(dead_code)]
pub const WEB_ENABLED: bool = !cfg!(feature = "no-web");

#[cfg(target_os = "macos")]
mod activity;
#[cfg(target_os = "macos")]
mod archive;
#[cfg(target_os = "macos")]
mod automations_page;
#[cfg(target_os = "macos")]
mod boot;
#[cfg(target_os = "macos")]
mod bridge;
#[cfg(target_os = "macos")]
mod capture;
#[cfg(target_os = "macos")]
mod chat;
#[cfg(target_os = "macos")]
mod commands;
#[cfg(target_os = "macos")]
mod controls;
#[cfg(target_os = "macos")]
mod dialog;
#[cfg(target_os = "macos")]
mod edit;
#[cfg(target_os = "macos")]
mod input;
#[cfg(target_os = "macos")]
mod layout;
#[cfg(target_os = "macos")]
mod markdown;
#[cfg(target_os = "macos")]
mod motion;
#[cfg(target_os = "macos")]
mod panels;
#[cfg(target_os = "macos")]
mod persist;
#[cfg(target_os = "macos")]
mod search;
#[cfg(target_os = "macos")]
mod settings;
#[cfg(target_os = "macos")]
mod sidebar;
#[cfg(target_os = "macos")]
mod snapshot;
#[cfg(target_os = "macos")]
mod tasks_page;
#[cfg(target_os = "macos")]
mod terminal;
#[cfg(target_os = "macos")]
mod theme;
#[cfg(target_os = "macos")]
mod transcript;
#[cfg(target_os = "macos")]
mod window;
#[cfg(target_os = "macos")]
mod workspace_dialog;

#[cfg(target_os = "macos")]
fn main() {
    let _ = boot::START.set(std::time::Instant::now());
    window::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("pdh-gui is macOS-only for now; use `pdh tui`.");
    std::process::exit(1);
}
