//! `pdh.selfhost` (Phase 10): the tools a self-improvement agent uses to
//! change PDH safely. Work happens in a git worktree (from `agent.run
//! {worktree: true}`); then:
//!
//! - `self.check {worktree}`: the test commands, in the worktree;
//! - `self.eval {worktree}`: build the worktree's HEAD, run the candidate's
//!   `eval run --json` against the *trusted* suite, gate it (ADR 0012); a
//!   pass is recorded for that commit and binary hash, in memory;
//! - `self.merge {worktree}` (guarded): fast-forward the repo's current
//!   branch to that commit; needs a pass for it. Uncommitted work in the
//!   checkout stays unless it touches the files the merge changes;
//! - `self.upgrade {worktree}` (guarded): hand the daemon over to that
//!   build when this turn ends (ADR 0013); needs a pass for it.
//!
//! ```toml
//! [[plugin]]
//! slot = "selfhost"
//! native = "selfhost"
//! config = { repo = "..", evals = "../evals",
//!            build = [["cargo", "build", "-q", "-p", "pdh-daemon", "--bin", "pdh"],
//!                     ["cargo", "build", "-q", "-p", "pdh-tui", "-p", "pdh-gui"]],
//!            test = [["cargo", "nextest", "run", "--workspace"]],
//!            target_dir = "../target/selfhost", build_dir = "../target",
//!            binary = "debug/pdh", clients = ["pdh-tui", "pdh-gui"],
//!            sweep = [["just", "sweep"]] }
//! ```
//!
//! `sweep` commands run in `repo` before self.check's tests and self.eval's
//! build: worktrees share the repo's build dir, and every check links a new
//! set of test binaries there. A failing sweep is reported, never fatal.
//!
//! A judged build keeps `pdh` and the `clients` built next to it under
//! `$PDH_HOME/builds/<commit>/`, so after an upgrade `pdh tui` / `pdh gui`
//! start the same build's clients and a running GUI offers to restart into
//! it.
//!
//! Command output (build, eval and test commands, each after a `$ <command>`
//! header) streams live as `tool.call.output` events for the call.
//!
//! Builds run with `CARGO_TARGET_DIR = target_dir` and
//! `CARGO_BUILD_BUILD_DIR = build_dir`: intermediate artifacts (compiled
//! dependencies) are shared with the repo's own builds, while the worktree's
//! binaries land in `target_dir`, never over the repo's `target/debug/pdh`.
//!
//! Test commands run with both variables *removed*: tests spawn nested
//! `cargo` on fixture crates, which would inherit them and reuse stale
//! fixture builds from a shared target dir. Worktree tests build into the
//! worktree's own `target/` (sharing intermediates through the `build-dir`
//! that `agent.run` writes to `$PDH_HOME/worktrees/.cargo/config.toml`).
//!
//! Every tool refuses unless the session runs a self-improvement agent (the
//! router's `self_improvement`, which brings hard per-task and per-day
//! budgets).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use pdh_protocol as proto;
use serde_json::{Value, json};

/// Where the daemon takes an upgrade request (none in-process).
pub trait Upgrader: Send + Sync {
    fn schedule(&self, req: proto::DaemonUpgrade) -> Result<(), String>;
}

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

#[derive(Debug, Clone)]
pub struct Config {
    pub repo: PathBuf,
    pub evals: PathBuf,
    pub build: Vec<Vec<String>>,
    pub test: Vec<Vec<String>>,
    /// Commands run in `repo` before tests and builds to free disk space.
    pub sweep: Vec<Vec<String>>,
    /// Client binaries kept with a judged build (next to `binary`).
    pub clients: Vec<String>,
    pub target_dir: PathBuf,
    /// Cargo's `build-dir` for worktree builds: shared intermediate artifacts
    /// (default the repo's `target/`).
    pub build_dir: PathBuf,
    /// The built `pdh`, relative to `target_dir`.
    pub binary: PathBuf,
    /// The plugins the candidate is evaluated with (default the repo's).
    pub dist: PathBuf,
    /// Evaluate with the plugins the build put in the worktree instead
    /// (relative to it, e.g. `plugins-dist` when `build` runs `just plugins`).
    pub candidate_dist: Option<PathBuf>,
    /// `$PDH_HOME`: builds are kept in `<home>/builds/<commit>/`.
    pub home: PathBuf,
    pub require_self_improvement: bool,
    pub build_timeout: Duration,
    pub test_timeout: Duration,
}

fn codegen_units(wt: &Path) -> (&'static str, Option<OsString>) {
    (
        "CARGO_PROFILE_DEV_CODEGEN_UNITS",
        Some(crate::subagent::codegen_units_for(wt).to_string().into()),
    )
}

impl Config {
    /// Where builds of the worktree `wt` put their artifacts. Its workspace
    /// crates get their own codegen-units, so they never share artifacts
    /// with another checkout's in the shared build dir (subagent.rs).
    fn cargo_env(&self, wt: &Path) -> Vec<(&'static str, Option<OsString>)> {
        vec![
            ("CARGO_TARGET_DIR", Some(self.target_dir.clone().into())),
            ("CARGO_BUILD_BUILD_DIR", Some(self.build_dir.clone().into())),
            codegen_units(wt),
        ]
    }

    /// Test commands: the target and build dirs removed, so nested `cargo`
    /// runs on fixture crates get their own target dirs (see the module
    /// docs); the worktree's codegen-units kept.
    fn test_env(&self, wt: &Path) -> Vec<(&'static str, Option<OsString>)> {
        vec![
            ("CARGO_TARGET_DIR", None),
            ("CARGO_BUILD_BUILD_DIR", None),
            codegen_units(wt),
        ]
    }

    pub fn from_json(config: &Value, home: PathBuf) -> Self {
        let path = |k: &str, default: &str| {
            PathBuf::from(config[k].as_str().unwrap_or(default).to_owned())
        };
        let commands = |k: &str, default: Vec<Vec<&str>>| -> Vec<Vec<String>> {
            match config[k].as_array() {
                Some(list) => list
                    .iter()
                    .map(|c| {
                        c.as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|s| s.as_str().map(str::to_owned))
                            .collect()
                    })
                    .filter(|c: &Vec<String>| !c.is_empty())
                    .collect(),
                None => default
                    .into_iter()
                    .map(|c| c.into_iter().map(str::to_owned).collect())
                    .collect(),
            }
        };
        let repo = path("repo", ".");
        Self {
            evals: config["evals"]
                .as_str()
                .map_or_else(|| repo.join("evals"), PathBuf::from),
            target_dir: config["target_dir"]
                .as_str()
                .map_or_else(|| repo.join("target/selfhost"), PathBuf::from),
            build_dir: config["build_dir"]
                .as_str()
                .map_or_else(|| repo.join("target"), PathBuf::from),
            dist: config["dist"]
                .as_str()
                .map_or_else(|| repo.join("plugins-dist"), PathBuf::from),
            build: commands(
                "build",
                vec![
                    vec!["cargo", "build", "-q", "-p", "pdh-daemon", "--bin", "pdh"],
                    vec!["cargo", "build", "-q", "-p", "pdh-tui", "-p", "pdh-gui"],
                ],
            ),
            clients: config["clients"].as_array().map_or_else(
                || vec!["pdh-tui".to_owned(), "pdh-gui".to_owned()],
                |a| {
                    a.iter()
                        .filter_map(|c| c.as_str().map(str::to_owned))
                        .collect()
                },
            ),
            test: commands("test", vec![vec!["cargo", "nextest", "run", "--workspace"]]),
            sweep: commands("sweep", vec![]),
            binary: path("binary", "debug/pdh"),
            candidate_dist: config["candidate_dist"].as_str().map(PathBuf::from),
            repo,
            home,
            require_self_improvement: config["require_self_improvement"].as_bool().unwrap_or(true),
            build_timeout: Duration::from_secs(config["build_timeout_s"].as_u64().unwrap_or(1800)),
            test_timeout: Duration::from_secs(config["test_timeout_s"].as_u64().unwrap_or(3600)),
        }
    }
}

/// A gate pass, by commit.
#[derive(Debug, Clone)]
pub struct Pass {
    pub binary: PathBuf,
    pub binary_hash: String,
    /// What `daemon.upgrade` checks (`passed`, `binary_hash`, …).
    pub gate: Value,
}

pub struct SelfHost {
    manifest: Manifest,
    config: Config,
    /// The session's effective profile (to check for a self-improvement agent).
    profile: PathBuf,
    upgrader: Option<Arc<dyn Upgrader>>,
}

impl SelfHost {
    pub fn new(config: Config, profile: PathBuf, upgrader: Option<Arc<dyn Upgrader>>) -> Self {
        Self {
            manifest: Manifest::new("pdh.selfhost", env!("CARGO_PKG_VERSION"))
                .provides(svc("tool@1")),
            config,
            profile,
            upgrader,
        }
    }
}

impl Plugin for SelfHost {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let latest = Arc::new(Mutex::new(None::<PathBuf>));
        // The most recent agent.run worktree: the default `worktree`.
        let l = Arc::clone(&latest);
        ctx.on("subagent.started", move |e| {
            let l = Arc::clone(&l);
            async move {
                if !e.payload["branch"].is_null()
                    && let Some(ws) = e.payload["workspace"].as_str()
                {
                    *l.lock().unwrap_or_else(PoisonError::into_inner) = Some(PathBuf::from(ws));
                }
            }
        })?;
        ctx.provide(
            svc("tool@1"),
            Arc::new(Service {
                ctx: ctx.clone(),
                config: self.config.clone(),
                profile: self.profile.clone(),
                upgrader: self.upgrader.clone(),
                passes: Mutex::new(BTreeMap::new()),
                latest,
            }),
        )?;
        Ok(())
    }
}

struct Service {
    ctx: Context,
    config: Config,
    profile: PathBuf,
    upgrader: Option<Arc<dyn Upgrader>>,
    passes: Mutex<BTreeMap<String, Pass>>,
    /// This session's most recent agent.run worktree.
    latest: Arc<Mutex<Option<PathBuf>>>,
}

/// A tool failure the model sees (not a service error).
struct Refusal(String);

type Outcome = Result<Value, Refusal>;

fn refuse(msg: impl Into<String>) -> Refusal {
    Refusal(msg.into())
}

/// The last `max` characters of `text`.
fn tail(text: &str, max: usize) -> String {
    let n = text.chars().count();
    if n <= max {
        return text.to_owned();
    }
    let skip = n - max;
    format!("…{}", text.chars().skip(skip).collect::<String>())
}

struct Ran {
    ok: bool,
    output: String,
}

/// Where command output goes as it arrives: `(stream, line)`, where `stream`
/// is `"stdout"` or `"stderr"` and `line` keeps its trailing newline.
pub type Sink<'a> = &'a (dyn Fn(&'static str, &str) + Send + Sync);

/// A [`Sink`] that drops everything.
pub fn quiet(_stream: &'static str, _line: &str) {}

/// Runs `command` in `dir` with a timeout, capturing combined output and
/// passing each line to `sink` as it arrives (after a `$ <command>` header).
async fn run(
    command: &[String],
    dir: &Path,
    env: &[(&str, Option<OsString>)],
    timeout: Duration,
    sink: Sink<'_>,
) -> Ran {
    let Some((program, args)) = command.split_first() else {
        return Ran {
            ok: false,
            output: "empty command".into(),
        };
    };
    sink("stdout", &format!("$ {}\n", command.join(" ")));
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in env {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            return Ran {
                ok: false,
                output: format!("{program}: {e}"),
            };
        }
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    if let Some(out) = child.stdout.take() {
        tokio::spawn(forward_lines(out, "stdout", tx.clone()));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(forward_lines(err, "stderr", tx.clone()));
    }
    drop(tx);
    let mut output = String::new();
    let collect = async {
        while let Some((stream, line)) = rx.recv().await {
            sink(stream, &line);
            output.push_str(&line);
        }
        child.wait().await
    };
    let outcome = tokio::time::timeout(timeout, collect).await;
    match outcome {
        Ok(Ok(status)) => Ran {
            ok: status.success(),
            output,
        },
        Ok(Err(e)) => Ran {
            ok: false,
            output: format!("{program}: {e}"),
        },
        Err(_) => {
            // The child is killed when dropped (`kill_on_drop`); be explicit.
            if let Err(error) = child.start_kill() {
                tracing::warn!(%error, "killing a timed-out command");
            }
            Ran {
                ok: false,
                output: format!(
                    "{} timed out after {}s",
                    command.join(" "),
                    timeout.as_secs()
                ),
            }
        }
    }
}

async fn forward_lines(
    reader: impl tokio::io::AsyncRead + Unpin,
    stream: &'static str,
    tx: tokio::sync::mpsc::UnboundedSender<(&'static str, String)>,
) {
    use tokio::io::AsyncBufReadExt;
    // Bytes, not `lines()`: invalid UTF-8 must not stop the reader (and
    // close the pipe under the child).
    let mut reader = tokio::io::BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) => break,
            Ok(_) => {
                if buf.last() == Some(&b'\n') {
                    buf.pop();
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                }
                let line = format!("{}\n", String::from_utf8_lossy(&buf));
                if tx.send((stream, line)).is_err() {
                    break;
                }
            }
            Err(error) => {
                tracing::warn!(%error, stream, "reading command output");
                break;
            }
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<String, Refusal> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| refuse(format!("git: {e}")))?;
    if !out.status.success() {
        return Err(refuse(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

impl Service {
    fn emit(&self, topic: &str, payload: Value, cause: Option<u64>) {
        let _ = match cause {
            Some(c) => self.ctx.emit_caused(topic, payload, c),
            None => self.ctx.emit(topic, payload),
        };
    }

    /// A [`Sink`] body: emits a line as `tool.call.output` for `call_id`.
    fn output(&self, call_id: &str, cause: Option<u64>, seq: &AtomicU64, stream: &str, text: &str) {
        let payload = json!({ "call_id": call_id, "seq": seq.fetch_add(1, Ordering::Relaxed),
                              "stream": stream, "text": text });
        let emitted = match cause {
            Some(c) => self.ctx.emit_caused("tool.call.output", payload, c),
            None => self.ctx.emit("tool.call.output", payload),
        };
        if let Err(error) = emitted {
            tracing::warn!(%error, "dropping self.* output");
        }
    }

    fn check_agent(&self) -> Result<(), Refusal> {
        if !self.config.require_self_improvement {
            return Ok(());
        }
        let on = crate::profile::Profile::read(&self.profile)
            .ok()
            .and_then(|p| {
                p.entry("model")
                    .map(|e| e.config["self_improvement"] == true)
            })
            .unwrap_or(false);
        if on {
            Ok(())
        } else {
            Err(refuse(
                "self.* tools need a self-improvement agent (hard per-task and per-day budgets): switch with /agent selfhost",
            ))
        }
    }

    /// A worktree of the configured repo, with a clean tree; its HEAD.
    fn worktree(&self, input: &Value) -> Result<(PathBuf, String), Refusal> {
        let wt = match input["worktree"].as_str().filter(|w| !w.trim().is_empty()) {
            Some(w) => expand_path(w.trim(), &self.config.repo),
            None => self
                .latest
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .ok_or_else(|| {
                    refuse("needs `worktree` (the path agent.run returned); no agent.run worktree in this session yet")
                })?,
        };
        worktree_head(&self.config.repo, &wt).map_err(refuse)
    }

    async fn check(&self, input: &Value, call_id: &str, cause: Option<u64>) -> Outcome {
        self.check_agent()?;
        let (wt, commit) = self.worktree(input)?;
        let seq = AtomicU64::new(0);
        let sink =
            |stream: &'static str, text: &str| self.output(call_id, cause, &seq, stream, text);
        let (passed, results) = run_tests(&self.config, &wt, &sink).await;
        Ok(json!({ "passed": passed, "commit": commit, "results": results }))
    }

    async fn eval(&self, input: &Value, call_id: &str, cause: Option<u64>) -> Outcome {
        self.check_agent()?;
        let (wt, commit) = self.worktree(input)?;
        let seq = AtomicU64::new(0);
        let sink =
            |stream: &'static str, text: &str| self.output(call_id, cause, &seq, stream, text);
        let judged = judge(&self.config, &wt, &commit, &sink)
            .await
            .map_err(refuse)?;
        if let Some(g) = &judged.gate {
            let short = &commit[..commit.len().min(12)];
            self.emit(
                "eval.gate",
                json!({ "subject": format!("branch:{short}"), "passed": g.passed, "regressions": g.regressions,
                        "warnings": g.warnings, "pass_rate": g.pass_rate, "commit": commit, "binary_hash": judged.binary_hash }),
                cause,
            );
        }
        if let Some(pass) = judged.pass {
            self.passes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(commit, pass);
        }
        Ok(judged.output)
    }

    /// The recorded pass for the worktree's HEAD, still matching its binary.
    fn pass_for(
        &self,
        input: &Value,
        action: &str,
        cause: Option<u64>,
    ) -> Result<(PathBuf, String, Pass), Refusal> {
        let (wt, commit) = self.worktree(input)?;
        let pass = self
            .passes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&commit)
            .cloned();
        let Some(pass) = pass else {
            self.emit(
                "selfhost.refused",
                json!({ "action": action, "commit": commit, "reason": "no passing eval gate for this commit" }),
                cause,
            );
            return Err(refuse(format!(
                "{action} needs a passing self.eval for commit {commit} in this session"
            )));
        };
        if crate::eval::file_hash(&pass.binary).as_deref() != Some(pass.binary_hash.as_str()) {
            return Err(refuse(
                "the evaluated build changed on disk; run self.eval again",
            ));
        }
        Ok((wt, commit, pass))
    }

    fn merge(&self, input: &Value, cause: Option<u64>) -> Outcome {
        self.check_agent()?;
        let (_, commit, _) = self.pass_for(input, "self.merge", cause)?;
        let repo = &self.config.repo;
        let into = git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
        merge_blocker(repo, &into, &commit)?;
        git(repo, &["merge", "--ff-only", "-q", &commit])?;
        self.emit(
            "selfhost.merged",
            json!({ "commit": commit, "into": into }),
            cause,
        );
        Ok(json!({ "merged": commit, "into": into }))
    }

    fn upgrade(&self, input: &Value, cause: Option<u64>) -> Outcome {
        self.check_agent()?;
        let (_, commit, pass) = self.pass_for(input, "self.upgrade", cause)?;
        let upgrader = self.upgrader.as_ref().ok_or_else(|| {
            refuse("self.upgrade needs the daemon (this session runs in-process)")
        })?;
        upgrader
            .schedule(proto::DaemonUpgrade {
                binary: pass.binary.clone(),
                gate: pass.gate.clone(),
                commit: Some(commit.clone()),
            })
            .map_err(refuse)?;
        self.emit(
            "selfhost.upgrade.scheduled",
            json!({ "commit": commit, "binary": pass.binary, "binary_hash": pass.binary_hash }),
            cause,
        );
        Ok(
            json!({ "scheduled": true, "commit": commit, "binary": pass.binary,
                   "note": "the daemon hands over to this build when the turn ends; this session resumes there with its history" }),
        )
    }
}

/// Why `commit` can't be fast-forwarded into the main checkout, if it
/// can't. Uncommitted work there is fine (people keep working on main while
/// PDH works in a worktree) unless the commit changes the same files; git
/// carries the rest across the fast-forward untouched.
fn merge_blocker(repo: &Path, into: &str, commit: &str) -> Result<(), Refusal> {
    let ancestor = std::process::Command::new("git")
        .args(["merge-base", "--is-ancestor", "HEAD", commit])
        .current_dir(repo)
        .status()
        .map_err(|e| refuse(format!("git: {e}")))?;
    if !ancestor.success() {
        let behind = git(repo, &["rev-list", "--count", &format!("{commit}..HEAD")])?;
        return Err(refuse(format!(
            "{into} has moved on: it has {behind} commit(s) the worktree's branch doesn't. \
             Rebase the branch onto {into} in the worktree (agent.run with `worktree` set to its path, \
             task: run `git rebase {into}` and resolve any conflicts), then run self.check and self.eval again"
        )));
    }
    let changed: std::collections::BTreeSet<String> =
        git(repo, &["diff", "--name-only", "HEAD", commit])?
            .lines()
            .map(str::to_owned)
            .collect();
    // Tracked files changed (staged or not) and untracked ones.
    let mut local = git(repo, &["diff", "--name-only", "HEAD"])?;
    local.push('\n');
    local.push_str(&git(repo, &["ls-files", "--others", "--exclude-standard"])?);
    let overlap: Vec<&str> = local.lines().filter(|p| changed.contains(*p)).collect();
    if !overlap.is_empty() {
        return Err(refuse(format!(
            "the main checkout has uncommitted changes to files this merge changes: {}. \
             Ask the user to commit or stash them, then run self.merge again",
            overlap.join(", ")
        )));
    }
    Ok(())
}

/// A path a model wrote: `~` is the home directory, relative paths are
/// relative to `base`.
pub fn expand_path(path: &str, base: &Path) -> PathBuf {
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    match path.strip_prefix("~") {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => match home() {
            Some(h) => h.join(rest.trim_start_matches('/')),
            None => PathBuf::from(path),
        },
        _ if Path::new(path).is_absolute() => PathBuf::from(path),
        _ => base.join(path),
    }
}

/// `wt` must be a worktree of `repo` (not the main checkout) with a clean
/// tree; returns its top directory and HEAD commit.
pub fn worktree_head(repo: &Path, wt: &Path) -> Result<(PathBuf, String), String> {
    let git = |dir: &Path, args: &[&str]| git(dir, args).map_err(|Refusal(m)| m);
    let top = PathBuf::from(git(wt, &["rev-parse", "--show-toplevel"])?);
    let common = PathBuf::from(git(
        wt,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?);
    let repo_common = PathBuf::from(git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?);
    if common.canonicalize().ok() != repo_common.canonicalize().ok() {
        return Err(format!(
            "{} is not a worktree of {}",
            wt.display(),
            repo.display()
        ));
    }
    if top.canonicalize().ok() == repo.canonicalize().ok() {
        return Err(String::from(
            "work in a worktree (agent.run with worktree=true), not the main checkout",
        ));
    }
    if !git(&top, &["status", "--porcelain"])?.is_empty() {
        return Err(String::from(
            "the worktree has uncommitted changes; commit them first",
        ));
    }
    let commit = git(&top, &["rev-parse", "HEAD"])?;
    Ok((top, commit))
}

/// The outcome of building and gating one commit.
pub struct Judged {
    /// What the tool (or `pdh upgrade`) reports.
    pub output: Value,
    /// Set when the build was evaluated (even if blocked).
    pub gate: Option<crate::eval::GateReport>,
    pub binary_hash: Option<String>,
    /// Set when the gate passed.
    pub pass: Option<Pass>,
}

/// Copies the configured clients built next to `built` beside `keep`, so the
/// kept build's `pdh gui` starts its own GUI. A client that was not built
/// (a build command without it) is skipped.
fn keep_clients(config: &Config, built: &Path, keep: &Path) {
    for client in &config.clients {
        let from = built.with_file_name(client);
        if from.is_file() {
            let to = keep.with_file_name(client);
            if let Err(error) = std::fs::copy(&from, &to) {
                tracing::warn!(%error, client, "selfhost: could not keep a client binary");
            }
        }
    }
}

/// Builds `wt` (at `commit`), keeps the binary under `<home>/builds/`,
/// runs that build's `eval run --json` against the configured (trusted)
/// suite and gates it against the suite's baseline and thresholds.
pub async fn judge(
    config: &Config,
    wt: &Path,
    commit: &str,
    sink: Sink<'_>,
) -> Result<Judged, String> {
    let short = &commit[..commit.len().min(12)];
    let failed = |output: Value| Judged {
        output,
        gate: None,
        binary_hash: None,
        pass: None,
    };
    sweep(config, sink).await;
    for command in &config.build {
        let r = run(
            command,
            wt,
            &config.cargo_env(wt),
            config.build_timeout,
            sink,
        )
        .await;
        if !r.ok {
            return Ok(failed(
                json!({ "passed": false, "commit": commit, "stage": "build", "command": command.join(" "), "output": tail(&r.output, 4000) }),
            ));
        }
    }
    let built = config.target_dir.join(&config.binary);
    // Keep this build: later builds must not change what was judged.
    let keep = config.home.join("builds").join(short).join("pdh");
    if let Some(dir) = keep.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::copy(&built, &keep).map_err(|e| format!("{}: {e}", built.display()))?;
    keep_clients(config, &built, &keep);
    let hash = crate::eval::file_hash(&keep).ok_or("cannot hash the build")?;
    let out_file = keep.with_file_name("eval.json");
    let _ = std::fs::remove_file(&out_file);
    let r = run(
        &[
            keep.display().to_string(),
            "eval".into(),
            "run".into(),
            "--suite".into(),
            config.evals.display().to_string(),
            "--dist".into(),
            config
                .candidate_dist
                .as_ref()
                .map_or_else(|| config.dist.clone(), |d| wt.join(d))
                .display()
                .to_string(),
            "--json".into(),
            "--no-gate".into(),
            "--out".into(),
            out_file.display().to_string(),
        ],
        &config.repo,
        &[],
        config.build_timeout,
        sink,
    )
    .await;
    let report = match (r.ok, crate::eval::Report::read(&out_file)) {
        (true, Ok(report)) => report,
        (_, report) => {
            return Ok(failed(
                json!({ "passed": false, "commit": commit, "stage": "eval",
                "error": report.err().map(|e| e.to_string()), "output": tail(&r.output, 4000) }),
            ));
        }
    };
    if report.binary_hash.as_deref() != Some(hash.as_str()) {
        return Err("the eval report is not from the build being judged".into());
    }
    // Trusted thresholds and baseline: the configured suite, never the worktree's.
    let gate_config = crate::eval::GateConfig::read(&config.evals.join("gate.toml"))
        .map_err(|e| e.to_string())?;
    let baseline = crate::eval::Report::read(&config.evals.join("baseline.json"))
        .map_err(|e| e.to_string())?;
    let g = crate::eval::gate(&report, &baseline, gate_config.for_mode(&report.mode));
    let mut gate_json = serde_json::to_value(&g).map_err(|e| e.to_string())?;
    gate_json["binary_hash"] = json!(hash);
    gate_json["commit"] = json!(commit);
    let output = json!({ "passed": g.passed, "commit": commit, "binary": keep, "summary": g.summary(),
                         "scores": report.table(Some(&baseline)) });
    let pass = g.passed.then(|| Pass {
        binary: keep.clone(),
        binary_hash: hash.clone(),
        gate: gate_json,
    });
    Ok(Judged {
        output,
        gate: Some(g),
        binary_hash: Some(hash),
        pass,
    })
}

/// Runs the `sweep` commands in the repo; their output streams like the
/// rest, and a failure is shown but does not stop the check or build.
async fn sweep(config: &Config, sink: Sink<'_>) {
    for command in &config.sweep {
        let r = run(command, &config.repo, &[], Duration::from_secs(600), sink).await;
        if !r.ok {
            sink(
                "stderr",
                &format!("sweep failed (continuing): {}\n", tail(&r.output, 400)),
            );
        }
    }
}

/// Runs the configured test commands in `wt`; stops at the first failure.
pub async fn run_tests(config: &Config, wt: &Path, sink: Sink<'_>) -> (bool, Vec<Value>) {
    sweep(config, sink).await;
    let mut outputs = Vec::new();
    for command in &config.test {
        let r = run(command, wt, &config.test_env(wt), config.test_timeout, sink).await;
        outputs.push(json!({ "command": command.join(" "), "passed": r.ok, "output": tail(&r.output, 4000) }));
        if !r.ok {
            return (false, outputs);
        }
    }
    (true, outputs)
}

fn specs() -> Value {
    let wt = json!({ "type": "object", "properties": { "worktree": { "type": "string", "description": "the worktree path agent.run returned (workspace); default: this session's most recent agent.run worktree" } } });
    json!([
        { "name": "self.check", "description": "Run PDH's tests in a worktree (its HEAD, committed). Returns pass/fail and the end of each command's output.", "input_schema": wt },
        { "name": "self.eval", "description": "Build the worktree's HEAD and run the eval suite with that build against the trusted baseline (the eval gate). A pass is required before self.merge or self.upgrade.", "input_schema": wt },
        { "name": "self.merge", "description": "Fast-forward the main checkout's branch to the worktree's HEAD. Uncommitted work in the main checkout is kept unless it touches the same files. Needs a passing self.eval for that commit; a human must approve.", "input_schema": wt, "requires_approval": true },
        { "name": "self.upgrade", "description": "Hand the running daemon over to the worktree's evaluated build when this turn ends; every session, this one included, resumes there with its history. Needs a passing self.eval; a human must approve.", "input_schema": wt, "requires_approval": true },
    ])
}

impl ServiceObj for Service {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "specs" => Ok(specs()),
                "invoke" => {
                    let input = &args["input"];
                    let cause = args["cause"].as_u64();
                    let call_id = args["call_id"].as_str().unwrap_or_default();
                    let outcome = match args["name"].as_str().unwrap_or_default() {
                        "self.check" => self.check(input, call_id, cause).await,
                        "self.eval" => self.eval(input, call_id, cause).await,
                        "self.merge" => self.merge(input, cause),
                        "self.upgrade" => self.upgrade(input, cause),
                        other => Err(refuse(format!("unknown tool {other}"))),
                    };
                    Ok(json!({ "result": match outcome {
                        Ok(output) => json!({ "status": "ok", "output": output }),
                        Err(Refusal(message)) => json!({ "status": "error", "message": message }),
                    } }))
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, script: &str) {
        let ok = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "{script}");
    }

    /// A repo with files a, b, c on main and a worktree branch that changes a.
    fn repo_with_branch() -> (tempfile::TempDir, PathBuf, String) {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap_or_else(|e| panic!("{e}"));
        sh(
            &repo,
            "git init -q -b main && echo a>a && echo b>b && echo c>c && git add . && git commit -qm init",
        );
        sh(
            &repo,
            "git worktree add -q -b br ../wt && cd ../wt && echo a2>a && git commit -qam a2",
        );
        let commit = git(&dir.path().join("wt"), &["rev-parse", "HEAD"])
            .unwrap_or_else(|Refusal(m)| panic!("{m}"));
        (dir, repo, commit)
    }

    #[test]
    fn merging_carries_unrelated_local_changes_across() {
        let (_dir, repo, commit) = repo_with_branch();
        sh(&repo, "echo b2>b && echo c2>c && git add c && echo n>new");
        assert!(merge_blocker(&repo, "main", &commit).is_ok());
        git(&repo, &["merge", "--ff-only", "-q", &commit])
            .unwrap_or_else(|Refusal(m)| panic!("{m}"));
        let read = |f: &str| std::fs::read_to_string(repo.join(f)).unwrap_or_default();
        assert_eq!(
            (read("a"), read("b"), read("c")),
            ("a2\n".into(), "b2\n".into(), "c2\n".into())
        );
    }

    #[test]
    fn merging_refuses_local_changes_to_the_same_files_and_a_moved_main() {
        let (_dir, repo, commit) = repo_with_branch();
        sh(&repo, "echo a3>a");
        let Err(Refusal(m)) = merge_blocker(&repo, "main", &commit) else {
            panic!("merged over a")
        };
        assert!(m.contains("files this merge changes: a."), "{m}");
        sh(
            &repo,
            "git checkout -q a && echo b3>b && git commit -qam b3",
        );
        let Err(Refusal(m)) = merge_blocker(&repo, "main", &commit) else {
            panic!("not a fast-forward")
        };
        assert!(
            m.contains("main has moved on: it has 1 commit(s)") && m.contains("git rebase main"),
            "{m}"
        );
    }

    #[test]
    fn judged_builds_keep_their_clients() {
        let dir = tempfile::tempdir().unwrap();
        let (built, keep) = (
            dir.path().join("t/debug/pdh"),
            dir.path().join("builds/abc/pdh"),
        );
        for p in [&built, &keep] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "pdh").unwrap();
        }
        std::fs::write(built.with_file_name("pdh-gui"), "gui").unwrap();
        let config = Config::from_json(&json!({}), dir.path().to_owned());
        assert_eq!(config.clients, ["pdh-tui", "pdh-gui"]);
        keep_clients(&config, &built, &keep);
        assert_eq!(
            std::fs::read_to_string(keep.with_file_name("pdh-gui")).unwrap(),
            "gui"
        );
        // Not built, not kept.
        assert!(!keep.with_file_name("pdh-tui").exists());
    }

    #[test]
    fn model_written_paths_expand_home_and_resolve_against_the_base() {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        assert_eq!(
            expand_path("~/.pdh/worktrees/x", Path::new("/r")),
            home.join(".pdh/worktrees/x")
        );
        assert_eq!(expand_path("~", Path::new("/r")), home);
        assert_eq!(
            expand_path("/abs/x", Path::new("/r")),
            PathBuf::from("/abs/x")
        );
        assert_eq!(
            expand_path("wt/x", Path::new("/r")),
            PathBuf::from("/r/wt/x")
        );
        assert_eq!(
            expand_path("~other/x", Path::new("/r")),
            PathBuf::from("/r/~other/x")
        );
    }

    fn cmd(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    #[tokio::test]
    async fn tests_run_without_the_build_target_dirs() {
        let config = Config::from_json(
            &json!({ "target_dir": "/tmp/pdh-t", "build_dir": "/tmp/pdh-b" }),
            std::env::temp_dir(),
        );
        let print = cmd(
            r#"echo "t=${CARGO_TARGET_DIR-unset} b=${CARGO_BUILD_BUILD_DIR-unset} cgu=${CARGO_PROFILE_DEV_CODEGEN_UNITS-unset}""#,
        );
        let dir = std::env::temp_dir();
        let cgu = crate::subagent::codegen_units_for(&dir);
        let secs = Duration::from_secs(10);
        let build = run(&print, &dir, &config.cargo_env(&dir), secs, &quiet).await;
        assert!(
            build
                .output
                .contains(&format!("t=/tmp/pdh-t b=/tmp/pdh-b cgu={cgu}")),
            "{}",
            build.output
        );
        // Removed even when the daemon itself inherited them; the worktree's
        // codegen-units stays, so tests never reuse another checkout's crates.
        let inherited = Some(OsString::from("/tmp/inherited"));
        let env: Vec<_> = [
            ("CARGO_TARGET_DIR", inherited.clone()),
            ("CARGO_BUILD_BUILD_DIR", inherited),
        ]
        .into_iter()
        .chain(config.test_env(&dir))
        .collect();
        let test = run(&print, &dir, &env, secs, &quiet).await;
        assert!(
            test.output.contains(&format!("t=unset b=unset cgu={cgu}")),
            "{}",
            test.output
        );
    }

    #[tokio::test]
    async fn sweep_runs_in_the_repo_first_and_never_stops_the_tests() {
        let repo = tempfile::TempDir::new().unwrap();
        let wt = tempfile::TempDir::new().unwrap();
        let config = Config::from_json(
            &json!({
                "repo": repo.path(),
                "sweep": [["sh", "-c", "pwd > swept; exit 3"]],
                "test": [["sh", "-c", "echo tested"]],
            }),
            std::env::temp_dir(),
        );
        let seen = Mutex::new(String::new());
        let sink = |_: &'static str, text: &str| seen.lock().unwrap().push_str(text);
        let (passed, results) = run_tests(&config, wt.path(), &sink).await;
        assert!(passed, "{results:?}");
        let swept = std::fs::read_to_string(repo.path().join("swept")).unwrap();
        assert_eq!(
            std::fs::canonicalize(swept.trim()).unwrap(),
            std::fs::canonicalize(repo.path()).unwrap()
        );
        let seen = seen.into_inner().unwrap();
        let (sweep, test) = (
            seen.find("sweep failed").unwrap(),
            seen.find("tested").unwrap(),
        );
        assert!(sweep < test, "{seen}");
        // Off unless configured.
        assert!(
            Config::from_json(&json!({}), std::env::temp_dir())
                .sweep
                .is_empty()
        );
    }

    #[tokio::test]
    async fn run_streams_both_streams_and_keeps_the_output() {
        let seen = Mutex::new(Vec::<(&'static str, String)>::new());
        let sink = |stream: &'static str, text: &str| {
            seen.lock().unwrap().push((stream, text.to_owned()));
        };
        let dir = std::env::temp_dir();
        let r = run(
            &cmd("echo one; echo two >&2; echo three"),
            &dir,
            &[],
            Duration::from_secs(10),
            &sink,
        )
        .await;
        assert!(r.ok);
        for line in ["one\n", "two\n", "three\n"] {
            assert!(r.output.contains(line), "{:?}", r.output);
        }
        let seen = seen.into_inner().unwrap();
        assert_eq!(
            seen[0],
            (
                "stdout",
                "$ sh -c echo one; echo two >&2; echo three\n".to_owned()
            )
        );
        let of = |s: &str| -> Vec<String> {
            seen[1..]
                .iter()
                .filter(|(st, _)| *st == s)
                .map(|(_, t)| t.clone())
                .collect()
        };
        assert_eq!(of("stdout"), ["one\n", "three\n"]);
        assert_eq!(of("stderr"), ["two\n"]);
        assert_eq!(seen.len(), 4);
    }

    #[tokio::test]
    async fn run_times_out_and_keeps_what_was_streamed() {
        let seen = Mutex::new(Vec::<(&'static str, String)>::new());
        let sink = |stream: &'static str, text: &str| {
            seen.lock().unwrap().push((stream, text.to_owned()));
        };
        let command = cmd("echo started; sleep 5");
        let started = std::time::Instant::now();
        let r = run(
            &command,
            &std::env::temp_dir(),
            &[],
            Duration::from_millis(200),
            &sink,
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(4));
        assert!(!r.ok);
        assert_eq!(r.output, "sh -c echo started; sleep 5 timed out after 0s");
        let seen = seen.into_inner().unwrap();
        assert!(
            seen.contains(&("stdout", "started\n".to_owned())),
            "{seen:?}"
        );
    }

    #[tokio::test]
    async fn quiet_sink_and_spawn_errors() {
        let r = run(
            &["/nonexistent/pdh-selfhost-test".to_owned()],
            &std::env::temp_dir(),
            &[],
            Duration::from_secs(5),
            &quiet,
        )
        .await;
        assert!(!r.ok);
        assert!(r.output.starts_with("/nonexistent/pdh-selfhost-test: "));
    }
}
