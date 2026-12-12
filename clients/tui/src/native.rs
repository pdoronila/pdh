//! The pane drawn by hand rather than as a view tree (ADR 0044): the daemon
//! (the GUI's connection light and its popover), which has to work when the
//! daemon doesn't.

use pdh_client::health::{self, Health};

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
