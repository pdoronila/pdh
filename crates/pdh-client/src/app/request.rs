//! The requests the controller makes of the daemon, carried out the same
//! way for both clients: the calls, their fallbacks, and the words for what
//! went wrong.

use std::collections::BTreeMap;
use std::path::Path;

use pdh_protocol::{self as proto, Method, code};

use super::{Call, NewSession, Request, Update};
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

/// A change of settings, or a mode and a message.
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

impl Request {
    /// Whether the next request must wait for this one's answer: what
    /// follows a change of settings counts on it.
    pub fn in_order(&self) -> bool {
        matches!(
            self,
            Request::Change(Change::Configure { .. } | Change::ModeSubmit { .. })
        )
    }

    /// Asks the daemon; what it answered, for
    /// [`Controller::update`](super::Controller::update), in order. `conn`
    /// is the number of `client`'s connection
    /// ([`Controller::conn`](super::Controller::conn)).
    pub async fn run(self, client: &Client, conn: u64) -> Vec<Update> {
        let said = |r: Result<String, ClientError>, what: &str| {
            vec![Update::Said(match r {
                Ok(s) => s,
                Err(e) => format!("{what} failed: {}", reason(&e)),
            })]
        };
        match self {
            Request::Create(new) => create(client, new).await,
            Request::Fork { session, turn } => fork(client, session, turn).await,
            Request::Rename { session, title } => {
                let r = client
                    .call(proto::SessionRename {
                        session_id: session,
                        title: title.clone(),
                    })
                    .await;
                said(
                    r.map(|ok| {
                        if ok {
                            format!("renamed to {title}")
                        } else {
                            "rename failed: no such session".into()
                        }
                    }),
                    "rename",
                )
            }
            Request::SetAgent { session, name } => {
                let r = client
                    .call(proto::SessionAgent {
                        session_id: session,
                        name: name.clone(),
                    })
                    .await;
                said(r.map(|_| format!("agent: {name}")), "switching agent")
            }
            Request::SetModel {
                session,
                provider,
                model,
            } => {
                let name = match &model {
                    Some(m) => format!("{provider}/{m}"),
                    None => provider.clone(),
                };
                let r = client
                    .call(proto::SessionModel {
                        session_id: session,
                        provider,
                        model,
                    })
                    .await;
                said(r.map(|_| format!("model: {name}")), "switching model")
            }
            Request::Cancel(session) => {
                let r = client
                    .call(proto::TurnCancel {
                        session_id: session,
                    })
                    .await;
                said(
                    r.map(|c| {
                        if c.cancelled {
                            "turn stopped".into()
                        } else {
                            "no turn running".into()
                        }
                    }),
                    "stopping",
                )
            }
            Request::Settings(session) => {
                let r = client
                    .call(proto::SessionSettings {
                        session_id: session.clone(),
                    })
                    .await;
                r.map(|settings| Update::Settings { session, settings })
                    .into_iter()
                    .collect()
            }
            Request::Change(change) => change.run(client).await,
            Request::Call(call) if call.conn() != conn => call.too_late(),
            Request::Call(call) => call.run(client).await,
        }
    }

    /// There is no connection to ask on.
    pub fn offline(self) -> Vec<Update> {
        match self {
            Request::Call(call) => call.too_late(),
            Request::Change(Change::ModeSubmit { session, text, .. }) => {
                vec![Update::NotSubmitted {
                    session,
                    text,
                    why: "Not connected: nothing was sent.".into(),
                }]
            }
            Request::Fork { .. } => vec![Update::ForkFailed("not connected".into())],
            Request::Settings(_) => Vec::new(),
            _ => vec![Update::Said("not connected".into())],
        }
    }
}

impl Call {
    fn conn(&self) -> u64 {
        match self {
            Call::Read { conn, .. } | Call::Attach { conn, .. } | Call::Submit { conn, .. } => {
                *conn
            }
        }
    }

    /// Its connection is gone: an open is asked for again on the new one, a
    /// message has to hear that it didn't leave.
    fn too_late(self) -> Vec<Update> {
        match self {
            Call::Submit { id, .. } => vec![Update::NeverLeft(id)],
            Call::Read { .. } | Call::Attach { .. } => Vec::new(),
        }
    }

    async fn run(self, client: &Client) -> Vec<Update> {
        vec![match self {
            Call::Read { conn, session } => {
                let page = client
                    .call(proto::LogRead {
                        session_id: session.clone(),
                        from_seq: 0,
                        limit: None,
                        topics: Vec::new(),
                        compact: true,
                    })
                    .await;
                Update::Read {
                    conn,
                    session,
                    events: page.ok().map(|p| p.events),
                }
            }
            Call::Attach {
                conn,
                session,
                profile,
                from_seq,
            } => {
                let r = client
                    .call(proto::SessionAttach {
                        session_id: session.clone(),
                        topics: Vec::new(),
                        from_seq: Some(from_seq),
                        compact: true,
                        env: env_of(profile.as_deref()),
                    })
                    .await;
                Update::Attached {
                    conn,
                    session,
                    result: r.map(|_| ()).map_err(|e| reason(&e)),
                }
            }
            Call::Submit {
                id,
                session,
                text,
                images,
                when,
                ..
            } => {
                let r = client
                    .call(proto::TurnSubmit {
                        session_id: session,
                        text,
                        images,
                        // Said even when no turn seems to run: one may have
                        // started meanwhile, and without it the daemon
                        // refuses. With none running every value is a turn.
                        when: Some(when),
                    })
                    .await;
                match r {
                    // An answer this client can't read is still a yes.
                    Ok(_) | Err(ClientError::Decode(_)) => Update::Delivered(id),
                    Err(ClientError::Rpc(e)) => Update::Refused { id, why: e.message },
                    Err(_) => Update::Unanswered(id),
                }
            }
        }]
    }
}

/// The env `profile` grants, from this client's own.
fn env_of(profile: Option<&Path>) -> BTreeMap<String, String> {
    profile.map(crate::granted_env).unwrap_or_default()
}

async fn create(client: &Client, new: NewSession) -> Vec<Update> {
    let env = env_of(Some(&new.profile));
    let workspace = std::path::absolute(&new.workspace).unwrap_or(new.workspace);
    let r = client
        .call(proto::SessionCreate {
            profile: new.profile,
            workspace,
            env,
            title: new.title,
            patches: new.patches,
            safe: std::env::var("PDH_SAFE").is_ok_and(|v| v == "1"),
            agent: new.agent,
            codemax: new.codemax,
            code_mode: new.code_mode,
        })
        .await;
    vec![match r {
        Ok(c) => Update::Created(c.session_id),
        Err(e) => Update::CreateFailed(reason(&e)),
    }]
}

async fn fork(client: &Client, session: String, turn: u64) -> Vec<Update> {
    // The fork runs on the same profile, so it needs the same keys.
    let profile = client
        .call(proto::SessionList {})
        .await
        .ok()
        .and_then(|l| l.into_iter().find(|s| s.session_id == session))
        .and_then(|s| s.profile);
    let r = client
        .call(proto::SessionFork {
            session_id: session,
            turn,
            env: env_of(profile.as_deref()),
        })
        .await;
    vec![match r {
        Ok(c) => Update::Forked(c.session_id),
        Err(e) => Update::ForkFailed(reason(&e)),
    }]
}

impl Change {
    pub fn configure(session: &str, set: Set) -> Self {
        Self::Configure {
            session: session.to_owned(),
            set,
        }
    }

    async fn run(self, client: &Client) -> Vec<Update> {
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
