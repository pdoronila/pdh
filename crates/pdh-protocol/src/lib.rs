//! The client/daemon protocol (v1): JSON-RPC 2.0 messages, typed.
//!
//! Every UI is a client of this protocol (docs/design.md, "Daemon protocol
//! and UI"). Transports frame one JSON message per line (Unix socket) or per
//! text frame (WebSocket); this crate only defines the messages.
//!
//! - [`Request`] carries a [`Call`]: one variant per method, with typed params.
//! - [`Response`] carries a result as JSON; [`Method`] ties each params type
//!   to its method name and result type, for typed clients.
//! - [`Notification`] carries a [`Notice`] (daemon → client).
//!
//! The first request on every connection must be `initialize` with the
//! daemon's token and [`PROTOCOL_VERSION`].

use std::collections::BTreeMap;
use std::path::PathBuf;

pub mod view;
pub mod view_patch;

pub use pdh_log::Event;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Major protocol version. A client and daemon must agree on it.
pub const PROTOCOL_VERSION: u32 = 1;

/// Error codes beyond the JSON-RPC 2.0 standard ones.
pub mod code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL: i64 = -32603;
    /// Protocol version mismatch in `initialize`.
    pub const VERSION_MISMATCH: i64 = -32001;
    /// Missing or wrong token, or a request before `initialize`.
    pub const UNAUTHORIZED: i64 = -32002;
    pub const NO_SUCH_SESSION: i64 = -32003;
    /// A turn is already running in that session.
    pub const BUSY: i64 = -32004;
    /// The session or plugin operation failed (message says why).
    pub const FAILED: i64 = -32005;
    /// The session is archived (ADR 0036): `session.unarchive` it first.
    pub const ARCHIVED: i64 = -32006;
}

/// The literal `"2.0"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct V2;

impl Serialize for V2 {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("2.0")
    }
}

impl<'de> Deserialize<'de> for V2 {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s == "2.0" {
            Ok(V2)
        } else {
            Err(serde::de::Error::custom(format!(
                "jsonrpc must be \"2.0\", got {s:?}"
            )))
        }
    }
}

/// A request id: number or string, echoed in the response.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Id {
    Num(u64),
    Str(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: V2,
    pub id: Id,
    #[serde(flatten)]
    pub call: Call,
}

impl Request {
    pub fn new(id: u64, call: Call) -> Self {
        Self {
            jsonrpc: V2,
            id: Id::Num(id),
            call,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    /// Whether this answers a request for `method` with "no such method":
    /// [`code::METHOD_NOT_FOUND`], or, from daemons before it was used for
    /// that, [`code::INVALID_PARAMS`] naming `method` as an unknown variant.
    pub fn is_unknown_method(&self, method: &str) -> bool {
        self.code == code::METHOD_NOT_FOUND
            || (self.code == code::INVALID_PARAMS
                && self
                    .message
                    .starts_with(&format!("unknown variant `{method}`")))
    }

    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: V2,
    /// `None` only for errors about a request whose id could not be read.
    pub id: Option<Id>,
    #[serde(flatten)]
    pub outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Outcome {
    #[serde(rename = "result")]
    Ok(Value),
    #[serde(rename = "error")]
    Err(RpcError),
}

impl Response {
    pub fn ok(id: Id, result: Value) -> Self {
        Self {
            jsonrpc: V2,
            id: Some(id),
            outcome: Outcome::Ok(result),
        }
    }

    pub fn err(id: Option<Id>, error: RpcError) -> Self {
        Self {
            jsonrpc: V2,
            id,
            outcome: Outcome::Err(error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub jsonrpc: V2,
    #[serde(flatten)]
    pub notice: Notice,
}

impl Notification {
    pub fn new(notice: Notice) -> Self {
        Self {
            jsonrpc: V2,
            notice,
        }
    }
}

/// Anything the daemon sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServerMessage {
    Response(Response),
    Notification(Notification),
}

/// A session id (UUIDv7, as text).
pub type SessionRef = String;

// ---- methods ----------------------------------------------------------------

/// One variant per method; `method` and `params` on the wire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum Call {
    #[serde(rename = "initialize")]
    Initialize(Initialize),
    #[serde(rename = "session.create")]
    SessionCreate(SessionCreate),
    #[serde(rename = "session.list")]
    SessionList(SessionList),
    #[serde(rename = "session.main")]
    SessionMain(SessionMain),
    #[serde(rename = "session.main.new")]
    SessionMainNew(SessionMainNew),
    #[serde(rename = "session.global")]
    SessionGlobal(SessionGlobal),
    #[serde(rename = "settings.get")]
    SettingsGet(SettingsGet),
    #[serde(rename = "settings.credential")]
    SettingsCredential(SettingsCredential),
    #[serde(rename = "settings.plugin")]
    SettingsPlugin(SettingsPlugin),
    #[serde(rename = "settings.patch")]
    SettingsPatch(SettingsPatch),
    #[serde(rename = "settings.budgets")]
    SettingsBudgets(SettingsBudgets),
    #[serde(rename = "settings.general")]
    SettingsGeneral(SettingsGeneral),
    #[serde(rename = "settings.check")]
    SettingsCheck(SettingsCheck),
    #[serde(rename = "settings.test")]
    SettingsTest(SettingsTest),
    #[serde(rename = "settings.models")]
    SettingsModels(SettingsModels),
    #[serde(rename = "settings.pick")]
    SettingsPick(SettingsPick),
    #[serde(rename = "settings.custom_provider")]
    SettingsCustomProvider(SettingsCustomProvider),
    #[serde(rename = "session.attach")]
    SessionAttach(SessionAttach),
    #[serde(rename = "session.detach")]
    SessionDetach(SessionDetach),
    #[serde(rename = "session.close")]
    SessionClose(SessionClose),
    #[serde(rename = "session.delete")]
    SessionDelete(SessionDelete),
    #[serde(rename = "session.fork")]
    SessionFork(SessionFork),
    #[serde(rename = "session.archive")]
    SessionArchive(SessionArchive),
    #[serde(rename = "session.unarchive")]
    SessionUnarchive(SessionUnarchive),
    #[serde(rename = "session.archived")]
    SessionArchivedList(SessionArchivedList),
    #[serde(rename = "session.search")]
    SessionSearch(SessionSearch),
    #[serde(rename = "session.search_pending")]
    SessionSearchPending(SessionSearchPending),
    #[serde(rename = "turn.submit")]
    TurnSubmit(TurnSubmit),
    #[serde(rename = "turn.cancel")]
    TurnCancel(TurnCancel),
    #[serde(rename = "turn.unqueue")]
    TurnUnqueue(TurnUnqueue),
    #[serde(rename = "approval.respond")]
    ApprovalRespond(ApprovalRespond),
    #[serde(rename = "plugin.list")]
    PluginList(PluginList),
    #[serde(rename = "plugin.load")]
    PluginLoad(PluginLoad),
    #[serde(rename = "plugin.unload")]
    PluginUnload(PluginUnload),
    #[serde(rename = "plugin.config.set")]
    PluginConfigSet(PluginConfigSet),
    #[serde(rename = "log.read")]
    LogRead(LogRead),
    #[serde(rename = "ui.command")]
    UiCommand(UiCommand),
    #[serde(rename = "agent.list")]
    AgentList(AgentList),
    #[serde(rename = "session.agent")]
    SessionAgent(SessionAgent),
    #[serde(rename = "model.list")]
    ModelList(ModelList),
    #[serde(rename = "session.model")]
    SessionModel(SessionModel),
    #[serde(rename = "daemon.info")]
    DaemonInfo(DaemonInfo),
    #[serde(rename = "daemon.upgrade")]
    DaemonUpgrade(DaemonUpgrade),
    #[serde(rename = "daemon.update")]
    DaemonUpdate(DaemonUpdate),
    #[serde(rename = "profile.list")]
    ProfileList(ProfileList),
    #[serde(rename = "session.rename")]
    SessionRename(SessionRename),
    #[serde(rename = "workspace.list")]
    WorkspaceList(WorkspaceList),
    #[serde(rename = "workspace.add")]
    WorkspaceAdd(WorkspaceAdd),
    #[serde(rename = "workspace.rename")]
    WorkspaceRename(WorkspaceRename),
    #[serde(rename = "workspace.remove")]
    WorkspaceRemove(WorkspaceRemove),
    #[serde(rename = "command.list")]
    CommandList(CommandList),
    #[serde(rename = "command.run")]
    CommandRun(CommandRun),
    #[serde(rename = "command.complete")]
    CommandComplete(CommandComplete),
    #[serde(rename = "ui.state")]
    UiState(UiState),
    #[serde(rename = "ui.resync")]
    UiResync(UiResync),
    #[serde(rename = "session.settings")]
    SessionSettings(SessionSettings),
    #[serde(rename = "session.configure")]
    SessionConfigure(SessionConfigure),
    #[serde(rename = "session.mode_submit")]
    SessionModeSubmit(SessionModeSubmit),
    #[serde(rename = "terminal.open")]
    TerminalOpen(TerminalOpen),
    #[serde(rename = "terminal.input")]
    TerminalInput(TerminalInput),
    #[serde(rename = "terminal.run")]
    TerminalRun(TerminalRun),
    #[serde(rename = "terminal.resize")]
    TerminalResize(TerminalResize),
    #[serde(rename = "terminal.close")]
    TerminalClose(TerminalClose),
    #[serde(rename = "terminal.list")]
    TerminalList(TerminalList),
    #[serde(rename = "spend.summary")]
    SpendSummary(SpendSummaryParams),
    #[serde(rename = "ui.capture.serve")]
    UiCaptureServe(UiCaptureServe),
    #[serde(rename = "ui.capture.done")]
    UiCaptureDone(UiCaptureDone),
    #[serde(rename = "ui.capture.request")]
    UiCaptureRequest(UiCaptureRequest),
    #[serde(rename = "ui.group.join")]
    UiGroupJoin(UiGroupJoin),
    #[serde(rename = "ui.group.select")]
    UiGroupSelect(UiGroupSelect),
    #[serde(rename = "ui.group.get")]
    UiGroupGet(UiGroupGet),
}

impl Call {
    pub fn method(&self) -> &'static str {
        match self {
            Call::Initialize(_) => Initialize::NAME,
            Call::SessionCreate(_) => SessionCreate::NAME,
            Call::SessionList(_) => SessionList::NAME,
            Call::SessionMain(_) => SessionMain::NAME,
            Call::SessionMainNew(_) => SessionMainNew::NAME,
            Call::SessionGlobal(_) => SessionGlobal::NAME,
            Call::SettingsGet(_) => SettingsGet::NAME,
            Call::SettingsCredential(_) => SettingsCredential::NAME,
            Call::SettingsPlugin(_) => SettingsPlugin::NAME,
            Call::SettingsPatch(_) => SettingsPatch::NAME,
            Call::SettingsBudgets(_) => SettingsBudgets::NAME,
            Call::SettingsGeneral(_) => SettingsGeneral::NAME,
            Call::SettingsCheck(_) => SettingsCheck::NAME,
            Call::SettingsTest(_) => SettingsTest::NAME,
            Call::SettingsModels(_) => SettingsModels::NAME,
            Call::SettingsPick(_) => SettingsPick::NAME,
            Call::SettingsCustomProvider(_) => SettingsCustomProvider::NAME,
            Call::SessionAttach(_) => SessionAttach::NAME,
            Call::SessionDetach(_) => SessionDetach::NAME,
            Call::SessionClose(_) => SessionClose::NAME,
            Call::SessionDelete(_) => SessionDelete::NAME,
            Call::SessionFork(_) => SessionFork::NAME,
            Call::SessionArchive(_) => SessionArchive::NAME,
            Call::SessionUnarchive(_) => SessionUnarchive::NAME,
            Call::SessionArchivedList(_) => SessionArchivedList::NAME,
            Call::SessionSearch(_) => SessionSearch::NAME,
            Call::SessionSearchPending(_) => SessionSearchPending::NAME,
            Call::TurnSubmit(_) => TurnSubmit::NAME,
            Call::TurnCancel(_) => TurnCancel::NAME,
            Call::TurnUnqueue(_) => TurnUnqueue::NAME,
            Call::ApprovalRespond(_) => ApprovalRespond::NAME,
            Call::PluginList(_) => PluginList::NAME,
            Call::PluginLoad(_) => PluginLoad::NAME,
            Call::PluginUnload(_) => PluginUnload::NAME,
            Call::PluginConfigSet(_) => PluginConfigSet::NAME,
            Call::LogRead(_) => LogRead::NAME,
            Call::UiCommand(_) => UiCommand::NAME,
            Call::AgentList(_) => AgentList::NAME,
            Call::SessionAgent(_) => SessionAgent::NAME,
            Call::ModelList(_) => ModelList::NAME,
            Call::SessionModel(_) => SessionModel::NAME,
            Call::DaemonInfo(_) => DaemonInfo::NAME,
            Call::DaemonUpgrade(_) => DaemonUpgrade::NAME,
            Call::DaemonUpdate(_) => DaemonUpdate::NAME,
            Call::ProfileList(_) => ProfileList::NAME,
            Call::SessionRename(_) => SessionRename::NAME,
            Call::WorkspaceList(_) => WorkspaceList::NAME,
            Call::WorkspaceAdd(_) => WorkspaceAdd::NAME,
            Call::WorkspaceRename(_) => WorkspaceRename::NAME,
            Call::WorkspaceRemove(_) => WorkspaceRemove::NAME,
            Call::CommandList(_) => CommandList::NAME,
            Call::CommandRun(_) => CommandRun::NAME,
            Call::CommandComplete(_) => CommandComplete::NAME,
            Call::UiState(_) => UiState::NAME,
            Call::UiResync(_) => UiResync::NAME,
            Call::SessionSettings(_) => SessionSettings::NAME,
            Call::SessionConfigure(_) => SessionConfigure::NAME,
            Call::SessionModeSubmit(_) => SessionModeSubmit::NAME,
            Call::TerminalOpen(_) => TerminalOpen::NAME,
            Call::TerminalInput(_) => TerminalInput::NAME,
            Call::TerminalRun(_) => TerminalRun::NAME,
            Call::TerminalResize(_) => TerminalResize::NAME,
            Call::TerminalClose(_) => TerminalClose::NAME,
            Call::TerminalList(_) => TerminalList::NAME,
            Call::SpendSummary(_) => SpendSummaryParams::NAME,
            Call::UiCaptureServe(_) => UiCaptureServe::NAME,
            Call::UiCaptureDone(_) => UiCaptureDone::NAME,
            Call::UiCaptureRequest(_) => UiCaptureRequest::NAME,
            Call::UiGroupJoin(_) => UiGroupJoin::NAME,
            Call::UiGroupSelect(_) => UiGroupSelect::NAME,
            Call::UiGroupGet(_) => UiGroupGet::NAME,
        }
    }
}

/// Ties a params type to its method name and result type.
pub trait Method: Serialize + DeserializeOwned + Into<Call> {
    const NAME: &'static str;
    type Result: Serialize + DeserializeOwned;
}

macro_rules! method {
    ($ty:ident, $variant:ident, $name:literal, $result:ty) => {
        impl Method for $ty {
            const NAME: &'static str = $name;
            type Result = $result;
        }
        impl From<$ty> for Call {
            fn from(params: $ty) -> Self {
                Call::$variant(params)
            }
        }
    };
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Initialize {
    pub protocol: u32,
    pub token: String,
    pub client: ClientInfo,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Initialized {
    pub protocol: u32,
    pub daemon_version: String,
    pub home: PathBuf,
}
method!(Initialize, Initialize, "initialize", Initialized);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionCreate {
    pub profile: PathBuf,
    pub workspace: PathBuf,
    /// Values for env names the profile grants, from the client's
    /// environment. Never logged.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Profile patch files, applied in order after the profile and
    /// `$PDH_HOME/profile.patch.toml`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patches: Vec<PathBuf>,
    /// Built-in plugins only (`pdh --safe`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub safe: bool,
    /// An agent profile (agents/<name>.toml) to start with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Codemax (ADR 0025): start in plan mode on the plan model, implement
    /// on the implement model. `None` takes Settings' default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codemax: Option<bool>,
    /// Code mode (ADR 0030): `code.run` beside the direct tools. `None`
    /// takes Settings' default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_mode: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Created {
    pub session_id: SessionRef,
    pub log: PathBuf,
}
method!(SessionCreate, SessionCreate, "session.create", Created);

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionList {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// Loaded in the daemon, no turn running.
    Idle,
    /// A turn is running.
    Running,
    /// A turn is waiting on a tool approval.
    Waiting,
    /// Not loaded; attaching resumes it from its log.
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: SessionRef,
    pub title: Option<String>,
    pub profile: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
    pub state: SessionState,
    /// Seq of the last event, if any.
    pub head: Option<u64>,
    pub updated: Option<String>,
    pub turns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<SessionRef>,
    /// The session whose subagent this is (`agent.run`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionRef>,
    /// What it is doing right now (`thinking`, a tool's name, `waiting
    /// for you: shell.exec`); `None` between turns (ADR 0023).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doing: Option<String>,
    /// When its last turn ended (RFC 3339), so a client can show recently
    /// finished agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    /// How the last turn ended: `finished`, `failed` or `cancelled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// `main` for the main (orchestrator) session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The session that started this one with `sessions.start` (the main
    /// session).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_by: Option<SessionRef>,
}
method!(SessionList, SessionList, "session.list", Vec<SessionInfo>);

/// The main session (ADR 0023): one per daemon home, not tied to a project;
/// it starts sessions and hands them work. Created on the first call (in
/// `$PDH_HOME/main`, with `profile` or the profile named `main`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMain {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MainSession {
    pub session_id: SessionRef,
    /// True when this call created it.
    pub created: bool,
}
method!(SessionMain, SessionMain, "session.main", MainSession);

/// Starts a fresh main session (ADR 0023, 2026-12-01): the current one gets
/// role `main-previous` and moves to the Archive, and the new one starts
/// with a short deterministic handoff (a `session.note`, no model call).
/// With no main session yet, this creates one like `session.main`. Refused
/// with `BUSY` while the current one runs a turn or waits on an approval.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionMainNew {
    /// The new session's profile; else the old one's, else the one named
    /// `main`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MainRotated {
    /// The new main session.
    pub session_id: SessionRef,
    /// The one it replaced (now archived), if there was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<SessionRef>,
    /// The handoff noted into the new session (empty without a previous).
    #[serde(default)]
    pub handoff: String,
}
method!(
    SessionMainNew,
    SessionMainNew,
    "session.main.new",
    MainRotated
);

/// The global host (ADR 0038): one hidden session per daemon home that
/// draws the `global`-region views (the task list, pipelines) without any
/// session of yours open. Created or resumed on the call; attach to it with
/// `session.attach` and send its buttons with `ui.command`. It is not in
/// `session.list`, takes no turns, and can't be closed, archived or deleted.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionGlobal {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GlobalSession {
    pub session_id: SessionRef,
    /// True when this call created it.
    pub created: bool,
}
method!(
    SessionGlobal,
    SessionGlobal,
    "session.global",
    GlobalSession
);

// ---- the Settings page (ADR 0024) -----------------------------------------
// Each changing method rewrites `$PDH_HOME/settings.toml` (or the keychain)
// and answers the whole page again, like `settings.get`.

/// The whole page: provider keys (stored yes/no, never values), models,
/// plugins and patches of the default profile, budgets, general.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsGet {}
method!(SettingsGet, SettingsGet, "settings.get", Value);

/// Saves a key in the keychain (`value`), or removes it (`null`). `name` is
/// a preset (`openrouter`) or an env name. Write-only: no method reads it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsCredential {
    pub name: String,
    #[serde(default)]
    pub value: Option<String>,
}

impl std::fmt::Debug for SettingsCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsCredential")
            .field("name", &self.name)
            .field("value", &self.value.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}
method!(
    SettingsCredential,
    SettingsCredential,
    "settings.credential",
    Value
);

/// Switches a plugin slot on or off for new sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsPlugin {
    pub slot: String,
    pub enabled: bool,
}
method!(SettingsPlugin, SettingsPlugin, "settings.plugin", Value);

/// A patch every new session starts with (`on`), or not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsPatch {
    pub name: String,
    pub on: bool,
}
method!(SettingsPatch, SettingsPatch, "settings.patch", Value);

/// `{daily_budget, session_budget, budget: {tokens, dollars}, ask_to_extend}`;
/// a key set to `null` clears it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsBudgets {
    pub budgets: Value,
}
method!(SettingsBudgets, SettingsBudgets, "settings.budgets", Value);

/// `{default_profile?, aws: {region?, profile?}?, clis: {name: [command]}?}`;
/// only the keys given change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsGeneral {
    pub general: Value,
}
method!(SettingsGeneral, SettingsGeneral, "settings.general", Value);

/// Probes one CLI again (`claude`, `codex`, `devin`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsCheck {
    pub cli: String,
}
method!(SettingsCheck, SettingsCheck, "settings.check", Value);

/// Lists a provider's models with its saved key: `{ok, count, sample}` or
/// `{ok: false, error}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsTest {
    pub provider: String,
}
method!(SettingsTest, SettingsTest, "settings.test", Value);

/// Every model a provider reaches (with its saved key, or the shipped
/// catalog for `claude-plan`): `{ok, models: [{id, context_window?, input?,
/// output?, picked}]}` or `{ok: false, error}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsModels {
    pub provider: String,
}
method!(SettingsModels, SettingsModels, "settings.models", Value);

/// Ticks (`on`) or unticks `provider/model` ids for the model pickers;
/// answers the page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsPick {
    pub ids: Vec<String>,
    pub on: bool,
}
method!(SettingsPick, SettingsPick, "settings.pick", Value);

/// Adds, updates or (`remove`) removes a custom provider, an Anthropic-style
/// endpoint with a bearer key (ADR 0024 addendum): `{name, base_url, models:
/// [{id, name}], context_window?, api_key?, remove?}`. The provider is its
/// `name`; `api_key` goes to the keychain, write-only. Answers the page.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsCustomProvider {
    pub name: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub models: Vec<Value>,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub remove: bool,
}

impl std::fmt::Debug for SettingsCustomProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsCustomProvider")
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("models", &self.models)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("remove", &self.remove)
            .finish()
    }
}
method!(
    SettingsCustomProvider,
    SettingsCustomProvider,
    "settings.custom_provider",
    Value
);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionAttach {
    pub session_id: SessionRef,
    /// Topic globs to stream (`*`, `tool.call.*`); empty means all.
    #[serde(default)]
    pub topics: Vec<String>,
    /// Backfill from this seq before streaming live; `None` streams only new
    /// events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_seq: Option<u64>,
    /// Fold the backfill for display (ADR 0036): runs of `model.chunk`
    /// merged, a call's `tool.call.output` merged into one, only each view's
    /// latest `ui.view.updated`, `model.request` blobs left as references.
    /// The transcript a client folds is the same; seqs skip what was merged.
    /// `log.read` still returns every event.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compact: bool,
    /// Settings: env values for a stopped session that resumes on attach.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attached {
    /// Last seq at attach time; backfill covers `from_seq..=head`.
    pub head: Option<u64>,
    pub state: SessionState,
    pub pending_approvals: Vec<PendingApproval>,
    /// The session was stopped and has been resumed by this attach.
    pub resumed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub call_id: String,
    pub name: String,
    pub input: Value,
    /// Seq of the `tool.call.approval.requested` event.
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Needs a human: automatic approval (`--yes`) must not answer it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub guarded: bool,
}
method!(SessionAttach, SessionAttach, "session.attach", Attached);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionDetach {
    pub session_id: SessionRef,
}
method!(SessionDetach, SessionDetach, "session.detach", Value);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionClose {
    pub session_id: SessionRef,
}
method!(SessionClose, SessionClose, "session.close", Value);

/// Stops a session if it runs and removes it (and its subagent sessions)
/// from disk. `false` when there was no such session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionDelete {
    pub session_id: SessionRef,
}
method!(SessionDelete, SessionDelete, "session.delete", bool);

/// Archives a session and its subagent sessions (ADR 0036): they stay on
/// disk (`sessions/<id>/archived`) but leave `session.list`, and attaching
/// refuses until `session.unarchive`. A session with a turn running or an
/// approval waiting is refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionArchive {
    pub session_id: SessionRef,
}

/// The sessions an archive or unarchive changed (the one named first).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ArchiveChange {
    pub sessions: Vec<SessionRef>,
}
method!(
    SessionArchive,
    SessionArchive,
    "session.archive",
    ArchiveChange
);

/// Brings an archived session (and its subagent sessions) back to
/// `session.list`; it can then be attached and continued.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionUnarchive {
    pub session_id: SessionRef,
}
method!(
    SessionUnarchive,
    SessionUnarchive,
    "session.unarchive",
    ArchiveChange
);

/// The archived sessions, most recently active first. `query` keeps those
/// whose title, workspace or id contains it (any case) or whose log matches
/// it as a full-text search (`hits`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionArchivedList {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchivedSession {
    #[serde(flatten)]
    pub info: SessionInfo,
    /// When it was archived (RFC 3339).
    pub archived_at: String,
    /// `user` (by hand) or `auto` (expired: Settings → General).
    pub by: String,
    /// Full-text matches for `query`, best first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hits: Vec<SearchHit>,
}
method!(
    SessionArchivedList,
    SessionArchivedList,
    "session.archived",
    Vec<ArchivedSession>
);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionFork {
    pub session_id: SessionRef,
    /// Keep turns `1..=turn`; the fork continues from there.
    pub turn: u64,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}
method!(SessionFork, SessionFork, "session.fork", Created);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSearch {
    /// FTS5 query syntax.
    pub query: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

fn default_limit() -> usize {
    20
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub session_id: SessionRef,
    pub seq: u64,
    pub topic: String,
    pub ts: String,
    pub snippet: String,
    pub rank: f64,
}
method!(
    SessionSearch,
    SessionSearch,
    "session.search",
    Vec<SearchHit>
);

/// How many sessions `session.search` doesn't look into yet: their index is
/// being built, which the first search of a home starts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSearchPending {}
method!(
    SessionSearchPending,
    SessionSearchPending,
    "session.search_pending",
    usize
);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnSubmit {
    pub session_id: SessionRef,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
    /// What to do while a turn is running (ADR 0021). Absent: answer BUSY.
    /// With no turn running, every value submits a new turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<When>,
}

/// How a message sent while a turn runs reaches the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum When {
    /// Into the running turn: the model reads it at its next step (and if
    /// the turn ends first, it runs as the next turn).
    Steer,
    /// Waits, and runs as the next turn when this one ends.
    Queue,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub media_type: String,
    /// Base64 (standard alphabet).
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Submitted {
    /// 1-based turn number (of the running turn when steered or queued).
    pub turn: u64,
    /// The queue id, when the message was queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued: Option<String>,
    /// True when the message went into the running turn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub steered: bool,
}
method!(TurnSubmit, TurnSubmit, "turn.submit", Submitted);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnCancel {
    pub session_id: SessionRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cancelled {
    /// False if no turn was running.
    pub cancelled: bool,
}
method!(TurnCancel, TurnCancel, "turn.cancel", Cancelled);

/// Takes a queued message off the queue (ADR 0021); with `send`, it goes
/// to the agent now: into the running turn, or as a new turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnUnqueue {
    pub session_id: SessionRef,
    pub id: String,
    #[serde(default)]
    pub send: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Unqueued {
    /// False if no queued message had that id.
    pub found: bool,
}
method!(TurnUnqueue, TurnUnqueue, "turn.unqueue", Unqueued);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRespond {
    pub session_id: SessionRef,
    pub call_id: String,
    pub approved: bool,
    /// With `approved: false`: deny and stop. A call made by a `code.run`
    /// script ends the script instead of handing it an error (ADR 0030).
    /// `stop: true` with `approved: true` is rejected as invalid params.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stop: bool,
}
method!(ApprovalRespond, ApprovalRespond, "approval.respond", Value);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginList {
    pub session_id: SessionRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginInfo {
    /// Profile slot, or `None` for plugins the session mounts itself.
    pub slot: Option<String>,
    pub plugin: String,
    pub version: String,
    /// `pending`, `active`, `disposing`, `disposed` or `failed`.
    pub state: String,
    pub source: Option<PluginSource>,
    pub config: Value,
    pub artifact_hash: Option<String>,
    pub provides: Vec<String>,
    pub requires: Vec<String>,
}

/// Where a slot's plugin comes from, as in a profile entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginSource {
    Wasm(PathBuf),
    Native(String),
    Process(PathBuf),
}
method!(PluginList, PluginList, "plugin.list", Vec<PluginInfo>);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginLoad {
    pub session_id: SessionRef,
    pub slot: String,
    /// `None` reloads the slot from its current source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PluginSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Loaded {
    pub plugin: String,
    pub state: String,
}
method!(PluginLoad, PluginLoad, "plugin.load", Loaded);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUnload {
    pub session_id: SessionRef,
    pub slot: String,
}
method!(PluginUnload, PluginUnload, "plugin.unload", Value);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginConfigSet {
    pub session_id: SessionRef,
    pub slot: String,
    pub config: Value,
}
method!(
    PluginConfigSet,
    PluginConfigSet,
    "plugin.config.set",
    Loaded
);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogRead {
    pub session_id: SessionRef,
    #[serde(default)]
    pub from_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Topic globs; empty means all.
    #[serde(default)]
    pub topics: Vec<String>,
    /// Folded for display, as `session.attach {compact}` (ADR 0036); with
    /// a `limit`, it counts the folded events.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compact: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogPage {
    pub events: Vec<Event>,
    /// Seq to pass as `from_seq` for the next page, if there is more.
    pub next: Option<u64>,
}
method!(LogRead, LogRead, "log.read", LogPage);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiCommand {
    pub session_id: SessionRef,
    /// The UI plugin's id (`view.update` names it).
    pub plugin: String,
    /// A button's `command`.
    pub command: String,
    #[serde(default)]
    pub args: Value,
}
method!(UiCommand, UiCommand, "ui.command", Value);

/// Sets a view's client state (a selected file, an expanded row); the
/// plugin re-renders with it. Shared by the session's clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiState {
    pub session_id: SessionRef,
    pub plugin: String,
    pub view: String,
    #[serde(default)]
    pub state: Value,
}
method!(UiState, UiState, "ui.state", Value);

/// A client missed or couldn't apply a `ui.view.patched` (ADR 0042): the
/// plugin's view (every view when empty) is rendered again and sent whole.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiResync {
    pub session_id: SessionRef,
    pub plugin: String,
    #[serde(default)]
    pub view: String,
}
method!(UiResync, UiResync, "ui.resync", Value);

/// Agent profiles available (to a session's workspace, if given).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentList {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionRef>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub models: Vec<String>,
    /// Shipped with PDH (`default`, `self-improve`, `plugin-maker`); agents
    /// you make are listed after these.
    #[serde(default)]
    pub builtin: bool,
}
method!(AgentList, AgentList, "agent.list", Vec<AgentInfo>);

/// Profiles a session can start with (for a new-session picker):
/// `$PDH_HOME/profiles`, then the workspace's, then the daemon's
/// `./profiles`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileList {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileInfo {
    pub name: String,
    /// Absolute; what `session.create` takes as `profile`.
    pub path: PathBuf,
    #[serde(default)]
    pub description: String,
}
method!(ProfileList, ProfileList, "profile.list", Vec<ProfileInfo>);

/// Sets (or, when empty, clears) a session's title.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRename {
    pub session_id: SessionRef,
    pub title: String,
}
method!(SessionRename, SessionRename, "session.rename", bool);

/// A path without trailing slashes, `.` parts or resolvable `..` parts (a
/// lexical clean: nothing is read from disk). Workspace paths and sessions'
/// folders are compared in this form (ADR 0039).
pub fn clean_path(path: &std::path::Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(".."),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// A named project folder PDH remembers; sessions live inside one
/// (docs/adr/0039).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub name: String,
    /// Absolute and unique.
    pub path: PathBuf,
    /// When it was added (RFC 3339).
    pub added: String,
    /// Top-level sessions in the folder (not archived).
    #[serde(default)]
    pub sessions: u64,
    /// Of those, the ones running or waiting.
    #[serde(default)]
    pub active: u64,
}

/// The remembered workspaces, in the order they were added.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct WorkspaceList {}
method!(
    WorkspaceList,
    WorkspaceList,
    "workspace.list",
    Vec<WorkspaceInfo>
);

/// Remembers a folder (it must exist); `name` defaults to its directory name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceAdd {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}
method!(WorkspaceAdd, WorkspaceAdd, "workspace.add", WorkspaceInfo);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceRename {
    pub path: PathBuf,
    pub name: String,
}
method!(
    WorkspaceRename,
    WorkspaceRename,
    "workspace.rename",
    WorkspaceInfo
);

/// Takes a folder off the list; its sessions stay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceRemove {
    pub path: PathBuf,
}
method!(WorkspaceRemove, WorkspaceRemove, "workspace.remove", bool);

/// The composer commands a session's `command@1` plugins offer
/// (docs/adr/0014).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandList {
    pub session_id: SessionRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandInfo {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub summary: String,
    /// A hint such as `<title>`.
    #[serde(default)]
    pub args: String,
    #[serde(default)]
    pub category: String,
    /// The plugin that offers it.
    #[serde(default)]
    pub plugin: String,
}
method!(CommandList, CommandList, "command.list", Vec<CommandInfo>);

/// Runs `/name args`. `context` is what the client knows (`turns`,
/// `last_answer`, `agent`, `model`); the daemon adds the workspace. The
/// result is one of `{submit}`, `{insert}`, `{note}` or `{action}`, for the
/// client to carry out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandRun {
    pub session_id: SessionRef,
    pub name: String,
    #[serde(default)]
    pub args: String,
    #[serde(default)]
    pub context: Value,
}
method!(CommandRun, CommandRun, "command.run", Value);

/// Completions for a composer trigger, e.g. `@` and a partial file name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandComplete {
    pub session_id: SessionRef,
    pub prefix: String,
    #[serde(default)]
    pub query: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Completion {
    pub label: String,
    #[serde(default)]
    pub detail: String,
    /// The text that replaces the trigger and query.
    pub insert: String,
    #[serde(default)]
    pub plugin: String,
}
method!(
    CommandComplete,
    CommandComplete,
    "command.complete",
    Vec<Completion>
);

/// Switches a session's agent between turns (`/agent`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionAgent {
    pub session_id: SessionRef,
    pub name: String,
}
method!(SessionAgent, SessionAgent, "session.agent", Value);

/// A session's settings: `{mode, patches, agent, source}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSettings {
    pub session_id: SessionRef,
}
method!(SessionSettings, SessionSettings, "session.settings", Value);

/// Changes a session's settings between turns: `mode` (`ask`, `auto`,
/// `plan`), the full list of `patches` (paths), or the `agent`. With none
/// of them (or `refresh`), re-reads the source profile and patches. Answers
/// the new settings; `session.settings.changed` is logged.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionConfigure {
    pub session_id: SessionRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patches: Option<Vec<PathBuf>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// A patch to turn on or off, by name (`rust-hooks`) or path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toggle_patch: Option<String>,
    /// Codemax on or off (ADR 0025); on also enters plan mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codemax: Option<bool>,
    /// Code mode on or off (ADR 0030).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refresh: bool,
}
method!(
    SessionConfigure,
    SessionConfigure,
    "session.configure",
    Value
);

/// Sets a session's mode, then submits `text` as a turn, as one step
/// (approving a plan). Nothing is submitted unless the mode change
/// succeeded; while a turn is running it fails with [`code::BUSY`].
/// `session.settings.changed` is logged before the turn's `session.user`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionModeSubmit {
    pub session_id: SessionRef,
    /// `ask`, `auto` or `plan`.
    pub mode: String,
    pub text: String,
}

/// What `session.mode_submit` answers: the new settings (as
/// `session.configure` answers them) and the started turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModeSubmitted {
    pub settings: Value,
    /// 1-based turn number, as in [`Submitted`].
    pub turn: u64,
}
method!(
    SessionModeSubmit,
    SessionModeSubmit,
    "session.mode_submit",
    ModeSubmitted
);

/// The session's models from the catalog (`/models`); `refresh` fetches
/// live provider lists first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelList {
    pub session_id: SessionRef,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refresh: bool,
}
method!(ModelList, ModelList, "model.list", Vec<Value>);

/// Puts `provider[/model]` first for the rest of the session (`/model`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionModel {
    pub session_id: SessionRef,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}
method!(SessionModel, SessionModel, "session.model", Value);

/// Which daemon build is serving (Phase 10: confirm an upgrade landed).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DaemonInfo {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub pid: u32,
    pub version: String,
    pub protocol: u32,
    /// blake3 of the daemon's executable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<PathBuf>,
    /// RFC 3339.
    pub started: String,
    /// The daemon this one took over from, if it was started by an upgrade.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgraded_from: Option<Value>,
    #[serde(default)]
    pub upgrading: bool,
    /// Sessions loaded now.
    pub sessions: usize,
}
method!(DaemonInfo, DaemonInfo, "daemon.info", DaemonStatus);

/// Hands the daemon over to `binary` (ADR 0013). `gate` must be a passing
/// eval gate for exactly that binary (`passed: true`, `binary_hash`).
/// Waits for running turns to finish; live sessions resume in the new
/// daemon, which takes over the socket; this daemon then exits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonUpgrade {
    pub binary: PathBuf,
    pub gate: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Upgraded {
    /// The new daemon's pid.
    pub pid: u32,
    /// The sessions it resumed.
    pub sessions: Vec<SessionRef>,
}
method!(DaemonUpgrade, DaemonUpgrade, "daemon.upgrade", Upgraded);

/// Looks for a newer PDH release on GitHub (ADR 0046); with `install`,
/// downloads, verifies and installs it even when automatic updates are off,
/// then hands the daemon over to it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DaemonUpdate {
    #[serde(default)]
    pub install: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UpdateStatus {
    /// disabled | idle | checking | up_to_date | available | downloading |
    /// installing | installed | restart_needed | failed
    pub state: String,
    pub current: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// RFC 3339, the last check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<String>,
}
method!(DaemonUpdate, DaemonUpdate, "daemon.update", UpdateStatus);

// ---- terminal ------------------------------------------------------------

// A session's shells live in the daemon (native plugin `terminal`), so every
// client of a session sees the same tabs, and they outlive any one client
// (docs/adr/0020-terminal.md). These calls are the client side of
// `terminal@1`; the agent reaches the same tabs through its `tool@1`.

/// Opens a tab. All fields are optional: the plugin picks the title, and a
/// client sends its viewport size.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalOpen {
    pub session_id: SessionRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
}
method!(TerminalOpen, TerminalOpen, "terminal.open", Value);

/// Bytes into a tab, as if typed. `source` is `user` for keystrokes; the log
/// keeps the text only for the other sources.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalInput {
    pub session_id: SessionRef,
    pub tab: String,
    pub data: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}
method!(TerminalInput, TerminalInput, "terminal.input", Value);

/// Types `cmd` into a tab and presses enter. This is what a ▶ button on a
/// suggested command calls: it runs in the tab the user is watching, and
/// needs no approval, because the user asked for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalRun {
    pub session_id: SessionRef,
    /// The tab; the plugin opens one when it is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<String>,
    pub cmd: String,
    /// How long the output must be quiet to count as finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<u64>,
}
method!(TerminalRun, TerminalRun, "terminal.run", Value);

/// Tells the shell its window changed size, so what it draws fits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalResize {
    pub session_id: SessionRef,
    pub tab: String,
    pub cols: u16,
    pub rows: u16,
}
method!(TerminalResize, TerminalResize, "terminal.resize", Value);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalClose {
    pub session_id: SessionRef,
    pub tab: String,
}
method!(TerminalClose, TerminalClose, "terminal.close", Value);

/// The session's tabs, as `terminal@1` describes them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalList {
    pub session_id: SessionRef,
}
method!(TerminalList, TerminalList, "terminal.list", Value);

/// Joins a client group (ADR 0044): the panes of one layout, which follow
/// one session. Created on the first join; it ends when its last member
/// disconnects. Nothing is persisted or logged. A connection may join
/// several groups.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiGroupJoin {
    pub group: String,
}

/// A group's state: its session, if one was chosen.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UiGroup {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionRef>,
}
method!(UiGroupJoin, UiGroupJoin, "ui.group.join", UiGroup);

/// Chooses a group's session; every member gets `ui.group.selected`. The
/// caller need not be a member (a script steering a layout). A group no
/// one has joined is created and kept until the daemon stops or a member
/// joins and leaves.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiGroupSelect {
    pub group: String,
    pub session_id: SessionRef,
}
method!(UiGroupSelect, UiGroupSelect, "ui.group.select", UiGroup);

/// A group's session, without joining it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiGroupGet {
    pub group: String,
}
method!(UiGroupGet, UiGroupGet, "ui.group.get", UiGroup);

/// A client offers to capture views as images (ADR 0042, previews layer
/// 3): while `on`, the daemon sends it `ui.capture` notices.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UiCaptureServe {
    pub on: bool,
}
method!(UiCaptureServe, UiCaptureServe, "ui.capture.serve", bool);

/// A client's answer to a `ui.capture` notice: `result` (`{png}`, the PNG
/// base64-encoded, `width`, `height`, `steps`) or `error`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UiCaptureDone {
    pub request_id: String,
    #[serde(default)]
    pub result: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
method!(UiCaptureDone, UiCaptureDone, "ui.capture.done", bool);

/// Asks a capturing client (the GUI) to draw and capture a view, as a
/// preview does (`pdh ui preview --png`): the client's `result`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UiCaptureRequest {
    pub request: Value,
}
method!(
    UiCaptureRequest,
    UiCaptureRequest,
    "ui.capture.request",
    Value
);

/// Spend across every session (ADR 0034): today, the last 5 days, 4 weeks
/// and 4 months, from the logs' `model.cost` events.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpendSummaryParams {}

/// One period of spend: a local day, a week (from Monday) or a month.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpendBucket {
    /// The period's first day, `YYYY-MM-DD`.
    pub start: String,
    /// For a chart axis: "Mon 24", "Nov 24", "Nov".
    pub label: String,
    pub dollars: f64,
    /// Input plus output tokens.
    pub tokens: u64,
    /// Model calls (`model.cost` events), priced or not.
    pub calls: u64,
    /// Calls with token usage that no catalog layer could price (counted
    /// as $0 in `dollars`).
    #[serde(default)]
    pub unpriced: u64,
    /// The period's spend per model, most dollars first (then tokens).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<SpendModel>,
}

/// One model's share of a [`SpendBucket`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpendModel {
    /// The model id (the provider when the call named no model).
    pub model: String,
    pub provider: String,
    /// Unpriced calls count as $0.
    pub dollars: f64,
    /// Input plus output tokens.
    pub tokens: u64,
    pub calls: u64,
}

/// What `spend.summary` answers. Lists are oldest first and end with the
/// current period.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpendSummary {
    pub today: SpendBucket,
    pub days: Vec<SpendBucket>,
    pub weeks: Vec<SpendBucket>,
    pub months: Vec<SpendBucket>,
    /// Dollars per day, week and month, averaged from the first recorded
    /// spend (at most 90 days back) to today.
    pub avg_day: f64,
    pub avg_week: f64,
    pub avg_month: f64,
    /// The first day the averages count from, `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}
method!(
    SpendSummaryParams,
    SpendSummary,
    "spend.summary",
    SpendSummary
);

// ---- notifications -------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum Notice {
    /// A log event from an attached session (backfill and live alike).
    #[serde(rename = "event")]
    Event {
        session_id: SessionRef,
        event: Box<Event>,
    },
    /// A view tree from a UI-contribution plugin (producers in Phase 6).
    #[serde(rename = "view.update")]
    ViewUpdate {
        session_id: SessionRef,
        /// The UI plugin that rendered it.
        plugin: String,
        view_id: String,
        tree: Value,
    },
    /// Draw `request` (`{plugin, view, tree, width, height, steps}`) and
    /// capture it; answer with `ui.capture.done`. Only sent to a client that
    /// asked with `ui.capture.serve` (ADR 0042).
    #[serde(rename = "ui.capture")]
    UiCapture { request_id: String, request: Value },
    /// A client group's session changed (ADR 0044): sent to every member,
    /// the one that chose it included.
    #[serde(rename = "ui.group.selected")]
    UiGroupSelected {
        group: String,
        session_id: SessionRef,
    },
    /// The client fell behind; the daemon closes the connection after this.
    /// Reconnect and attach with `from_seq = last_seq + 1`.
    #[serde(rename = "lagged")]
    Lagged {
        session_id: SessionRef,
        last_seq: Option<u64>,
    },
}

/// Where a running daemon advertises itself: `$PDH_HOME/run/daemon.json`
/// (mode 0600, in a 0700 directory), next to `daemon.sock`.
pub mod runtime {
    use std::path::{Path, PathBuf};

    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct RuntimeInfo {
        pub pid: u32,
        pub socket: PathBuf,
        pub ws_url: Option<String>,
        pub token: String,
        pub protocol: u32,
    }

    /// `$PDH_HOME/run`.
    pub fn run_dir(home: &Path) -> PathBuf {
        home.join("run")
    }

    pub fn info_path(home: &Path) -> PathBuf {
        run_dir(home).join("daemon.json")
    }

    /// `$PDH_HOME/run/daemon.sock`, or, when that is too long for a Unix
    /// socket address (104 bytes on macOS), `/tmp/pdh-<uid>/<hash>.sock`.
    /// Clients read the real path from `daemon.json`.
    pub fn socket_path(home: &Path) -> PathBuf {
        let preferred = run_dir(home).join("daemon.sock");
        if preferred.as_os_str().len() < MAX_SOCKET_PATH {
            return preferred;
        }
        use std::hash::{Hash, Hasher};
        use std::os::unix::fs::MetadataExt;
        let uid = std::fs::metadata(home).map(|m| m.uid()).unwrap_or(0);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        home.hash(&mut hasher);
        PathBuf::from(format!("/tmp/pdh-{uid}")).join(format!("{:016x}.sock", hasher.finish()))
    }

    /// Longest socket path that fits `sockaddr_un` on every supported OS.
    pub const MAX_SOCKET_PATH: usize = 100;

    pub fn read(home: &Path) -> Option<RuntimeInfo> {
        let text = std::fs::read_to_string(info_path(home)).ok()?;
        serde_json::from_str(&text).ok()
    }
}

/// Does `topic` match a glob where `*` matches any run of characters?
/// An empty list of globs matches everything.
pub fn topic_matches(globs: &[String], topic: &str) -> bool {
    globs.is_empty() || globs.iter().any(|g| glob_match(g, topic))
}

fn glob_match(glob: &str, text: &str) -> bool {
    let (g, t): (Vec<char>, Vec<char>) = (glob.chars().collect(), text.chars().collect());
    let (mut gi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if gi < g.len() && g[gi] == '*' {
            star = Some(gi);
            gi += 1;
            mark = ti;
        } else if gi < g.len() && g[gi] == t[ti] {
            gi += 1;
            ti += 1;
        } else if let Some(s) = star {
            gi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while gi < g.len() && g[gi] == '*' {
        gi += 1;
    }
    gi == g.len()
}
