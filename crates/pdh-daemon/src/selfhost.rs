//! `pdh.selfhost` (Phase 10): the tools a self-improvement agent uses to
//! change PDH safely. Work happens in a git worktree (from `agent.run
//! {worktree: true}`); then:
//!
//! - `self.check {worktree}`: the test commands, in the worktree, scoped
//!   to what the commit changed (since it left the repo's HEAD): the
//!   touched crates and their reverse dependencies, `--workspace` in a test
//!   command becoming `-p a -p b …` ([`scope`]). The root `Cargo.toml`,
//!   `Cargo.lock`, `.config/`, any file outside a workspace crate, any
//!   file inside one that is neither `.rs` nor its own `Cargo.toml` (other
//!   crates may `include_str!` it), or `scope: "workspace"` run everything. The result is recorded by commit
//!   in `$PDH_HOME/selfhost/checks/<commit>.json` (passes and failures
//!   alike, keyed by a hash of the scoped test commands, their environment
//!   and timeout, the sweep, and the toolchain (`rustc -V`, `cargo -V`));
//!   checking the same commit with the same commands again returns that
//!   record (`cached: true`) without running anything, and `fresh: true`
//!   reruns. Uncommitted changes are refused, so they never get a cached
//!   result;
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
//!            target_dir = "../target/selfhost",
//!            binary = "debug/pdh", clients = ["pdh-tui", "pdh-gui"],
//!            sweep = [["just", "sweep"]] }
//! ```
//!
//! `sweep` commands run in `repo` before self.check's tests and self.eval's
//! build: the repo's own `target/` grows with every build there (and
//! `target_dir` with every judged build). A failing sweep is reported,
//! never fatal; each command is cut off after `sweep_timeout_s` (default 600).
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
//! `CARGO_BUILD_BUILD_DIR` = the worktree's own `target/` (or `build_dir`,
//! an explicit override): intermediate artifacts stay in the worktree,
//! already warm from its own builds and seeded with the repo's compiled
//! dependencies when `agent.run` made it (copy-on-write clones, see
//! subagent.rs), while the binaries land in `target_dir`, never over the
//! repo's `target/debug/pdh`.
//!
//! Test commands run with both variables *removed*: tests spawn nested
//! `cargo` on fixture crates, which would inherit them and reuse stale
//! fixture builds from a shared target dir. Worktree tests build into the
//! worktree's own `target/`.
//!
//! Both also remove `CARGO_PROFILE_DEV_CODEGEN_UNITS`: older daemons gave
//! each worktree its own codegen-units to keep it apart in a shared
//! build-dir, and a value inherited from whoever started this daemon must
//! not reach worktree builds or tests. Worktrees have private targets now;
//! legacy worktrees still get theirs from their own `.cargo/config.toml`.
//!
//! Invariant: two checkouts never share or overwrite each other's
//! artifacts. Each worktree writes only to its own `target/` (its seed is
//! a copy-on-write clone, so writes never reach the repo's files), and
//! self.eval's final binaries go to `target_dir`.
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

mod scope;
pub use scope::{
    Graph, Member, Scope, apply_scope, changed_files, scope_for, workspace_graph, workspace_wide,
};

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
    /// Cargo's `build-dir` for worktree builds, an explicit override
    /// (default each worktree's own `target/`).
    pub build_dir: Option<PathBuf>,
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
    /// How long each `sweep` command may run before it is cut off (the
    /// check or build goes on either way).
    pub sweep_timeout: Duration,
}

impl Config {
    /// Where builds of the worktree `wt` put their artifacts: binaries in
    /// `target_dir`, intermediates in the worktree's own `target/` (or
    /// `build_dir`), never in another checkout's. An inherited
    /// codegen-units is removed (see the module docs).
    fn cargo_env(&self, wt: &Path) -> Vec<(&'static str, Option<OsString>)> {
        let build_dir = self.build_dir.clone().unwrap_or_else(|| wt.join("target"));
        vec![
            ("CARGO_TARGET_DIR", Some(self.target_dir.clone().into())),
            ("CARGO_BUILD_BUILD_DIR", Some(build_dir.into())),
            ("CARGO_PROFILE_DEV_CODEGEN_UNITS", None),
        ]
    }

    /// Test commands: the target and build dirs removed, so nested `cargo`
    /// runs on fixture crates get their own target dirs, and an inherited
    /// codegen-units removed too (see the module docs).
    fn test_env() -> Vec<(&'static str, Option<OsString>)> {
        vec![
            ("CARGO_TARGET_DIR", None),
            ("CARGO_BUILD_BUILD_DIR", None),
            ("CARGO_PROFILE_DEV_CODEGEN_UNITS", None),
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
            build_dir: config["build_dir"].as_str().map(PathBuf::from),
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
            sweep_timeout: Duration::from_secs(config["sweep_timeout_s"].as_u64().unwrap_or(600)),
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
    /// Why the factory's review (ADR 0026) stops a merge of this commit,
    /// when it does.
    pub blocked: Option<String>,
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
                .provides(svc("tool@1"))
                .optionally(svc("sessions@1")),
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
                reviews: Mutex::new(BTreeMap::new()),
                merged: Mutex::new(BTreeMap::new()),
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
    /// Reviews that paused at max_steps, by commit: the next self.eval of
    /// that commit takes the review up again (as a task's Check does).
    reviews: Mutex<BTreeMap<String, Value>>,
    /// Worktrees whose commit self.merge merged, by path (as given and as
    /// git named it): the task list removes a merged worktree, and a later
    /// self.upgrade of it uses the recorded commit.
    merged: Mutex<BTreeMap<PathBuf, String>>,
    /// This session's most recent agent.run worktree.
    latest: Arc<Mutex<Option<PathBuf>>>,
}

/// A tool failure the model sees (not a service error).
struct Refusal(String);

type Outcome = Result<Value, Refusal>;

fn refuse(msg: impl Into<String>) -> Refusal {
    Refusal(msg.into())
}

pub use crate::runner::{Sink, quiet};
use crate::runner::{run, tail};

fn git(dir: &Path, args: &[&str]) -> Result<String, Refusal> {
    crate::git::git(dir, args).map_err(Refusal)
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
                "self.* tools need a self-improvement agent (hard per-task and per-day budgets): switch with /agent self-improve",
            ))
        }
    }

    /// A worktree of the configured repo, with a clean tree; its HEAD.
    fn worktree(&self, input: &Value) -> Result<(PathBuf, String), Refusal> {
        let wt = self.worktree_path(input)?;
        worktree_head(&self.config.repo, &wt).map_err(refuse)
    }

    /// The worktree path the input names (or the latest agent.run one).
    fn worktree_path(&self, input: &Value) -> Result<PathBuf, Refusal> {
        Ok(match input["worktree"].as_str().filter(|w| !w.trim().is_empty()) {
            Some(w) => expand_path(w.trim(), &self.config.repo),
            None => self
                .latest
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .ok_or_else(|| {
                    refuse("needs `worktree` (the path agent.run returned); no agent.run worktree in this session yet")
                })?,
        })
    }

    async fn check(&self, input: &Value, call_id: &str, cause: Option<u64>) -> Outcome {
        self.check_agent()?;
        let (wt, commit) = self.worktree(input)?;
        let seq = AtomicU64::new(0);
        let sink =
            |stream: &'static str, text: &str| self.output(call_id, cause, &seq, stream, text);
        let options = CheckOptions::from_input(input);
        Ok(checked(&self.config, &wt, &commit, &options, &sink).await)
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
        let mut output = judged.output;
        if let Some(mut pass) = judged.pass {
            // The factory's review (ADR 0026), once the gate passed: its
            // verdict is in front of the human before self.merge asks.
            if let Some(verdict) = self.review(&wt, &commit, cause).await? {
                pass.blocked = verdict["blocked"].as_str().map(str::to_owned);
                output["review"] = verdict;
            }
            self.passes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(commit, pass);
        }
        Ok(output)
    }

    /// The factory's review of `commit`, when the factory is on (the
    /// `sessions@1` service is there) and the repo's `.pdh/project.toml` has
    /// a `[review]`: `{verdict, findings, session, blocked?}`.
    async fn review(
        &self,
        wt: &Path,
        commit: &str,
        cause: Option<u64>,
    ) -> Result<Option<Value>, Refusal> {
        let repo = &self.config.repo;
        let Some(review) = crate::project::Project::load(repo)
            .map_err(refuse)?
            .and_then(|p| p.review)
        else {
            return Ok(None);
        };
        let Some(sessions) = self.ctx.inject(&svc("sessions@1")).ok().flatten() else {
            // Said, so a skipped review is never a surprise.
            return Ok(Some(json!({ "skipped":
                "review skipped: the repo has a [review] but the factory patch is off (/patch factory)" })));
        };
        let base = git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
        let log = git(
            repo,
            &["log", "--format=%s%n%b", &format!("{base}..{commit}")],
        )?;
        let title = log
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("this change")
            .to_owned();
        let of = crate::project::ReviewOf {
            repo,
            worktree: wt,
            base: &base,
            head: commit,
            title: &title,
            summary: &log,
        };
        let earlier = self
            .reviews
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(commit);
        let mut verdict = crate::project::review_or_resume(
            sessions.as_ref(),
            &of,
            &review,
            earlier.as_ref(),
            Some(&json!(commit)),
            &|_| {},
        )
        .await
        .map_err(refuse)?;
        if verdict["paused"] == true {
            let mut paused = verdict.clone();
            paused["commit"] = json!(commit);
            self.reviews
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(commit.to_owned(), paused);
        }
        if let Some(why) = crate::project::blocked_by(&review, &verdict) {
            verdict["blocked"] = json!(why);
        }
        self.emit(
            "selfhost.review",
            json!({ "commit": commit, "verdict": verdict["verdict"], "findings": verdict["findings"],
                    "session": verdict["session"], "blocked": verdict["blocked"] }),
            cause,
        );
        Ok(Some(verdict))
    }

    /// The recorded pass for the worktree's HEAD, still matching its binary.
    fn pass_for(
        &self,
        input: &Value,
        action: &str,
        cause: Option<u64>,
    ) -> Result<(PathBuf, String, Pass), Refusal> {
        let wt = self.worktree_path(input)?;
        let (wt, commit) = {
            let merged = self.merged.lock().unwrap_or_else(PoisonError::into_inner);
            resolve_worktree(&self.config.repo, &wt, &merged, action)?
        };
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
        if let Some(why) = &pass.blocked {
            self.emit(
                "selfhost.refused",
                json!({ "action": action, "commit": commit, "reason": why }),
                cause,
            );
            return Err(refuse(format!(
                "{action}: {why}. Fix it in the worktree, then self.check and self.eval again"
            )));
        }
        Ok((wt, commit, pass))
    }

    fn merge(&self, input: &Value, cause: Option<u64>) -> Outcome {
        self.check_agent()?;
        let given = self.worktree_path(input)?;
        let (wt, commit, _) = self.pass_for(input, "self.merge", cause)?;
        let repo = &self.config.repo;
        let into = git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
        merge_blocker(repo, &into, &commit)?;
        let before = git(repo, &["rev-parse", "HEAD"])?;
        git(repo, &["merge", "--ff-only", "-q", &commit])?;
        // The task list removes the worktree once it sees the merge; a
        // self.upgrade of it afterwards goes by this record.
        let mut merged = self.merged.lock().unwrap_or_else(PoisonError::into_inner);
        merged.insert(given, commit.clone());
        merged.insert(wt, commit.clone());
        drop(merged);
        self.emit(
            "selfhost.merged",
            json!({ "commit": commit, "into": into }),
            cause,
        );
        // The repo's [[deploy]] steps the merge touched, in the background.
        // They run in this self-host service's scope: disposing it (the
        // session ends, a refresh, a daemon handover) cancels a running
        // step, and no `project.deploy.finished` is logged for it.
        let deploying = crate::project::spawn_deploy(
            &self.ctx,
            repo.clone(),
            before,
            commit.clone(),
            json!({ "self.merge": commit }),
            |_| {},
        );
        Ok(json!({ "merged": commit, "into": into, "deploy": deploying }))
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

/// The worktree `wt` and its HEAD, as [`worktree_head`] finds them. Only
/// when the worktree directory is gone (the task list removed it after
/// self.merge) and `merged` has a commit for `wt` is that commit used,
/// except for self.merge, which has nothing left to merge. A worktree that
/// still exists (dirty, say) always gets [`worktree_head`]'s error.
fn resolve_worktree(
    repo: &Path,
    wt: &Path,
    merged: &BTreeMap<PathBuf, String>,
    action: &str,
) -> Result<(PathBuf, String), Refusal> {
    let error = match worktree_head(repo, wt) {
        Ok(found) => return Ok(found),
        Err(error) => error,
    };
    if wt.exists() {
        return Err(refuse(error));
    }
    match merged.get(wt) {
        Some(commit) if action == "self.merge" => Err(refuse(format!(
            "{} was already merged (commit {commit}) and its worktree removed; \
             nothing left to merge (self.upgrade still works)",
            wt.display()
        ))),
        Some(commit) => Ok((wt.to_path_buf(), commit.clone())),
        None => Err(refuse(error)),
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
    let overlap = crate::git::local_overlap(repo, &changed).map_err(Refusal)?;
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

pub use crate::git::worktree_head;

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
        blocked: None,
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
        let r = run(command, &config.repo, &[], config.sweep_timeout, sink).await;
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
    run_commands(config, wt, &config.test, sink).await
}

/// Runs the sweep, then `commands` in `wt`; stops at the first failure.
async fn run_commands(
    config: &Config,
    wt: &Path,
    commands: &[Vec<String>],
    sink: Sink<'_>,
) -> (bool, Vec<Value>) {
    sweep(config, sink).await;
    let mut outputs = Vec::new();
    for command in commands {
        let r = run(command, wt, &Config::test_env(), config.test_timeout, sink).await;
        outputs.push(json!({ "command": command.join(" "), "passed": r.ok, "output": tail(&r.output, 4000) }));
        if !r.ok {
            return (false, outputs);
        }
    }
    (true, outputs)
}

/// What a `self.check` call asks for.
#[derive(Debug, Clone, Default)]
pub struct CheckOptions {
    /// Run even when a result for this commit and these commands is recorded.
    pub fresh: bool,
    /// Run every test command as configured, never scoped to what changed.
    pub workspace: bool,
}

impl CheckOptions {
    fn from_input(input: &Value) -> Self {
        Self {
            fresh: input["fresh"].as_bool().unwrap_or(false),
            workspace: input["scope"] == "workspace",
        }
    }
}

/// What checking `commit` in `wt` covers (see [`scope`]); the workspace
/// when the change cannot be scoped.
async fn resolve_scope(config: &Config, wt: &Path, commit: &str, options: &CheckOptions) -> Scope {
    if options.workspace {
        return Scope::Workspace {
            reason: "scope: workspace was asked for".into(),
        };
    }
    let (repo, wt, commit) = (config.repo.clone(), wt.to_path_buf(), commit.to_owned());
    tokio::task::spawn_blocking(move || scope_of(&repo, &wt, &commit))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .unwrap_or_else(|e| Scope::Workspace {
            reason: format!("could not scope the change: {e}"),
        })
}

/// What `commit` in `wt` (a worktree of `repo`) needs tested: the whole
/// workspace for a workspace-wide change (without asking cargo), otherwise
/// [`scope_for`] over the worktree's real workspace graph.
fn scope_of(repo: &Path, wt: &Path, commit: &str) -> Result<Scope, String> {
    let changed = changed_files(repo, wt, commit)?;
    if let Some(reason) = workspace_wide(&changed) {
        return Ok(Scope::Workspace { reason });
    }
    Ok(scope_for(&changed, &workspace_graph(wt)?))
}

/// Where the result of checking `commit` is recorded.
fn check_record(config: &Config, commit: &str) -> PathBuf {
    config
        .home
        .join("selfhost")
        .join("checks")
        .join(format!("{commit}.json"))
}

/// What a recorded check depends on besides the commit: the sweep, the
/// test commands that run, their environment and their timeout, and the
/// toolchain (`rustc -V` and `cargo -V` in `wt`; empty when they fail).
fn check_key(config: &Config, wt: &Path, commands: &[Vec<String>]) -> String {
    let version = |tool: &str| {
        std::process::Command::new(tool)
            .arg("-V")
            .current_dir(wt)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default()
    };
    let env: Vec<(&str, Option<String>)> = Config::test_env()
        .into_iter()
        .map(|(k, v)| (k, v.map(|v| v.to_string_lossy().into_owned())))
        .collect();
    let what = json!({ "sweep": config.sweep, "test": commands, "env": env,
                       "timeout_s": config.test_timeout.as_secs(),
                       "sweep_timeout_s": config.sweep_timeout.as_secs(),
                       "rustc": version("rustc"), "cargo": version("cargo") });
    blake3::hash(what.to_string().as_bytes())
        .to_hex()
        .to_string()
}

/// `self.check` without the kernel: refuses a dirty or foreign worktree
/// (so uncommitted changes never get a cached result), then [`checked`].
pub async fn self_check(
    config: &Config,
    wt: &Path,
    options: &CheckOptions,
    sink: Sink<'_>,
) -> Result<Value, String> {
    let (wt, commit) = worktree_head(&config.repo, wt)?;
    Ok(checked(config, &wt, &commit, options, sink).await)
}

/// Checks the clean worktree `wt` at `commit`: the recorded result when
/// there is one for this commit and these commands (and `fresh` is off),
/// otherwise runs the tests and records the result, pass or fail.
pub async fn checked(
    config: &Config,
    wt: &Path,
    commit: &str,
    options: &CheckOptions,
    sink: Sink<'_>,
) -> Value {
    let scope = resolve_scope(config, wt, commit, options).await;
    let commands = apply_scope(&config.test, &scope);
    let key = check_key(config, wt, &commands);
    let record = check_record(config, commit);
    if !options.fresh
        && let Ok(text) = std::fs::read_to_string(&record)
        && let Ok(old) = serde_json::from_str::<Value>(&text)
        && old["commit"] == commit
        && old["key"] == key.as_str()
    {
        let ran_at = old["ran_at"].as_str().unwrap_or("an earlier check");
        let note = format!(
            "{} for {commit} recorded at {ran_at}; fresh: true reruns",
            if old["passed"] == true {
                "passed"
            } else {
                "failed"
            }
        );
        sink("stdout", &format!("{note}\n"));
        return json!({ "passed": old["passed"], "commit": commit, "results": old["results"],
                       "scope": scope.to_json(), "cached": true, "note": note });
    }
    let (passed, results) = run_commands(config, wt, &commands, sink).await;
    let entry = json!({ "commit": commit, "key": key, "passed": passed, "results": results,
                        "scope": scope.to_json(),
                        "ran_at": chrono::Utc::now().to_rfc3339() });
    // Written beside it and renamed into place, so a reader never sees a
    // half-written record.
    let tmp = record.with_file_name(format!("{commit}.json.tmp"));
    let written = record
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&tmp, entry.to_string()))
        .and_then(|()| std::fs::rename(&tmp, &record));
    if let Err(error) = written {
        tracing::warn!(%error, record = %record.display(), "selfhost: could not record a check");
    }
    json!({ "passed": passed, "commit": commit, "results": results, "scope": scope.to_json(),
            "cached": false })
}

fn specs() -> Value {
    let wt = json!({ "type": "object", "properties": { "worktree": { "type": "string", "description": "the worktree path agent.run returned (workspace); default: this session's most recent agent.run worktree" } } });
    let check = json!({ "type": "object", "properties": {
        "worktree": wt["properties"]["worktree"],
        "fresh": { "type": "boolean", "default": false, "description": "rerun even when this commit's result is recorded" },
        "scope": { "type": "string", "enum": ["changed", "workspace"], "default": "changed", "description": "changed: the crates the commit touches and their reverse dependencies (workspace-wide files run everything); workspace: every test" },
    } });
    json!([
        { "name": "self.check", "description": "Run PDH's tests in a worktree (its HEAD, committed). Returns pass/fail, the scope and the end of each command's output. self.check is cached and scoped: it tests the crates the commit changed and their reverse dependencies, and reuses the recorded result for the same commit; fresh: true reruns, scope: \"workspace\" runs everything.", "input_schema": check },
        { "name": "self.eval", "description": "Build the worktree's HEAD and run the eval suite with that build against the trusted baseline (the eval gate). A pass is required before self.merge or self.upgrade.", "input_schema": wt },
        { "name": "self.merge", "description": "Fast-forward the main checkout's branch to the worktree's HEAD. Uncommitted work in the main checkout is kept unless it touches the same files. Needs a passing self.eval for that commit; a human must approve. Afterwards the repo's .pdh/project.toml [[deploy]] steps the merge touched run in the main checkout in the background (`deploy` says which).", "input_schema": wt, "requires_approval": true },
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

    /// A real two-crate workspace (b depends on a): a change to b tests b,
    /// a change to a tests a and b.
    #[test]
    fn scope_of_uses_the_real_workspace_graph() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap_or_else(|e| panic!("{e}"));
        sh(
            &repo,
            "mkdir -p crates/a/src crates/b/src && touch crates/a/src/lib.rs crates/b/src/lib.rs \
             && printf '[workspace]\\nmembers = [\"crates/a\", \"crates/b\"]\\nresolver = \"2\"\\n' > Cargo.toml \
             && printf '[package]\\nname = \"a\"\\nversion = \"0.1.0\"\\nedition = \"2021\"\\n' > crates/a/Cargo.toml \
             && printf '[package]\\nname = \"b\"\\nversion = \"0.1.0\"\\nedition = \"2021\"\\n[dependencies]\\na = { path = \"../a\" }\\n' > crates/b/Cargo.toml \
             && cargo generate-lockfile --offline -q \
             && git init -q -b main && git add . && git commit -qm init && git worktree add -q -b work ../wt",
        );
        let wt = dir.path().join("wt");
        let head = |wt: &Path| {
            crate::git::git(wt, &["rev-parse", "HEAD"])
                .unwrap_or_else(|e| panic!("{e}"))
                .trim()
                .to_owned()
        };
        let crates = |scope: Scope| match scope {
            Scope::Crates { crates, .. } => crates,
            other => panic!("{other:?}"),
        };
        // The lock file is committed: cargo metadata runs `--locked`.
        sh(
            &wt,
            "echo '// b' > crates/b/src/lib.rs && git add crates/b && git commit -qm b",
        );
        let scope = scope_of(&repo, &wt, &head(&wt)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(crates(scope), ["b"]);
        sh(
            &wt,
            "echo '// a' > crates/a/src/lib.rs && git add crates/a && git commit -qm a",
        );
        let scope = scope_of(&repo, &wt, &head(&wt)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(crates(scope), ["a", "b"]);
    }

    #[test]
    fn check_options_read_fresh_and_scope() {
        let o = CheckOptions::from_input(&json!({}));
        assert!(!o.fresh && !o.workspace);
        let o = CheckOptions::from_input(&json!({ "fresh": true, "scope": "workspace" }));
        assert!(o.fresh && o.workspace);
        let o = CheckOptions::from_input(&json!({ "scope": "changed" }));
        assert!(!o.workspace);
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
        let print = cmd(
            r#"echo "t=${CARGO_TARGET_DIR-unset} b=${CARGO_BUILD_BUILD_DIR-unset} cgu=${CARGO_PROFILE_DEV_CODEGEN_UNITS-unset}""#,
        );
        let dir = std::env::temp_dir();
        let secs = Duration::from_secs(10);
        // What the daemon may have inherited from whoever started it (or,
        // here, from the test runner): set first, so every assertion holds
        // whatever the outer environment is.
        let inherited = Some(OsString::from("/tmp/inherited"));
        let outer = [
            ("CARGO_TARGET_DIR", inherited.clone()),
            ("CARGO_BUILD_BUILD_DIR", inherited),
            (
                "CARGO_PROFILE_DEV_CODEGEN_UNITS",
                Some(OsString::from("853")),
            ),
        ];
        let with_outer = |env: Vec<(&'static str, Option<OsString>)>| -> Vec<_> {
            outer.iter().cloned().chain(env).collect()
        };
        // By default a build's intermediates go to the worktree's own
        // target/, its binaries to target_dir; codegen-units is removed.
        let wt = Path::new("/tmp/pdh-wt");
        let config = Config::from_json(&json!({ "target_dir": "/tmp/pdh-t" }), dir.clone());
        assert_eq!(config.build_dir, None);
        let build = run(
            &print,
            &dir,
            &with_outer(config.cargo_env(wt)),
            secs,
            &quiet,
        )
        .await;
        assert!(
            build
                .output
                .contains("t=/tmp/pdh-t b=/tmp/pdh-wt/target cgu=unset"),
            "{}",
            build.output
        );
        // An explicit build_dir overrides it.
        let config = Config::from_json(
            &json!({ "target_dir": "/tmp/pdh-t", "build_dir": "/tmp/pdh-b" }),
            dir.clone(),
        );
        let build = run(
            &print,
            &dir,
            &with_outer(config.cargo_env(wt)),
            secs,
            &quiet,
        )
        .await;
        assert!(
            build.output.contains("t=/tmp/pdh-t b=/tmp/pdh-b cgu=unset"),
            "{}",
            build.output
        );
        // Tests: all three removed.
        let env = with_outer(Config::test_env());
        let test = run(&print, &dir, &env, secs, &quiet).await;
        assert!(
            test.output.contains("t=unset b=unset cgu=unset"),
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
    async fn a_slow_sweep_is_cut_off_and_the_tests_still_run() {
        let repo = tempfile::TempDir::new().unwrap();
        let wt = tempfile::TempDir::new().unwrap();
        let config = Config::from_json(
            &json!({
                "repo": repo.path(),
                "sweep": [["sleep", "30"]],
                "sweep_timeout_s": 1,
                "test": [["sh", "-c", "echo tested"]],
            }),
            std::env::temp_dir(),
        );
        assert_eq!(config.sweep_timeout, Duration::from_secs(1));
        let seen = Mutex::new(String::new());
        let sink = |_: &'static str, text: &str| seen.lock().unwrap().push_str(text);
        let started = std::time::Instant::now();
        let (passed, results) = run_tests(&config, wt.path(), &sink).await;
        assert!(passed, "{results:?}");
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
        let seen = seen.into_inner().unwrap();
        assert!(
            seen.contains("sweep failed") && seen.contains("timed out after 1s"),
            "{seen}"
        );
        assert!(
            seen.find("timed out").unwrap() < seen.find("tested").unwrap(),
            "{seen}"
        );
        // Ten minutes unless configured.
        assert_eq!(
            Config::from_json(&json!({}), std::env::temp_dir()).sweep_timeout,
            Duration::from_secs(600)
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
    async fn run_times_out_and_kills_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("sleep.pid");
        let script = format!("sleep 30 & echo $! > '{}'; wait", pidfile.display());
        let r = run(
            &cmd(&script),
            dir.path(),
            &[],
            Duration::from_millis(500),
            &quiet,
        )
        .await;
        assert!(!r.ok);
        let pid = std::fs::read_to_string(&pidfile).unwrap();
        let alive = || {
            std::process::Command::new("kill")
                .args(["-0", pid.trim()])
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while alive() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive(), "the background sleep outlived the timeout");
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

    /// A repo and a worktree of it, on a branch with one commit.
    fn repo_and_worktree() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "git init -q -b main && echo a > a && git add a && git commit -qm init \
             && git worktree add -q -b work ../wt",
        );
        let wt = dir.path().join("wt");
        (dir, repo, wt)
    }

    #[test]
    fn upgrade_after_merge_resolves_the_recorded_commit_when_the_worktree_is_gone() {
        let (_dir, repo, wt) = repo_and_worktree();
        sh(&wt, "echo b > b && git add b && git commit -qm b");
        let mut merged = BTreeMap::new();
        let Ok((top, commit)) = resolve_worktree(&repo, &wt, &merged, "self.upgrade") else {
            panic!("a live worktree resolves")
        };
        // What self.merge records: the path as given and as git named it.
        merged.insert(wt.clone(), commit.clone());
        merged.insert(top, commit.clone());
        sh(
            &repo,
            &format!("git worktree remove --force {}", wt.display()),
        );
        assert!(!wt.exists());
        let Ok((_, got)) = resolve_worktree(&repo, &wt, &merged, "self.upgrade") else {
            panic!("the recorded commit")
        };
        assert_eq!(got, commit);
        let Err(Refusal(m)) = resolve_worktree(&repo, &wt, &merged, "self.merge") else {
            panic!("merged twice")
        };
        assert!(m.contains("already merged"), "{m}");
        // Never merged: git's own error.
        let Err(Refusal(m)) = resolve_worktree(&repo, &wt, &BTreeMap::new(), "self.upgrade") else {
            panic!("resolved a missing worktree")
        };
        assert!(m.starts_with("git "), "{m}");
    }

    #[test]
    fn a_dirty_worktree_is_refused_even_with_a_recorded_merge() {
        let (_dir, repo, wt) = repo_and_worktree();
        sh(&wt, "echo b > b && git add b && git commit -qm b");
        let Ok((top, commit)) = resolve_worktree(&repo, &wt, &BTreeMap::new(), "self.upgrade")
        else {
            panic!("a live worktree resolves")
        };
        let mut merged = BTreeMap::new();
        merged.insert(wt.clone(), commit.clone());
        merged.insert(top, commit.clone());
        std::fs::write(wt.join("c"), "uncommitted\n").unwrap();
        let Err(Refusal(m)) = resolve_worktree(&repo, &wt, &merged, "self.upgrade") else {
            panic!("a dirty worktree resolved to the recorded commit")
        };
        assert!(m.contains("uncommitted changes"), "{m}");
        assert!(!m.contains(&commit), "{m}");
    }

    fn counting_config(repo: &Path, home: &Path, counter: &Path, tag: &str) -> Config {
        Config::from_json(
            &json!({ "repo": repo,
                     "test": [["sh", "-c", format!("echo {tag} >> '{}'", counter.display())]] }),
            home.to_path_buf(),
        )
    }

    fn runs(counter: &Path) -> usize {
        std::fs::read_to_string(counter).map_or(0, |s| s.lines().count())
    }

    #[tokio::test]
    async fn checks_are_recorded_by_commit_and_reused() {
        let (dir, repo, wt) = repo_and_worktree();
        let home = dir.path().join("home");
        let counter = dir.path().join("counter");
        let config = counting_config(&repo, &home, &counter, "one");
        let options = CheckOptions::default();
        let first = self_check(&config, &wt, &options, &quiet).await.unwrap();
        assert_eq!(first["passed"], true, "{first}");
        assert_eq!(first["cached"], false);
        // Not a cargo workspace, nothing changed: the whole (unscoped) set.
        assert_eq!(first["scope"]["kind"], "workspace", "{first}");
        assert_eq!(runs(&counter), 1);
        let commit = first["commit"].as_str().unwrap().to_owned();
        let record: Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(format!("selfhost/checks/{commit}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(record["commit"], commit.as_str());
        assert!(record["key"].as_str().is_some_and(|k| !k.is_empty()));
        assert!(record["ran_at"].as_str().is_some());

        // Same commit, same commands: served from the record, nothing runs.
        let seen = Mutex::new(String::new());
        let sink = |_: &'static str, text: &str| seen.lock().unwrap().push_str(text);
        let second = self_check(&config, &wt, &options, &sink).await.unwrap();
        assert_eq!(second["cached"], true, "{second}");
        assert_eq!(second["passed"], true);
        assert_eq!(second["results"], first["results"]);
        assert!(
            second["note"]
                .as_str()
                .unwrap()
                .contains("fresh: true reruns")
        );
        assert!(seen.into_inner().unwrap().contains("recorded at"));
        assert_eq!(runs(&counter), 1);

        // fresh: true reruns.
        let fresh = CheckOptions {
            fresh: true,
            ..CheckOptions::default()
        };
        let third = self_check(&config, &wt, &fresh, &quiet).await.unwrap();
        assert_eq!(third["cached"], false);
        assert_eq!(runs(&counter), 2);

        // Different test commands: a miss.
        let other = counting_config(&repo, &home, &counter, "two");
        let fourth = self_check(&other, &wt, &options, &quiet).await.unwrap();
        assert_eq!(fourth["cached"], false);
        assert_eq!(runs(&counter), 3);

        // A dirty tree is refused, never answered from the record.
        std::fs::write(wt.join("a"), "changed").unwrap();
        let dirty = self_check(&other, &wt, &options, &quiet).await;
        assert!(
            dirty.as_ref().is_err_and(|e| e.contains("uncommitted")),
            "{dirty:?}"
        );
        assert_eq!(runs(&counter), 3);

        // A new commit: a miss.
        sh(&wt, "git commit -qam change");
        let fifth = self_check(&other, &wt, &options, &quiet).await.unwrap();
        assert_eq!(fifth["cached"], false);
        assert_ne!(fifth["commit"], first["commit"]);
        assert_eq!(runs(&counter), 4);
    }

    #[tokio::test]
    async fn failures_are_recorded_too() {
        let (dir, repo, wt) = repo_and_worktree();
        let home = dir.path().join("home");
        let counter = dir.path().join("counter");
        let config = Config::from_json(
            &json!({ "repo": repo,
                     "test": [["sh", "-c", format!("echo x >> '{}'; exit 1", counter.display())]] }),
            home,
        );
        let options = CheckOptions::default();
        let first = self_check(&config, &wt, &options, &quiet).await.unwrap();
        assert_eq!(first["passed"], false);
        let second = self_check(&config, &wt, &options, &quiet).await.unwrap();
        assert_eq!(second["passed"], false);
        assert_eq!(second["cached"], true);
        assert!(second["note"].as_str().unwrap().starts_with("failed"));
        assert_eq!(runs(&counter), 1);
    }
}
