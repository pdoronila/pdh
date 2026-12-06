//! `pdh.pipeline` (native, ADR 0027): runs pipelines, declared sets of
//! stages (`pipelines/<name>.toml`, or inline), as one unit.
//!
//! - **State is the log.** Every step is a `pipeline.*` event in the
//!   hosting session; [`Runs`] folds them, live and after a restart, and a
//!   run picks up where its events end (an agent stage waits on its
//!   session again, a gate asks again, a check runs again).
//! - **Stages** go through services: `sessions@1` (agent and implement
//!   sessions), `tasks@1` (checks, review, merge: the same gate as the
//!   Tasks buttons), `tool-registry@1.ask` (a human gate: the approval
//!   bar).
//! - **Started by** `pipeline.run` (a tool), `/pipeline <name> <input>`, or
//!   the Pipelines tab's form (the side panel); `pipeline.status`,
//!   `pipeline.cancel`, `pipeline.list`.
//! - **The view** (region `global`) lists this session's runs, then other
//!   sessions' from their summaries in `$PDH_HOME/pipeline-runs`. The GUI's
//!   Pipelines tab reads the **global host**'s instance (ADR 0038,
//!   `config = { global = true }`), so it works with no session open: it
//!   lists every session's runs, and its Retry and Cancel go to the session
//!   hosting the run (`sessions@1`). A run started from its form is hosted
//!   by a new ordinary session in the run's repo (`Ui::host_run`), so its
//!   gates ask in that session's approval bar.
//!
//! ```toml
//! [[plugin]]
//! slot = "pipeline"
//! native = "pipeline"
//! config = { allowed_agents = [] }   # empty: every agent but self-improve
//! ```

pub mod def;
mod run;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use def::Def;

pub const ID: &str = "pdh.pipeline";
const VIEW: &str = "pipelines";

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

pub struct PipelinePlugin {
    manifest: Manifest,
    session: String,
    workspace: PathBuf,
    home: PathBuf,
    log: PathBuf,
    allowed: Vec<String>,
    /// The global host's instance (ADR 0038).
    global: bool,
}

impl PipelinePlugin {
    pub fn new(
        session: String,
        workspace: PathBuf,
        home: PathBuf,
        log: PathBuf,
        config: &Value,
    ) -> Self {
        let allowed = config["allowed_agents"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a.as_str().map(str::to_owned))
            .collect();
        Self {
            manifest: Manifest::new(ID, env!("CARGO_PKG_VERSION"))
                .provides(svc("tool@1"))
                .provides(svc("ui@1"))
                .provides(svc("command@1"))
                .optionally(svc("sessions@1"))
                .optionally(svc("tasks@1"))
                .optionally(svc("tool-registry@1")),
            session,
            workspace,
            home,
            log,
            allowed,
            global: config["global"] == true,
        }
    }
}

/// One stage of a run as the log tells it.
#[derive(Debug, Clone, Default)]
pub struct StageView {
    pub stage: String,
    pub item: Option<usize>,
    /// running | ok | failed | skipped | waiting
    pub status: String,
    pub session: Option<String>,
    pub task: Option<String>,
    pub result: Value,
    pub reason: Option<String>,
    /// What `stage.started` recorded (a worktree, its start commit, …).
    pub started: Value,
    /// Waiting for you to continue its session, paused at this many steps
    /// (`pipeline.stage.waiting`).
    pub paused: Option<u64>,
}

/// A run as the log tells it.
#[derive(Debug, Clone)]
pub struct RunView {
    pub id: String,
    pub name: String,
    pub def: Def,
    pub input: String,
    pub repo: PathBuf,
    pub base: String,
    pub depth: usize,
    /// running | ok | failed | cancelled
    pub status: String,
    pub reason: Option<String>,
    pub started: String,
    pub stages: Vec<StageView>,
    /// Retries so far per (stage, item).
    pub attempts: HashMap<(String, Option<usize>), u32>,
    /// Time its stages spent waiting for you to continue a paused session
    /// (from `pipeline.stage.waiting` until none is paused, by the events'
    /// times): off the run's clock.
    pub paused_total: std::time::Duration,
    /// Since when a stage of it is paused, if one is now.
    pub paused_since: Option<chrono::DateTime<chrono::Utc>>,
}

impl RunView {
    /// How long its stages have waited paused, up to `now`.
    pub fn paused_for(&self, now: chrono::DateTime<chrono::Utc>) -> std::time::Duration {
        let open = self
            .paused_since
            .and_then(|since| (now - since).to_std().ok())
            .unwrap_or_default();
        self.paused_total + open
    }

    pub fn stage(&self, stage: &str, item: Option<usize>) -> Option<&StageView> {
        self.stages
            .iter()
            .find(|s| s.stage == stage && s.item == item)
    }

    fn stage_mut(&mut self, stage: &str, item: Option<usize>) -> &mut StageView {
        if let Some(i) = self
            .stages
            .iter()
            .position(|s| s.stage == stage && s.item == item)
        {
            return &mut self.stages[i];
        }
        self.stages.push(StageView {
            stage: stage.to_owned(),
            item,
            ..StageView::default()
        });
        let last = self.stages.len() - 1;
        &mut self.stages[last]
    }

    /// `{input, item, stages: {id: result}}` for templates and conditions:
    /// the item's own results over the run's shared ones.
    pub fn context(&self, item: Option<(usize, &Value)>) -> Value {
        let mut stages = serde_json::Map::new();
        for s in self.stages.iter().filter(|s| s.item.is_none()) {
            stages.insert(s.stage.clone(), s.result.clone());
        }
        if let Some((i, _)) = item {
            for s in self.stages.iter().filter(|s| s.item == Some(i)) {
                stages.insert(s.stage.clone(), s.result.clone());
            }
        }
        json!({ "input": self.input, "item": item.map(|(_, v)| v.clone()), "stages": stages })
    }
}

/// Every run, folded from `pipeline.*` events.
#[derive(Debug, Default)]
pub struct Runs(pub BTreeMap<String, RunView>);

fn item_of(p: &Value) -> Option<usize> {
    p["item"].as_u64().and_then(|i| usize::try_from(i).ok())
}

impl Runs {
    /// Folds one event (`ts` is the event's time).
    pub fn apply(&mut self, topic: &str, p: &Value, ts: &str) {
        let run = p["run"].as_str().unwrap_or_default().to_owned();
        if topic == "pipeline.run.started" {
            let Ok(def) = serde_json::from_value::<Def>(p["def"].clone()) else {
                return;
            };
            self.0.insert(
                run.clone(),
                RunView {
                    id: run,
                    name: p["name"].as_str().unwrap_or("inline").to_owned(),
                    def,
                    input: p["input"].as_str().unwrap_or_default().to_owned(),
                    repo: PathBuf::from(p["repo"].as_str().unwrap_or_default()),
                    base: p["base"].as_str().unwrap_or_default().to_owned(),
                    depth: p["depth"].as_u64().map_or(0, |d| d as usize),
                    status: "running".into(),
                    reason: None,
                    started: ts.to_owned(),
                    stages: Vec::new(),
                    attempts: HashMap::new(),
                    paused_total: std::time::Duration::ZERO,
                    paused_since: None,
                },
            );
            return;
        }
        let Some(r) = self.0.get_mut(&run) else {
            return;
        };
        let stage = p["stage"].as_str().unwrap_or_default().to_owned();
        let item = item_of(p);
        let was_paused = r.stages.iter().any(|s| s.paused.is_some());
        Self::fold(r, topic, p, stage, item);
        // The run's clock stops while any stage of it is paused.
        let is_paused = r.stages.iter().any(|s| s.paused.is_some());
        if was_paused != is_paused
            && let Ok(at) = chrono::DateTime::parse_from_rfc3339(ts)
        {
            let at = at.with_timezone(&chrono::Utc);
            if is_paused {
                r.paused_since = Some(at);
            } else {
                r.paused_total = r.paused_for(at);
                r.paused_since = None;
            }
        }
    }

    fn fold(r: &mut RunView, topic: &str, p: &Value, stage: String, item: Option<usize>) {
        match topic {
            "pipeline.stage.started" => {
                let s = r.stage_mut(&stage, item);
                s.status = "running".into();
                s.reason = None;
                s.paused = None;
                s.session = p["session"].as_str().map(str::to_owned);
                s.task = p["task"].as_str().map(str::to_owned);
                s.started = p.clone();
            }
            "pipeline.gate.waiting" => r.stage_mut(&stage, item).status = "waiting".into(),
            // Its session paused at max_steps: waiting for you to continue.
            "pipeline.stage.waiting" => {
                let s = r.stage_mut(&stage, item);
                s.status = "waiting".into();
                s.paused = Some(p["steps"].as_u64().unwrap_or(0));
                s.reason = p["reason"].as_str().map(str::to_owned);
                if let Some(x) = p["session"].as_str() {
                    s.session = Some(x.to_owned());
                }
            }
            // You said yes (or it was not paused after all): running again,
            // on the stage's and the run's clocks.
            "pipeline.stage.resumed" => {
                let s = r.stage_mut(&stage, item);
                s.status = "running".into();
                s.paused = None;
                s.reason = None;
            }
            "pipeline.stage.finished" => {
                let s = r.stage_mut(&stage, item);
                s.paused = None;
                s.status = p["status"].as_str().unwrap_or("ok").to_owned();
                s.result = p["result"].clone();
                s.reason = p["reason"].as_str().map(str::to_owned);
                if let Some(t) = p["result"]["task"].as_str() {
                    s.task = Some(t.to_owned());
                }
                if let Some(x) = p["result"]["session"].as_str() {
                    s.session = Some(x.to_owned());
                }
            }
            "pipeline.stage.retry" => {
                *r.attempts.entry((stage, item)).or_default() += 1;
            }
            "pipeline.stage.reset" => {
                let ids: Vec<&str> = p["stages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                r.stages
                    .retain(|s| !(s.item == item && ids.contains(&s.stage.as_str())));
            }
            // Retry: the run goes on from where it stopped. A stage whose
            // session is still there picks it up; the others run again.
            "pipeline.run.retried" => {
                r.status = "running".into();
                r.reason = None;
                r.attempts.clear();
                let listed = |key: &str, s: &StageView| {
                    p[key].as_array().into_iter().flatten().any(|x| {
                        x["stage"].as_str() == Some(s.stage.as_str()) && item_of(x) == s.item
                    })
                };
                r.stages.retain(|s| !listed("reset", s));
                for s in r.stages.iter_mut().filter(|s| listed("resume", s)) {
                    s.status = "retry".into();
                }
            }
            "pipeline.run.finished" | "pipeline.run.cancelled" => {
                r.status = if topic == "pipeline.run.cancelled" {
                    "cancelled".into()
                } else {
                    p["status"].as_str().unwrap_or("ok").to_owned()
                };
                r.reason = p["reason"].as_str().map(str::to_owned);
            }
            _ => {}
        }
    }
}

/// What the plugin shares between its services and its runs.
pub struct Engine {
    ctx: Context,
    /// The session hosting these runs (other sessions' views link to it).
    session: String,
    workspace: PathBuf,
    home: PathBuf,
    allowed: Vec<String>,
    /// The global host's instance (ADR 0038): no repo of its own, and it
    /// lists every session's runs.
    global: bool,
    runs: Mutex<Runs>,
    cancels: Mutex<HashMap<String, CancellationToken>>,
    /// The last view emitted, so an unchanged one is not logged again.
    last: Mutex<String>,
}

impl Plugin for PipelinePlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let engine = Arc::new(Engine {
            ctx: ctx.clone(),
            session: self.session.clone(),
            workspace: self.workspace.clone(),
            home: self.home.clone(),
            allowed: self.allowed.clone(),
            global: self.global,
            runs: Mutex::new(Runs::default()),
            cancels: Mutex::new(HashMap::new()),
            last: Mutex::new(String::new()),
        });
        // The log so far: runs from before a restart, and those to resume.
        if let Ok(scan) =
            crate::server::sessions::scan_events(&self.log, 0, |e| e.topic.starts_with("pipeline."))
        {
            let mut runs = engine.lock();
            for e in &scan.events {
                runs.apply(&e.topic, &e.payload, &e.ts.to_rfc3339());
            }
        }
        let unfinished: Vec<String> = engine
            .lock()
            .0
            .values()
            .filter(|r| r.status == "running" && r.depth == 0)
            .map(|r| r.id.clone())
            .collect();
        ctx.provide(svc("tool@1"), Arc::new(Tools(Arc::clone(&engine))))?;
        ctx.provide(svc("ui@1"), Arc::new(Ui(Arc::clone(&engine))))?;
        ctx.provide(svc("command@1"), Arc::new(Commands(Arc::clone(&engine))))?;
        for run in unfinished {
            let e = Arc::clone(&engine);
            ctx.spawn(async move { e.drive(run).await })?;
        }
        let e = Arc::clone(&engine);
        let stop = ctx.cancel_token();
        ctx.spawn(async move { e.follow_others(stop).await })?;
        Ok(())
    }
}

impl Engine {
    fn lock(&self) -> std::sync::MutexGuard<'_, Runs> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Logs a `pipeline.*` event, folds it in, redraws.
    fn emit(&self, topic: &str, payload: Value) {
        if let Err(error) = self.ctx.emit(topic, payload.clone()) {
            tracing::warn!(%error, topic, "pipeline: could not log");
        }
        self.lock()
            .apply(topic, &payload, &chrono::Utc::now().to_rfc3339());
        if let Some(run) = payload["run"].as_str() {
            self.share(run);
        }
        self.publish();
    }

    /// Where every session's runs are summed up, so each session's view
    /// lists the others' too: `$PDH_HOME/pipeline-runs/<run>.json`.
    fn shared_dir(&self) -> PathBuf {
        self.home.join("pipeline-runs")
    }

    /// Writes a run's summary for the other sessions' views.
    fn share(&self, run: &str) {
        let Some(r) = self.view(run).filter(|r| r.depth == 0) else {
            return;
        };
        let summary = json!({ "run": r.id, "name": r.name, "status": r.status, "session": self.session,
            "repo": r.repo, "input": r.input.lines().find(|l| !l.trim().is_empty()).unwrap_or(""),
            "badges": badges(&r), "updated": chrono::Utc::now().to_rfc3339() });
        let dir = self.shared_dir();
        let _ = std::fs::create_dir_all(&dir);
        let tmp = dir.join(format!(".{run}.{}.tmp", uuid::Uuid::now_v7().simple()));
        if std::fs::write(&tmp, summary.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, dir.join(format!("{run}.json")));
        }
    }

    /// Draws the view, then redraws it whenever another session's run
    /// changes (its summary file is replaced, which touches the folder), so
    /// "Runs in other sessions" never shows a finished run as running.
    async fn follow_others(&self, stop: CancellationToken) {
        let stamp = |dir: &Path| std::fs::metadata(dir).and_then(|m| m.modified()).ok();
        let dir = self.shared_dir();
        let mut seen = stamp(&dir);
        self.publish();
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
            }
            let now = stamp(&dir);
            if now != seen {
                seen = now;
                self.publish();
            }
        }
    }

    /// Runs other sessions host, newest first.
    fn others(&self, own: &BTreeMap<String, RunView>) -> Vec<Value> {
        let mut out: Vec<Value> = std::fs::read_dir(self.shared_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .filter_map(|t| serde_json::from_str::<Value>(&t).ok())
            .filter(|v| {
                v["session"] != self.session.as_str()
                    && !own.contains_key(v["run"].as_str().unwrap_or_default())
            })
            .collect();
        out.sort_by(|a, b| b["updated"].as_str().cmp(&a["updated"].as_str()));
        out.truncate(if self.global { 10 } else { 5 });
        out
    }

    /// Where pipelines are looked up besides `$PDH_HOME/pipelines`: this
    /// session's repo (the global host has none).
    fn repo_dir(&self) -> Option<&Path> {
        (!self.global).then_some(self.workspace.as_path())
    }

    pub fn view(&self, run: &str) -> Option<RunView> {
        self.lock().0.get(run).cloned()
    }

    fn service(&self, name: &str) -> Result<pdh_kernel::Service, String> {
        self.ctx
            .inject(&svc(name))
            .ok()
            .flatten()
            .ok_or_else(|| format!("pipelines need {name} (the factory patch: /patch factory)"))
    }

    fn agent_allowed(&self, agent: &str) -> bool {
        if self.allowed.is_empty() {
            agent != "self-improve" && agent != "selfhost"
        } else {
            self.allowed.iter().any(|a| a == agent)
        }
    }

    /// A definition by name or inline, checked.
    fn definition(
        &self,
        name: Option<&str>,
        inline: Option<&Value>,
        repo: &Path,
    ) -> Result<(String, Def), String> {
        let (name, def) = match (name, inline) {
            (_, Some(v)) if !v.is_null() => {
                let def = Def::from_value(v)?;
                (
                    def.pipeline.name.clone().unwrap_or_else(|| "inline".into()),
                    def,
                )
            }
            (Some(n), _) => {
                let (_, def) = def::find(n, &self.home, Some(repo))?;
                (n.to_owned(), def)
            }
            _ => return Err("needs `name` (pipeline.list) or `definition`".into()),
        };
        def.validate(&|a| self.agent_allowed(a))?;
        Ok((name, def))
    }

    /// Starts a run in the background: its id.
    pub fn start(
        self: &Arc<Self>,
        name: Option<&str>,
        inline: Option<&Value>,
        input: &str,
        repo: Option<&str>,
    ) -> Result<String, String> {
        let dir = match repo {
            Some(r) => PathBuf::from(r),
            None if self.global => return Err("give the repo folder to run it in".into()),
            None => self.workspace.clone(),
        };
        let (repo, base) = checkout(&dir)?;
        let (name, def) = self.definition(name, inline, &repo)?;
        let id = self.begin(&name, &def, input, &repo, &base, 0, None)?;
        let e = Arc::clone(self);
        let run = id.clone();
        self.ctx
            .spawn(async move { e.drive(run).await })
            .map_err(|e| e.to_string())?;
        Ok(id)
    }

    /// Logs a run's start: its id.
    #[allow(clippy::too_many_arguments)]
    fn begin(
        &self,
        name: &str,
        def: &Def,
        input: &str,
        repo: &Path,
        base: &str,
        depth: usize,
        parent: Option<&str>,
    ) -> Result<String, String> {
        let uuid = pdh_log::SessionId::new().0.simple().to_string();
        let id = format!("r-{}", &uuid[uuid.len() - 8..]);
        let def_json = serde_json::to_value(def).map_err(|e| e.to_string())?;
        self.emit(
            "pipeline.run.started",
            json!({ "run": id, "name": name, "def": def_json, "input": input, "repo": repo,
                    "base": base, "depth": depth, "parent": parent }),
        );
        Ok(id)
    }

    /// Goes on with a failed or cancelled run from where it stopped: an
    /// agent or implement stage with a session picks that session up (its
    /// answer if it has one by now, else it is asked to carry on); any other
    /// stopped stage runs again.
    pub fn retry(self: &Arc<Self>, run: &str) -> Result<(), String> {
        let r = self.view(run).ok_or_else(|| format!("no run {run}"))?;
        if r.depth > 0 {
            return Err(format!("{run} runs inside another run: retry that one"));
        }
        let busy = self
            .cancels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(run);
        if busy || !matches!(r.status.as_str(), "failed" | "cancelled") {
            return Err(format!(
                "{run} is {}: only a stopped run can be retried",
                r.status
            ));
        }
        let (mut resume, mut reset) = (Vec::new(), Vec::new());
        for s in r.stages.iter().filter(|s| s.status == "failed") {
            let kind = r
                .def
                .stages
                .iter()
                .find(|d| d.id == s.stage)
                .map(|d| d.kind);
            let at = json!({ "stage": s.stage, "item": s.item });
            if matches!(kind, Some(def::Kind::Agent | def::Kind::Implement)) && s.session.is_some()
            {
                resume.push(at);
            } else {
                reset.push(at);
            }
        }
        self.emit(
            "pipeline.run.retried",
            json!({ "run": run, "resume": resume, "reset": reset }),
        );
        let (e, run) = (Arc::clone(self), run.to_owned());
        self.ctx
            .spawn(async move { e.drive(run).await })
            .map_err(|e| e.to_string())
    }

    pub fn cancel(&self, run: &str) -> Result<(), String> {
        let token = self
            .cancels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(run)
            .cloned()
            .ok_or_else(|| format!("no running pipeline {run}"))?;
        token.cancel();
        Ok(())
    }

    /// The view: a Run form, then the runs, newest first.
    fn tree(&self) -> Value {
        let runs = self.lock();
        let names: Vec<String> = def::list(&self.home, self.repo_dir())
            .iter()
            .filter_map(|p| p["name"].as_str().map(str::to_owned))
            .collect();
        let repo = self
            .repo_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_default();
        let mut children = vec![json!({
            "type": "form", "submit": "run", "submit_label": "Run pipeline",
            "fields": [
                { "name": "pipeline", "label": format!("Pipeline ({})", names.join(", ")),
                  "value": names.first().cloned().unwrap_or_default() },
                { "name": "repo", "label": "Repo folder", "value": repo },
                { "name": "input", "label": "Input (the issue, the change to make…)", "value": "" },
            ] })];
        if runs.0.is_empty() {
            children.push(json!({ "type": "markdown", "text":
                "No runs yet. Start one here, with `/pipeline <name> <input>`, or ask: *run issue-to-pr on this repo: …*" }));
        }
        for r in runs.0.values().rev().filter(|r| r.depth == 0).take(10) {
            children.push(run_card(r));
        }
        let others = self.others(&runs.0);
        if !others.is_empty() {
            let heading = if self.global {
                "**Runs**"
            } else {
                "**Runs in other sessions**"
            };
            children.push(json!({ "type": "markdown", "text": heading }));
        }
        for o in others {
            children.push(json!({ "type": "panel",
                "title": format!("{} · {}", o["name"].as_str().unwrap_or("?"), o["status"].as_str().unwrap_or("?")),
                "children": [
                    { "type": "markdown", "text": format!("`{}` · {}", o["run"].as_str().unwrap_or_default(), o["input"].as_str().unwrap_or_default()) },
                    { "type": "badges", "items": o["badges"] },
                    { "type": "button", "label": "Open the session running it", "command": "open", "args": { "session": o["session"] } },
                ] }));
            let button = match o["status"].as_str() {
                Some("failed" | "cancelled") => Some("Retry"),
                Some("running") => Some("Cancel"),
                _ => None,
            };
            if let Some(label) = button
                && let Some(kids) = children
                    .last_mut()
                    .and_then(|p| p["children"].as_array_mut())
            {
                kids.push(
                    json!({ "type": "button", "label": label, "command": label.to_lowercase(),
                    "args": { "run": o["run"], "session": o["session"] } }),
                );
            }
        }
        json!({ "type": "panel", "title": "Pipelines", "children": children })
    }

    /// Emits the view when it changed.
    fn publish(&self) {
        let tree = self.tree();
        let running = self
            .lock()
            .0
            .values()
            .filter(|r| r.status == "running")
            .count();
        let title = if running > 0 {
            format!("Pipelines {running}")
        } else {
            "Pipelines".into()
        };
        let key = format!("{title}{tree}");
        {
            let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
            if *last == key {
                return;
            }
            *last = key;
        }
        if let Err(error) = self.ctx.emit(
            "ui.view.updated",
            json!({ "plugin": ID, "view": VIEW, "tree": tree, "region": "global", "title": title }),
        ) {
            tracing::warn!(%error, "pipeline: the view");
        }
    }
}

/// The git checkout `dir` is in, and its branch.
fn checkout(dir: &Path) -> Result<(PathBuf, String), String> {
    let top = crate::git::git(dir, &["rev-parse", "--show-toplevel"])
        .map_err(|e| format!("{} is not in a git repository: {e}", dir.display()))?;
    let top = PathBuf::from(top);
    let base = crate::git::git(&top, &["symbolic-ref", "--short", "HEAD"])
        .map_err(|e| format!("{}: not on a branch: {e}", top.display()))?;
    Ok((top, base))
}

/// A run's stages as badges.
fn badges(r: &RunView) -> Value {
    let mut out = Vec::new();
    for (i, st) in r.def.stages.iter().enumerate() {
        let views: Vec<&StageView> = r.stages.iter().filter(|s| s.stage == st.id).collect();
        let lane = r.def.lane().is_some_and(|l| l.contains(&i));
        if views.is_empty() {
            out.push(json!({ "label": format!("· {}", st.id), "tone": "" }));
        }
        for s in views {
            let (mark, tone) = mark(&s.status);
            let label = match (lane, s.item) {
                (true, Some(n)) => format!("{mark} {} #{}", st.id, n + 1),
                _ => format!("{mark} {}", st.id),
            };
            out.push(json!({ "label": label, "tone": tone }));
        }
    }
    json!(out)
}

fn mark(status: &str) -> (&'static str, &'static str) {
    match status {
        "ok" => ("✓", "ok"),
        "failed" => ("✗", "error"),
        "skipped" => ("–", ""),
        "waiting" => ("⏸", "warn"),
        _ => ("⏳", "user"),
    }
}

/// One run: its stages as badges, then what needs you.
fn run_card(r: &RunView) -> Value {
    let mut lines = Vec::new();
    for st in &r.def.stages {
        for s in r.stages.iter().filter(|s| s.stage == st.id) {
            if let Some(session) = &s.session {
                lines.push(
                    json!({ "type": "button", "label": format!("Open {}", match s.item {
                    Some(n) => format!("{} #{}", st.id, n + 1),
                    None => st.id.clone(),
                }), "command": "open", "args": { "session": session } }),
                );
            }
        }
    }
    let mut children = vec![json!({ "type": "markdown", "text": format!(
        "`{}` · `{}` · {}", r.id, r.repo.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        r.input.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(160).collect::<String>()) })];
    children.push(json!({ "type": "badges", "items": badges(r) }));
    if let Some(waiting) = r.stages.iter().find(|s| s.status == "waiting") {
        let text = match waiting.paused {
            Some(steps) => format!(
                "**Waiting for you:** continue `{}` (paused at {steps} steps).",
                waiting.stage
            ),
            None => format!(
                "**Waiting for you:** approve `{}` in the approval bar (Y / N).",
                waiting.stage
            ),
        };
        children.push(json!({ "type": "markdown", "text": text }));
    }
    if let Some(reason) = &r.reason {
        children.push(
            json!({ "type": "markdown", "text": format!("**{}:** {reason}",
            if r.status == "cancelled" { "Cancelled" } else { "Stopped" }) }),
        );
    }
    for s in r.stages.iter().filter(|s| s.status == "failed") {
        if let Some(reason) = &s.reason {
            children.push(json!({ "type": "entry", "tag": s.stage, "tone": "error",
                "text": reason.lines().next().unwrap_or_default(), "detail": reason }));
        }
    }
    children.extend(lines);
    if r.status == "running" {
        children.push(json!({ "type": "button", "label": "Cancel", "command": "cancel", "args": { "run": r.id } }));
    }
    if r.status == "failed" || r.status == "cancelled" {
        children.push(json!({ "type": "button", "label": "Retry", "command": "retry", "args": { "run": r.id } }));
    }
    json!({ "type": "panel", "title": format!("{} · {}", r.name, r.status), "children": children })
}

struct Tools(Arc<Engine>);

fn specs() -> Value {
    json!([
        { "name": "pipeline.list", "description": "The pipelines you can run (pipelines/*.toml, $PDH_HOME/pipelines, the repo's .pdh/pipelines): name, what it does, its stages.",
          "input_schema": { "type": "object", "properties": {} } },
        { "name": "pipeline.run", "description": "Start a pipeline run in the background: a declared sequence of stages (agent sessions, a change in a worktree, the repo's checks, a review, a human approval, a merge). Give `name` (from pipeline.list) or `definition` (an inline pipeline as JSON: {pipeline: {description, limits}, stage: [{id, kind, prompt, ...}]}, the same shape as the TOML files), the `input` its stages read as {{input}}, and the `repo` folder (default: this session's workspace). Returns the run id; pipeline.status follows it.",
          "input_schema": { "type": "object", "properties": {
              "name": { "type": "string" }, "definition": { "type": "object" },
              "input": { "type": "string" }, "repo": { "type": "string" } }, "required": ["input"] } },
        { "name": "pipeline.status", "description": "Runs and their stages (or one run): status, each stage's result, what it waits for.",
          "input_schema": { "type": "object", "properties": { "run": { "type": "string" } } } },
        { "name": "pipeline.retry", "description": "Go on with a failed or cancelled run from where it stopped: a stage whose session is still there picks it up (its answer, or it is asked to carry on), any other stopped stage runs again.",
          "input_schema": { "type": "object", "properties": { "run": { "type": "string" } }, "required": ["run"] } },
        { "name": "pipeline.cancel", "description": "Stop a running pipeline. Its sessions and tasks stay for you to look at.",
          "input_schema": { "type": "object", "properties": { "run": { "type": "string" } }, "required": ["run"] } },
    ])
}

fn status_json(r: &RunView) -> Value {
    json!({ "run": r.id, "name": r.name, "status": r.status, "reason": r.reason, "repo": r.repo,
        "stages": r.stages.iter().map(|s| json!({ "stage": s.stage, "item": s.item, "status": s.status,
            "session": s.session, "task": s.task, "reason": s.reason,
            "result": s.result.get("text").map_or_else(|| s.result.clone(), |t| json!(t.as_str().map(|t| t.chars().take(600).collect::<String>()))) })).collect::<Vec<_>>() })
}

impl Tools {
    fn invoke(&self, name: &str, input: &Value) -> Result<Value, String> {
        let e = &self.0;
        match name {
            "pipeline.list" => Ok(json!(def::list(&e.home, e.repo_dir()))),
            "pipeline.run" => {
                let id = e.start(
                    input["name"].as_str(),
                    input.get("definition"),
                    input["input"].as_str().unwrap_or_default(),
                    input["repo"].as_str(),
                )?;
                Ok(
                    json!({ "run": id, "note": "started; pipeline.status follows it, and the Pipelines tab shows it" }),
                )
            }
            "pipeline.status" => {
                let runs = e.lock();
                Ok(match input["run"].as_str() {
                    Some(id) => status_json(runs.0.get(id).ok_or_else(|| format!("no run {id}"))?),
                    None => json!(
                        runs.0
                            .values()
                            .rev()
                            .take(10)
                            .map(status_json)
                            .collect::<Vec<_>>()
                    ),
                })
            }
            "pipeline.retry" => {
                let id = input["run"].as_str().ok_or("needs `run`")?;
                e.retry(id)?;
                Ok(json!({ "run": id, "retried": true }))
            }
            "pipeline.cancel" => {
                let id = input["run"].as_str().ok_or("needs `run`")?;
                e.cancel(id)?;
                Ok(json!({ "run": id, "cancelled": true }))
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
                    Ok(json!({ "result": match self.invoke(name, &args["input"]) {
                        Ok(output) => json!({ "status": "ok", "output": output }),
                        Err(message) => json!({ "status": "error", "message": message }),
                    } }))
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

struct Ui(Arc<Engine>);

impl Ui {
    /// The global host's Run form (ADR 0038): the host has no approval bar
    /// (`tool-registry@1`), so the run goes to a new, ordinary session in
    /// the repo ("Pipeline: <name>", profile `coding` with the `factory`
    /// patch, started idle) that hosts it as its own form would: its gates
    /// ask there, and the host's view lists it under Runs with "Open the
    /// session running it". `profile` in the args replaces `coding` (and
    /// then no patch is added: that profile brings its own pipeline).
    async fn host_run(&self, args: &Value) -> Result<Value, String> {
        let e = &self.0;
        let input = args["input"].as_str().unwrap_or_default();
        if input.trim().is_empty() {
            return Err("give the pipeline an input".into());
        }
        let text = |k: &str| args[k].as_str().map(str::trim).filter(|t| !t.is_empty());
        let repo = text("repo").ok_or("give the repo folder to run it in")?;
        let (repo, _) = checkout(Path::new(repo))?;
        // Checked here first, so a bad name starts no session.
        let definition = args.get("definition").filter(|d| !d.is_null());
        let (name, _) = e.definition(text("pipeline"), definition, &repo)?;
        let (profile, patches) = match text("profile") {
            Some(p) => (p.to_owned(), json!([])),
            None => ("coding".to_owned(), json!(["factory"])),
        };
        let sessions = e.service("sessions@1")?;
        let started = sessions
            .call(
                "start",
                json!({ "workspace": repo, "idle": true, "title": format!("Pipeline: {name}"),
                        "profile": profile, "patches": patches, "notify": false }),
            )
            .await
            .map_err(|e| e.to_string())?;
        let session = started["id"]
            .as_str()
            .ok_or("the new session has no id")?
            .to_owned();
        let answer = sessions
            .call(
                "command",
                json!({ "id": session, "plugin": ID, "command": "run", "args": {
                    "pipeline": text("pipeline"), "definition": definition,
                    "repo": repo, "input": input } }),
            )
            .await
            .map_err(|e| e.to_string())
            .and_then(|answer| match answer["run"].as_str() {
                Some(run) => Ok(run.to_owned()),
                None => Err(format!(
                    "the session {session} did not start it: {}",
                    answer["note"].as_str().unwrap_or("no answer")
                )),
            });
        let run = match answer {
            Ok(run) => run,
            Err(error) => {
                // Don't leave the empty session behind (best effort).
                if let Err(cleanup) = sessions.call("delete", json!({ "id": session })).await {
                    tracing::warn!(%cleanup, %session, "pipeline: could not delete its host");
                }
                return Err(error);
            }
        };
        // Its summary is written by now: list it under Runs.
        e.publish();
        Ok(json!({
            "note": format!(
                "started pipeline run `{run}` in a new session, \"Pipeline: {name}\": its approvals ask there (Runs → Open the session running it)"
            ),
            "run": run,
            "session": session,
        }))
    }

    /// Retry or Cancel, here or in the session that hosts the run (the
    /// global host's view lists every session's runs, ADR 0038).
    async fn elsewhere(&self, command: &str, args: &Value) -> Result<Value, String> {
        let e = &self.0;
        let run = args["run"].as_str().ok_or("needs `run`")?;
        if e.view(run).is_some() {
            return if command == "retry" {
                e.retry(run)?;
                Ok(json!({ "note": format!("retrying `{run}`") }))
            } else {
                e.cancel(run)?;
                Ok(Value::Null)
            };
        }
        let host = args["session"]
            .as_str()
            .ok_or_else(|| format!("no run {run} here"))?;
        let sessions = e.service("sessions@1")?;
        let answer = sessions
            .call(
                "command",
                json!({ "id": host, "plugin": ID, "command": command, "args": { "run": run } }),
            )
            .await
            .map_err(|e| e.to_string())?;
        // The hosting session's own answer (`{note}`).
        Ok(answer)
    }

    fn command(&self, name: &str, args: &Value) -> Result<Value, String> {
        let e = &self.0;
        match name {
            "open" => {
                let session = args["session"].as_str().ok_or("needs `session`")?;
                Ok(json!({ "action": { "kind": "open-session", "session": session } }))
            }
            "run" => {
                let input = args["input"].as_str().unwrap_or_default();
                if input.trim().is_empty() {
                    return Err("give the pipeline an input".into());
                }
                let repo = args["repo"].as_str().filter(|r| !r.trim().is_empty());
                let name = args["pipeline"].as_str().filter(|n| !n.trim().is_empty());
                let id = e.start(name, args.get("definition"), input, repo)?;
                Ok(json!({ "note": format!("started pipeline run `{id}`"), "run": id }))
            }
            other => Err(format!("no command {other}")),
        }
    }
}

impl ServiceObj for Ui {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "views" => Ok(json!([VIEW])),
                "render" => Ok(self.0.tree()),
                "state" => Ok(Value::Null),
                "command" => {
                    if args["plugin"] != ID {
                        return Ok(Value::Null);
                    }
                    let name = args["name"].as_str().unwrap_or_default();
                    let result = if name == "retry" || name == "cancel" {
                        self.elsewhere(name, &args["args"]).await
                    } else if name == "run" && self.0.global {
                        self.host_run(&args["args"]).await
                    } else {
                        self.command(name, &args["args"])
                    };
                    let result = match result {
                        Ok(v) => v,
                        Err(note) => json!({ "note": note }),
                    };
                    Ok(json!({ "result": result }))
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

/// `/pipeline <name> <input>`.
struct Commands(Arc<Engine>);

impl ServiceObj for Commands {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "available" => Ok(
                    json!([{ "name": "pipeline", "aliases": ["pipe"], "plugin": ID,
                    "summary": "Run a pipeline: /pipeline <name> <input> (the Pipelines tab follows it)",
                    "args": "<name> <input>", "category": "factory" }]),
                ),
                "complete" => Ok(json!([])),
                "run" => {
                    if args["plugin"] != ID {
                        return Ok(Value::Null);
                    }
                    let text = args["args"].as_str().unwrap_or_default().trim();
                    let result = match text.split_once(char::is_whitespace) {
                        None if text.is_empty() => {
                            let names: Vec<String> =
                                def::list(&self.0.home, Some(&self.0.workspace))
                                    .iter()
                                    .filter_map(|p| p["name"].as_str().map(str::to_owned))
                                    .collect();
                            json!({ "note": format!("/pipeline <name> <input>; pipelines: {}", names.join(", ")) })
                        }
                        None => {
                            json!({ "note": format!("/pipeline {text} <input>: what should it work on?") })
                        }
                        Some((name, input)) => {
                            let repo = args["context"]["workspace"].as_str();
                            match self.0.start(Some(name), None, input.trim(), repo) {
                                Ok(id) => {
                                    json!({ "note": format!("started pipeline `{name}` as run `{id}`: see the Pipelines tab") })
                                }
                                Err(e) => json!({ "note": e }),
                            }
                        }
                    };
                    Ok(json!({ "result": result }))
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}
