//! The daemon connection, on its own tokio runtime thread. The GPUI side
//! sends [`Cmd`]s and receives [`Update`]s over tokio channels (which work
//! from any executor). The window decides what to attach; this only talks.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use pdh_client::pdh_protocol::{self as proto, Event, Notice};
use pdh_client::{Client, Endpoint};
use tokio::sync::mpsc;

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// Attach from `from_seq`; `profile` grants the env a stopped session
    /// needs to resume.
    Attach {
        session: String,
        profile: Option<PathBuf>,
        from_seq: u64,
    },
    Submit {
        session: String,
        text: String,
        images: Vec<proto::Image>,
    },
    Approve {
        session: String,
        call_id: String,
        approved: bool,
    },
    Cancel(String),
    UiCommand {
        session: String,
        plugin: String,
        command: String,
        args: serde_json::Value,
    },
    Create {
        profile: PathBuf,
        workspace: PathBuf,
        agent: Option<String>,
        title: Option<String>,
        /// Profile patches, applied in this order.
        patches: Vec<PathBuf>,
    },
    /// Stop the session and remove it (and its subagents) from disk.
    Delete(String),
    Rename {
        session: String,
        title: String,
    },
    ListProfiles {
        workspace: Option<PathBuf>,
    },
    ListAgents {
        session: Option<String>,
    },
    ListModels {
        session: String,
    },
    SetAgent {
        session: String,
        name: String,
    },
    /// `session.configure`: a mode, a patch to toggle, or a refresh.
    Configure {
        session: String,
        mode: Option<String>,
        toggle_patch: Option<String>,
        refresh: bool,
    },
    SetModel {
        session: String,
        provider: String,
        model: Option<String>,
    },
    Fork {
        session: String,
        turn: u64,
    },
    ListCommands {
        session: String,
    },
    RunCommand {
        session: String,
        name: String,
        args: String,
        context: serde_json::Value,
    },
    Complete {
        session: String,
        prefix: String,
        query: String,
    },
}

#[derive(Debug, Clone)]
pub enum Update {
    Connected(String),
    /// The running daemon's executable (from `daemon.info`).
    DaemonBinary(std::path::PathBuf),
    Disconnected(String),
    Sessions(Vec<proto::SessionInfo>),
    Event(String, Box<Event>),
    Created(String),
    Status(String),
    Profiles(Vec<proto::ProfileInfo>),
    Agents(Vec<proto::AgentInfo>),
    /// `provider/model` ids.
    Models(Vec<String>),
    /// A fork was created (its id).
    Forked(String),
    Commands {
        session: String,
        list: Vec<proto::CommandInfo>,
    },
    /// What a command asks the client to do (`{submit}`, `{insert}`,
    /// `{note}` or `{action}`).
    CommandResult(serde_json::Value),
    Completions {
        query: String,
        list: Vec<proto::Completion>,
    },
}

pub fn start(endpoint: Endpoint) -> (mpsc::UnboundedSender<Cmd>, mpsc::UnboundedReceiver<Update>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (up_tx, up_rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                let _ = up_tx.send(Update::Disconnected(format!("tokio: {e}")));
                return;
            }
        };
        runtime.block_on(run(endpoint, cmd_rx, up_tx));
    });
    (cmd_tx, up_rx)
}

async fn run(
    endpoint: Endpoint,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
    up: mpsc::UnboundedSender<Update>,
) {
    loop {
        let (client, mut notices) = match pdh_client::connect_or_start(&endpoint).await {
            Ok(c) => c,
            Err(e) => {
                let _ = up.send(Update::Disconnected(e.to_string()));
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        let client = Arc::new(client);
        let _ = up.send(Update::Connected(client.info.daemon_version.clone()));
        if let Ok(info) = client.call(proto::DaemonInfo {}).await
            && let Some(binary) = info.binary
        {
            let _ = up.send(Update::DaemonBinary(binary));
        }
        let mut tick = tokio::time::interval(Duration::from_millis(1500));
        loop {
            tokio::select! {
                _ = tick.tick() => match client.call(proto::SessionList {}).await {
                    Ok(list) => {
                        let _ = up.send(Update::Sessions(list));
                    }
                    Err(_) => break,
                },
                notice = notices.recv() => match notice {
                    Some(Notice::Event { session_id, event }) => {
                        let _ = up.send(Update::Event(session_id, event));
                    }
                    Some(_) => {}
                    None => break,
                },
                cmd = cmds.recv() => {
                    let Some(cmd) = cmd else { return };
                    // Settings changes finish before later commands start:
                    // approving a plan is "mode, then send the plan".
                    if matches!(cmd, Cmd::Configure { .. }) {
                        perform(&client, cmd, &up).await;
                        continue;
                    }
                    let client = Arc::clone(&client);
                    let up = up.clone();
                    tokio::spawn(async move { perform(&client, cmd, &up).await });
                }
            }
        }
        let _ = up.send(Update::Disconnected("connection lost; reconnecting".into()));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn perform(client: &Client, cmd: Cmd, up: &mpsc::UnboundedSender<Update>) {
    let status = |s: String| {
        let _ = up.send(Update::Status(s));
    };
    match cmd {
        Cmd::Attach {
            session,
            profile,
            from_seq,
        } => {
            let env = profile
                .as_deref()
                .map(pdh_client::granted_env)
                .unwrap_or_default();
            if let Err(e) = client
                .call(proto::SessionAttach {
                    session_id: session,
                    topics: Vec::new(),
                    from_seq: Some(from_seq),
                    env,
                })
                .await
            {
                status(format!("attach failed: {e}"));
            }
        }
        Cmd::Submit {
            session,
            text,
            images,
        } => {
            if let Err(e) = client
                .call(proto::TurnSubmit {
                    session_id: session,
                    text,
                    images,
                })
                .await
            {
                status(format!("submit failed: {e}"));
            }
        }
        Cmd::Approve {
            session,
            call_id,
            approved,
        } => {
            if let Err(e) = client
                .call(proto::ApprovalRespond {
                    session_id: session,
                    call_id,
                    approved,
                })
                .await
            {
                status(format!("approval failed: {e}"));
            }
        }
        Cmd::Cancel(session) => {
            if let Err(e) = client
                .call(proto::TurnCancel {
                    session_id: session,
                })
                .await
            {
                status(format!("stop failed: {e}"));
            }
        }
        Cmd::UiCommand {
            session,
            plugin,
            command,
            args,
        } => {
            match client
                .call(proto::UiCommand {
                    session_id: session,
                    plugin,
                    command,
                    args,
                })
                .await
            {
                // A button may ask for what a command can (ADR 0018).
                Ok(result) if pdh_client::sessions::is_command_result(&result) => {
                    let _ = up.send(Update::CommandResult(result));
                }
                Ok(_) => {}
                Err(e) => status(format!("command failed: {e}")),
            }
        }
        Cmd::Create {
            profile,
            workspace,
            agent,
            title,
            patches,
        } => {
            let env = pdh_client::granted_env(&profile);
            match client
                .call(proto::SessionCreate {
                    profile,
                    workspace,
                    env,
                    title,
                    patches,
                    safe: false,
                    agent,
                })
                .await
            {
                Ok(c) => {
                    // Show it in the sidebar now, not on the next poll.
                    if let Ok(list) = client.call(proto::SessionList {}).await {
                        let _ = up.send(Update::Sessions(list));
                    }
                    let _ = up.send(Update::Created(c.session_id));
                }
                Err(e) => status(format!("could not start the session: {e}")),
            }
        }
        Cmd::Delete(session) => {
            match client
                .call(proto::SessionDelete {
                    session_id: session,
                })
                .await
            {
                Ok(true) => {
                    if let Ok(list) = client.call(proto::SessionList {}).await {
                        let _ = up.send(Update::Sessions(list));
                    }
                }
                Ok(false) => status("delete failed: no such session".into()),
                Err(e) => status(format!("delete failed: {e}")),
            }
        }
        Cmd::Rename { session, title } => {
            match client
                .call(proto::SessionRename {
                    session_id: session,
                    title,
                })
                .await
            {
                Ok(true) => {
                    if let Ok(list) = client.call(proto::SessionList {}).await {
                        let _ = up.send(Update::Sessions(list));
                    }
                }
                Ok(false) => status("rename failed: no such session".into()),
                Err(e) => status(format!("rename failed: {e}")),
            }
        }
        Cmd::ListProfiles { workspace } => {
            match client.call(proto::ProfileList { workspace }).await {
                Ok(list) => {
                    let _ = up.send(Update::Profiles(list));
                }
                Err(e) => status(format!("listing profiles failed: {e}")),
            }
        }
        Cmd::ListAgents { session } => {
            match client
                .call(proto::AgentList {
                    session_id: session,
                })
                .await
            {
                Ok(list) => {
                    let _ = up.send(Update::Agents(list));
                }
                Err(e) => status(format!("listing agents failed: {e}")),
            }
        }
        Cmd::ListModels { session } => {
            match client
                .call(proto::ModelList {
                    session_id: session,
                    refresh: false,
                })
                .await
            {
                Ok(list) => {
                    let ids = list
                        .iter()
                        .filter_map(|m| {
                            Some(format!(
                                "{}/{}",
                                m["provider"].as_str()?,
                                m["model"].as_str()?
                            ))
                        })
                        .collect();
                    let _ = up.send(Update::Models(ids));
                }
                Err(e) => status(format!("listing models failed: {e}")),
            }
        }
        Cmd::Configure {
            session,
            mode,
            toggle_patch,
            refresh,
        } => match client
            .call(proto::SessionConfigure {
                session_id: session,
                mode,
                toggle_patch,
                refresh,
                ..Default::default()
            })
            .await
        {
            Ok(s) => status(format!(
                "mode {} · {} patch(es)",
                s["mode"].as_str().unwrap_or("?"),
                s["patches"].as_array().map_or(0, Vec::len)
            )),
            Err(e) => status(format!("settings: {e}")),
        },
        Cmd::SetAgent { session, name } => {
            if let Err(e) = client
                .call(proto::SessionAgent {
                    session_id: session,
                    name,
                })
                .await
            {
                status(format!("switching agent failed: {e}"));
            }
        }
        Cmd::Fork { session, turn } => {
            let profile = client
                .call(proto::SessionList {})
                .await
                .ok()
                .and_then(|l| l.into_iter().find(|s| s.session_id == session))
                .and_then(|s| s.profile);
            let env = profile
                .as_deref()
                .map(pdh_client::granted_env)
                .unwrap_or_default();
            match client
                .call(proto::SessionFork {
                    session_id: session,
                    turn,
                    env,
                })
                .await
            {
                Ok(c) => {
                    // Show it in the sidebar now, not on the next poll.
                    if let Ok(list) = client.call(proto::SessionList {}).await {
                        let _ = up.send(Update::Sessions(list));
                    }
                    let _ = up.send(Update::Forked(c.session_id));
                }
                Err(e) => status(format!("fork failed: {e}")),
            }
        }
        Cmd::ListCommands { session } => {
            match client
                .call(proto::CommandList {
                    session_id: session.clone(),
                })
                .await
            {
                Ok(list) => {
                    let _ = up.send(Update::Commands { session, list });
                }
                // A session without command plugins has no commands.
                Err(_) => {
                    let _ = up.send(Update::Commands {
                        session,
                        list: Vec::new(),
                    });
                }
            }
        }
        Cmd::RunCommand {
            session,
            name,
            args,
            context,
        } => {
            match client
                .call(proto::CommandRun {
                    session_id: session,
                    name: name.clone(),
                    args,
                    context,
                })
                .await
            {
                Ok(result) => {
                    let _ = up.send(Update::CommandResult(result));
                }
                Err(e) => status(format!("/{name}: {e}")),
            }
        }
        Cmd::Complete {
            session,
            prefix,
            query,
        } => {
            if let Ok(list) = client
                .call(proto::CommandComplete {
                    session_id: session,
                    prefix,
                    query: query.clone(),
                })
                .await
            {
                let _ = up.send(Update::Completions { query, list });
            }
        }
        Cmd::SetModel {
            session,
            provider,
            model,
        } => {
            if let Err(e) = client
                .call(proto::SessionModel {
                    session_id: session,
                    provider,
                    model,
                })
                .await
            {
                status(format!("switching model failed: {e}"));
            }
        }
    }
}
