//! The `pdh` daemon as a library: profiles and agent sessions.
//!
//! Phase 3 runs headless and in-process (`pdh run`); the protocol server
//! arrives in Phase 5. See docs/adr/0003-minimal-agent.md.

pub mod export;
pub mod logcli;
mod printer;
mod process;
pub mod profile;
pub mod replay;
mod session;

use std::path::PathBuf;

pub use session::{Approvals, Session, SessionOptions};

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("profile: {0}")]
    Profile(String),

    #[error("session is not ready: {0}")]
    NotReady(String),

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
