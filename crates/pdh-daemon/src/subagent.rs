//! Native subagents: the `agent.run` tool runs tasks as child sessions,
//! concurrently, each optionally in a fresh git worktree.
//!
//! ```text
//! agent.run {tasks: [{task, agent?, profile?, worktree?: bool | path, max_steps?, max_tokens?}]}
//! ```
//!
//! - **Each child** is a real session (its own log under `sessions/<id>`)
//!   whose `session.started` carries `parent {session, call_id}`. Its
//!   profile is the task's `profile`, or the parent's minus the `subagent`
//!   slot (no recursion). `max_steps` overrides the loop's; `max_tokens`
//!   cancels the child's turn once its model calls pass it.
//! - **With `worktree: true`**, the child works in
//!   `$PDH_HOME/worktrees/<id>/<repo>` on a new branch `pdh/sub-<id8>` from
//!   the parent workspace's HEAD; whatever it changed is committed there, so
//!   the branch carries its work.
//! - **With `worktree: "<path>"`** (a worktree of the parent's repository,
//!   such as the `workspace` an earlier task returned), the child continues
//!   there on that worktree's branch and its changes are committed the same
//!   way. This is how a parent fixes a worktree: its own tools only reach
//!   its own workspace.
//! - **In a Rust workspace**, `$PDH_HOME/worktrees/<id>/.cargo/config.toml`
//!   (Cargo reads config from parent directories) makes the parent
//!   checkout's `target/` the worktree's `build-dir`, so compiled crates.io
//!   dependencies are shared rather than rebuilt per worktree. Cargo gives a
//!   workspace crate the same artifact hash in every checkout, so the file
//!   also sets a codegen-units value unique to the worktree
//!   ([`codegen_units_for`]). The workspace pins dependencies to rustc's
//!   default, so only workspace crates change hash, and two checkouts never
//!   overwrite each other's crates or test binaries. Final binaries stay in
//!   the worktree's own `target/`.
//! - **The parent logs** `subagent.started {child, call_id, task, workspace,
//!   branch}` and `subagent.finished {child, status, summary, branch, commit,
//!   files}`, caused by the tool call.
//! - **Where children run** is the [`Children`] the session was started
//!   with: the daemon's session registry (so clients list them and answer
//!   their approvals), or in-process sessions inheriting the parent's
//!   approval mode.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use serde_json::{Value, json};

use crate::profile::Profile;
use crate::{Approvals, DaemonError, Session, SessionOptions};

/// What a child session is started from.
pub struct ChildSpec {
    pub profile: Profile,
    pub workspace: PathBuf,
    /// `{session, call_id}` of the parent's tool call.
    pub parent: Value,
    pub env: BTreeMap<String, String>,
    pub approvals: Approvals,
    pub credentials: Option<pdh_credentials::Credentials>,
}

/// A started child session.
pub struct Child {
    pub id: String,
    pub log: PathBuf,
    pub session: ChildRef,
}

pub enum ChildRef {
    Own(Arc<Session>),
    Daemon(Arc<crate::server::sessions::Running>),
}

impl ChildRef {
    pub fn session(&self) -> &Session {
        match self {
            Self::Own(s) => s,
            Self::Daemon(r) => &r.session,
        }
    }
}

/// Starts and finishes child sessions.
pub trait Children: Send + Sync {
    fn start(&self, spec: ChildSpec) -> BoxFuture<'_, Result<Child, DaemonError>>;
    fn finish(&self, child: Child) -> BoxFuture<'_, ()>;
}

/// In-process children under `<home>/sessions/<id>`.
pub struct LocalChildren {
    pub home: PathBuf,
}

impl Children for LocalChildren {
    fn start(&self, spec: ChildSpec) -> BoxFuture<'_, Result<Child, DaemonError>> {
        Box::pin(async move {
            let id = pdh_log::SessionId::new();
            let key = id.0.to_string();
            let dir = self.home.join("sessions").join(&key);
            std::fs::create_dir_all(&dir)
                .map_err(|e| DaemonError::Profile(format!("{}: {e}", dir.display())))?;
            let profile_path = dir.join("profile.toml");
            let text =
                toml::to_string(&spec.profile).map_err(|e| DaemonError::Profile(e.to_string()))?;
            std::fs::write(&profile_path, text)
                .map_err(|e| DaemonError::Profile(format!("writing child profile: {e}")))?;
            let log = dir.join("session.jsonl");
            let session = Session::start_with(
                SessionOptions {
                    profile: profile_path,
                    workspace: spec.workspace,
                    log_path: log.clone(),
                    resume: false,
                    approvals: spec.approvals,
                    transcript: None,
                    redaction_key: None,
                    replay: None,
                    session_id: Some(id),
                    env: spec.env,
                    layers: None,
                },
                crate::session::Links {
                    parent: Some(spec.parent),
                    children: Some(Arc::new(LocalChildren {
                        home: self.home.clone(),
                    })),
                    upgrader: None,
                    orchestrator: None,
                    credentials: spec.credentials,
                },
            )
            .await?;
            Ok(Child {
                id: key,
                log,
                session: ChildRef::Own(Arc::new(session)),
            })
        })
    }

    fn finish(&self, child: Child) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Err(error) = child.session.session().close().await {
                tracing::warn!(child = %child.id, %error, "closing a child session");
            }
        })
    }
}

/// What the tool knows about its own session.
#[derive(Clone)]
pub struct ParentInfo {
    pub session_id: String,
    pub workspace: PathBuf,
    pub profile_path: PathBuf,
    pub env: BTreeMap<String, String>,
    pub approvals: Approvals,
    pub children: Arc<dyn Children>,
    pub home: PathBuf,
    pub credentials: Option<pdh_credentials::Credentials>,
}

pub struct Subagent {
    manifest: Manifest,
    parent: ParentInfo,
}

impl Subagent {
    pub fn new(parent: ParentInfo) -> Self {
        Self {
            manifest: Manifest::new("pdh.subagent", env!("CARGO_PKG_VERSION"))
                .provides(svc("tool@1")),
            parent,
        }
    }
}

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

impl Plugin for Subagent {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        ctx.provide(
            svc("tool@1"),
            Arc::new(Service {
                ctx: ctx.clone(),
                parent: self.parent.clone(),
            }),
        )?;
        Ok(())
    }
}

struct Service {
    ctx: Context,
    parent: ParentInfo,
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// The Cargo `codegen-units` value for the workspace crates of the checkout
/// at `checkout`: the one its PDH-written config file records (subagent
/// worktrees, see [`worktree_cargo_config`]), else one hashed from its path.
/// Either way it differs from rustc's default (256), which the main checkout
/// uses, and only changes artifact hashes.
pub fn codegen_units_for(checkout: &Path) -> u32 {
    recorded_units(checkout).unwrap_or_else(|| hashed_units(checkout))
}

/// Values available to worktrees: 257..=1280.
const UNITS_FROM: u32 = 257;
const UNITS_SPAN: u32 = 1024;

fn hashed_units(checkout: &Path) -> u32 {
    let path = checkout
        .canonicalize()
        .unwrap_or_else(|_| checkout.to_owned());
    let hash = blake3::hash(path.to_string_lossy().as_bytes());
    let [a, b, c, d, ..] = *hash.as_bytes();
    UNITS_FROM + u32::from_le_bytes([a, b, c, d]) % UNITS_SPAN
}

/// The value in a PDH-written `<checkout>/../.cargo/config.toml`.
fn recorded_units(checkout: &Path) -> Option<u32> {
    let path = checkout.parent()?.join(".cargo/config.toml");
    units_in(&std::fs::read_to_string(path).ok()?)
}

fn units_in(config: &str) -> Option<u32> {
    if !config.starts_with(WRITTEN_BY_PDH) {
        return None;
    }
    let table: toml::Table = config.parse().ok()?;
    u32::try_from(
        table
            .get("profile")?
            .get("dev")?
            .get("codegen-units")?
            .as_integer()?,
    )
    .ok()
}

/// A value for a new worktree under `worktrees`: its hash, or the next one
/// up that no other worktree's config uses (two worktrees sharing a value
/// would share and overwrite each other's crates). Called under
/// `WORKTREE_ADD`, so two new worktrees never pick at once.
fn free_units(worktrees: &Path, checkout: &Path) -> u32 {
    let used: std::collections::HashSet<u32> = std::fs::read_dir(worktrees)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path().join(".cargo/config.toml")).ok())
        .filter_map(|text| units_in(&text))
        .collect();
    let start = hashed_units(checkout) - UNITS_FROM;
    (0..UNITS_SPAN)
        .map(|i| UNITS_FROM + (start + i) % UNITS_SPAN)
        .find(|u| !used.contains(u))
        .unwrap_or(UNITS_FROM + start)
}

const WRITTEN_BY_PDH: &str = "# Written by PDH";

/// The Cargo config for the worktree at `checkout` (written to
/// `<checkout>/../.cargo/config.toml`), if the parent is a Cargo workspace:
/// the parent's target dir as `build-dir`, and the worktree's own
/// codegen-units (see the module docs).
fn worktree_cargo_config(
    workspace: &Path,
    checkout: &Path,
    target: Option<String>,
) -> Result<(), String> {
    let top = PathBuf::from(git(workspace, &["rev-parse", "--show-toplevel"])?);
    if !top.join("Cargo.toml").is_file() {
        return Ok(());
    }
    let target = target.map_or_else(|| top.join("target"), |t| top.join(t));
    let dir = checkout
        .parent()
        .ok_or("a worktree checkout has a parent directory")?
        .join(".cargo");
    let worktrees = checkout
        .parent()
        .and_then(Path::parent)
        .ok_or("a worktree lives under the worktrees directory")?;
    let text = format!(
        "{WRITTEN_BY_PDH}: this worktree shares the parent checkout's compiled\n\
         # dependencies (build-dir); its codegen-units keeps its own crates apart.\n\
         [build]\nbuild-dir = {}\n\n[profile.dev]\ncodegen-units = {}\n",
        toml::Value::String(target.to_string_lossy().into_owned()),
        free_units(worktrees, checkout),
    );
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("config.toml"), text).map_err(|e| e.to_string())
}

/// Removes the `$PDH_HOME/worktrees/.cargo/config.toml` older PDH builds
/// wrote for every worktree at once; it made all of them share one set of
/// workspace-crate artifacts.
fn remove_shared_cargo_config(worktrees: &Path) {
    let path = worktrees.join(".cargo/config.toml");
    if std::fs::read_to_string(&path).is_ok_and(|t| t.starts_with(WRITTEN_BY_PDH)) {
        let _ = std::fs::remove_file(&path);
    }
}

/// Held while a subagent worktree is created (see `run_one`).
static WORKTREE_ADD: std::sync::Mutex<()> = std::sync::Mutex::new(());

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())
}

struct Task {
    task: String,
    profile: Option<String>,
    /// An agent profile (agents/<name>.toml) applied to the child's profile.
    agent: Option<String>,
    worktree: Worktree,
    max_steps: Option<u64>,
    max_tokens: Option<u64>,
}

/// Where a task's child works.
#[derive(Debug, Clone, PartialEq)]
enum Worktree {
    /// The parent's workspace.
    No,
    /// A fresh worktree on a new branch.
    New,
    /// An existing worktree of the parent's repository (a path an earlier
    /// `agent.run` returned), to continue or fix its work on its branch.
    Existing(String),
}

impl Worktree {
    fn from_input(v: &Value) -> Self {
        match v {
            Value::Bool(true) => Self::New,
            Value::String(s) if !s.trim().is_empty() => Self::Existing(s.trim().to_owned()),
            _ => Self::No,
        }
    }
}

/// An existing worktree of `repo`'s repository (not `repo` itself): its top
/// directory and branch.
fn existing_worktree(repo: &Path, path: &str) -> Result<(PathBuf, String), String> {
    let wt = crate::selfhost::expand_path(path, repo);
    let top = PathBuf::from(
        git(&wt, &["rev-parse", "--show-toplevel"])
            .map_err(|e| format!("{}: not a git worktree ({e})", wt.display()))?,
    );
    let common = |dir: &Path| {
        git(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .map(|c| PathBuf::from(c).canonicalize().ok())
    };
    if common(&top)? != common(repo)? {
        return Err(format!(
            "{} is not a worktree of {}",
            top.display(),
            repo.display()
        ));
    }
    if top.canonicalize().ok() == repo.canonicalize().ok() {
        return Err(String::from(
            "that is this session's own checkout; pass the path of a worktree agent.run made",
        ));
    }
    let branch = git(&top, &["symbolic-ref", "--short", "-q", "HEAD"])
        .ok()
        .filter(|b| !b.is_empty())
        .ok_or_else(|| {
            format!(
                "{}: HEAD is detached; the worktree needs a branch",
                top.display()
            )
        })?;
    Ok((top, branch))
}

impl Service {
    /// The child's profile: the task's, or the parent's without `subagent`.
    /// The child's profile, and whether it runs on the parent's picked
    /// model: yes, unless the task names a profile or an agent with models
    /// of its own.
    fn child_profile(&self, t: &Task) -> Result<(Profile, bool), String> {
        let mut inherit = t.profile.is_none();
        let mut profile = match &t.profile {
            Some(p) => {
                let path = Path::new(p);
                let path = if path.is_absolute() {
                    path.to_owned()
                } else {
                    self.parent.workspace.join(path)
                };
                crate::profile::compose_with(&path, &self.parent.home, &[], false)
                    .map_err(|e| e.to_string())?
                    .profile
            }
            None => {
                let base = self
                    .parent
                    .profile_path
                    .parent()
                    .unwrap_or(Path::new("."))
                    .to_owned();
                Profile::read(&self.parent.profile_path)
                    .map_err(|e| e.to_string())?
                    .absolute(&base)
            }
        };
        profile
            .plugins
            .retain(|e| e.native.as_deref() != Some("subagent"));
        if let Some(name) = &t.agent {
            let path = crate::agent::locate(name, &self.parent.home, Some(&self.parent.workspace))
                .map_err(|e| e.to_string())?;
            let agent = crate::agent::load(&path).map_err(|e| e.to_string())?;
            crate::agent::apply(&mut profile, &agent).map_err(|e| e.to_string())?;
            inherit &= agent.models.is_empty();
        }
        if let (Some(n), Some(entry)) = (
            t.max_steps,
            profile.plugins.iter_mut().find(|e| e.slot == "loop"),
        ) {
            if !entry.config.is_object() {
                entry.config = json!({});
            }
            entry.config["max_steps"] = json!(n);
        }
        Ok((profile, inherit))
    }

    async fn run_one(&self, t: Task, call_id: String, cause: Option<u64>) -> Value {
        let mut branch = None;
        let mut workspace = self.parent.workspace.clone();
        if let Worktree::Existing(path) = &t.worktree {
            let (repo, path) = (self.parent.workspace.clone(), path.clone());
            match blocking(move || existing_worktree(&repo, &path))
                .await
                .and_then(|r| r)
            {
                Ok((dir, name)) => {
                    workspace = dir;
                    branch = Some(name);
                }
                Err(e) => {
                    return json!({ "task": t.task, "status": "error", "error": format!("worktree: {e}") });
                }
            }
        }
        if t.worktree == Worktree::New {
            let target = self
                .parent
                .env
                .get("CARGO_TARGET_DIR")
                .cloned()
                .or_else(|| std::env::var("CARGO_TARGET_DIR").ok());
            let (repo, home) = (self.parent.workspace.clone(), self.parent.home.clone());
            match blocking(move || new_worktree(&repo, &home, target))
                .await
                .and_then(|r| r)
            {
                Ok((dir, name)) => {
                    workspace = dir;
                    branch = Some(name);
                }
                Err(e) => {
                    return json!({ "task": t.task, "status": "error", "error": format!("creating a worktree: {e}") });
                }
            }
        }
        let (profile, inherit) = match self.child_profile(&t) {
            Ok(p) => p,
            Err(e) => {
                return json!({ "task": t.task, "status": "error", "error": format!("child profile: {e}") });
            }
        };
        let spec = ChildSpec {
            profile,
            workspace: workspace.clone(),
            parent: json!({ "session": self.parent.session_id, "call_id": call_id }),
            env: self.parent.env.clone(),
            approvals: self.parent.approvals,
            credentials: self.parent.credentials.clone(),
        };
        let child = match self.parent.children.start(spec).await {
            Ok(c) => c,
            Err(e) => {
                return json!({ "task": t.task, "status": "error", "error": format!("starting the child: {e}") });
            }
        };
        // The model you picked for this session goes to its subagents.
        if inherit {
            let parent_log = self.parent.profile_path.with_file_name("session.jsonl");
            if let Err(error) = child.session.session().inherit_model(&parent_log) {
                tracing::warn!(%error, "subagent: inheriting the model");
            }
        }
        let emit = |topic: &str, payload: Value| {
            let r = match cause {
                Some(c) => self.ctx.emit_caused(topic, payload, c),
                None => self.ctx.emit(topic, payload),
            };
            if let Err(error) = r {
                tracing::warn!(%error, "subagent: emitting {topic}");
            }
        };
        emit(
            "subagent.started",
            json!({ "child": child.id, "call_id": call_id, "task": t.task, "workspace": workspace, "branch": branch, "log": child.log }),
        );

        // Where the branch started: the child may commit on its own.
        let start = match branch {
            Some(_) => git(&workspace, &["rev-parse", "HEAD"]).ok(),
            None => None,
        };
        let session = child.session.session();
        let (status, text, tokens) = run_with_budget(session, &t.task, t.max_tokens).await;
        // The child's priced spend and agent, from its log.
        let _ = session.kernel().flush_log();
        let (mut dollars, mut agent) = (None::<f64>, t.agent.clone());
        if let Ok(reader) = pdh_log::Reader::open(&child.log) {
            for e in reader.filter_map(Result::ok) {
                match e.topic.as_str() {
                    "model.cost" | "subagent.finished" => {
                        if let Some(d) = e.payload["dollars"].as_f64() {
                            dollars = Some(dollars.unwrap_or(0.0) + d);
                        }
                    }
                    "session.started" if agent.is_none() => {
                        agent = e.payload["agent"].as_str().map(str::to_owned)
                    }
                    _ => {}
                }
            }
        }

        // Commit what the child left uncommitted, then report everything on
        // its branch since it started (its own commits included).
        let (mut commit, mut files) = (None, Vec::new());
        if branch.is_some() {
            let (ws, msg) = (
                workspace.clone(),
                format!(
                    "pdh subagent: {}",
                    t.task.lines().next().unwrap_or_default()
                ),
            );
            let start = start.clone();
            if let Ok(Ok((c, f))) =
                blocking(move || commit_since(&ws, start.as_deref(), &msg)).await
            {
                commit = c;
                files = f;
            }
        }
        let summary: String = text.chars().take(4000).collect();
        emit(
            "subagent.finished",
            json!({ "child": child.id, "call_id": call_id, "status": status, "summary": summary,
                    "branch": branch, "commit": commit, "files": files, "tokens": tokens,
                    "agent": agent, "dollars": dollars }),
        );
        let id = child.id.clone();
        self.parent.children.finish(child).await;
        json!({ "task": t.task, "status": status, "summary": summary, "child_session": id,
                "agent": agent, "workspace": workspace, "branch": branch, "commit": commit, "files": files, "tokens": tokens, "dollars": dollars })
    }
}

/// A new worktree of `repo` for one piece of work: `$PDH_HOME/worktrees/
/// <id>/<repo name>` on branch `pdh/sub-<id>`, from HEAD, sharing the
/// cargo build dir. Blocking.
pub(crate) fn new_worktree(
    repo: &Path,
    home: &Path,
    target: Option<String>,
) -> Result<(PathBuf, String), String> {
    // UUIDv7 starts with the time; the random tail tells worktrees apart.
    let uuid = pdh_log::SessionId::new().0.simple().to_string();
    let short = uuid[uuid.len() - 8..].to_owned();
    let repo_name = repo
        .file_name()
        .map_or_else(|| "checkout".into(), |n| n.to_string_lossy().into_owned());
    let dir = home.join("worktrees").join(&short).join(repo_name);
    let name = format!("pdh/sub-{short}");
    // Concurrent `git worktree add`s on one repository race on
    // `.git/worktrees/` ("failed to read .../commondir"): one at a time.
    let _one_at_a_time = WORKTREE_ADD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = dir.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    if let Some(worktrees) = root.parent() {
        remove_shared_cargo_config(worktrees);
    }
    git(
        repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            &name,
            &dir.to_string_lossy(),
            "HEAD",
        ],
    )?;
    if let Err(error) = worktree_cargo_config(repo, &dir, target) {
        tracing::warn!(%error, "subagent: sharing the cargo build dir");
    }
    Ok((dir, name))
}

/// Commits what is left uncommitted in `ws` (as `msg`), then reports the
/// branch's head and the files changed since `start`: `(None, [])` when
/// nothing changed. Blocking.
pub(crate) fn commit_since(
    ws: &Path,
    start: Option<&str>,
    msg: &str,
) -> Result<(Option<String>, Vec<String>), String> {
    let changed = git(ws, &["status", "--porcelain"])?;
    // `git` trims its output, so " M b" comes back as "M b": anything is a change.
    if !changed.trim().is_empty() {
        git(ws, &["add", "-A"])?;
        git(
            ws,
            &[
                "-c",
                "user.name=PDH subagent",
                "-c",
                "user.email=pdh@localhost",
                "commit",
                "-q",
                "-m",
                msg,
            ],
        )?;
    }
    let head = git(ws, &["rev-parse", "HEAD"])?;
    let Some(start) = start.filter(|s| *s != head) else {
        return Ok((None, Vec::new()));
    };
    let files = git(ws, &["diff", "--name-only", &format!("{start}..HEAD")])?
        .lines()
        .map(str::to_owned)
        .collect();
    Ok((Some(head), files))
}

/// Runs one turn, cancelling it if the model calls pass `max_tokens`.
async fn run_with_budget(
    session: &Session,
    task: &str,
    max_tokens: Option<u64>,
) -> (&'static str, String, u64) {
    let mut responses = match session.kernel().subscribe("model.response", 1024) {
        Ok(s) => s,
        Err(e) => return ("error", e.to_string(), 0),
    };
    let mut used = 0u64;
    // Boxed so that dropping it really ends the turn.
    let mut turn = Box::pin(session.run_turn(task));
    loop {
        tokio::select! {
            out = &mut turn => {
                while let Some(e) = responses.try_recv() {
                    used += tokens_of(&e.payload);
                }
                return match out {
                    Ok(v) => ("ok", v["text"].as_str().unwrap_or_default().to_owned(), used),
                    Err(e) => ("error", e.to_string(), used),
                };
            }
            Some(e) = responses.recv() => {
                used += tokens_of(&e.payload);
                if max_tokens.is_some_and(|max| used > max) {
                    break;
                }
            }
        }
    }
    // Over budget: dropping the turn cancels it (open tool calls are closed).
    drop(turn);
    let _ = session.kernel().emit(
        "session.turn.cancelled",
        json!({ "reason": "budget", "tokens": used }),
    );
    (
        "budget_exceeded",
        format!(
            "stopped after {used} tokens (budget {})",
            max_tokens.unwrap_or(0)
        ),
        used,
    )
}

/// Budget tokens of a `model.response`: cache reads count a tenth, as in
/// the router (plugins/router `tokens_of`).
fn tokens_of(p: &Value) -> u64 {
    let usage = &p["usage"];
    let input = usage["input_tokens"].as_u64().unwrap_or(0);
    let cached = usage["cached_tokens"].as_u64().unwrap_or(0).min(input);
    input - cached + cached.div_ceil(10) + usage["output_tokens"].as_u64().unwrap_or(0)
}

impl ServiceObj for Service {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "specs" => Ok(json!([{
                    "name": "agent.run",
                    "description": "Run tasks with subagents, concurrently. Each subagent is a separate session with its own tools and budget; with worktree=true it works on its own git branch, so parallel tasks don't touch each other's files, and with worktree=<path> it continues in that worktree. Returns each task's final answer, changed files and branch.",
                    "input_schema": { "type": "object", "properties": { "tasks": { "type": "array", "items": {
                        "type": "object", "properties": {
                            "task": { "type": "string", "description": "complete instructions; the subagent sees nothing else" },
                            "agent": { "type": "string", "description": "agent profile name (agents/<name>.toml): its models, tools, prompt and budget" },
                            "profile": { "type": "string", "description": "a whole profile file instead; default this session's" },
                            "worktree": { "type": ["boolean", "string"], "description": "true: work in a fresh git worktree and branch. A path (the `workspace` an earlier agent.run returned): continue in that worktree on its branch, e.g. to fix what self.check reported" },
                            "max_steps": { "type": "integer" },
                            "max_tokens": { "type": "integer" } },
                        "required": ["task"] } } }, "required": ["tasks"] },
                }])),
                "invoke" => {
                    let call_id = args["call_id"].as_str().unwrap_or_default().to_owned();
                    let cause = args["cause"].as_u64();
                    let tasks: Vec<Task> = args["input"]["tasks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|t| {
                            Some(Task {
                                task: t["task"]
                                    .as_str()
                                    .filter(|s| !s.trim().is_empty())?
                                    .to_owned(),
                                profile: t["profile"].as_str().map(str::to_owned),
                                agent: t["agent"].as_str().map(str::to_owned),
                                worktree: Worktree::from_input(&t["worktree"]),
                                max_steps: t["max_steps"].as_u64(),
                                max_tokens: t["max_tokens"].as_u64(),
                            })
                        })
                        .collect();
                    if tasks.is_empty() {
                        return Ok(
                            json!({ "result": { "status": "error", "message": "agent.run needs `tasks` with a `task` each" } }),
                        );
                    }
                    let results = futures_util::future::join_all(
                        tasks
                            .into_iter()
                            .map(|t| self.run_one(t, call_id.clone(), cause)),
                    )
                    .await;
                    let all_ok = results.iter().all(|r| r["status"] == "ok");
                    let output = json!({ "results": results });
                    Ok(json!({ "result": if all_ok {
                        json!({ "status": "ok", "output": output })
                    } else {
                        json!({ "status": "ok", "output": output, "note": "some tasks did not finish" })
                    } }))
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn a_task_can_continue_in_an_existing_worktree_on_its_branch() {
        assert_eq!(Worktree::from_input(&json!(true)), Worktree::New);
        assert_eq!(Worktree::from_input(&json!(false)), Worktree::No);
        assert_eq!(Worktree::from_input(&json!(" ")), Worktree::No);
        assert_eq!(
            Worktree::from_input(&json!("/w")),
            Worktree::Existing("/w".into())
        );

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let sh = |d: &Path, s: &str| {
            let ok = Command::new("sh")
                .args(["-c", s])
                .current_dir(d)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .status()
                .unwrap()
                .success();
            assert!(ok, "{s}");
        };
        sh(
            &repo,
            "git init -q -b main && echo a>a && git add . && git commit -qm init && git worktree add -q -b pdh/sub-1 ../wt && mkdir ../other && cd ../other && git init -q",
        );
        let (top, branch) = existing_worktree(&repo, "../wt/").unwrap();
        assert_eq!(
            top.canonicalize().unwrap(),
            dir.path().join("wt").canonicalize().unwrap()
        );
        assert_eq!(branch, "pdh/sub-1");
        assert!(
            existing_worktree(&repo, ".")
                .unwrap_err()
                .contains("own checkout")
        );
        assert!(
            existing_worktree(&repo, "../other")
                .unwrap_err()
                .contains("not a worktree of")
        );
        assert!(
            existing_worktree(&repo, "../missing")
                .unwrap_err()
                .contains("not a git worktree")
        );
        sh(&dir.path().join("wt"), "git checkout -q --detach");
        assert!(
            existing_worktree(&repo, "../wt")
                .unwrap_err()
                .contains("detached")
        );
    }

    fn config(dir: &Path, units: u32) {
        std::fs::create_dir_all(dir.join(".cargo")).unwrap();
        std::fs::write(
            dir.join(".cargo/config.toml"),
            format!("{WRITTEN_BY_PDH}: test\n[profile.dev]\ncodegen-units = {units}\n"),
        )
        .unwrap();
    }

    #[test]
    fn a_new_worktree_never_reuses_another_ones_codegen_units() {
        let root = tempfile::TempDir::new().unwrap();
        let worktrees = root.path().join("worktrees");
        let checkout = worktrees.join("b/repo");
        std::fs::create_dir_all(&checkout).unwrap();
        let hashed = hashed_units(&checkout);
        // Another worktree already holds this one's hashed value (and the
        // next): the new one takes the first free value after them.
        config(&worktrees.join("a"), hashed);
        config(
            &worktrees.join("c"),
            UNITS_FROM + (hashed - UNITS_FROM + 1) % UNITS_SPAN,
        );
        let picked = free_units(&worktrees, &checkout);
        assert_eq!(picked, UNITS_FROM + (hashed - UNITS_FROM + 2) % UNITS_SPAN);
        // Once written, the recorded value is the worktree's value.
        config(&worktrees.join("b"), picked);
        assert_eq!(codegen_units_for(&checkout), picked);
        // Without a PDH-written config, the hash decides.
        assert_eq!(codegen_units_for(root.path()), hashed_units(root.path()));
        assert!((UNITS_FROM..UNITS_FROM + UNITS_SPAN).contains(&hashed));
    }
}
