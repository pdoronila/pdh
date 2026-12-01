//! `pdh.orchestrator` (native, ADR 0023): the main session's tools for
//! handing work to other sessions.
//!
//! - `sessions.list {active_only?}`: every session with its workspace,
//!   state, what it is doing and when it last moved.
//! - `sessions.workspaces`: the remembered workspaces (ADR 0039).
//! - `sessions.start {workspace, task, title?, profile?, agent?}`: a new
//!   top-level session in `workspace` (a workspace name or an absolute
//!   path) that starts on `task`.
//! - `sessions.send {id, text, when?}`: work for an existing session
//!   (resumed if stopped). A busy session gets it queued, or with
//!   `when: "steer"` mid-turn.
//! - `sessions.read {id, turns?}`: what a session was asked and answered in
//!   its last turns.
//!
//! Sessions it started or sent work to are watched by the daemon: when one
//! ends a turn, its answer comes back to this session as a new (queued)
//! turn, so the main session follows up on its own.
//!
//! ```toml
//! [[plugin]]
//! slot = "orchestrator"
//! native = "orchestrator"
//! ```
//!
//! `pdh.sessions` (native `sessions`, ADR 0026) is the same as a service,
//! `sessions@1`, for plugins: `list`, `start` (with `notify: false` the
//! answer is not pushed back as a turn; `patches: [name]` adds patches;
//! `idle: true` starts it without a task, for a plugin that then hands it
//! work with `command`, e.g. a pipeline run from the global host, ADR 0038;
//! the model's `sessions.start` tool refuses `idle` and `patches`),
//! `send`, `read`, and `wait {id, timeout_s, turn?, paused?}` for the
//! session's turn to end
//! (`finished|failed|incomplete|paused|timeout|idle`). `paused`: the turn
//! stopped at `max_steps` with nobody to answer, and a "Continue?" is open
//! in the session; `wait {paused: <its pause>}` waits through it.

use std::sync::Arc;

use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use serde_json::{Value, json};

/// What the daemon lets the main session do with other sessions.
pub trait Orchestrator: Send + Sync {
    /// Every session, as `session.list` reports it.
    fn list(&self) -> BoxFuture<'_, Vec<pdh_protocol::SessionInfo>>;
    /// The remembered workspaces (ADR 0039) with their session counts.
    fn workspaces(&self) -> BoxFuture<'_, Vec<pdh_protocol::WorkspaceInfo>> {
        Box::pin(async { Vec::new() })
    }
    /// Starts a session in `workspace` on `task`; its id.
    fn start(&self, from: &str, spec: Start) -> BoxFuture<'_, Result<String, String>>;
    /// Hands `text` to session `id`: `"started"` (a new turn), `"queued"`
    /// or `"steered"`, and the turn it runs in (1-based).
    fn send(
        &self,
        from: &str,
        id: &str,
        text: String,
        steer: bool,
        notify: bool,
    ) -> BoxFuture<'_, Result<(String, u64), String>>;
    /// The last `turns` turns of session `id`: `[{asked, answered}]`.
    fn read(&self, id: &str, turns: usize) -> Result<Value, String>;
    /// Waits for session `id`'s turn to end (the first one, for a session
    /// started with `notify: false`): `{status: finished|failed|incomplete|
    /// paused|timeout|idle, text, error?}`.
    /// With `turn`, waits for that turn (from `send`) to be over instead.
    /// `paused` (`{pause, reason, steps, additional_steps}`): the turn
    /// stopped at `max_steps` with nobody to answer its continue ask, and a
    /// "Continue?" question is open in the session for the person.
    fn wait(
        &self,
        id: &str,
        timeout: std::time::Duration,
        turn: Option<u64>,
    ) -> BoxFuture<'_, Result<Value, String>>;
    /// After a `paused` answer: waits while its question (`pause`) is open
    /// and through the continuation a yes starts; that turn's end, or
    /// `incomplete` after a no.
    fn wait_past(
        &self,
        id: &str,
        timeout: std::time::Duration,
        pause: u64,
    ) -> BoxFuture<'_, Result<Value, String>> {
        let _ = pause;
        self.wait(id, timeout, None)
    }
    /// A UI plugin's command in session `id`, as its panel's button would
    /// run it (a plugin acting on a run another session hosts). Not a tool.
    fn command(
        &self,
        id: &str,
        plugin: &str,
        command: &str,
        args: Value,
    ) -> BoxFuture<'_, Result<Value, String>> {
        let _ = (id, plugin, command, args);
        Box::pin(async { Err("not available here".to_owned()) })
    }
}

/// `sessions.start`'s input.
#[derive(Debug, Clone, Default)]
pub struct Start {
    pub workspace: std::path::PathBuf,
    /// Its first turn; empty: none (started idle).
    pub task: String,
    pub title: Option<String>,
    /// A profile name or path (default `coding`).
    pub profile: Option<String>,
    pub agent: Option<String>,
    /// Push the session's answers back to the caller as turns (the main
    /// session's way); `false` for a plugin that `wait`s instead.
    pub notify: bool,
    /// Started as the caller's child: it nests under the caller in the
    /// sidebar, and its approvals show there (pipeline stages, reviews).
    pub child: bool,
    /// The session mode its first turn runs in (`ask | auto | plan`), set
    /// before the task is submitted as `session.mode_submit` does; none
    /// keeps the new session's default (ADR 0032).
    pub mode: Option<String>,
    /// Patches by name or path, on top of those Settings switch on.
    pub patches: Vec<String>,
}

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

pub struct OrchestratorPlugin {
    manifest: Manifest,
    session: String,
    daemon: Option<Arc<dyn Orchestrator>>,
}

impl OrchestratorPlugin {
    pub fn new(session: String, daemon: Option<Arc<dyn Orchestrator>>) -> Self {
        Self {
            manifest: Manifest::new("pdh.orchestrator", env!("CARGO_PKG_VERSION"))
                .provides(svc("tool@1")),
            session,
            daemon,
        }
    }
}

impl Plugin for OrchestratorPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        ctx.provide(
            svc("tool@1"),
            Arc::new(Tools {
                ctx: ctx.clone(),
                session: self.session.clone(),
                daemon: self.daemon.clone(),
            }),
        )?;
        Ok(())
    }
}

struct Tools {
    ctx: Context,
    session: String,
    daemon: Option<Arc<dyn Orchestrator>>,
}

fn specs() -> Value {
    json!([
        { "name": "sessions.list", "description": "The user's sessions: id, title, workspace, state (idle/running/waiting/stopped), what each is doing now and when it last moved. Use it to find a session already working in a repo before starting a new one.",
          "input_schema": { "type": "object", "properties": { "active_only": { "type": "boolean", "description": "only sessions loaded in the daemon or active in the last day" } } } },
        { "name": "sessions.workspaces", "description": "The user's workspaces: named project folders PDH remembers, with their path, how many sessions each has and how many are active. Pick the folder for a piece of work from here; ask the user when it is unclear which one.",
          "input_schema": { "type": "object", "properties": {} } },
        { "name": "sessions.start", "description": "Start a new session in a project folder and give it a task. It works on its own; when it ends a turn, its answer comes back to you as a new message. Returns its id.",
          "input_schema": { "type": "object", "properties": {
              "workspace": { "type": "string", "description": "a workspace name (see sessions.workspaces) or the absolute path of the project folder (must exist)" },
              "task": { "type": "string", "description": "the work, written for an agent that knows nothing of this conversation" },
              "title": { "type": "string" },
              "profile": { "type": "string", "description": "profile name or path (default coding)" },
              "agent": { "type": "string" } }, "required": ["workspace", "task"] } },
        { "name": "sessions.send", "description": "Give work or a follow-up to an existing session. A busy session gets it queued after its current turn (or steered into it with when=steer). Its answer comes back to you as a new message.",
          "input_schema": { "type": "object", "properties": {
              "id": { "type": "string" }, "text": { "type": "string" },
              "when": { "type": "string", "enum": ["queue", "steer"] } }, "required": ["id", "text"] } },
        { "name": "sessions.read", "description": "What a session was asked and answered in its last turns.",
          "input_schema": { "type": "object", "properties": { "id": { "type": "string" }, "turns": { "type": "integer", "minimum": 1, "maximum": 10 } }, "required": ["id"] } },
    ])
}

/// Who called a `sessions.*` method: the model (the `tool@1` tools) or a
/// plugin (`sessions@1`), which may use the plugin-only inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Caller {
    Model,
    Plugin,
}

/// Inputs `sessions.start` takes from plugins (`sessions@1`) only.
const PLUGIN_ONLY: [&str; 2] = ["idle", "patches"];

/// `sessions.start`'s input as a [`Start`]. `idle` (no first turn) and
/// `patches` are for `sessions@1`: the model's tool refuses them.
fn start_spec(input: &Value, caller: Caller) -> Result<Start, String> {
    if caller == Caller::Model
        && let Some(key) = PLUGIN_ONLY.iter().find(|k| !input[**k].is_null())
    {
        return Err(format!(
            "`{key}` is not an input of the sessions.start tool (sessions@1 only)"
        ));
    }
    let text = |k: &str| input[k].as_str().map(str::to_owned);
    let workspace = text("workspace").ok_or("needs `workspace`")?;
    let task = match text("task").filter(|t| !t.trim().is_empty()) {
        Some(t) => t,
        None if input["idle"] == true => String::new(),
        None => return Err("needs `task`".into()),
    };
    Ok(Start {
        workspace: std::path::PathBuf::from(workspace),
        task,
        title: text("title"),
        profile: text("profile"),
        agent: text("agent"),
        notify: input["notify"] != false,
        child: input["child"] == true,
        mode: text("mode"),
        patches: input["patches"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str().map(str::to_owned))
            .collect(),
    })
}

impl Tools {
    async fn invoke(&self, name: &str, input: &Value, caller: Caller) -> Result<Value, String> {
        let daemon = self
            .daemon
            .as_ref()
            .ok_or("sessions.* need the daemon (this session runs in-process)")?;
        let text = |k: &str| input[k].as_str().map(str::to_owned);
        match name {
            "sessions.workspaces" => {
                let list: Vec<Value> = daemon
                    .workspaces()
                    .await
                    .into_iter()
                    .map(|w| json!({ "name": w.name, "path": w.path, "sessions": w.sessions, "active": w.active }))
                    .collect();
                Ok(json!(list))
            }
            "sessions.list" => {
                let workspaces = daemon.workspaces().await;
                let active = input["active_only"] == true;
                let day_ago = (chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339();
                let list: Vec<Value> = daemon
                    .list()
                    .await
                    .into_iter()
                    .filter(|s| s.session_id != self.session && s.role.as_deref() != Some("main"))
                    .filter(|s| {
                        !active
                            || s.state != pdh_protocol::SessionState::Stopped
                            || s.updated.as_deref().is_some_and(|u| u > day_ago.as_str())
                    })
                    .map(|s| {
                        json!({ "id": s.session_id, "title": s.title, "workspace": s.workspace,
                                "state": s.state, "doing": s.doing, "turns": s.turns,
                                "workspace_name": workspaces.iter()
                                    .find(|w| {
                                        s.workspace.as_deref().is_some_and(|p| {
                                            pdh_protocol::clean_path(p)
                                                == pdh_protocol::clean_path(&w.path)
                                        })
                                    })
                                    .map(|w| w.name.clone()),
                                "updated": s.updated, "subagent_of": s.parent })
                    })
                    .collect();
                Ok(json!(list))
            }
            "sessions.start" => {
                let mut spec = start_spec(input, caller)?;
                // A workspace's name stands for its folder.
                if !spec.workspace.is_absolute()
                    && let Some(w) = daemon
                        .workspaces()
                        .await
                        .into_iter()
                        .find(|w| spec.workspace.as_os_str() == w.name.as_str())
                {
                    spec.workspace = w.path;
                }
                if !spec.workspace.is_dir() {
                    return Err(format!("{} is not a folder", spec.workspace.display()));
                }
                let (workspace, title) = (spec.workspace.clone(), spec.title.clone());
                let id = daemon.start(&self.session, spec).await?;
                let _ = self.ctx.emit(
                    "orchestrator.delegated",
                    json!({ "id": id, "workspace": workspace, "title": title, "how": "started" }),
                );
                Ok(if input["notify"] == false {
                    json!({ "id": id })
                } else {
                    json!({ "id": id, "note": "started; its answer will come back to you as a new message" })
                })
            }
            "sessions.send" => {
                let id = text("id").ok_or("needs `id`")?;
                let body = text("text")
                    .filter(|t| !t.trim().is_empty())
                    .ok_or("needs `text`")?;
                let (how, turn) = daemon
                    .send(
                        &self.session,
                        &id,
                        body,
                        input["when"] == "steer",
                        input["notify"] != false,
                    )
                    .await?;
                let _ = self
                    .ctx
                    .emit("orchestrator.delegated", json!({ "id": id, "how": how }));
                Ok(json!({ "id": id, "how": how, "turn": turn }))
            }
            "sessions.read" => {
                let id = text("id").ok_or("needs `id`")?;
                let turns = input["turns"].as_u64().unwrap_or(1).clamp(1, 10) as usize;
                daemon.read(&id, turns)
            }
            "sessions.wait" => {
                let id = text("id").ok_or("needs `id`")?;
                let secs = input["timeout_s"].as_u64().unwrap_or(600).clamp(1, 3600);
                if let Some(pause) = input["paused"].as_u64() {
                    return daemon
                        .wait_past(&id, std::time::Duration::from_secs(secs), pause)
                        .await;
                }
                daemon
                    .wait(
                        &id,
                        std::time::Duration::from_secs(secs),
                        input["turn"].as_u64(),
                    )
                    .await
            }
            other => Err(format!("unknown tool {other}")),
        }
    }
}

impl ServiceObj for Tools {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "specs" => Ok(specs()),
                "invoke" => {
                    let name = args["name"].as_str().unwrap_or_default();
                    Ok(
                        json!({ "result": match self.invoke(name, &args["input"], Caller::Model).await {
                        Ok(output) => json!({ "status": "ok", "output": output }),
                        Err(message) => json!({ "status": "error", "message": message }),
                    } }),
                    )
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

/// `pdh.sessions`: `sessions@1` for plugins (ADR 0026).
pub struct SessionsPlugin {
    manifest: Manifest,
    session: String,
    daemon: Option<Arc<dyn Orchestrator>>,
}

impl SessionsPlugin {
    pub fn new(session: String, daemon: Option<Arc<dyn Orchestrator>>) -> Self {
        Self {
            manifest: Manifest::new("pdh.sessions", env!("CARGO_PKG_VERSION"))
                .provides(svc("sessions@1")),
            session,
            daemon,
        }
    }
}

impl Plugin for SessionsPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        ctx.provide(
            svc("sessions@1"),
            Arc::new(SessionsService(Tools {
                ctx: ctx.clone(),
                session: self.session.clone(),
                daemon: self.daemon.clone(),
            })),
        )?;
        Ok(())
    }
}

/// `sessions@1`: each method is the `sessions.<method>` tool, answering its
/// output or a service error.
struct SessionsService(Tools);

impl ServiceObj for SessionsService {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            if method == "command" {
                let daemon = self.0.daemon.as_ref().ok_or_else(|| {
                    ServiceError::Failed("sessions@1 needs the daemon".to_owned())
                })?;
                let text = |k: &str| args[k].as_str().unwrap_or_default().to_owned();
                return daemon
                    .command(
                        &text("id"),
                        &text("plugin"),
                        &text("command"),
                        args["args"].clone(),
                    )
                    .await
                    .map_err(ServiceError::Failed);
            }
            if !matches!(
                method,
                "workspaces" | "list" | "start" | "send" | "read" | "wait"
            ) {
                return Err(ServiceError::UnknownMethod(method.to_owned()));
            }
            self.0
                .invoke(&format!("sessions.{method}"), &args, Caller::Plugin)
                .await
                .map_err(ServiceError::Failed)
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Caller, start_spec};

    #[test]
    fn the_model_tool_refuses_plugin_only_start_inputs() {
        for extra in [json!({ "idle": true }), json!({ "patches": ["factory"] })] {
            let mut input = json!({ "workspace": "/tmp", "task": "x" });
            for (k, v) in extra.as_object().into_iter().flatten() {
                input[k] = v.clone();
            }
            let error = start_spec(&input, Caller::Model).expect_err("refused");
            assert!(error.contains("sessions@1"), "{error}");
        }
        let plain = start_spec(&json!({ "workspace": "/tmp", "task": "x" }), Caller::Model)
            .expect("a plain start");
        assert!(plain.patches.is_empty() && plain.task == "x");
    }

    #[test]
    fn sessions_at_1_keeps_idle_and_patches() {
        let spec = start_spec(
            &json!({ "workspace": "/tmp", "idle": true, "patches": ["factory"] }),
            Caller::Plugin,
        )
        .expect("a plugin's idle start");
        assert!(spec.task.is_empty(), "idle: no first turn");
        assert_eq!(spec.patches, ["factory"]);
        assert!(start_spec(&json!({ "workspace": "/tmp" }), Caller::Plugin).is_err());
    }
}
