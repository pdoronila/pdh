//! Changes to a session's settings, and the one request that sets a mode
//! and sends a message (ADR 0019): the same call, fallback and words for
//! both clients.

use pdh_protocol::{self as proto, Method, code};

use super::Update;
use crate::{Client, ClientError};

/// One thing to set on a session.
#[derive(Debug, Clone, PartialEq)]
pub enum Set {
    /// `ask`, `auto` or `plan`.
    Mode(String),
    /// A patch, by name or path, on or off.
    Patch(String),
    Codemax(bool),
    CodeMode(bool),
    /// Reads the profile again.
    Refresh,
}

/// A request whose order counts: a client carries out a `Configure` or
/// `ModeSubmit` before the next thing it asks of the daemon.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// Ask or auto for every session (ADR 0027).
    DefaultMode(String),
    Configure {
        session: String,
        set: Set,
    },
    /// Sets the mode and, only if that worked, sends `text` as a turn.
    ModeSubmit {
        session: String,
        mode: String,
        text: String,
    },
}

/// The daemon's message without the `daemon: ` prefix.
fn reason(e: &ClientError) -> String {
    match e {
        ClientError::Rpc(r) => r.message.clone(),
        other => other.to_string(),
    }
}

fn busy(e: &ClientError) -> bool {
    matches!(e, ClientError::Rpc(r) if r.code == code::BUSY)
}

fn configure_failed(e: &ClientError) -> Update {
    Update::ConfigureFailed(if busy(e) {
        "A turn is running, and settings change between turns: stop it (or wait for it to \
         finish), then try again."
            .into()
    } else {
        format!("The settings didn't change: {}", reason(e))
    })
}

/// `sent`: the failed request carried the text (not only the mode).
fn not_submitted(session: String, text: String, e: &ClientError, sent: bool) -> Update {
    let why = match e {
        e if busy(e) => {
            "A turn is running: stop it, then approve again. Nothing was sent.".to_owned()
        }
        e if !sent || matches!(e, ClientError::Rpc(_)) => format!(
            "Nothing was sent: {}. The text is still in the composer.",
            reason(e)
        ),
        // The connection went before the answer: it may have arrived.
        other => format!(
            "No answer from the daemon ({other}): it may have been sent. Look at the chat \
             before sending it again; the text is still in the composer."
        ),
    };
    Update::NotSubmitted { session, text, why }
}

impl Change {
    pub fn configure(session: &str, set: Set) -> Self {
        Self::Configure {
            session: session.to_owned(),
            set,
        }
    }

    /// Asks the daemon; what it answered, for
    /// [`Controller::update`](super::Controller::update), in order.
    pub async fn run(self, client: &Client) -> Vec<Update> {
        match self {
            Change::DefaultMode(mode) => {
                let general = serde_json::json!({ "default_mode": mode });
                match client.call(proto::SettingsGeneral { general }).await {
                    Ok(_) => Vec::new(),
                    Err(e) => vec![Update::ConfigureFailed(format!(
                        "Setting the mode for every session failed: {}",
                        reason(&e)
                    ))],
                }
            }
            Change::Configure { session, set } => {
                let mut req = proto::SessionConfigure {
                    session_id: session.clone(),
                    ..Default::default()
                };
                match set {
                    Set::Mode(m) => req.mode = Some(m),
                    Set::Patch(p) => req.toggle_patch = Some(p),
                    Set::Codemax(on) => req.codemax = Some(on),
                    Set::CodeMode(on) => req.code_mode = Some(on),
                    Set::Refresh => req.refresh = true,
                }
                vec![match client.call(req).await {
                    Ok(settings) => Update::Configured { session, settings },
                    Err(e) => configure_failed(&e),
                }]
            }
            Change::ModeSubmit {
                session,
                mode,
                text,
            } => mode_submit(client, session, mode, text).await,
        }
    }
}

async fn mode_submit(client: &Client, session: String, mode: String, text: String) -> Vec<Update> {
    let call = proto::SessionModeSubmit {
        session_id: session.clone(),
        mode: mode.clone(),
        text: text.clone(),
    };
    let settings = match client.call(call).await {
        Ok(done) => {
            return vec![
                Update::Configured {
                    session: session.clone(),
                    settings: done.settings,
                },
                Update::Submitted { session, text },
            ];
        }
        // An older daemon: the mode, and only then the text.
        Err(ClientError::Rpc(e))
            if e.is_unknown_method(<proto::SessionModeSubmit as Method>::NAME) =>
        {
            let configure = proto::SessionConfigure {
                session_id: session.clone(),
                mode: Some(mode),
                ..Default::default()
            };
            match client.call(configure).await {
                Ok(settings) => settings,
                Err(e) => return vec![not_submitted(session, text, &e, false)],
            }
        }
        Err(e) => return vec![not_submitted(session, text, &e, true)],
    };
    let submit = proto::TurnSubmit {
        session_id: session.clone(),
        text: text.clone(),
        images: Vec::new(),
        when: None,
    };
    let configured = Update::Configured {
        session: session.clone(),
        settings,
    };
    vec![
        configured,
        match client.call(submit).await {
            Ok(_) => Update::Submitted { session, text },
            Err(e) => not_submitted(session, text, &e, true),
        },
    ]
}
