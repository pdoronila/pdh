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
//! - **Children inherit the parent's settings** (`settings.json`: mode,
//!   codemax, code mode, safe, patches, unattended) and its model pick
//!   (`/model`, never a codemax handback's), with the `subagent` slot
//!   excluded, unless the task names an agent or a profile: a task's agent
//!   becomes the child's agent (one with `models` pins its own), a task's
//!   profile starts the child from that profile alone.
//! - **With `worktree: true`**, the child works in
//!   `$PDH_HOME/worktrees/<id>/<repo>` on a new branch `pdh/sub-<id8>` from
//!   the parent workspace's HEAD; whatever it changed is committed there, so
//!   the branch carries its work.
//! - **With `worktree: "<path>"`** (a worktree of the parent's repository,
//!   such as the `workspace` an earlier task returned), the child continues
//!   there on that worktree's branch and its changes are committed the same
//!   way. This is how a parent fixes a worktree: its own tools only reach
//!   its own workspace.
//! - **In a Rust workspace**, a new worktree gets its own `target/`, its
//!   `target/debug` seeded from the parent checkout's (its target dir:
//!   `CARGO_TARGET_DIR` from the parent's environment, else `target/`) by
//!   copy-on-write clone ([`seed_target`]): the units in `.fingerprint/`,
//!   `build/` and `deps/` of crates outside the workspace (named neither
//!   like a workspace package nor a target, per `cargo metadata`), without
//!   `.o` files or workspace crates, which Cargo rebuilds or relinks. The
//!   clone is `cp -c` within one APFS volume on macOS and
//!   `cp --reflink=always` on Linux; where it can't clone, the worktree
//!   starts with an empty `target/` (never a real copy). So compiled
//!   dependencies are not rebuilt, and no build waits on another
//!   checkout's lock or searches its hundreds of thousands of files.
//!   Invariant: two checkouts never share or overwrite each other's
//!   artifacts. Each worktree writes only to its own `target/` (clones are
//!   copy-on-write, so its writes never reach the parent's files).
//!   Worktrees made by older PDH builds keep their
//!   `$PDH_HOME/worktrees/<id>/.cargo/config.toml` (the parent's `target/`
//!   as `build-dir`, with a codegen-units of their own that keeps their
//!   workspace crates apart), which stays safe.
//! - **The parent logs** `subagent.started {child, call_id, task, workspace,
//!   branch}` and `subagent.finished {child, status, summary, branch, commit,
//!   files}`, caused by the tool call.
//! - **Where children run** is the [`Children`] the session was started
//!   with: the daemon's session registry (so clients list them and answer
//!   their approvals), or in-process sessions inheriting the parent's
//!   approval mode.

use std::collections::{BTreeMap, HashSet};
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
    /// The child's session settings (`settings.json`): the parent's mode,
    /// codemax, code mode, safe, patches and agent. `None` when the task
    /// names a profile, or the parent has none.
    pub settings: Option<crate::settings::Settings>,
}

/// Writes a child's `profile.toml`: with settings, composed from them (and
/// `settings.json` saved), as every later rebuild will be, so the two
/// agree; without, `spec.profile` as it is.
pub(crate) fn write_child(
    dir: &Path,
    home: &Path,
    spec: &ChildSpec,
) -> Result<PathBuf, DaemonError> {
    let path = dir.join("profile.toml");
    match &spec.settings {
        Some(settings) => {
            let built = crate::settings::compose(settings, dir, home, Some(&spec.workspace))?;
            crate::settings::write(dir, settings, &built)?;
            settings.save(dir)?;
        }
        None => {
            let text =
                toml::to_string(&spec.profile).map_err(|e| DaemonError::Profile(e.to_string()))?;
            std::fs::write(&path, text)
                .map_err(|e| DaemonError::Profile(format!("writing child profile: {e}")))?;
        }
    }
    Ok(path)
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
            let profile_path = write_child(&dir, &self.home, &spec)?;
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
                    settings: None,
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
    /// Whether children take the saved Settings step limit from `home`
    /// (config `saved_step_limit`, default true; eval runs turn it off).
    pub saved_step_limit: bool,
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

const WRITTEN_BY_PDH: &str = "# Written by PDH";

/// The subdirectories of `target/debug` a seed takes units from.
const SEEDED: [&str; 3] = [".fingerprint", "build", "deps"];

/// Paths handed to one `cp`.
const CLONE_BATCH: usize = 500;

/// The names Cargo may give a workspace unit: every package and target name
/// in `cargo metadata --no-deps` output, as written and with `_` for `-`.
fn workspace_names(metadata: &Value) -> HashSet<String> {
    let mut names = HashSet::new();
    for p in metadata["packages"].as_array().into_iter().flatten() {
        let targets = p["targets"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| &t["name"]);
        for name in std::iter::once(&p["name"])
            .chain(targets)
            .filter_map(Value::as_str)
        {
            names.insert(name.to_owned());
            names.insert(name.replace('-', "_"));
        }
    }
    names
}

/// The unit name in a Cargo artifact entry `<name>-<16 hex>[.ext]`.
fn unit_name(entry: &str) -> Option<&str> {
    let stem = entry.split_once('.').map_or(entry, |(stem, _)| stem);
    let (name, hash) = stem.rsplit_once('-')?;
    let hex = hash.len() == 16
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    (hex && !name.is_empty()).then_some(name)
}

/// The entries of a `target/debug/{.fingerprint,build,deps}` listing a new
/// worktree is seeded with: units (`<name>-<16 hex>[.ext]`, in `deps/`
/// maybe `lib`-prefixed) of crates outside the workspace, without object
/// files. Workspace units would be rebuilt anyway; `.o` files are hundreds
/// per unit and only feed links Cargo redoes.
fn seed_entries<'a>(entries: &'a [String], workspace: &HashSet<String>) -> Vec<&'a str> {
    entries
        .iter()
        .map(String::as_str)
        .filter(|e| !e.ends_with(".o"))
        .filter(|e| {
            unit_name(e).is_some_and(|name| {
                let bare = name.strip_prefix("lib");
                !workspace.contains(name) && !bare.is_some_and(|b| workspace.contains(b))
            })
        })
        .collect()
}

/// `cp` flags that clone (copy-on-write) from `source` into `dest`, never
/// copying for real; `None` where that is impossible. macOS `cp -c` quietly
/// copies when `clonefile` fails, so it is only used within one APFS volume.
#[cfg(target_os = "macos")]
fn clone_flags(source: &Path, dest: &Path) -> Option<&'static [&'static str]> {
    use std::os::unix::fs::MetadataExt;
    let same_volume = source.metadata().ok()?.dev() == dest.metadata().ok()?.dev();
    // `df -T apfs <path>` lists the volume only when it is APFS.
    let apfs = Command::new("df")
        .args(["-T", "apfs"])
        .arg(dest)
        .output()
        .is_ok_and(|o| {
            o.status.success() && String::from_utf8_lossy(&o.stdout).lines().count() > 1
        });
    (same_volume && apfs).then_some(&["-c", "-R", "-p"])
}

/// `--reflink=always` fails (rather than copies) where reflinks don't work.
#[cfg(target_os = "linux")]
fn clone_flags(_source: &Path, _dest: &Path) -> Option<&'static [&'static str]> {
    Some(&["--reflink=always", "-R", "-p"])
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn clone_flags(_source: &Path, _dest: &Path) -> Option<&'static [&'static str]> {
    None
}

/// `cargo metadata --no-deps` of the workspace at `top`, offline.
fn cargo_metadata(top: &Path) -> Result<Value, String> {
    let out = Command::new("cargo")
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--offline",
        ])
        .current_dir(top)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .output()
        .map_err(|e| format!("cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "cargo metadata: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("cargo metadata: {e}"))
}

/// Seeds the new worktree `checkout`'s `target/debug` with the parent
/// checkout's compiled dependencies (see the module docs). Best effort: a
/// failed seed is removed and the worktree builds from scratch. Blocking.
fn seed_target(repo: &Path, checkout: &Path, target: Option<String>) {
    let started = std::time::Instant::now();
    match try_seed(repo, checkout, target) {
        Ok(Some(units)) => tracing::info!(
            units,
            elapsed_ms = started.elapsed().as_millis(),
            checkout = %checkout.display(),
            "subagent: seeded the worktree's target/ by clone"
        ),
        Ok(None) => {}
        Err(error) => {
            let _ = std::fs::remove_dir_all(checkout.join("target"));
            tracing::info!(%error, checkout = %checkout.display(), "subagent: worktree target/ not seeded");
        }
    }
}

/// The number of entries cloned, or `None` when there is nothing to seed
/// from (not a Cargo workspace, or no `target/debug`).
fn try_seed(repo: &Path, checkout: &Path, target: Option<String>) -> Result<Option<usize>, String> {
    let top = PathBuf::from(git(repo, &["rev-parse", "--show-toplevel"])?);
    if !top.join("Cargo.toml").is_file() {
        return Ok(None);
    }
    let source = target
        .map_or_else(|| top.join("target"), |t| top.join(t))
        .join("debug");
    if !source.is_dir() {
        return Ok(None);
    }
    let dest = checkout.join("target").join("debug");
    std::fs::create_dir_all(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let flags = clone_flags(&source, &dest)
        .ok_or("no copy-on-write clone from the parent's target/ here")?;
    let names = workspace_names(&cargo_metadata(&top)?);
    if names.is_empty() {
        return Err("cargo metadata listed no workspace packages".into());
    }
    let mut cloned = 0;
    for sub in SEEDED {
        let from = source.join(sub);
        let Ok(listing) = std::fs::read_dir(&from) else {
            continue;
        };
        let entries: Vec<String> = listing
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        let picked = seed_entries(&entries, &names);
        let to = dest.join(sub);
        std::fs::create_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
        // No lock on the parent's target/: a dependency rebuilt in place
        // during the clone could leave a stale fingerprint beside a
        // half-written rlib. Rare, since dependency units are rebuilt only
        // when their hash changes (a new hash means new file names), and
        // cargo rebuilds a unit whose output doesn't match its fingerprint.
        for batch in picked.chunks(CLONE_BATCH) {
            let out = Command::new("cp")
                .args(flags)
                .args(batch.iter().map(|e| from.join(e)))
                .arg(&to)
                .output()
                .map_err(|e| format!("cp: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "cp {}: {}",
                    flags.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
        }
        cloned += picked.len();
    }
    Ok(Some(cloned))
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

impl ParentInfo {
    /// The child's profile (the task's, or the parent's without `subagent`),
    /// and whether it runs on the parent's picked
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
                    self.workspace.join(path)
                };
                crate::profile::compose_with(&path, &self.home, &[], false)
                    .map_err(|e| e.to_string())?
                    .profile
            }
            None => {
                let base = self
                    .profile_path
                    .parent()
                    .unwrap_or(Path::new("."))
                    .to_owned();
                let mut inherited = Profile::read(&self.profile_path)
                    .map_err(|e| e.to_string())?
                    .absolute(&base);
                crate::settings::restore_inherited_step_limit(&mut inherited);
                inherited
            }
        };
        profile
            .plugins
            .retain(|e| e.native.as_deref() != Some("subagent"));
        if let Some(name) = &t.agent {
            let path = crate::agent::locate(name, &self.home, Some(&self.workspace))
                .map_err(|e| e.to_string())?;
            let agent = crate::agent::load(&path).map_err(|e| e.to_string())?;
            // The user's Settings budgets win per field over the agent's.
            let budgets = if crate::profile::safe_mode() {
                serde_json::json!({})
            } else {
                crate::user_settings::UserSettings::load_or_default(&self.home)
                    .map(|s| s.budgets())
                    .unwrap_or_else(|| serde_json::json!({}))
            };
            crate::agent::apply_with_settings(&mut profile, &agent, &budgets)
                .map_err(|e| e.to_string())?;
            inherit &= agent.models.is_empty();
        }
        let saved =
            if t.max_steps.is_some() || crate::profile::safe_mode() || !self.saved_step_limit {
                None
            } else {
                crate::user_settings::UserSettings::load_or_default(&self.home)
                    .and_then(|u| u.agent_step_limit)
            };
        crate::settings::agent_step_limit(
            &mut profile,
            t.max_steps.or(saved.map(std::num::NonZeroU64::get)),
        );
        Ok((profile, inherit))
    }

    /// The child's session settings: the parent's (source, patches, mode,
    /// codemax, code mode, safe, unattended), with the task's agent if it
    /// names one, marked as a child so rebuilds keep the `subagent` slot
    /// out and `profile`'s step limit (from [`Self::child_profile`]) when
    /// the task pinned one. The child's profile is then composed from them.
    /// `None` (the child runs on `profile` as it is) when the task names a
    /// profile of its own, or the parent has no settings with a source.
    fn child_settings(&self, t: &Task, profile: &Profile) -> Option<crate::settings::Settings> {
        if t.profile.is_some() {
            return None;
        }
        let dir = self.profile_path.parent()?;
        let parent = crate::settings::Settings::load(dir)?;
        parent.source.as_ref()?;
        let max_steps = if t.max_steps.is_some() || !self.saved_step_limit {
            profile
                .entry("loop")
                .and_then(|e| e.config.get("max_steps"))
                .and_then(Value::as_u64)
        } else {
            None
        };
        Some(crate::settings::Settings {
            agent: t.agent.clone().or(parent.agent.clone()),
            child: Some(crate::settings::ChildLimits {
                max_steps,
                workspace: Some(self.workspace.clone()),
                no_global_step_limit: !self.saved_step_limit,
            }),
            ..parent
        })
    }
}

impl Service {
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
        let (profile, inherit) = match self.parent.child_profile(&t) {
            Ok(p) => p,
            Err(e) => {
                return json!({ "task": t.task, "status": "error", "error": format!("child profile: {e}") });
            }
        };
        let spec = ChildSpec {
            workspace: workspace.clone(),
            parent: json!({ "session": self.parent.session_id, "call_id": call_id }),
            env: self.parent.env.clone(),
            approvals: self.parent.approvals,
            credentials: self.parent.credentials.clone(),
            settings: self.parent.child_settings(&t, &profile),
            profile,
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
/// <id>/<repo name>` on branch `pdh/sub-<id>`, from HEAD, its `target/`
/// seeded from the parent's ([`seed_target`]). Blocking.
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
    {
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
    }
    seed_target(repo, &dir, target);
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
                    Err(DaemonError::Incomplete(message)) => ("incomplete", message, used),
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

    /// A parent session under `<home>/sessions/p` on a codemax + code mode
    /// session in `auto`, whose profile routes to `claude-plan/impl` (the
    /// implement model, as codemax left it).
    fn parent_session(home: &Path) -> ParentInfo {
        let dir = home.join("sessions/p");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("profile.toml"),
            "[[plugin]]\nslot = \"model\"\nnative = \"router\"\nconfig = { models = [\"claude-plan/impl\"], agent = \"default\" }\n\n[[plugin]]\nslot = \"subagent\"\nnative = \"subagent\"\n",
        )
        .unwrap();
        crate::settings::Settings {
            source: Some(home.join("coding.toml")),
            patches: vec![home.join("rust-hooks.toml")],
            agent: Some("reviewer".into()),
            mode: "auto".into(),
            safe: false,
            codemax: true,
            code_mode: true,
            unattended: false,
            child: None,
        }
        .save(&dir)
        .unwrap();
        ParentInfo {
            session_id: "p".into(),
            workspace: home.to_owned(),
            profile_path: dir.join("profile.toml"),
            env: BTreeMap::new(),
            approvals: Approvals::Always(true),
            children: Arc::new(LocalChildren {
                home: home.to_owned(),
            }),
            home: home.to_owned(),
            credentials: None,
            saved_step_limit: false,
        }
    }

    fn task(agent: Option<&str>) -> Task {
        Task {
            task: "do it".into(),
            profile: None,
            agent: agent.map(str::to_owned),
            worktree: Worktree::No,
            max_steps: None,
            max_tokens: None,
        }
    }

    #[test]
    fn a_child_inherits_the_parents_settings() {
        let home = tempfile::tempdir().unwrap();
        let parent = parent_session(home.path());
        let t = task(None);
        let settings = parent
            .child_settings(&t, &parent.child_profile(&t).unwrap().0)
            .unwrap();
        // What the child's start writes as its settings.json.
        let child = home.path().join("sessions/c");
        std::fs::create_dir_all(&child).unwrap();
        settings.save(&child).unwrap();
        let saved = crate::settings::Settings::load(&child).unwrap();
        assert_eq!(saved.mode, "auto");
        assert!(saved.codemax);
        assert!(saved.code_mode);
        assert_eq!(saved.agent.as_deref(), Some("reviewer"));
        assert_eq!(saved.patches, vec![home.path().join("rust-hooks.toml")]);
        // The profile is the parent's, on its (implement) model, with no
        // subagent slot of its own.
        let (profile, inherit) = parent.child_profile(&t).unwrap();
        assert!(inherit);
        assert_eq!(
            profile.entry("model").unwrap().config["models"][0],
            "claude-plan/impl"
        );
        assert!(profile.entry("subagent").is_none());
        // A task with a profile of its own starts from that, not these.
        let own = Task {
            profile: Some("other.toml".into()),
            ..task(None)
        };
        assert!(parent.child_settings(&own, &profile).is_none());
    }

    #[test]
    fn a_rebuilt_child_keeps_out_the_subagent_slot_and_its_step_limit() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let parent = parent_session(home);
        let source = home.join("coding.toml");
        std::fs::write(
            &source,
            "[[plugin]]\nslot = \"model\"\nnative = \"router\"\nconfig = { models = [\"m/a\"] }\n\n[[plugin]]\nslot = \"loop\"\nwasm = \"/d/loop-react\"\nconfig = { max_steps = 12 }\n\n[[plugin]]\nslot = \"subagent\"\nnative = \"subagent\"\n",
        )
        .unwrap();
        std::fs::copy(&source, &parent.profile_path).unwrap();
        let dir = parent.profile_path.parent().unwrap();
        crate::settings::Settings {
            source: Some(source),
            patches: vec![],
            agent: None,
            mode: "ask".into(),
            safe: false,
            codemax: false,
            code_mode: false,
            unattended: false,
            child: None,
        }
        .save(dir)
        .unwrap();
        let t = Task {
            max_steps: Some(5),
            ..task(None)
        };
        let (profile, _) = parent.child_profile(&t).unwrap();
        let settings = parent.child_settings(&t, &profile);
        let spec = ChildSpec {
            profile,
            workspace: home.to_owned(),
            parent: json!({}),
            env: BTreeMap::new(),
            approvals: Approvals::Always(true),
            credentials: None,
            settings,
        };
        let child = home.join("sessions/c");
        std::fs::create_dir_all(&child).unwrap();
        write_child(&child, home, &spec).unwrap();
        let no_subagent = |p: &Profile| {
            !p.plugins
                .iter()
                .any(|e| e.native.as_deref() == Some("subagent"))
        };
        let steps = |p: &Profile| p.entry("loop").unwrap().config["max_steps"].clone();
        let written = Profile::read(&child.join("profile.toml")).unwrap();
        assert!(no_subagent(&written));
        assert_eq!(steps(&written), json!(5));
        // A mode switch rebuilds the child from its saved settings.
        let mut saved = crate::settings::Settings::load(&child).unwrap();
        let limits = saved.child.clone().unwrap();
        // Agents are found in the parent's workspace; eval's parent keeps
        // the global step limit out.
        assert_eq!(limits.workspace.as_deref(), Some(home));
        assert!(limits.no_global_step_limit);
        saved.mode = "auto".into();
        let built = crate::settings::compose(&saved, &child, home, Some(home)).unwrap();
        assert!(no_subagent(&built.base) && no_subagent(&built.effective));
        assert_eq!(steps(&built.effective), json!(5));
    }

    #[test]
    fn a_task_agent_with_models_names_the_childs_agent_and_models() {
        let home = tempfile::tempdir().unwrap();
        let parent = parent_session(home.path());
        let agents = home.path().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("fixer.toml"),
            "[agent]\ndescription = \"fixes\"\nmodels = [\"anthropic/fixer-model\"]\n",
        )
        .unwrap();
        let t = task(Some("fixer"));
        let settings = parent
            .child_settings(&t, &parent.child_profile(&t).unwrap().0)
            .unwrap();
        assert_eq!(settings.agent.as_deref(), Some("fixer"));
        assert!(settings.codemax && settings.code_mode);
        let (profile, inherit) = parent.child_profile(&t).unwrap();
        assert!(!inherit, "an agent with models keeps its own");
        let router = &profile.entry("model").unwrap().config;
        assert_eq!(router["models"][0], "anthropic/fixer-model");
        assert_eq!(router["agent"], "fixer");
    }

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

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn seeds_take_dependency_units_and_leave_workspace_ones() {
        let metadata = json!({ "packages": [
            { "name": "pdh-daemon", "targets": [{ "name": "pdh_daemon" }, { "name": "pdh" }, { "name": "coding" }] },
            { "name": "libfoo", "targets": [{ "name": "libfoo" }] },
        ] });
        let workspace = workspace_names(&metadata);
        for n in ["pdh-daemon", "pdh_daemon", "pdh", "coding", "libfoo"] {
            assert!(workspace.contains(n), "{n}");
        }
        let h = "0123456789abcdef";
        let entries = names(&[
            // Dependencies: fingerprint and build dirs, deps files with and
            // without the `lib` prefix, dash and underscore names.
            &format!("serde-{h}"),
            &format!("serde_json-{h}"),
            &format!("proc-macro2-{h}"),
            &format!("libserde-{h}.rlib"),
            &format!("libserde-{h}.rmeta"),
            &format!("serde-{h}.d"),
            &format!("libc-{h}"),
            &format!("liblibc-{h}.rlib"),
            // Object files, even of dependencies.
            &format!("serde-{h}.serde.a1b2c3-cgu.0.rcgu.o"),
            // Workspace units, in every spelling.
            &format!("pdh-daemon-{h}"),
            &format!("pdh_daemon-{h}"),
            &format!("libpdh_daemon-{h}.rlib"),
            &format!("pdh-{h}"),
            &format!("coding-{h}"),
            &format!("libfoo-{h}"),
            &format!("liblibfoo-{h}.rlib"),
            // Not hashed units.
            "pdh",
            "libserde.rlib",
            "serde-0123",
            "serde-0123456789ABCDEF",
            &format!("-{h}"),
            "CACHEDIR.TAG",
        ]);
        assert_eq!(
            seed_entries(&entries, &workspace),
            [
                format!("serde-{h}"),
                format!("serde_json-{h}"),
                format!("proc-macro2-{h}"),
                format!("libserde-{h}.rlib"),
                format!("libserde-{h}.rmeta"),
                format!("serde-{h}.d"),
                format!("libc-{h}"),
                format!("liblibc-{h}.rlib"),
            ]
        );
    }
}
