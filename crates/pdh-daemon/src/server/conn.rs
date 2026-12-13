//! One client connection: handshake, request dispatch, attached sessions.
//!
//! Transport-agnostic: messages come in on a channel and go out on a bounded
//! one (the Unix socket and WebSocket adapters bridge to them). Requests run
//! concurrently, so a slow `session.create` never holds up an
//! `approval.respond`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use pdh_kernel::Event;
use pdh_protocol::{self as proto, Call, Id, Notice, Notification, Response, RpcError, code};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::sessions::{Running, Sessions, read_events, read_raw_events};
use crate::DaemonError;

/// Messages a connection may have queued before it counts as lagging.
pub const OUTBOUND_CAPACITY: usize = 8192;

pub struct Connection {
    sessions: Arc<Sessions>,
    out: mpsc::Sender<String>,
    /// Cancelled to close the connection (lagging, or the daemon stopping).
    pub closed: CancellationToken,
    ready: AtomicBool,
    attached: Mutex<HashMap<String, JoinHandle<()>>>,
    /// Keys this connection in the capture hub (ADR 0042).
    id: u64,
}

static NEXT_CONN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Connection {
    pub fn new(sessions: Arc<Sessions>, out: mpsc::Sender<String>) -> Arc<Self> {
        Arc::new(Self {
            sessions,
            out,
            closed: CancellationToken::new(),
            ready: AtomicBool::new(false),
            attached: Mutex::new(HashMap::new()),
            id: NEXT_CONN.fetch_add(1, Ordering::SeqCst),
        })
    }

    /// Handles incoming messages until the client goes away.
    pub async fn run(self: Arc<Self>, mut incoming: mpsc::Receiver<String>) {
        loop {
            let message = tokio::select! {
                () = self.closed.cancelled() => break,
                message = incoming.recv() => message,
            };
            let Some(message) = message else { break };
            let request: proto::Request = match serde_json::from_str(&message) {
                Ok(request) => request,
                Err(error) => {
                    let raw = serde_json::from_str::<Value>(&message).ok();
                    let id = raw
                        .as_ref()
                        .and_then(|v| serde_json::from_value::<Id>(v["id"].clone()).ok());
                    let method = raw
                        .as_ref()
                        .and_then(|v| v["method"].as_str().map(str::to_owned));
                    let unknown = method.is_some_and(|m| {
                        error
                            .to_string()
                            .starts_with(&format!("unknown variant `{m}`"))
                    });
                    let code = match id {
                        Some(_) if unknown => code::METHOD_NOT_FOUND,
                        Some(_) => code::INVALID_PARAMS,
                        None => code::PARSE_ERROR,
                    };
                    self.reply(Response::err(id, RpcError::new(code, error.to_string())))
                        .await;
                    continue;
                }
            };
            if !self.ready.load(Ordering::SeqCst) {
                // The handshake runs inline: nothing else may start before it.
                let response = self.handshake(request);
                let ok = matches!(response.outcome, proto::Outcome::Ok(_));
                self.reply(response).await;
                if !ok {
                    break;
                }
                continue;
            }
            let conn = Arc::clone(&self);
            tokio::spawn(async move {
                let id = request.id.clone();
                // Attach replies first, then starts streaming, so the
                // response always precedes the session's events.
                let (result, go) = match request.call {
                    Call::SessionAttach(req) => match conn.attach(req).await {
                        Ok((attached, go)) => (Ok(to_value(attached)), Some(go)),
                        Err(error) => (Err(error), None),
                    },
                    call => (conn.handle(call).await, None),
                };
                let response = match result {
                    Ok(result) => Response::ok(id, result),
                    Err(error) => Response::err(Some(id), error),
                };
                conn.reply(response).await;
                if let Some(go) = go {
                    let _ = go.send(());
                }
            });
        }
        self.closed.cancel();
        crate::capture::hub().serve(self.id, self.out.clone(), false);
        crate::ui_group::hub().leave_all(self.id);
        for (_, task) in self
            .attached
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
        {
            task.abort();
        }
    }

    async fn reply(&self, response: Response) {
        if let Ok(text) = serde_json::to_string(&response) {
            let _ = self.out.send(text).await;
        }
    }

    fn handshake(&self, request: proto::Request) -> Response {
        let Call::Initialize(init) = request.call else {
            return Response::err(
                Some(request.id),
                RpcError::new(code::UNAUTHORIZED, "the first request must be initialize"),
            );
        };
        if init.protocol != proto::PROTOCOL_VERSION {
            let mut error = RpcError::new(
                code::VERSION_MISMATCH,
                format!(
                    "protocol {} is not supported; this daemon speaks {}",
                    init.protocol,
                    proto::PROTOCOL_VERSION
                ),
            );
            error.data = Some(
                serde_json::json!({ "daemon": proto::PROTOCOL_VERSION, "client": init.protocol }),
            );
            return Response::err(Some(request.id), error);
        }
        if !constant_time_eq(init.token.as_bytes(), self.sessions.config.token.as_bytes()) {
            return Response::err(
                Some(request.id),
                RpcError::new(code::UNAUTHORIZED, "wrong token"),
            );
        }
        self.ready.store(true, Ordering::SeqCst);
        tracing::debug!(client = %init.client.name, "client connected");
        let result = proto::Initialized {
            protocol: proto::PROTOCOL_VERSION,
            daemon_version: env!("CARGO_PKG_VERSION").into(),
            home: self.sessions.config.home.clone(),
        };
        Response::ok(request.id, to_value(result))
    }

    async fn handle(self: &Arc<Self>, call: Call) -> Result<Value, RpcError> {
        let s = &self.sessions;
        Ok(match call {
            Call::Initialize(_) => {
                return Err(RpcError::new(code::INVALID_REQUEST, "already initialized"));
            }
            Call::DaemonInfo(_) => to_value(s.info().await),
            Call::SpendSummary(_) => to_value(s.spend_summary().await.map_err(failed)?),
            Call::UiGroupJoin(req) => {
                to_value(crate::ui_group::hub().join(&req.group, self.id, self.out.clone()))
            }
            Call::UiGroupSelect(req) => {
                to_value(crate::ui_group::hub().select(&req.group, &req.session_id))
            }
            Call::UiGroupGet(req) => to_value(crate::ui_group::hub().get(&req.group)),
            Call::UiCaptureServe(req) => {
                crate::capture::hub().serve(self.id, self.out.clone(), req.on);
                Value::Bool(true)
            }
            Call::UiCaptureRequest(req) => crate::capture::hub()
                .capture(req.request, crate::capture::TIMEOUT)
                .await
                .map_err(|e| RpcError::new(code::INTERNAL, e))?,
            Call::UiCaptureDone(req) => Value::Bool(crate::capture::hub().done(
                &req.request_id,
                match req.error {
                    Some(e) => Err(e),
                    None => Ok(req.result),
                },
            )),
            Call::DaemonUpgrade(req) => to_value(s.upgrade(req).await.map_err(failed)?),
            Call::DaemonUpdate(req) => to_value(s.update_now(req.install).await.map_err(failed)?),
            Call::SessionCreate(_)
            | Call::SessionMain(_)
            | Call::SessionMainNew(_)
            | Call::SessionGlobal(_)
            | Call::SessionFork(_)
            | Call::TurnSubmit(_)
            | Call::TurnUnqueue(_)
            | Call::SessionModeSubmit(_)
                if s.upgrading() =>
            {
                return Err(RpcError::new(
                    code::BUSY,
                    "the daemon is upgrading; retry in a moment",
                ));
            }
            Call::SessionCreate(req) => {
                let workspace = req.workspace.clone();
                let created = s.create(req).await.map_err(failed)?;
                // A top-level session's folder joins the workspaces (ADR 0039).
                s.register_workspace(&workspace).await;
                to_value(created)
            }
            Call::SessionList(_) => to_value(s.list().await),
            Call::SessionMain(req) => to_value(s.main(req.profile).await.map_err(failed)?),
            Call::SessionMainNew(req) => to_value(s.main_new(req.profile).await?),
            Call::SessionGlobal(_) => to_value(s.global().await.map_err(failed)?),
            Call::SettingsGet(_) => s.settings_get().map_err(failed)?,
            Call::SettingsCredential(req) => s
                .settings_credential(&req.name, req.value)
                .await
                .map_err(failed)?,
            Call::SettingsPlugin(req) => s
                .settings_plugin(&req.slot, req.enabled)
                .await
                .map_err(failed)?,
            Call::SettingsPatch(req) => {
                s.settings_patch(&req.name, req.on).await.map_err(failed)?
            }
            Call::SettingsBudgets(req) => s.settings_budgets(&req.budgets).await.map_err(failed)?,
            Call::SettingsGeneral(req) => s.settings_general(&req.general).await.map_err(failed)?,
            Call::SettingsCheck(req) => s.settings_check(&req.cli).await.map_err(failed)?,
            Call::SettingsTest(req) => s.settings_test(&req.provider).await.map_err(failed)?,
            Call::SettingsModels(req) => s.settings_models(&req.provider).await.map_err(failed)?,
            Call::SettingsCustomProvider(req) => {
                s.settings_custom_provider(req).await.map_err(failed)?
            }
            Call::SettingsPick(req) => s.settings_pick(&req.ids, req.on).await.map_err(failed)?,
            Call::SessionAttach(_) => {
                return Err(RpcError::new(
                    code::INTERNAL,
                    "attach is handled by the connection",
                ));
            }
            Call::SessionDetach(req) => {
                let task = self
                    .attached
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&req.session_id);
                if let Some(task) = &task {
                    task.abort();
                }
                Value::Bool(task.is_some())
            }
            Call::SessionClose(req) => {
                s.refuse_global(&req.session_id, "closed")?;
                Value::Bool(s.close(&req.session_id).await.map_err(failed)?)
            }
            Call::SessionDelete(req) => {
                s.refuse_global(&req.session_id, "deleted")?;
                Value::Bool(s.delete(&req.session_id).await.map_err(failed)?)
            }
            Call::SessionFork(req) => {
                s.refuse_global(&req.session_id, "forked")?;
                to_value(s.fork(req).await.map_err(failed)?)
            }
            Call::SessionArchive(req) => {
                let change = s.archive(&req.session_id, "user").await?;
                // Its attach forwarders end with it.
                for id in &change.sessions {
                    if let Some(task) = self
                        .attached
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(id)
                    {
                        task.abort();
                    }
                }
                to_value(change)
            }
            Call::SessionUnarchive(req) => to_value(s.unarchive(&req.session_id)?),
            Call::SessionArchivedList(req) => {
                let sessions = Arc::clone(s);
                to_value(
                    tokio::task::spawn_blocking(move || sessions.archived(&req))
                        .await
                        .map_err(|e| RpcError::new(code::INTERNAL, e.to_string()))?,
                )
            }
            Call::SessionSearch(req) => {
                // Running sessions buffer their last events; index what
                // they have written so far.
                s.flush_all().await;
                let sessions = Arc::clone(s);
                let hits =
                    tokio::task::spawn_blocking(move || sessions.search(&req.query, req.limit))
                        .await
                        .map_err(|e| RpcError::new(code::INTERNAL, e.to_string()))?;
                to_value(hits)
            }
            Call::SessionSearchPending(_) => to_value(s.search_pending()),
            Call::TurnSubmit(req) => {
                s.refuse_global(&req.session_id, "sent a turn")?;
                let running = s.running(&req.session_id).await?;
                s.user_wrote(&req.session_id);
                to_value(running.submit(req.text, req.images, req.when)?)
            }
            Call::TurnUnqueue(req) => {
                let running = s.running(&req.session_id).await?;
                to_value(proto::Unqueued {
                    found: running.unqueue(&req.id, req.send)?,
                })
            }
            Call::TurnCancel(req) => {
                let running = s.running(&req.session_id).await?;
                to_value(proto::Cancelled {
                    cancelled: running.cancel().await.map_err(failed)?,
                })
            }
            Call::ApprovalRespond(req) => {
                // `stop` is deny-and-stop: an approval can't also stop.
                if req.stop && req.approved {
                    return Err(RpcError::new(
                        code::INVALID_PARAMS,
                        "approval.respond: `stop: true` needs `approved: false`",
                    ));
                }
                let running = s.running(&req.session_id).await?;
                let session = &running.session;
                let seq = if req.stop {
                    session.respond_and_stop(&req.call_id).await
                } else {
                    session.respond(&req.call_id, req.approved).await
                }
                .map_err(failed)?;
                serde_json::json!({ "seq": seq })
            }
            Call::PluginList(req) => {
                let running = s.running(&req.session_id).await?;
                to_value(running.plugins().await.map_err(failed)?)
            }
            Call::PluginLoad(req) => {
                let running = s.running(&req.session_id).await?;
                to_value(running.load_plugin(req).await.map_err(failed)?)
            }
            Call::PluginUnload(req) => {
                let running = s.running(&req.session_id).await?;
                running
                    .session
                    .remove_slot(&req.slot)
                    .await
                    .map_err(failed)?;
                Value::Bool(true)
            }
            Call::PluginConfigSet(req) => {
                let running = s.running(&req.session_id).await?;
                to_value(
                    running
                        .set_config(&req.slot, req.config)
                        .await
                        .map_err(failed)?,
                )
            }
            Call::LogRead(req) => to_value(self.log_read(req).await?),
            Call::ProfileList(req) => to_value(
                crate::profile::list(&s.config.home, req.workspace.as_deref())
                    .into_iter()
                    .map(|p| proto::ProfileInfo {
                        name: p.name,
                        path: p.path,
                        description: p.description,
                    })
                    .collect::<Vec<_>>(),
            ),
            Call::SessionRename(req) => {
                Value::Bool(s.rename(&req.session_id, &req.title).map_err(failed)?)
            }
            Call::WorkspaceList(_) => to_value(s.workspaces().await.map_err(failed)?),
            Call::WorkspaceAdd(req) => to_value(
                s.edit_workspaces(|l| crate::workspaces::add(l, &req.path, req.name.as_deref()))
                    .await
                    .map_err(failed)?,
            ),
            Call::WorkspaceRename(req) => to_value(
                s.edit_workspaces(|l| crate::workspaces::rename(l, &req.path, &req.name))
                    .await
                    .map_err(failed)?,
            ),
            Call::WorkspaceRemove(req) => {
                Value::Bool(s.remove_workspace(&req.path).await.map_err(failed)?)
            }
            Call::AgentList(req) => {
                let workspace = match &req.session_id {
                    Some(id) => s.running(id).await?.session.workspace().map(Path::to_owned),
                    None => None,
                };
                let agents = crate::agent::listed(&s.config.home, workspace.as_deref());
                // `default`: the profile as it is, no agent layered on.
                let mut out = vec![proto::AgentInfo {
                    name: "default".into(),
                    description: "The profile's own models, tools and prompt".into(),
                    models: Vec::new(),
                    builtin: true,
                }];
                out.extend(agents.into_iter().filter(|(a, _)| a.name != "default").map(
                    |(a, builtin)| proto::AgentInfo {
                        name: a.name,
                        description: a.description,
                        models: a.models,
                        builtin,
                    },
                ));
                to_value(out)
            }
            Call::SessionAgent(req) => {
                let running = s.running(&req.session_id).await?;
                running
                    .switch_agent(&s.config.home, &req.name)
                    .await
                    .map_err(failed)?
            }
            Call::SessionSettings(req) => {
                let running = s.running(&req.session_id).await?;
                crate::settings::Settings::load_or_legacy(&running.dir)
                    .map_err(failed)?
                    .json()
            }
            Call::SessionConfigure(req) => {
                s.refuse_global(&req.session_id, "configured")?;
                let running = s.running(&req.session_id).await?;
                running
                    .configure(
                        &s.config.home,
                        crate::settings::Change {
                            mode: req.mode,
                            patches: req.patches,
                            agent: req.agent,
                            toggle_patch: req.toggle_patch,
                            codemax: req.codemax,
                            code_mode: req.code_mode,
                        },
                    )
                    .await
                    .map_err(failed)?
                    .json()
            }
            Call::SessionModeSubmit(req) => {
                s.refuse_global(&req.session_id, "sent a turn")?;
                let running = s.running(&req.session_id).await?;
                if running.turn_running() {
                    return Err(RpcError::new(
                        code::BUSY,
                        "a turn is running: stop it, then approve again",
                    ));
                }
                // The mode first; only once it holds does the text go in.
                let settings = running
                    .configure(
                        &s.config.home,
                        crate::settings::Change {
                            mode: Some(req.mode),
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(failed)?
                    .json();
                let submitted = running.submit(req.text, Vec::new(), None)?;
                to_value(proto::ModeSubmitted {
                    settings,
                    turn: submitted.turn,
                })
            }
            Call::ModelList(req) => {
                let running = s.running(&req.session_id).await?;
                if req.refresh {
                    running
                        .session
                        .call_service("model-catalog@1", "refresh", Value::Null)
                        .await
                        .map_err(failed)?;
                }
                // The session's providers, and the catalog's entries for them.
                let providers = running
                    .session
                    .call_service("model@1", "providers", Value::Null)
                    .await
                    .unwrap_or(Value::Null);
                let mut out = Vec::new();
                for p in providers["providers"].as_array().into_iter().flatten() {
                    let name = p["provider"].as_str().unwrap_or_default();
                    let list = running
                        .session
                        .call_service(
                            "model-catalog@1",
                            "list",
                            serde_json::json!({ "provider": name }),
                        )
                        .await
                        .unwrap_or(Value::Null);
                    let entries = list.as_array().cloned().unwrap_or_default();
                    if entries.is_empty() {
                        out.push(serde_json::json!({ "provider": name, "model": p["model"], "source": "configured" }));
                    } else {
                        out.extend(entries);
                    }
                }
                // Only the models ticked in Settings (ADR 0025), plus the
                // ones the session routes to (its profile's or agent's list,
                // codemax's models).
                let user =
                    crate::user_settings::UserSettings::load(&s.config.home).unwrap_or_default();
                let configured: Vec<(String, String)> = providers["providers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| {
                        Some((
                            p["provider"].as_str()?.to_owned(),
                            p["model"].as_str().unwrap_or_default().to_owned(),
                        ))
                    })
                    .collect();
                let mut keep: Vec<String> =
                    crate::profile::Profile::read(running.session.profile_path())
                        .ok()
                        .and_then(|p| p.entry("model").map(|e| e.config["models"].clone()))
                        .and_then(|m| m.as_array().cloned())
                        .unwrap_or_default()
                        .iter()
                        .filter_map(|m| m.as_str().map(str::to_owned))
                        .collect();
                if crate::settings::Settings::load(&running.dir).is_some_and(|x| x.codemax) {
                    keep.push(user.codemax.plan_model());
                    keep.push(user.codemax.implement_model());
                    keep.push(user.codemax.review_model());
                }
                to_value(super::settings_page::picked(out, &user, &keep, &configured))
            }
            Call::SessionModel(req) => {
                let running = s.running(&req.session_id).await?;
                let seq = running
                    .session
                    .select_model(&req.provider, req.model.as_deref())
                    .map_err(failed)?;
                serde_json::json!({ "seq": seq })
            }
            Call::UiResync(req) => {
                let running = s.running(&req.session_id).await?;
                running
                    .session
                    .ui_resync(&req.plugin, &req.view)
                    .await
                    .map_err(failed)?
            }
            Call::UiState(req) => {
                let running = s.running(&req.session_id).await?;
                running
                    .session
                    .ui_state(&req.plugin, &req.view, req.state)
                    .await
                    .map_err(failed)?
            }
            Call::CommandList(req) => {
                let running = s.running(&req.session_id).await?;
                to_value(running.session.commands().await.map_err(failed)?)
            }
            Call::CommandRun(req) => {
                let running = s.running(&req.session_id).await?;
                running
                    .session
                    .run_command(&req.name, &req.args, req.context)
                    .await
                    .map_err(failed)?
            }
            Call::CommandComplete(req) => {
                let running = s.running(&req.session_id).await?;
                to_value(
                    running
                        .session
                        .complete(&req.prefix, &req.query)
                        .await
                        .map_err(failed)?,
                )
            }
            Call::UiCommand(req) => {
                // A button in a session the daemon hasn't loaded (a finished
                // subagent's, after a restart): load it, as attaching does.
                let running = match s.get(&req.session_id).await {
                    Some(r) => r,
                    None => {
                        s.resume(&req.session_id, Default::default())
                            .await
                            .map_err(failed)?
                            .0
                    }
                };
                running
                    .session
                    .ui_command(&req.plugin, &req.command, req.args)
                    .await
                    .map_err(failed)?
            }
            // The session's shells, through the `terminal` plugin. A ▶ over
            // the protocol is the user's own click: no policy, no approval
            // (docs/adr/0020-terminal.md).
            Call::TerminalOpen(req) => {
                let running = s.running(&req.session_id).await?;
                let mut args = serde_json::json!({});
                if let Some(title) = req.title {
                    args["title"] = serde_json::json!(title);
                }
                if let Some(cols) = req.cols {
                    args["cols"] = serde_json::json!(cols);
                }
                if let Some(rows) = req.rows {
                    args["rows"] = serde_json::json!(rows);
                }
                running
                    .session
                    .call_service("terminal@1", "open", args)
                    .await
                    .map_err(failed)?
            }
            Call::TerminalInput(req) => {
                let running = s.running(&req.session_id).await?;
                let mut args = serde_json::json!({ "tab": req.tab, "data": req.data });
                if let Some(source) = req.source {
                    args["source"] = serde_json::json!(source);
                }
                running
                    .session
                    .call_service("terminal@1", "input", args)
                    .await
                    .map_err(failed)?
            }
            Call::TerminalRun(req) => {
                let running = s.running(&req.session_id).await?;
                let mut args = serde_json::json!({ "cmd": req.cmd });
                if let Some(tab) = req.tab {
                    args["tab"] = serde_json::json!(tab);
                }
                // `idle_ms`/`timeout_s` are omitted, not null: the plugin
                // reads their presence as "wait for the output", and a ▶
                // should stream into the tab rather than block the caller.
                if let Some(idle_ms) = req.idle_ms {
                    args["idle_ms"] = serde_json::json!(idle_ms);
                }
                if let Some(timeout_s) = req.timeout_s {
                    args["timeout_s"] = serde_json::json!(timeout_s);
                }
                running
                    .session
                    .call_service("terminal@1", "run", args)
                    .await
                    .map_err(failed)?
            }
            Call::TerminalResize(req) => {
                let running = s.running(&req.session_id).await?;
                running
                    .session
                    .call_service(
                        "terminal@1",
                        "resize",
                        serde_json::json!({ "tab": req.tab, "cols": req.cols, "rows": req.rows }),
                    )
                    .await
                    .map_err(failed)?
            }
            Call::TerminalClose(req) => {
                let running = s.running(&req.session_id).await?;
                running
                    .session
                    .call_service("terminal@1", "close", serde_json::json!({ "tab": req.tab }))
                    .await
                    .map_err(failed)?
            }
            Call::TerminalList(req) => {
                let running = s.running(&req.session_id).await?;
                running
                    .session
                    .call_service("terminal@1", "list", serde_json::json!({}))
                    .await
                    .map_err(failed)?
            }
        })
    }

    async fn log_read(&self, req: proto::LogRead) -> Result<proto::LogPage, RpcError> {
        let log = match self.sessions.get(&req.session_id).await {
            Some(running) => {
                running.session.kernel().flush_log().map_err(failed)?;
                running.log()
            }
            None => self
                .sessions
                .sessions_dir()
                .join(&req.session_id)
                .join("session.jsonl"),
        };
        if uuid::Uuid::parse_str(&req.session_id).is_err() || !log.is_file() {
            return Err(RpcError::new(
                code::NO_SUCH_SESSION,
                format!("no session {}", req.session_id),
            ));
        }
        let from = req.from_seq;
        let topics = req.topics;
        let limit = req.limit.unwrap_or(usize::MAX);
        let compact = req.compact;
        tokio::task::spawn_blocking(move || {
            let events = if compact {
                let raw = read_raw_events(&log, from).map_err(failed)?;
                super::backfill::compact(raw, &log)
            } else {
                read_events(&log, from).map_err(failed)?
            };
            let mut page = Vec::new();
            let mut next = None;
            for event in events {
                if !proto::topic_matches(&topics, &event.topic) {
                    continue;
                }
                if page.len() == limit {
                    next = Some(event.seq);
                    break;
                }
                page.push(event);
            }
            Ok(proto::LogPage { events: page, next })
        })
        .await
        .map_err(|e| RpcError::new(code::INTERNAL, e.to_string()))?
    }

    /// Subscribes first, then reads the backlog, so nothing falls between.
    /// The response goes out before any `event` notification.
    async fn attach(
        self: &Arc<Self>,
        req: proto::SessionAttach,
    ) -> Result<(proto::Attached, tokio::sync::oneshot::Sender<()>), RpcError> {
        if self.sessions.upgrading() {
            return Err(RpcError::new(
                code::BUSY,
                "the daemon is upgrading; retry in a moment",
            ));
        }
        let (running, resumed) = self
            .sessions
            .resume(&req.session_id, req.env)
            .await
            .map_err(failed)?;
        let kernel = running.session.kernel().clone();
        let live = kernel.subscribe("*", 1 << 14).map_err(failed)?;
        let head_at_subscribe = kernel.head_seq();
        kernel.flush_log().map_err(failed)?;
        let compact = req.compact;
        let backlog = match req.from_seq {
            Some(from) => {
                let log = running.log();
                tokio::task::spawn_blocking(move || {
                    if compact {
                        read_raw_events(&log, from)
                            .map(|events| super::backfill::compact(events, &log))
                    } else {
                        read_events(&log, from)
                    }
                })
                .await
                .map_err(|e| RpcError::new(code::INTERNAL, e.to_string()))?
                .map_err(failed)?
            }
            None => Vec::new(),
        };
        // Anything after head_at_subscribe arrives on `live`, so it is a safe
        // head when there is no backlog; never read it later than the subscribe.
        let head = backlog.last().map(|e| e.seq).or(head_at_subscribe);
        let attached = proto::Attached {
            head,
            state: running.state(),
            pending_approvals: running.pending(),
            resumed,
        };
        // Reply now; the forwarder starts after the reply is queued.
        let conn = Arc::clone(self);
        let topics = req.topics;
        let id = req.session_id.clone();
        let response = attached.clone();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            if go_rx.await.is_err() {
                return;
            }
            conn.forward(running, id, topics, backlog, head, live).await;
        });
        if let Some(old) = self
            .attached
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(req.session_id.clone(), task)
        {
            old.abort();
        }
        Ok((response, go_tx))
    }

    /// Sends the backlog, then live events, gap-free and in seq order. A gap
    /// in the live stream (this subscriber lagged on the bus) is filled from
    /// the log file.
    async fn forward(
        &self,
        running: Arc<Running>,
        session_id: String,
        topics: Vec<String>,
        backlog: Vec<Event>,
        head: Option<u64>,
        mut live: pdh_kernel::Subscription,
    ) {
        let mut last = head;
        // The backlog waits for room (ADR 0036): it is finite, and a long
        // session's history once overflowed the queue and dropped the
        // client as lagged. Only the live stream may lag.
        for event in backlog {
            if !self.send_backlog_event(&session_id, &topics, event).await {
                return;
            }
        }
        while let Some(event) = live.recv().await {
            if last.is_some_and(|l| event.seq <= l) {
                continue;
            }
            let expected = last.map_or(0, |l| l + 1);
            if event.seq > expected {
                // Missed some on the bus: read them back from the log.
                let _ = running.session.kernel().flush_log();
                let missing = read_events(&running.log(), expected).unwrap_or_default();
                for e in missing.into_iter().filter(|e| e.seq < event.seq) {
                    let seq = e.seq;
                    if !self.send_event(&session_id, &topics, e) {
                        return self.lagged(&session_id, Some(seq.saturating_sub(1)));
                    }
                }
            }
            let seq = event.seq;
            if !self.send_event(&session_id, &topics, (*event).clone()) {
                return self.lagged(&session_id, last);
            }
            last = Some(seq);
        }
    }

    /// Queues an event if its topic is wanted. False if the queue is full.
    fn send_event(&self, session_id: &str, topics: &[String], event: Event) -> bool {
        self.notifications(session_id, topics, event)
            .into_iter()
            .all(|text| self.out.try_send(text).is_ok())
    }

    /// The notifications an event goes out as: none if its topic is not
    /// wanted, else `event` (and `view.update` for a view tree).
    fn notifications(&self, session_id: &str, topics: &[String], event: Event) -> Vec<String> {
        if !proto::topic_matches(topics, &event.topic) {
            return Vec::new();
        }
        // View trees also go out as `view.update` (design doc, protocol v1).
        let view = (event.topic == "ui.view.updated").then(|| {
            Notification::new(Notice::ViewUpdate {
                session_id: session_id.to_owned(),
                plugin: event.payload["plugin"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                view_id: event.payload["view"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                tree: event.payload["tree"].clone(),
            })
        });
        let note = Notification::new(Notice::Event {
            session_id: session_id.to_owned(),
            event: Box::new(event),
        });
        let mut out: Vec<String> = serde_json::to_string(&note).into_iter().collect();
        out.extend(view.and_then(|v| serde_json::to_string(&v).ok()));
        out
    }

    /// [`Self::send_event`] for the backlog: waits for room in the queue.
    /// False once the connection is gone.
    async fn send_backlog_event(&self, session_id: &str, topics: &[String], event: Event) -> bool {
        for text in self.notifications(session_id, topics, event) {
            tokio::select! {
                sent = self.out.send(text) => if sent.is_err() { return false },
                () = self.closed.cancelled() => return false,
            }
        }
        true
    }

    fn lagged(&self, session_id: &str, last_seq: Option<u64>) {
        tracing::warn!(%session_id, ?last_seq, "client lagged; closing its connection");
        let note = Notification::new(Notice::Lagged {
            session_id: session_id.to_owned(),
            last_seq,
        });
        if let Ok(text) = serde_json::to_string(&note) {
            let _ = self.out.try_send(text);
        }
        self.closed.cancel();
    }
}

fn to_value(value: impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn failed(error: impl Into<FailedError>) -> RpcError {
    let FailedError(code, message) = error.into();
    RpcError::new(code, message)
}

struct FailedError(i64, String);

impl From<DaemonError> for FailedError {
    fn from(e: DaemonError) -> Self {
        let code = match e {
            DaemonError::Busy(_) => code::BUSY,
            DaemonError::Archived(_) => code::ARCHIVED,
            _ => code::FAILED,
        };
        Self(code, e.to_string())
    }
}

impl From<pdh_kernel::KernelError> for FailedError {
    fn from(e: pdh_kernel::KernelError) -> Self {
        Self(code::FAILED, e.to_string())
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
