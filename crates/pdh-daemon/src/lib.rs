//! The `pdh` daemon as a library: profiles and agent sessions.
//!
//! [`Session`] is one agent session (a kernel with a profile's plugins).
//! [`server`] hosts many of them behind the client protocol (Phase 5;
//! docs/adr/0005-daemon-protocol.md); `pdh run --in-process` still drives a
//! [`Session`] directly.

pub mod agent;
pub mod automations;
pub mod capture;
pub mod catalog;
pub mod clis;
pub mod credentials;
pub mod eval;
pub mod export;
pub mod git;
pub mod global;
pub mod keys;
pub mod listcli;
mod log_tail;
pub mod logcli;
pub mod mode;
mod natives;
pub mod orchestrator;
pub mod parent_watch;
pub mod pipeline;
pub mod printer;
mod process;
pub mod profile;
pub mod project;
pub mod replay;
pub mod runner;
pub mod selfhost;
pub mod server;
mod session;
pub mod settings;
pub mod settings_views;
pub mod skills;
pub mod spend;
pub mod spend_view;
pub mod subagent;
pub mod tasks;
pub mod tokenstats;
pub mod ui_group;
pub mod update;
pub mod user_settings;
pub mod workspaces;

use std::path::PathBuf;

/// False in a `no-web` build: no web plugin is ever composed, Settings has
/// no web section and the registry refuses `web.*`. The clients mirror it
/// with their own `no-web` feature.
pub const WEB_ENABLED: bool = !cfg!(feature = "no-web");

/// False in a `no-selfhost` build (every release build, ADR 0043): a
/// released binary has no PDH source to improve, so the self-improve agent,
/// any `kind = "self-improvement"` agent, the `selfhost` patch and native
/// (the `self.*` tools) and `pdh upgrade` are refused.
pub const SELFHOST_ENABLED: bool = !cfg!(feature = "no-selfhost");

/// Why a `no-selfhost` build refuses self-hosting.
pub const SELFHOST_COMPILED_OUT: &str = "self-hosting is not in this build: release builds of PDH \
     have no PDH source to improve (the self-improve agent, the selfhost patch and \
     `pdh upgrade` come with a build from a PDH checkout, e.g. `just dev`)";

pub use session::{Approvals, Links, Session, SessionOptions};

/// Picks rustls's process-wide crypto provider. Both `ring` (wasmtime's
/// HTTP client) and `aws-lc-rs` (reqwest, aws-config) are compiled in, and
/// with two candidates rustls panics on the first TLS handshake instead of
/// choosing. Idempotent; sessions call it on start.
pub fn init_tls() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("profile: {0}")]
    Profile(String),

    #[error("session is not ready: {0}")]
    NotReady(String),

    /// A turn is running; the request has to wait for it (`code::BUSY`).
    #[error("{0}")]
    Busy(String),

    /// The session is archived (ADR 0036; `code::ARCHIVED`).
    #[error("session {0} is archived; unarchive it to open it")]
    Archived(String),

    /// The turn stopped cleanly without a final answer.
    #[error("{0}")]
    Incomplete(String),

    #[error(transparent)]
    Kernel(#[from] pdh_kernel::KernelError),

    #[error(transparent)]
    Load(#[from] pdh_wasm_host::LoadError),

    #[error(transparent)]
    Service(#[from] pdh_kernel::ServiceError),

    #[error("watching the profile: {0}")]
    Watch(#[from] notify::Error),

    #[error("{0}")]
    Process(String),
}

/// `$PDH_HOME`, defaulting to `~/.pdh`.
pub fn pdh_home() -> PathBuf {
    std::env::var_os("PDH_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".pdh")))
        .unwrap_or_else(|| PathBuf::from(".pdh"))
}

#[cfg(test)]
mod tls_tests {
    #[test]
    fn a_tls_client_config_builds_with_both_backends_compiled_in() {
        super::init_tls();
        super::init_tls();
        // Panics without a process default when ring and aws-lc-rs are both enabled.
        let _ = rustls::ClientConfig::builder();
    }
}
