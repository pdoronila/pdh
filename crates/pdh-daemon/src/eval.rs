//! `pdh eval`: a fixed suite of tasks on fixture repos plus golden recorded
//! sessions, scored for pass rate, turns, steps, tokens and cost, and
//! compared against a stored baseline by the gate (ADR 0012).
//!
//! ```text
//! evals/
//!   tasks/<name>.toml          [task] fixture, overlay, prompt, check, kind, mock, mock_profile, max_steps
//!                              [task.codemax] plan_mock + Settings → Codemax values (ADR 0029)
//!   checks/                    acceptance scripts and held-out tests (`{evals}` in `check`)
//!   tasks/<name>.mock.json     model-mock script for the deterministic suite
//!   golden/<name>/session.jsonl (+ blobs/, golden.toml: task = "<name>")
//!   baseline.json              scores of the deterministic suite
//!   gate.toml                  thresholds
//! ```
//!
//! Without an agent every task runs on the `mock` profile with its script,
//! so the suite is deterministic and a regression is a real change in PDH
//! (prompt, loop, registry, tools, kernel). With `--agent` it runs on the
//! `coding` profile against real models.
//!
//! A task with `[task.codemax]` runs as a codemax session past planning
//! (auto mode): with the mock, the router's `impl` provider plays the
//! `mock` script and `lead` (the plan and review model) plays `plan_mock`;
//! live, the models are Settings → Codemax's. The table's other keys are
//! Settings → Codemax values (`handback`, `review`, `friction`, ...). The
//! turns the guard queues (reviews, fixes) run after the task's own, as
//! the daemon's queue would run them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::profile::{self, Profile};
use crate::{Approvals, DaemonError, Links, Session, SessionOptions};

fn err(msg: impl Into<String>) -> DaemonError {
    DaemonError::Profile(msg.into())
}

/// One task from `evals/tasks/<name>.toml`.
#[derive(Debug, Clone)]
pub struct Task {
    pub name: String,
    pub fixture: PathBuf,
    /// Copied over the fixture: the few files that make this task's
    /// starting point (a seeded bug) differ from the shared fixture.
    pub overlay: Option<PathBuf>,
    pub prompt: String,
    pub check: Vec<String>,
    pub kind: String,
    /// The model-mock script (responses) for the deterministic suite.
    pub mock: Option<Value>,
    /// The profile (`profiles/test/<name>.toml`) the deterministic suite runs
    /// the task on; `mock` unless the task needs the coding tools. Live runs
    /// always use `coding`.
    pub mock_profile: String,
    pub max_steps: Option<u64>,
    /// Codemax (ADR 0029): Settings → Codemax values, and the plan model's
    /// script for the mock suite.
    pub codemax: Option<CodemaxTask>,
}

#[derive(Debug, Clone)]
pub struct CodemaxTask {
    pub settings: Value,
    pub plan_mock: Option<Value>,
}

/// Turns queued in one eval session (the guard's reviews and fixes) run
/// after the task's turn, at most this many.
const QUEUED_TURNS: usize = 8;

/// A recorded session replayed against recorded tool results.
#[derive(Debug, Clone)]
pub struct Golden {
    pub name: String,
    pub log: PathBuf,
    /// The task whose profile and fixture the replay uses.
    pub task: String,
}

#[derive(Debug, Clone)]
pub struct Suite {
    pub dir: PathBuf,
    /// The checkout the suite belongs to (fixture paths resolve against it).
    pub repo: PathBuf,
    pub tasks: Vec<Task>,
    pub golden: Vec<Golden>,
}

impl Suite {
    /// Loads `dir` (an `evals/` directory; the repo is its parent).
    pub fn load(dir: &Path) -> Result<Self, DaemonError> {
        let dir = std::path::absolute(dir).map_err(|e| err(e.to_string()))?;
        let repo = dir.parent().map(Path::to_owned).unwrap_or_default();
        let mut tasks = Vec::new();
        for path in sorted(&dir.join("tasks"), "toml")? {
            tasks.push(load_task(&path, &repo)?);
        }
        let mut golden = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir.join("golden")) {
            let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            dirs.sort();
            for d in dirs
                .into_iter()
                .filter(|d| d.join("session.jsonl").is_file())
            {
                let name = file_name(&d);
                let meta: toml::Table = std::fs::read_to_string(d.join("golden.toml"))
                    .unwrap_or_default()
                    .parse()
                    .map_err(|e| err(format!("{}/golden.toml: {e}", d.display())))?;
                let task = meta
                    .get("task")
                    .and_then(|t| t.as_str())
                    .unwrap_or(&name)
                    .to_owned();
                golden.push(Golden {
                    name,
                    log: d.join("session.jsonl"),
                    task,
                });
            }
        }
        if tasks.is_empty() {
            return Err(err(format!("no tasks in {}/tasks", dir.display())));
        }
        Ok(Self {
            dir,
            repo,
            tasks,
            golden,
        })
    }

    pub fn task(&self, name: &str) -> Option<&Task> {
        self.tasks.iter().find(|t| t.name == name)
    }
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn sorted(dir: &Path, ext: &str) -> Result<Vec<PathBuf>, DaemonError> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| err(format!("{}: {e}", dir.display())))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == ext))
        .collect();
    out.sort();
    Ok(out)
}

fn load_task(path: &Path, repo: &Path) -> Result<Task, DaemonError> {
    let text =
        std::fs::read_to_string(path).map_err(|e| err(format!("{}: {e}", path.display())))?;
    let table: toml::Table = text
        .parse()
        .map_err(|e| err(format!("{}: {e}", path.display())))?;
    let v = serde_json::to_value(table).map_err(|e| err(e.to_string()))?;
    let t = &v["task"];
    let field = |k: &str| {
        t[k].as_str()
            .map(str::to_owned)
            .ok_or_else(|| err(format!("{}: [task] needs `{k}`", path.display())))
    };
    let name = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let script = |m: &str| -> Result<Value, DaemonError> {
        let file = path.parent().unwrap_or(Path::new(".")).join(m);
        let text =
            std::fs::read_to_string(&file).map_err(|e| err(format!("{}: {e}", file.display())))?;
        let v: Value =
            serde_json::from_str(&text).map_err(|e| err(format!("{}: {e}", file.display())))?;
        Ok(v["responses"].clone())
    };
    let mock = t["mock"].as_str().map(script).transpose()?;
    let codemax = match t["codemax"].as_object() {
        Some(table) => {
            let mut settings = table.clone();
            let plan_mock = settings
                .remove("plan_mock")
                .and_then(|m| m.as_str().map(str::to_owned))
                .map(|m| script(&m))
                .transpose()?;
            Some(CodemaxTask {
                settings: Value::Object(settings),
                plan_mock,
            })
        }
        None => None,
    };
    // `{evals}` is the suite directory, so a check can use scripts and
    // held-out tests the agent never sees in its workspace.
    let evals = path
        .parent()
        .and_then(Path::parent)
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    let check: Vec<String> = t["check"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_str().map(|s| s.replace("{evals}", &evals)))
        .collect();
    if check.is_empty() {
        return Err(err(format!(
            "{}: [task] needs a `check` command",
            path.display()
        )));
    }
    Ok(Task {
        name,
        fixture: repo.join(field("fixture")?),
        overlay: t["overlay"].as_str().map(|o| repo.join(o)),
        prompt: field("prompt")?,
        check,
        kind: t["kind"].as_str().unwrap_or("task").to_owned(),
        mock,
        mock_profile: t["mock_profile"].as_str().unwrap_or("mock").to_owned(),
        max_steps: t["max_steps"].as_u64(),
        codemax,
    })
}

/// Scores for one task.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskScore {
    pub kind: String,
    pub pass: bool,
    pub turns: u64,
    pub steps: u64,
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dollars: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Wall time; reported, never gated.
    #[serde(default)]
    pub millis: u64,
    /// Codemax handbacks (`codemax.escalated`, ADR 0029); kept in the
    /// baseline so a change in when the guard fires shows in its diff.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub handbacks: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Scores for one golden replay.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GoldenScore {
    pub identical: bool,
    pub diverged: u64,
    pub steps: u64,
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A suite run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// `mock` (deterministic) or `live`.
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default = "one")]
    pub repeat: u32,
    pub tasks: BTreeMap<String, TaskScore>,
    #[serde(default)]
    pub golden: BTreeMap<String, GoldenScore>,
    /// The `pdh` binary that ran the suite (blake3), so a gate pass can be
    /// tied to the build it judged. Not part of baselines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<u32>,
}

fn one() -> u32 {
    1
}

impl Report {
    pub fn pass_rate(&self) -> f64 {
        if self.tasks.is_empty() {
            return 0.0;
        }
        self.tasks.values().filter(|t| t.pass).count() as f64 / self.tasks.len() as f64
    }

    /// The report without run-specific fields, as stored in a baseline.
    pub fn baseline(&self) -> Self {
        let mut b = self.clone();
        b.binary_hash = None;
        b.protocol = None;
        for t in b.tasks.values_mut() {
            t.millis = 0;
            t.error = None;
        }
        for g in b.golden.values_mut() {
            g.error = None;
        }
        b
    }

    pub fn read(path: &Path) -> Result<Self, DaemonError> {
        let text =
            std::fs::read_to_string(path).map_err(|e| err(format!("{}: {e}", path.display())))?;
        serde_json::from_str(&text).map_err(|e| err(format!("{}: {e}", path.display())))
    }

    pub fn write(&self, path: &Path) -> Result<(), DaemonError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| err(e.to_string()))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| err(e.to_string()))?;
        std::fs::write(path, text + "\n").map_err(|e| err(format!("{}: {e}", path.display())))
    }

    /// A table of the scores, with the baseline's in brackets where they differ.
    pub fn table(&self, baseline: Option<&Report>) -> String {
        let mut out = format!(
            "{:<22} {:<9} {:>5} {:>6} {:>6} {:>9} {:>9}\n",
            "task", "kind", "pass", "turns", "steps", "tokens", "$"
        );
        let cmp = |now: String, before: Option<String>| match before {
            Some(b) if b != now => format!("{now} ({b})"),
            _ => now,
        };
        for (name, t) in &self.tasks {
            let b = baseline.and_then(|b| b.tasks.get(name));
            out.push_str(&format!(
                "{:<22} {:<9} {:>5} {:>6} {:>6} {:>9} {:>9}\n",
                name,
                t.kind,
                cmp(yes(t.pass), b.map(|b| yes(b.pass))),
                cmp(t.turns.to_string(), b.map(|b| b.turns.to_string())),
                cmp(t.steps.to_string(), b.map(|b| b.steps.to_string())),
                cmp(t.tokens.to_string(), b.map(|b| b.tokens.to_string())),
                t.dollars.map_or("-".into(), |d| format!("{d:.4}")),
            ));
            if let Some(e) = &t.error {
                out.push_str(&format!("  error: {e}\n"));
            }
        }
        for (name, g) in &self.golden {
            out.push_str(&format!(
                "golden {:<15} {:<9} {:>5} {:>6} {:>6} {:>9}\n",
                name,
                if g.identical { "identical" } else { "diverged" },
                "",
                "",
                g.steps,
                g.tokens
            ));
            if let Some(e) = &g.error {
                out.push_str(&format!("  error: {e}\n"));
            }
        }
        out.push_str(&format!(
            "pass rate {:.0}%{}\n",
            self.pass_rate() * 100.0,
            baseline.map_or(String::new(), |b| format!(
                " (baseline {:.0}%)",
                b.pass_rate() * 100.0
            ))
        ));
        out
    }
}

fn yes(b: bool) -> String {
    if b { "yes" } else { "no" }.into()
}

/// How to run the suite.
pub struct EvalOptions {
    pub suite: Suite,
    /// Run on real models with this agent (on the `coding` profile);
    /// `None` runs the deterministic mock suite.
    pub agent: Option<String>,
    /// Another `plugins-dist` (a candidate build) for every plugin path
    /// under the repo's `plugins-dist`.
    pub dist: Option<PathBuf>,
    /// Extra profile layers (a Creator candidate slot).
    pub patches: Vec<PathBuf>,
    /// Task (and golden) name filter; `*` matches anything.
    pub filter: Option<String>,
    /// Where workspaces and session logs go.
    pub work_dir: PathBuf,
    /// `$PDH_HOME` for live runs (agents, keychain); mock runs use an empty one.
    pub home: Option<PathBuf>,
    pub credentials: Option<pdh_credentials::Credentials>,
    /// Live runs: run each task this many times and keep the medians.
    pub repeat: u32,
    /// Copy each task's session into `evals/golden/<task>/`.
    pub record_golden: bool,
}

/// Runs the suite. Tasks run concurrently; golden replays after them.
pub async fn run(options: EvalOptions) -> Result<Report, DaemonError> {
    let EvalOptions {
        suite,
        agent,
        dist,
        patches,
        filter,
        work_dir,
        home,
        credentials,
        repeat,
        record_golden,
    } = options;
    let repeat = if agent.is_some() { repeat.max(1) } else { 1 };
    std::fs::create_dir_all(&work_dir).map_err(|e| err(e.to_string()))?;
    let empty_home = work_dir.join("home");
    std::fs::create_dir_all(&empty_home).map_err(|e| err(e.to_string()))?;
    let home = match (&agent, home) {
        (Some(_), Some(h)) => h,
        _ => empty_home,
    };
    let ctx = RunCtx {
        suite: &suite,
        agent: agent.as_deref(),
        dist: dist.as_deref(),
        patches: &patches,
        home: &home,
        credentials: credentials.as_ref(),
    };
    let selected: Vec<&Task> = suite
        .tasks
        .iter()
        .filter(|t| filter.as_deref().is_none_or(|f| glob(f, &t.name)))
        .collect();
    let jobs: Vec<(&Task, PathBuf)> = selected
        .iter()
        .flat_map(|task| (0..repeat).map(|i| (*task, work_dir.join(format!("{}-{i}", task.name)))))
        .collect();
    let ctx = &ctx;
    let runs = futures_util::future::join_all(
        jobs.into_iter()
            .map(|(task, dir)| async move { (task.name.clone(), ctx.run_task(task, &dir).await) }),
    )
    .await;
    let mut by_task: BTreeMap<String, Vec<TaskScore>> = BTreeMap::new();
    for (name, scored) in runs {
        let (score, session_dir) = scored?;
        if record_golden
            && !by_task.contains_key(&name)
            && let Some(dir) = &session_dir
        {
            record(&suite.dir.join("golden").join(&name), dir, &name)?;
        }
        by_task.entry(name).or_default().push(score);
    }
    let tasks = by_task
        .into_iter()
        .map(|(name, scores)| (name, median(scores)))
        .collect();

    let mut golden = BTreeMap::new();
    if agent.is_none() {
        for g in suite
            .golden
            .iter()
            .filter(|g| filter.as_deref().is_none_or(|f| glob(f, &g.name)))
        {
            let dir = work_dir.join(format!("golden-{}", g.name));
            golden.insert(g.name.clone(), ctx.replay_golden(g, &dir).await);
        }
    }
    Ok(Report {
        mode: if agent.is_some() { "live" } else { "mock" }.into(),
        agent,
        repeat,
        tasks,
        golden,
        binary_hash: current_binary_hash(),
        protocol: Some(pdh_protocol::PROTOCOL_VERSION),
    })
}

/// Runs the mock suite in `suite_dir` with a candidate (extra profile
/// layers and/or another plugins-dist) and gates it against the suite's
/// baseline with the `mode` thresholds of the suite's `gate.toml`.
pub async fn gate_candidate(
    suite_dir: &Path,
    patches: Vec<PathBuf>,
    dist: Option<PathBuf>,
    work_dir: &Path,
    mode: &str,
) -> Result<(Report, GateReport), DaemonError> {
    let suite = Suite::load(suite_dir)?;
    let config = GateConfig::read(&suite.dir.join("gate.toml"))?;
    let baseline = Report::read(&suite.dir.join("baseline.json"))?;
    let report = run(EvalOptions {
        suite,
        agent: None,
        dist,
        patches,
        filter: None,
        work_dir: work_dir.to_owned(),
        home: None,
        credentials: None,
        repeat: 1,
        record_golden: false,
    })
    .await;
    let _ = std::fs::remove_dir_all(work_dir);
    let report = report?;
    let g = gate(&report, &baseline, config.for_mode(mode));
    Ok((report, g))
}

/// blake3 of the running executable.
pub fn current_binary_hash() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    file_hash(&exe)
}

pub fn file_hash(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(blake3::hash(&bytes).to_hex().to_string())
}

fn record(dest: &Path, session_dir: &Path, task: &str) -> Result<(), DaemonError> {
    let _ = std::fs::remove_dir_all(dest);
    copy_dir(session_dir, dest)?;
    let _ = std::fs::remove_file(dest.join("profile.toml"));
    std::fs::write(
        dest.join("golden.toml"),
        format!("# Recorded by `pdh eval run --record-golden`.\ntask = {task:?}\n"),
    )
    .map_err(|e| err(e.to_string()))
}

/// Medians over repeated runs; pass if most runs passed.
fn median(mut scores: Vec<TaskScore>) -> TaskScore {
    if scores.len() == 1 {
        return scores.remove(0);
    }
    let mid = |mut v: Vec<u64>| {
        v.sort_unstable();
        v[v.len() / 2]
    };
    let passes = scores.iter().filter(|s| s.pass).count();
    let mut dollars: Vec<f64> = scores.iter().filter_map(|s| s.dollars).collect();
    dollars.sort_by(f64::total_cmp);
    TaskScore {
        kind: scores[0].kind.clone(),
        pass: passes * 2 > scores.len(),
        turns: mid(scores.iter().map(|s| s.turns).collect()),
        steps: mid(scores.iter().map(|s| s.steps).collect()),
        tokens: mid(scores.iter().map(|s| s.tokens).collect()),
        dollars: dollars.get(dollars.len() / 2).copied(),
        error: scores.iter().find_map(|s| s.error.clone()),
        millis: mid(scores.iter().map(|s| s.millis).collect()),
        handbacks: mid(scores.iter().map(|s| s.handbacks).collect()),
    }
}

/// `*` matches any run of characters; everything else is literal.
pub fn glob(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let mut rest = name;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(at) => rest = &rest[at + part.len()..],
                None => return false,
            }
        }
    }
    true
}

struct RunCtx<'a> {
    suite: &'a Suite,
    agent: Option<&'a str>,
    dist: Option<&'a Path>,
    patches: &'a [PathBuf],
    home: &'a Path,
    credentials: Option<&'a pdh_credentials::Credentials>,
}

impl RunCtx<'_> {
    /// The task's composed profile, written into `dir`.
    fn profile(&self, task: &Task, dir: &Path) -> Result<PathBuf, DaemonError> {
        // Live runs use `coding`; mock runs the scripted profiles in
        // profiles/test.
        let path = match self.agent {
            Some(_) => self.suite.repo.join("profiles/coding.toml"),
            None => self
                .suite
                .repo
                .join("profiles/test")
                .join(format!("{}.toml", task.mock_profile)),
        };
        let mut composed = profile::compose_with(&path, self.home, self.patches, false)?;
        let p = &mut composed.profile;
        match self.agent {
            // `default`: the coding profile as it is.
            Some("default") => {}
            Some(name) => {
                let agent = crate::agent::load(&crate::agent::locate(
                    name,
                    self.home,
                    Some(&self.suite.repo),
                )?)?;
                crate::agent::apply(p, &agent)?;
            }
            None => {
                let script = task
                    .mock
                    .clone()
                    .ok_or_else(|| err(format!("task {} has no mock script", task.name)))?;
                let model = p
                    .plugins
                    .iter_mut()
                    .find(|e| e.slot == "model")
                    .ok_or_else(|| err("the mock profile has no model slot"))?;
                model.config = json!({ "script": script });
            }
        }
        if let Some(cm) = &task.codemax {
            self.codemax(p, task, cm, dir)?;
        }
        if let Some(n) = task.max_steps
            && let Some(e) = p.plugins.iter_mut().find(|e| e.slot == "loop")
        {
            e.config["max_steps"] = json!(n);
        }
        if let Some(dist) = self.dist {
            redirect_dist(p, &self.suite.repo.join("plugins-dist"), dist);
        }
        std::fs::create_dir_all(dir).map_err(|e| err(e.to_string()))?;
        let out = dir.join("profile.toml");
        let text = toml::to_string(&composed.profile).map_err(|e| err(e.to_string()))?;
        std::fs::write(&out, text).map_err(|e| err(e.to_string()))?;
        Ok(out)
    }

    /// A codemax task's profile: the guard, routing by mode, auto mode.
    /// The guard's ledger stays in the run's folder, not `$PDH_HOME`.
    fn codemax(
        &self,
        p: &mut Profile,
        task: &Task,
        cm: &CodemaxTask,
        dir: &Path,
    ) -> Result<(), DaemonError> {
        let mut picks = match self.agent {
            Some(_) => crate::user_settings::UserSettings::load(self.home)?.codemax,
            None => {
                // The router over two scripted providers: `impl` plays the
                // task's script, `lead` the planner's.
                let model = p
                    .plugins
                    .iter()
                    .position(|e| e.slot == "model")
                    .ok_or_else(|| err("the mock profile has no model slot"))?;
                let mock = p.plugins[model].clone();
                let plan = cm.plan_mock.clone().ok_or_else(|| {
                    err(format!(
                        "task {}: [task.codemax] needs plan_mock",
                        task.name
                    ))
                })?;
                let provider = |slot: &str, script: Value| {
                    let mut e = mock.clone();
                    e.slot = slot.to_owned();
                    e.provide_as = Some("model-provider@1".into());
                    e.config = json!({ "script": script, "model": "m" });
                    e
                };
                let implement = provider("impl", p.plugins[model].config["script"].clone());
                let lead = provider("lead", plan);
                let router: crate::profile::Entry = toml::from_str(
                    "slot = \"model\"\nnative = \"router\"\nconfig = { models = [\"impl\", \"lead\"] }",
                )
                .map_err(|e| err(e.to_string()))?;
                p.plugins[model] = router;
                p.plugins.insert(model + 1, implement);
                p.plugins.insert(model + 2, lead);
                crate::user_settings::Codemax {
                    plan: Some("lead/m".into()),
                    implement: Some("impl/m".into()),
                    ..Default::default()
                }
            }
        };
        picks.set(&cm.settings)?;
        crate::settings::codemax(p, &picks, dir);
        crate::mode::apply(p, "auto")
    }

    /// A fresh copy of the task's fixture, as a git repo.
    fn workspace(&self, task: &Task, dir: &Path) -> Result<PathBuf, DaemonError> {
        let ws = dir.join("workspace");
        let _ = std::fs::remove_dir_all(&ws);
        copy_dir(&task.fixture, &ws)?;
        if let Some(overlay) = &task.overlay {
            copy_dir(overlay, &ws)?;
        }
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&ws)
                .args(args)
                .output()
        };
        let _ = git(&["init", "-q"]);
        let _ = git(&["add", "-A"]);
        let _ = git(&[
            "-c",
            "user.name=pdh eval",
            "-c",
            "user.email=eval@pdh.invalid",
            "commit",
            "-qm",
            "fixture",
        ]);
        Ok(ws)
    }

    async fn run_task(
        &self,
        task: &Task,
        dir: &Path,
    ) -> Result<(TaskScore, Option<PathBuf>), DaemonError> {
        let started = Instant::now();
        let profile = self.profile(task, dir)?;
        let ws = self.workspace(task, dir)?;
        let session_dir = dir.join("session");
        std::fs::create_dir_all(&session_dir).map_err(|e| err(e.to_string()))?;
        std::fs::copy(&profile, session_dir.join("profile.toml"))
            .map_err(|e| err(e.to_string()))?;
        let log = session_dir.join("session.jsonl");
        let mut error = None;
        let queue = std::sync::Arc::new(Queue::default());
        match Session::start_with(
            SessionOptions {
                profile: session_dir.join("profile.toml"),
                workspace: ws.clone(),
                log_path: log.clone(),
                resume: false,
                approvals: Approvals::Always(true),
                transcript: None,
                redaction_key: Some([7; 32]),
                replay: None,
                session_id: None,
                env: Default::default(),
                layers: None,
            },
            Links {
                credentials: self.credentials.cloned(),
                orchestrator: Some(
                    queue.clone() as std::sync::Arc<dyn crate::orchestrator::Orchestrator>
                ),
                ..Default::default()
            },
        )
        .await
        {
            Ok(session) => {
                if let Err(e) = session.run_turn(&task.prompt).await {
                    error = Some(e.to_string());
                }
                // What the guard queued (reviews, fixes), as the daemon's
                // queue would run it.
                for _ in 0..QUEUED_TURNS {
                    let Some(text) = queue.next() else { break };
                    if let Err(e) = session.run_turn(&text).await {
                        error.get_or_insert(e.to_string());
                    }
                }
                let _ = session.shutdown().await;
            }
            Err(e) => error = Some(format!("session failed to start: {e}")),
        }
        let pass = check(&task.check, &ws).await;
        let m = metrics(&log);
        Ok((
            TaskScore {
                kind: task.kind.clone(),
                pass,
                turns: m.turns,
                steps: m.steps,
                tokens: m.tokens,
                dollars: m.dollars,
                error,
                millis: started.elapsed().as_millis() as u64,
                handbacks: m.handbacks,
            },
            log.is_file().then_some(session_dir),
        ))
    }

    async fn replay_golden(&self, golden: &Golden, dir: &Path) -> GoldenScore {
        let failed = |e: String| GoldenScore {
            error: Some(e),
            ..Default::default()
        };
        let Some(task) = self.suite.task(&golden.task) else {
            return failed(format!("golden {}: no task {:?}", golden.name, golden.task));
        };
        let (profile, ws) = match self
            .profile(task, dir)
            .and_then(|p| Ok((p, self.workspace(task, dir)?)))
        {
            Ok(v) => v,
            Err(e) => return failed(e.to_string()),
        };
        let report = crate::replay::replay(crate::replay::ReplayOptions {
            original: golden.log.clone(),
            profile: Some(profile),
            swaps: Vec::new(),
            live_tools: false,
            workspace: Some(ws),
            session_dir: dir.join("session"),
            approvals: Approvals::Always(true),
            redaction_key: Some([7; 32]),
        })
        .await;
        match report {
            Ok(r) => {
                let m = metrics(&r.log);
                GoldenScore {
                    identical: r.identical && m.diverged == 0,
                    diverged: m.diverged,
                    steps: m.steps,
                    tokens: m.tokens,
                    error: None,
                }
            }
            Err(e) => failed(e.to_string()),
        }
    }
}

/// Points every plugin under `from` at the same name under `to`.
fn redirect_dist(profile: &mut Profile, from: &Path, to: &Path) {
    let from = lexical(from);
    for e in &mut profile.plugins {
        for path in [e.wasm.as_mut(), e.process.as_mut()].into_iter().flatten() {
            let normal = lexical(path);
            if let Ok(rest) = normal.strip_prefix(&from) {
                *path = to.join(rest);
            }
        }
    }
}

/// `a/b/../c` → `a/c`, without touching the filesystem.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Runs the task's check command in the workspace; exit 0 passes.
async fn check(command: &[String], ws: &Path) -> bool {
    let Some((program, args)) = command.split_first() else {
        return false;
    };
    let child = tokio::process::Command::new(program)
        .args(args)
        .current_dir(ws)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status();
    matches!(
        tokio::time::timeout(Duration::from_secs(300), child).await,
        Ok(Ok(s)) if s.success()
    )
}

/// `sessions@1` for an eval session: `send` with `when: queue` (the
/// codemax guard's review and fix turns) queues the text for the runner;
/// everything else is not available.
#[derive(Default)]
struct Queue(std::sync::Mutex<std::collections::VecDeque<String>>);

impl Queue {
    fn next(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
    }
}

impl crate::orchestrator::Orchestrator for Queue {
    fn list(&self) -> pdh_kernel::BoxFuture<'_, Vec<pdh_protocol::SessionInfo>> {
        Box::pin(async { Vec::new() })
    }

    fn start(
        &self,
        _from: &str,
        _spec: crate::orchestrator::Start,
    ) -> pdh_kernel::BoxFuture<'_, Result<String, String>> {
        Box::pin(async { Err("no other sessions in an eval".to_owned()) })
    }

    fn send(
        &self,
        from: &str,
        id: &str,
        text: String,
        steer: bool,
        _notify: bool,
    ) -> pdh_kernel::BoxFuture<'_, Result<(String, u64), String>> {
        let own = id == from || id.is_empty();
        let queued = (own && !steer).then(|| {
            let mut q = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            q.push_back(text);
            q.len() as u64
        });
        Box::pin(async move {
            match queued {
                Some(n) => Ok(("queued".to_owned(), n)),
                None => Err("an eval session can only queue turns for itself".to_owned()),
            }
        })
    }

    fn read(&self, _id: &str, _turns: usize) -> Result<Value, String> {
        Err("no other sessions in an eval".to_owned())
    }

    fn wait(
        &self,
        _id: &str,
        _timeout: Duration,
        _turn: Option<u64>,
    ) -> pdh_kernel::BoxFuture<'_, Result<Value, String>> {
        Box::pin(async { Err("no other sessions in an eval".to_owned()) })
    }
}

#[derive(Default)]
struct Metrics {
    turns: u64,
    steps: u64,
    tokens: u64,
    dollars: Option<f64>,
    diverged: u64,
    handbacks: u64,
}

fn metrics(log: &Path) -> Metrics {
    let mut m = Metrics::default();
    let Ok(reader) = pdh_log::Reader::open(log) else {
        return m;
    };
    for event in reader.hydrated().flatten() {
        let p = &event.payload;
        match event.topic.as_str() {
            "session.user" => m.turns += 1,
            "codemax.escalated" => m.handbacks += 1,
            "session.turn.finished" => m.steps += p["steps"].as_u64().unwrap_or(0),
            "model.response" => {
                m.tokens += p["usage"]["input_tokens"].as_u64().unwrap_or(0)
                    + p["usage"]["output_tokens"].as_u64().unwrap_or(0);
            }
            "model.cost" => {
                if let Some(d) = p["dollars"].as_f64() {
                    *m.dollars.get_or_insert(0.0) += d;
                }
            }
            "tool.call.finished" if p.to_string().contains("\"diverged\":true") => m.diverged += 1,
            _ => {}
        }
    }
    m
}

pub(crate) fn copy_dir(from: &Path, to: &Path) -> Result<(), DaemonError> {
    std::fs::create_dir_all(to).map_err(|e| err(format!("{}: {e}", to.display())))?;
    let entries = std::fs::read_dir(from).map_err(|e| err(format!("{}: {e}", from.display())))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let target = to.join(entry.file_name());
        if path.is_dir() {
            if entry.file_name() == ".git" {
                continue;
            }
            copy_dir(&path, &target)?;
        } else {
            std::fs::copy(&path, &target).map_err(|e| err(format!("{}: {e}", path.display())))?;
        }
    }
    Ok(())
}

/// Where a baseline lives: the suite's own for the mock suite, per agent
/// under `$PDH_HOME/evals` for live runs.
pub fn baseline_path(suite: &Suite, home: &Path, agent: Option<&str>) -> PathBuf {
    match agent {
        None => suite.dir.join("baseline.json"),
        Some(a) => home.join("evals").join(format!("baseline-{a}.json")),
    }
}

/// Gate thresholds for one mode (`[mock]` or `[live]` in `evals/gate.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Thresholds {
    /// A task that passed in the baseline fails now.
    pub block_new_failures: bool,
    /// The share of passing tasks drops.
    pub block_pass_rate_drop: bool,
    /// A golden replay is no longer identical (or has diverged calls);
    /// false only warns.
    pub block_golden_divergence: bool,
    /// Per-task steps may grow by this share (0.25 = 25%).
    pub max_steps_increase: f64,
    /// Per-task tokens may grow by this share …
    pub max_tokens_increase: f64,
    /// … or by this many tokens, whichever is larger.
    pub max_tokens_increase_abs: u64,
    /// Total dollars may grow by this share (live runs; unset = ungated).
    pub max_cost_increase: Option<f64>,
    /// Live runs: repeats per task (medians are compared).
    pub repeat: u32,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self::mock()
    }
}

impl Thresholds {
    pub fn mock() -> Self {
        Self {
            block_new_failures: true,
            block_pass_rate_drop: true,
            block_golden_divergence: true,
            max_steps_increase: 0.0,
            max_tokens_increase: 0.10,
            max_tokens_increase_abs: 0,
            max_cost_increase: None,
            repeat: 1,
        }
    }

    /// Creator promotes: as strict as `mock` on behaviour, but a new tool
    /// or prompt section legitimately grows every prompt.
    pub fn creator() -> Self {
        Self {
            max_tokens_increase: 0.50,
            ..Self::mock()
        }
    }

    pub fn live() -> Self {
        Self {
            block_new_failures: true,
            block_pass_rate_drop: true,
            block_golden_divergence: false,
            max_steps_increase: 0.25,
            max_tokens_increase: 0.25,
            max_tokens_increase_abs: 2_000,
            max_cost_increase: Some(0.15),
            repeat: 3,
        }
    }
}

/// `evals/gate.toml`: `[mock]` and `[live]` tables over the defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateConfig {
    #[serde(default = "Thresholds::mock")]
    pub mock: Thresholds,
    #[serde(default = "Thresholds::live")]
    pub live: Thresholds,
    #[serde(default = "Thresholds::creator")]
    pub creator: Thresholds,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            mock: Thresholds::mock(),
            live: Thresholds::live(),
            creator: Thresholds::creator(),
        }
    }
}

impl GateConfig {
    /// Reads `path`; a missing file means the defaults.
    pub fn read(path: &Path) -> Result<Self, DaemonError> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| err(format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(err(format!("{}: {e}", path.display()))),
        }
    }

    pub fn for_mode(&self, mode: &str) -> &Thresholds {
        match mode {
            "live" => &self.live,
            "creator" => &self.creator,
            _ => &self.mock,
        }
    }
}

/// One rule a candidate broke.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Regression {
    /// The task or golden session (`*` for suite-wide rules).
    pub subject: String,
    pub rule: String,
    pub baseline: Value,
    pub candidate: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateReport {
    pub passed: bool,
    pub regressions: Vec<Regression>,
    pub warnings: Vec<Regression>,
    pub pass_rate: f64,
    pub baseline_pass_rate: f64,
}

impl GateReport {
    pub fn summary(&self) -> String {
        let mut out = format!(
            "eval gate: {} (pass rate {:.0}%, baseline {:.0}%)\n",
            if self.passed { "passed" } else { "BLOCKED" },
            self.pass_rate * 100.0,
            self.baseline_pass_rate * 100.0
        );
        for (label, list) in [
            ("regression", &self.regressions),
            ("warning", &self.warnings),
        ] {
            for r in list {
                out.push_str(&format!(
                    "  {label}: {} {}: {} → {}\n",
                    r.subject, r.rule, r.baseline, r.candidate
                ));
            }
        }
        out
    }
}

/// Compares `candidate` with `baseline` under `t`. Pure; every rule is in
/// ADR 0012.
pub fn gate(candidate: &Report, baseline: &Report, t: &Thresholds) -> GateReport {
    let mut regressions = Vec::new();
    let mut warnings = Vec::new();
    let mut push = |block: bool, subject: &str, rule: &str, b: Value, c: Value| {
        let r = Regression {
            subject: subject.to_owned(),
            rule: rule.to_owned(),
            baseline: b,
            candidate: c,
        };
        if block {
            regressions.push(r)
        } else {
            warnings.push(r)
        }
    };
    for (name, b) in &baseline.tasks {
        let Some(c) = candidate.tasks.get(name) else {
            push(true, name, "missing", json!(b.pass), Value::Null);
            continue;
        };
        if b.pass && !c.pass {
            push(
                t.block_new_failures,
                name,
                "now fails",
                json!(true),
                json!(false),
            );
        }
        let grew = |before: u64, now: u64, share: f64, abs: u64| {
            now > before && (now - before) as f64 > before as f64 * share && now - before > abs
        };
        if grew(b.steps, c.steps, t.max_steps_increase, 0) {
            push(true, name, "steps", json!(b.steps), json!(c.steps));
        }
        if grew(
            b.tokens,
            c.tokens,
            t.max_tokens_increase,
            t.max_tokens_increase_abs,
        ) {
            push(true, name, "tokens", json!(b.tokens), json!(c.tokens));
        }
    }
    let (rate, base_rate) = (candidate.pass_rate(), baseline.pass_rate());
    if rate < base_rate {
        push(
            t.block_pass_rate_drop,
            "*",
            "pass rate",
            json!(base_rate),
            json!(rate),
        );
    }
    if let Some(share) = t.max_cost_increase {
        let total = |r: &Report| r.tasks.values().filter_map(|t| t.dollars).sum::<f64>();
        let (b, c) = (total(baseline), total(candidate));
        if c > b && c - b > b * share {
            push(true, "*", "cost", json!(b), json!(c));
        }
    }
    for (name, b) in &baseline.golden {
        match candidate.golden.get(name) {
            None => push(
                true,
                name,
                "golden missing",
                json!(b.identical),
                Value::Null,
            ),
            Some(c) if b.identical && !c.identical => push(
                t.block_golden_divergence,
                name,
                "golden diverged",
                json!({ "identical": true }),
                json!({ "identical": false, "diverged": c.diverged, "error": c.error }),
            ),
            _ => {}
        }
    }
    GateReport {
        passed: regressions.is_empty(),
        regressions,
        warnings,
        pass_rate: rate,
        baseline_pass_rate: base_rate,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn tasks_name_their_overlay_profile_and_held_out_checks() {
        let repo = tempfile::tempdir().unwrap();
        let tasks = repo.path().join("evals/tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        let path = tasks.join("t.toml");
        std::fs::write(
            &path,
            "[task]\nfixture = \"f\"\noverlay = \"o\"\nprompt = \"p\"\nmock_profile = \"mock-coding\"\ncheck = [\"sh\", \"{evals}/checks/c.sh\", \"t\"]\n",
        )
        .unwrap();
        let t = load_task(&path, repo.path()).unwrap();
        assert_eq!(t.overlay, Some(repo.path().join("o")));
        assert_eq!(t.mock_profile, "mock-coding");
        assert_eq!(
            t.check[1],
            format!("{}/checks/c.sh", repo.path().join("evals").display())
        );
        std::fs::write(
            &path,
            "[task]\nfixture = \"f\"\nprompt = \"p\"\ncheck = [\"true\"]\n",
        )
        .unwrap();
        let t = load_task(&path, repo.path()).unwrap();
        assert_eq!((t.overlay, t.mock_profile.as_str()), (None, "mock"));
        assert!(t.codemax.is_none());

        // [task.codemax]: the planner's script, and Settings → Codemax
        // values for the rest.
        std::fs::write(
            tasks.join("p.json"),
            r#"{ "responses": [{ "text": "planned" }] }"#,
        )
        .unwrap();
        std::fs::write(
            &path,
            "[task]\nfixture = \"f\"\nprompt = \"p\"\ncheck = [\"true\"]\n\n[task.codemax]\nplan_mock = \"p.json\"\nreview = false\n\n[task.codemax.friction]\nrepeat = 2\n",
        )
        .unwrap();
        let cm = load_task(&path, repo.path()).unwrap().codemax.unwrap();
        assert_eq!(cm.plan_mock, Some(json!([{ "text": "planned" }])));
        assert_eq!(
            cm.settings,
            json!({ "review": false, "friction": { "repeat": 2 } })
        );
    }

    #[test]
    fn dist_redirects_normalized_plugin_paths() {
        let mut p: Profile = toml::from_str(
            "[[plugin]]\nslot = \"fs\"\nwasm = \"/r/profiles/../plugins-dist/tool-fs\"\n\n[[plugin]]\nslot = \"x\"\nwasm = \"/elsewhere/x\"\n",
        )
        .unwrap();
        redirect_dist(
            &mut p,
            Path::new("/r/plugins-dist"),
            Path::new("/cand/dist"),
        );
        assert_eq!(
            p.plugins[0].wasm.as_deref(),
            Some(Path::new("/cand/dist/tool-fs"))
        );
        assert_eq!(
            p.plugins[1].wasm.as_deref(),
            Some(Path::new("/elsewhere/x"))
        );
    }

    #[test]
    fn globs_match() {
        assert!(glob("*", "anything"));
        assert!(glob("bugfix-*", "bugfix-calc"));
        assert!(!glob("bugfix-*", "feature-calc"));
        assert!(glob("*-calc", "feature-calc"));
        assert!(glob("a*c*e", "abcde"));
        assert!(glob("exact", "exact") && !glob("exact", "exactly"));
    }

    #[test]
    fn repeated_runs_keep_medians_and_a_majority_pass() {
        let s = |pass, steps, tokens| TaskScore {
            pass,
            steps,
            tokens,
            ..Default::default()
        };
        let m = median(vec![s(true, 4, 100), s(false, 9, 900), s(true, 5, 120)]);
        assert!(m.pass);
        assert_eq!((m.steps, m.tokens), (5, 120));
    }

    fn report(tasks: &[(&str, bool, u64, u64, Option<f64>)]) -> Report {
        Report {
            mode: "mock".into(),
            tasks: tasks
                .iter()
                .map(|(n, pass, steps, tokens, dollars)| {
                    (
                        (*n).to_owned(),
                        TaskScore {
                            pass: *pass,
                            steps: *steps,
                            tokens: *tokens,
                            dollars: *dollars,
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            ..Default::default()
        }
    }

    fn rules(g: &GateReport) -> Vec<(String, String)> {
        g.regressions
            .iter()
            .map(|r| (r.subject.clone(), r.rule.clone()))
            .collect()
    }

    #[test]
    fn the_gate_passes_an_equal_or_better_run() {
        let base = report(&[("a", true, 4, 1000, None), ("b", false, 6, 900, None)]);
        let better = report(&[("a", true, 3, 900, None), ("b", true, 6, 900, None)]);
        let g = gate(&better, &base, &Thresholds::mock());
        assert!(g.passed, "{}", g.summary());
        assert!(gate(&base, &base, &Thresholds::mock()).passed);
    }

    #[test]
    fn mock_thresholds_block_failures_steps_and_tokens() {
        let base = report(&[("a", true, 4, 1000, None), ("b", true, 4, 1000, None)]);
        let worse = report(&[("a", false, 4, 1000, None), ("b", true, 5, 1101, None)]);
        let g = gate(&worse, &base, &Thresholds::mock());
        assert!(!g.passed);
        assert_eq!(
            rules(&g),
            [
                ("a".into(), "now fails".into()),
                ("b".into(), "steps".into()),
                ("b".into(), "tokens".into()),
                ("*".into(), "pass rate".into()),
            ]
        );
        // 10% more tokens is within the mock threshold.
        let ok = report(&[("a", true, 4, 1100, None), ("b", true, 4, 1000, None)]);
        assert!(gate(&ok, &base, &Thresholds::mock()).passed);
        // A task that disappeared is a regression.
        let missing = report(&[("a", true, 4, 1000, None)]);
        assert_eq!(
            rules(&gate(&missing, &base, &Thresholds::mock()))[0].1,
            "missing"
        );
    }

    #[test]
    fn live_thresholds_allow_noise_but_not_cost_blowups() {
        let base = report(&[("a", true, 8, 10_000, Some(1.0))]);
        let noisy = report(&[("a", true, 10, 12_400, Some(1.1))]);
        assert!(gate(&noisy, &base, &Thresholds::live()).passed);
        // +25% tokens but under the 2k absolute floor still passes.
        let small = report(&[("a", true, 8, 1_000, Some(1.0))]);
        let small_more = report(&[("a", true, 8, 2_900, Some(1.0))]);
        assert!(gate(&small_more, &small, &Thresholds::live()).passed);
        let pricey = report(&[("a", true, 8, 10_000, Some(1.2))]);
        assert_eq!(
            rules(&gate(&pricey, &base, &Thresholds::live())),
            [("*".into(), "cost".into())]
        );
    }

    #[test]
    fn golden_divergence_blocks_in_mock_and_warns_live() {
        let mut base = report(&[("a", true, 4, 1000, None)]);
        base.golden.insert(
            "g".into(),
            GoldenScore {
                identical: true,
                ..Default::default()
            },
        );
        let mut cand = base.clone();
        cand.golden.insert(
            "g".into(),
            GoldenScore {
                identical: false,
                diverged: 2,
                ..Default::default()
            },
        );
        assert!(!gate(&cand, &base, &Thresholds::mock()).passed);
        let live = gate(&cand, &base, &Thresholds::live());
        assert!(live.passed && live.warnings.len() == 1);
    }

    #[test]
    fn gate_config_reads_partial_tables() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("gate.toml");
        std::fs::write(&path, "[mock]\nmax_tokens_increase = 0.2\n").unwrap();
        let c = GateConfig::read(&path).unwrap();
        assert_eq!(c.mock.max_tokens_increase, 0.2);
        assert!(c.mock.block_new_failures);
        assert_eq!(c.live, Thresholds::live());
        assert_eq!(
            GateConfig::read(&dir.path().join("none.toml")).unwrap(),
            GateConfig::default()
        );
    }
}
