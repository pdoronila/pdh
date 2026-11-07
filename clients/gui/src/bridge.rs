//! The daemon connection, on its own tokio runtime thread. The GPUI side
//! sends [`Cmd`]s and receives [`Update`]s over tokio channels (which work
//! from any executor).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use pdh_client::pdh_protocol::{self as proto, Event, Notice};
use pdh_client::{Client, Endpoint};
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub enum Cmd {
    Attach(String),
    Submit {
        session: String,
        text: String,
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
    },
}

#[derive(Debug, Clone)]
pub enum Update {
    Connected(String),
    Disconnected(String),
    Sessions(Vec<proto::SessionInfo>),
    Event(String, Box<Event>),
    Created(String),
    Status(String),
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
        let mut attached: BTreeSet<String> = BTreeSet::new();
        let mut tick = tokio::time::interval(Duration::from_millis(1500));
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    match client.call(proto::SessionList {}).await {
                        Ok(list) => {
                            for s in list.iter().filter(|s| s.state != proto::SessionState::Stopped) {
                                if attached.insert(s.session_id.clone()) {
                                    attach(&client, &s.session_id).await;
                                }
                            }
                            let _ = up.send(Update::Sessions(list));
                        }
                        Err(_) => break,
                    }
                }
                notice = notices.recv() => match notice {
                    Some(Notice::Event { session_id, event }) => {
                        let _ = up.send(Update::Event(session_id, event));
                    }
                    Some(_) => {}
                    None => break,
                },
                cmd = cmds.recv() => {
                    let Some(cmd) = cmd else { return };
                    if let Cmd::Attach(id) = &cmd
                        && !attached.insert(id.clone())
                    {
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

async fn attach(client: &Client, id: &str) {
    let _ = client
        .call(proto::SessionAttach {
            session_id: id.to_owned(),
            topics: Vec::new(),
            from_seq: Some(0),
            env: Default::default(),
        })
        .await;
}

async fn perform(client: &Client, cmd: Cmd, up: &mpsc::UnboundedSender<Update>) {
    let status = |s: String| {
        let _ = up.send(Update::Status(s));
    };
    match cmd {
        Cmd::Attach(id) => attach(client, &id).await,
        Cmd::Submit { session, text } => {
            if let Err(e) = client
                .call(proto::TurnSubmit {
                    session_id: session,
                    text,
                    images: Vec::new(),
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
            let _ = client
                .call(proto::TurnCancel {
                    session_id: session,
                })
                .await;
        }
        Cmd::UiCommand {
            session,
            plugin,
            command,
            args,
        } => {
            if let Err(e) = client
                .call(proto::UiCommand {
                    session_id: session,
                    plugin,
                    command,
                    args,
                })
                .await
            {
                status(format!("command failed: {e}"));
            }
        }
        Cmd::Create { profile, workspace } => {
            let env = pdh_client::granted_env(&profile);
            match client
                .call(proto::SessionCreate {
                    profile,
                    workspace,
                    env,
                    title: None,
                    patches: Vec::new(),
                    safe: false,
                    agent: None,
                })
                .await
            {
                Ok(c) => {
                    attach(client, &c.session_id).await;
                    let _ = up.send(Update::Created(c.session_id));
                }
                Err(e) => status(format!("could not start: {e}")),
            }
        }
    }
}
