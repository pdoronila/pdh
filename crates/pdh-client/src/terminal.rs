//! A session's shells, over the protocol.
//!
//! The tabs belong to the daemon, not to any one client, so what the user
//! types in the GUI is the same shell the agent drives with its
//! `terminal.*` tools. These are one-liners over [`Client::call`]; the
//! daemon routes each to the session's `terminal@1` plugin
//! (docs/adr/0020-terminal.md).
//!
//! Clients need more than send and receive: they draw the screen from
//! `terminal.output` events, so attaching (see [`crate::attach`]) already
//! gives them what a reattached client needs to rebuild the visible screen.

use serde_json::Value;

use crate::{Client, ClientError};
use pdh_protocol::{
    TerminalClose, TerminalInput, TerminalList, TerminalOpen, TerminalResize, TerminalRun,
};

/// Opens a tab; `title` and the size are optional.
pub async fn open(
    client: &Client,
    session: &str,
    title: Option<String>,
    cols: Option<u16>,
    rows: Option<u16>,
) -> Result<Value, ClientError> {
    client
        .call(TerminalOpen {
            session_id: session.to_owned(),
            title,
            cols,
            rows,
        })
        .await
}

/// Bytes into `tab`, as if typed. `source` names who typed them.
pub async fn input(
    client: &Client,
    session: &str,
    tab: &str,
    data: &str,
    source: Option<&str>,
) -> Result<Value, ClientError> {
    client
        .call(TerminalInput {
            session_id: session.to_owned(),
            tab: tab.to_owned(),
            data: data.to_owned(),
            source: source.map(str::to_owned),
        })
        .await
}

/// Runs `cmd` in `tab` (or a new one) and answers with its output. This is
/// what a ▶ on a suggested command calls; it needs no approval.
pub async fn run(
    client: &Client,
    session: &str,
    tab: Option<&str>,
    cmd: &str,
) -> Result<Value, ClientError> {
    client
        .call(TerminalRun {
            session_id: session.to_owned(),
            tab: tab.map(str::to_owned),
            cmd: cmd.to_owned(),
            idle_ms: None,
            timeout_s: None,
        })
        .await
}

pub async fn resize(
    client: &Client,
    session: &str,
    tab: &str,
    cols: u16,
    rows: u16,
) -> Result<Value, ClientError> {
    client
        .call(TerminalResize {
            session_id: session.to_owned(),
            tab: tab.to_owned(),
            cols,
            rows,
        })
        .await
}

pub async fn close(client: &Client, session: &str, tab: &str) -> Result<Value, ClientError> {
    client
        .call(TerminalClose {
            session_id: session.to_owned(),
            tab: tab.to_owned(),
        })
        .await
}

/// The session's tabs; `[]` when it has none.
pub async fn list(client: &Client, session: &str) -> Result<Value, ClientError> {
    client
        .call(TerminalList {
            session_id: session.to_owned(),
        })
        .await
}
