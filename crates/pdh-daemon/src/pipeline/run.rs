//! Running a pipeline (ADR 0027): the stages in order, a fan-out's items
//! in parallel, failures sent back to an earlier stage's session, every
//! step logged. What the log says is done is not done again, so the same
//! code starts a run and resumes one after a restart.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::def::{self, Kind, Output, Stage};
use super::{Engine, RunView, StageView};

/// A failed stage: what it found, and why it failed.
type Failed = (Value, String);

/// How long a wait past a pause (`wait {paused}`) runs before the stage
/// looks again whether you said yes: past a yes, the continuation is on
/// the stage's clock again, at most this late.
const PAUSED_POLL_S: u64 = if cfg!(test) { 1 } else { 10 };

/// A minute of a run's `limits.minutes` (a second in tests).
const RUN_MINUTE_S: u64 = if cfg!(test) { 1 } else { 60 };

fn fail(why: impl Into<String>) -> Failed {
    (Value::Null, why.into())
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())
}

/// The last fenced JSON block in an answer.
fn last_json(text: &str) -> Option<Value> {
    let mut found = None;
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let body_start = after.find('\n').map_or(0, |n| n + 1);
        let Some(end) = after[body_start..].find("```") else {
            break;
        };
        if let Ok(v) = serde_json::from_str::<Value>(after[body_start..body_start + end].trim()) {
            found = Some(v);
        }
        rest = &after[body_start + end + 3..];
    }
    found
}

/// `pdh/sub-1234abcd` → the task id `sub-1234abcd`.
fn task_id(branch: &str) -> String {
    branch.trim_start_matches("pdh/").to_owned()
}

impl Engine {
    /// Runs (or resumes) a run to its end and logs how it ended.
    pub(crate) async fn drive(self: Arc<Self>, run: String) {
        // A resumed run starts while the session still mounts: wait (a
        // little) for the services its stages use.
        for _ in 0..100 {
            if ["sessions@1", "tasks@1", "tool-registry@1"]
                .iter()
                .all(|s| self.service(s).is_ok())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let token = CancellationToken::new();
        self.cancels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(run.clone(), token.clone());
        let minutes = self
            .view(&run)
            .map_or(240, |r| r.def.pipeline.limits.minutes);
        let mut exec = Arc::clone(&self).execute(run.clone());
        // The run's time, from now (a resumed run starts its clock again),
        // without the time its stages wait for you to continue a paused
        // session: that is folded from the log's times, so a pause that
        // spans a restart counts only from here.
        let start = tokio::time::Instant::now();
        let limit = Duration::from_secs(minutes * RUN_MINUTE_S);
        let paused_before = self
            .view(&run)
            .map(|r| r.paused_for(chrono::Utc::now()))
            .unwrap_or_default();
        let mut wake = start + limit;
        let outcome = loop {
            tokio::select! {
                () = token.cancelled() => break Err("cancelled".to_owned()),
                r = &mut exec => break r,
                () = tokio::time::sleep_until(wake) => {
                    let Some(view) = self.view(&run) else {
                        break Err("the run is gone".to_owned());
                    };
                    let now = tokio::time::Instant::now();
                    let paused = view.paused_for(chrono::Utc::now()).saturating_sub(paused_before);
                    let deadline = start + limit + paused;
                    // A stage waiting for you to continue its paused
                    // session holds the clock (cancel still stops it).
                    if view.stages.iter().any(|s| s.paused.is_some()) {
                        wake = now + Duration::from_secs(PAUSED_POLL_S);
                    } else if now < deadline {
                        wake = deadline;
                    } else {
                        break Err(format!("ran out of time ({minutes} min)"));
                    }
                }
            }
        };
        self.cancels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&run);
        match outcome {
            Ok(()) => self.emit(
                "pipeline.run.finished",
                json!({ "run": run, "status": "ok" }),
            ),
            Err(why) if token.is_cancelled() => {
                // A gate it waited at is answered, so no approval is left up.
                let waiting: Vec<StageView> = self
                    .view(&run)
                    .map(|r| {
                        r.stages
                            .into_iter()
                            .filter(|s| s.status == "waiting" && s.paused.is_none())
                            .collect()
                    })
                    .unwrap_or_default();
                for s in waiting {
                    let call_id =
                        format!("pipeline:{run}:{}:{}", s.stage, s.item.map_or(0, |n| n + 1));
                    if let Err(error) = self.ctx.emit(
                        "tool.call.approval.resolved",
                        json!({ "call_id": call_id, "approved": false, "cancelled": true }),
                    ) {
                        tracing::warn!(%error, "pipeline: closing a gate");
                    }
                }
                self.emit(
                    "pipeline.run.cancelled",
                    json!({ "run": run, "reason": why }),
                );
            }
            Err(why) => self.emit(
                "pipeline.run.finished",
                json!({ "run": run, "status": "failed", "reason": why }),
            ),
        }
    }

    /// The run's stages: before a fan-out, its items in parallel, after it.
    fn execute(
        self: Arc<Self>,
        run: String,
    ) -> futures_util::future::BoxFuture<'static, Result<(), String>> {
        Box::pin(async move {
            let view = self.view(&run).ok_or("the run is gone")?;
            let def = view.def.clone();
            let n = def.stages.len();
            let Some(lane) = def.lane() else {
                return self.segment(&run, 0..n, None).await;
            };
            self.segment(&run, 0..lane.start, None).await?;
            let ctx = self.view(&run).ok_or("the run is gone")?.context(None);
            let path = def.stages[lane.start].for_each.clone().unwrap_or_default();
            let items: Vec<Value> = def::lookup(&ctx, &path)
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| format!("for_each {path}: not a list"))?;
            if items.is_empty() {
                return Err(format!("for_each {path}: the list is empty"));
            }
            if items.len() > def::MAX_FAN_OUT * 4 {
                return Err(format!("for_each {path}: {} items, too many", items.len()));
            }
            let permits = Arc::new(tokio::sync::Semaphore::new(
                def.pipeline.limits.fan_out.max(1),
            ));
            let lanes = items.into_iter().enumerate().map(|(i, item)| {
                let (me, permits, lane, run) = (
                    Arc::clone(&self),
                    Arc::clone(&permits),
                    lane.clone(),
                    run.clone(),
                );
                async move {
                    let _turn = permits.acquire_owned().await.map_err(|e| e.to_string())?;
                    me.segment(&run, lane, Some((i, item))).await
                }
            });
            for result in futures_util::future::join_all(lanes).await {
                result?;
            }
            self.segment(&run, lane.end..n, None).await
        })
    }

    /// Stages `range`, for one fan-out item or none.
    async fn segment(
        self: &Arc<Self>,
        run: &str,
        range: Range<usize>,
        item: Option<(usize, Value)>,
    ) -> Result<(), String> {
        let idx = item.as_ref().map(|(n, _)| *n);
        let mut i = range.start;
        while i < range.end {
            let view = self.view(run).ok_or("the run is gone")?;
            let st = view.def.stages[i].clone();
            if view
                .stage(&st.id, idx)
                .is_some_and(|s| matches!(s.status.as_str(), "ok" | "skipped"))
            {
                i += 1;
                continue;
            }
            let ctx = view.context(item.as_ref().map(|(n, v)| (*n, v)));
            let at = json!({ "run": run, "stage": st.id, "item": idx });
            if !def::holds(st.when.as_deref(), &ctx)? {
                self.emit(
                    "pipeline.stage.finished",
                    with(&at, json!({ "status": "skipped" })),
                );
                i += 1;
                continue;
            }
            match self.stage(run, &view, &st, item.as_ref(), &ctx).await {
                Ok(result) => {
                    self.emit(
                        "pipeline.stage.finished",
                        with(&at, json!({ "status": "ok", "result": result })),
                    );
                    i += 1;
                }
                Err((result, why)) => {
                    self.emit(
                        "pipeline.stage.finished",
                        with(
                            &at,
                            json!({ "status": "failed", "result": result, "reason": why }),
                        ),
                    );
                    let tries = view
                        .attempts
                        .get(&(st.id.clone(), idx))
                        .copied()
                        .unwrap_or(0);
                    let Some(f) = st.on_fail.as_ref().filter(|f| tries < f.max) else {
                        return Err(format!("{}: {why}", st.id));
                    };
                    let target = view.def.index(&f.goto).ok_or("bad on_fail.goto")?;
                    if target < range.start {
                        return Err(format!(
                            "{}: {why} (on_fail.goto {} is outside this fan-out item)",
                            st.id, f.goto
                        ));
                    }
                    let mut ctx2 = ctx.clone();
                    ctx2["stages"][&st.id] = result;
                    let say = def::render(&f.say, &ctx2)
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| why.clone());
                    self.emit(
                        "pipeline.stage.retry",
                        with(&at, json!({ "attempt": tries + 1, "goto": f.goto })),
                    );
                    let prev = view
                        .stage(&f.goto, idx)
                        .cloned()
                        .ok_or_else(|| format!("{}: no session to send the fix to", f.goto))?;
                    let tgt = view.def.stages[target].clone();
                    let new = self
                        .follow_up(run, &tgt, &prev, &say)
                        .await
                        .map_err(|e| format!("{}: {e}", f.goto))?;
                    let reset: Vec<&str> = view.def.stages[target + 1..=i]
                        .iter()
                        .map(|s| s.id.as_str())
                        .collect();
                    self.emit(
                        "pipeline.stage.reset",
                        json!({ "run": run, "item": idx, "stages": reset }),
                    );
                    self.emit(
                        "pipeline.stage.finished",
                        json!({ "run": run, "stage": tgt.id, "item": idx, "status": "ok", "result": new }),
                    );
                    i = target + 1;
                }
            }
        }
        Ok(())
    }

    /// One stage: what it found, or why it failed.
    async fn stage(
        self: &Arc<Self>,
        run: &str,
        view: &RunView,
        st: &Stage,
        item: Option<&(usize, Value)>,
        ctx: &Value,
    ) -> Result<Value, Failed> {
        let idx = item.map(|(n, _)| *n);
        let at = json!({ "run": run, "stage": st.id, "item": idx });
        let prompt = || def::render(st.prompt.as_deref().unwrap_or_default(), ctx).map_err(fail);
        // A stage the log says is under way (a restart): pick it up. One
        // waiting for you to continue its paused session is under way too.
        // A retried one (`retry`): the same, after a look at what its
        // session did since.
        let in_flight = view
            .stage(&st.id, idx)
            .filter(|s| {
                matches!(s.status.as_str(), "running" | "retry" | "waiting") && s.session.is_some()
            })
            .cloned();
        let retry = in_flight.as_ref().filter(|s| s.status == "retry").cloned();
        if let Some(s) = &retry {
            // Running again, with what it started with.
            self.emit("pipeline.stage.started", with(&s.started, at.clone()));
        }
        match st.kind {
            Kind::Agent => {
                let session = match &in_flight {
                    Some(s) => s.session.clone().unwrap_or_default(),
                    None => {
                        let id = self
                            .start_session(&view.repo, &prompt()?, st, &view.name)
                            .await
                            .map_err(fail)?;
                        self.emit(
                            "pipeline.stage.started",
                            with(&at, json!({ "session": id })),
                        );
                        id
                    }
                };
                let text = match &retry {
                    Some(s) => self.pick_up(&at, &session, st, s).await,
                    None => self.wait_turn(&at, &session, st.timeout_s, None).await,
                }
                .map_err(fail)?;
                agent_result(st, session, text)
            }
            Kind::Implement => {
                let (session, wt, branch, start) = match &in_flight {
                    Some(s) => (
                        s.session.clone().unwrap_or_default(),
                        PathBuf::from(s.started["worktree"].as_str().unwrap_or_default()),
                        s.started["branch"].as_str().unwrap_or_default().to_owned(),
                        s.started["start"].as_str().unwrap_or_default().to_owned(),
                    ),
                    None => {
                        let prompt = prompt()?;
                        let (repo, home) = (view.repo.clone(), self.home.clone());
                        let (wt, branch) =
                            blocking(move || crate::subagent::new_worktree(&repo, &home, None))
                                .await
                                .and_then(|r| r)
                                .map_err(|e| fail(format!("creating a worktree: {e}")))?;
                        let start = crate::git::git(&wt, &["rev-parse", "HEAD"]).map_err(fail)?;
                        let id = self
                            .start_session(&wt, &prompt, st, &view.name)
                            .await
                            .map_err(fail)?;
                        // The task list tracks it like an agent.run worktree.
                        self.emit(
                            "subagent.started",
                            json!({ "child": id, "call_id": run, "task": prompt, "workspace": wt,
                                    "branch": branch, "repo": view.repo, "base": view.base }),
                        );
                        self.emit(
                            "pipeline.stage.started",
                            with(
                                &at,
                                json!({ "session": id, "task": task_id(&branch), "worktree": wt,
                                              "branch": branch, "start": start }),
                            ),
                        );
                        (id, wt, branch, start)
                    }
                };
                let text = match &retry {
                    Some(s) => self.pick_up(&at, &session, st, s).await,
                    None => {
                        self.wait_turn(&at, &session, st.timeout_s.or(Some(3600)), None)
                            .await
                    }
                }
                .map_err(fail)?;
                self.report(run, &session, &wt, &branch, &start, &text)
                    .await
            }
            Kind::Check | Kind::Review => {
                self.emit("pipeline.stage.started", at.clone());
                self.gate_task(view, st, idx).await
            }
            Kind::Gate => {
                let reg = self.service("tool-registry@1").map_err(fail)?;
                let done: Vec<String> = view
                    .stages
                    .iter()
                    .filter(|s| s.status == "ok")
                    .map(|s| match s.item {
                        Some(n) => format!("{} #{}", s.stage, n + 1),
                        None => s.stage.clone(),
                    })
                    .collect();
                let reason = format!(
                    "Pipeline `{}` ({run}) on {}: approve to go on past `{}`. Done: {}.",
                    view.name,
                    view.repo.display(),
                    st.id,
                    done.join(", ")
                );
                self.emit("pipeline.gate.waiting", at.clone());
                let call_id = format!("pipeline:{run}:{}:{}", st.id, idx.map_or(0, |n| n + 1));
                let answer = reg
                    .call(
                        "ask",
                        json!({ "call_id": call_id, "name": "pipeline.approve", "guarded": true, "reason": reason,
                                "input": { "run": run, "pipeline": view.name, "stage": st.id, "repo": view.repo } }),
                    )
                    .await
                    .map_err(|e| fail(e.to_string()))?;
                let approved = answer["approved"] == true;
                self.emit(
                    "pipeline.gate.resolved",
                    with(&at, json!({ "approved": approved })),
                );
                if approved {
                    Ok(json!({ "approved": true }))
                } else {
                    Err((json!({ "approved": false }), "not approved".into()))
                }
            }
            Kind::Merge => {
                self.emit("pipeline.stage.started", at.clone());
                let tasks = tasks_for(view, idx);
                if tasks.is_empty() {
                    return Err(fail("nothing to merge: no implement stage made a task"));
                }
                let svc = self.service("tasks@1").map_err(fail)?;
                let mut merged = Vec::new();
                for t in tasks {
                    let v = svc
                        .call("merge", json!({ "id": t }))
                        .await
                        .map_err(|e| fail(e.to_string()))?;
                    if v["merged"] != true {
                        return Err((
                            json!({ "merged": merged }),
                            format!("{t}: {}", v["why"].as_str().unwrap_or("not merged")),
                        ));
                    }
                    merged.push(t);
                }
                Ok(json!({ "merged": merged }))
            }
            Kind::Pipeline => {
                if view.depth + 1 >= def::MAX_DEPTH {
                    return Err(fail(format!(
                        "pipelines nest at most {} deep",
                        def::MAX_DEPTH
                    )));
                }
                let name = st.pipeline.clone().unwrap_or_default();
                let input = match &st.input {
                    Some(t) => def::render(t, ctx).map_err(fail)?,
                    None => view.input.clone(),
                };
                let (_, child_def) =
                    def::find(&name, &self.home, Some(&view.repo)).map_err(fail)?;
                child_def
                    .validate(&|a| self.agent_allowed(a))
                    .map_err(fail)?;
                let child = self
                    .begin(
                        &name,
                        &child_def,
                        &input,
                        &view.repo,
                        &view.base,
                        view.depth + 1,
                        Some(run),
                    )
                    .map_err(fail)?;
                self.emit(
                    "pipeline.stage.started",
                    with(&at, json!({ "child": child })),
                );
                let outcome = Arc::clone(self).execute(child.clone()).await;
                match &outcome {
                    Ok(()) => self.emit(
                        "pipeline.run.finished",
                        json!({ "run": child, "status": "ok" }),
                    ),
                    Err(why) => self.emit(
                        "pipeline.run.finished",
                        json!({ "run": child, "status": "failed", "reason": why }),
                    ),
                }
                outcome
                    .map(|()| json!({ "run": child }))
                    .map_err(|why| (json!({ "run": child }), why))
            }
        }
    }

    /// `check` / `review` on the stage's task(s) through `tasks@1`: the
    /// same gate as the Tasks buttons.
    async fn gate_task(
        &self,
        view: &RunView,
        st: &Stage,
        idx: Option<usize>,
    ) -> Result<Value, Failed> {
        let tasks = tasks_for(view, idx);
        if tasks.is_empty() {
            return Err(fail("no task: an implement stage must come first"));
        }
        let svc = self.service("tasks@1").map_err(fail)?;
        let only = if st.kind == Kind::Check {
            "checks"
        } else {
            "review"
        };
        let (mut answers, mut failed, mut findings) = (Vec::new(), Vec::new(), Vec::new());
        let mut verdict = "approve".to_owned();
        let at = json!({ "run": view.id, "stage": st.id, "item": idx });
        for t in &tasks {
            let check = || async {
                svc.call("check", json!({ "id": t, "only": only }))
                    .await
                    .map_err(|e| fail(e.to_string()))
            };
            let mut v = check().await?;
            // A review paused at max_steps (nobody answered its reviewer's
            // continue ask) is no verdict yet: the stage waits for you to
            // continue it (`waiting`, no deadline while paused), then
            // checks again, which takes the continued review's verdict.
            while st.kind == Kind::Review
                && v["review"]["paused"] == true
                && let Some(reviewer) = v["review"]["session"].as_str().map(str::to_owned)
            {
                let timeout = st.timeout_s.or(Some(crate::project::TIMEOUT_S));
                if let Err(why) = self.wait_turn(&at, &reviewer, timeout, None).await {
                    return Err((
                        json!({ "verdict": "paused", "session": reviewer, "results": [v] }),
                        format!("the review did not finish: {why}"),
                    ));
                }
                if self.stage_paused(&at) {
                    self.emit(
                        "pipeline.stage.resumed",
                        with(&at, json!({ "session": reviewer })),
                    );
                }
                v = check().await?;
            }
            let head = if tasks.len() > 1 {
                format!("[{t}] ")
            } else {
                String::new()
            };
            if st.kind == Kind::Review
                && let Some(r) = v.get("review").filter(|r| !r.is_null())
            {
                let line = crate::project::findings_line(r, 10);
                if !line.is_empty() {
                    findings.push(format!("{head}{line}"));
                }
                let said = r["verdict"].as_str().unwrap_or("changes");
                if said != "approve" && verdict == "approve" {
                    verdict = said.to_owned();
                }
            }
            if v["passed"] != true {
                let why = v["why"].as_str().unwrap_or("did not pass").to_owned();
                let detail: Vec<String> = v["checks"]["results"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|r| r["passed"] == false)
                    .map(|r| {
                        format!(
                            "{} ({}):\n{}",
                            r["name"].as_str().unwrap_or("?"),
                            r["command"]
                                .as_array()
                                .map(|c| c
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(" "))
                                .unwrap_or_default(),
                            r["output"].as_str().unwrap_or_default()
                        )
                    })
                    .collect();
                failed.push(format!(
                    "{head}{}",
                    if detail.is_empty() {
                        why
                    } else {
                        detail.join("\n\n")
                    }
                ));
            }
            answers.push(v);
        }
        let result = match st.kind {
            Kind::Check => {
                json!({ "passed": failed.is_empty(), "failed": failed.join("\n\n"), "results": answers })
            }
            _ => {
                json!({ "verdict": verdict, "findings": findings.join("\n"), "failed": failed.join("\n\n"), "results": answers })
            }
        };
        if failed.is_empty() {
            Ok(result)
        } else {
            let first = failed[0].lines().next().unwrap_or_default().to_owned();
            Err((result, first))
        }
    }

    /// Sends a fix to an earlier stage's session and takes its new answer.
    async fn follow_up(
        &self,
        run: &str,
        st: &Stage,
        prev: &StageView,
        say: &str,
    ) -> Result<Value, String> {
        let session = prev
            .session
            .clone()
            .or_else(|| prev.result["session"].as_str().map(str::to_owned))
            .ok_or("no session to send the fix to")?;
        let sessions = self.service("sessions@1")?;
        let sent = sessions
            .call(
                "send",
                json!({ "id": session, "text": say, "notify": false }),
            )
            .await
            .map_err(|e| e.to_string())?;
        let at = json!({ "run": run, "stage": st.id, "item": prev.item });
        let text = self
            .wait_turn(
                &at,
                &session,
                st.timeout_s.or(Some(3600)),
                sent["turn"].as_u64(),
            )
            .await?;
        match st.kind {
            Kind::Implement => {
                let field = |k: &str| {
                    prev.result[k]
                        .as_str()
                        .or_else(|| prev.started[k].as_str())
                        .unwrap_or_default()
                        .to_owned()
                };
                let (wt, branch, start) = (
                    PathBuf::from(field("worktree")),
                    field("branch"),
                    field("start"),
                );
                self.report(run, &session, &wt, &branch, &start, &text)
                    .await
                    .map_err(|(_, why)| why)
            }
            _ => agent_result(st, session, text).map_err(|(_, why)| why),
        }
    }

    /// An implement stage's end: what it left committed, reported to the
    /// task list like an agent.run.
    async fn report(
        &self,
        run: &str,
        session: &str,
        wt: &Path,
        branch: &str,
        start: &str,
        text: &str,
    ) -> Result<Value, Failed> {
        let (ws, s, msg) = (
            wt.to_path_buf(),
            start.to_owned(),
            format!(
                "pdh pipeline: {}",
                text.lines()
                    .next()
                    .unwrap_or("work")
                    .chars()
                    .take(72)
                    .collect::<String>()
            ),
        );
        let (commit, files) = blocking(move || crate::subagent::commit_since(&ws, Some(&s), &msg))
            .await
            .and_then(|r| r)
            .map_err(fail)?;
        let summary: String = text.chars().take(4000).collect();
        self.emit(
            "subagent.finished",
            json!({ "child": session, "call_id": run, "status": if files.is_empty() { "error" } else { "ok" },
                    "summary": summary, "branch": branch, "commit": commit, "files": files }),
        );
        // The task list hears that event on its own time: wait until it has.
        if let Ok(tasks) = self.service("tasks@1") {
            for _ in 0..100 {
                let t = tasks
                    .call("get", json!({ "id": task_id(branch) }))
                    .await
                    .unwrap_or(Value::Null);
                let settled = !t.is_null()
                    && t["status"] != "pending"
                    && (commit.is_none() || t["commit"].as_str() == commit.as_deref());
                if settled {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let result = json!({ "text": text, "session": session, "task": task_id(branch), "worktree": wt,
            "branch": branch, "start": start, "commit": commit, "files": files });
        if files.is_empty() {
            return Err((result, "made no changes".into()));
        }
        Ok(result)
    }

    /// A retried stage's answer from its session: the turn under way, a
    /// turn that finished after the stage failed (you carried on there
    /// yourself), a paused one's "Continue?" still open (waited on), or a
    /// new one asking it to carry on.
    async fn pick_up(
        &self,
        at: &Value,
        session: &str,
        st: &Stage,
        was: &StageView,
    ) -> Result<String, String> {
        let timeout = st.timeout_s.or(Some(3600));
        let sessions = self.service("sessions@1")?;
        let now = sessions
            .call("wait", json!({ "id": session, "timeout_s": 1 }))
            .await
            .map_err(|e| e.to_string())?;
        match now["status"].as_str() {
            Some("timeout" | "paused") => return self.wait_turn(at, session, timeout, None).await,
            Some("finished") => return Ok(now["text"].as_str().unwrap_or_default().to_owned()),
            _ => {}
        }
        let why = was.reason.clone().unwrap_or_default();
        // The turn never gave an answer (it failed or ran out of time): a
        // finished last turn is a later one.
        let turn_broke =
            why.starts_with("the session's turn failed") || why.starts_with("no answer within");
        let last = sessions
            .call("read", json!({ "id": session, "turns": 1 }))
            .await
            .map_err(|e| e.to_string())?;
        if turn_broke
            && turn_finished(&last[0])
            && let Some(text) = last[0]["answered"].as_str()
        {
            return Ok(text.to_owned());
        }
        let say = if turn_broke {
            format!("Your last turn stopped before it finished ({why}). Carry on with the task.")
        } else {
            format!("The pipeline could not use your last answer: {why}. Fix that and carry on.")
        };
        let sent = sessions
            .call(
                "send",
                json!({ "id": session, "text": say, "notify": false }),
            )
            .await
            .map_err(|e| e.to_string())?;
        self.wait_turn(at, session, timeout, sent["turn"].as_u64())
            .await
    }

    async fn start_session(
        &self,
        workspace: &Path,
        prompt: &str,
        st: &Stage,
        name: &str,
    ) -> Result<String, String> {
        let sessions = self.service("sessions@1")?;
        let v = sessions
            .call(
                "start",
                json!({ "workspace": workspace, "task": prompt, "title": format!("{name}: {}", st.id),
                        "agent": st.agent, "profile": st.profile, "notify": false, "child": true }),
            )
            .await
            .map_err(|e| e.to_string())?;
        v["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "sessions@1.start gave no id".into())
    }

    /// Whether the log has the stage at `at` waiting on a paused session.
    fn stage_paused(&self, at: &Value) -> bool {
        let (Some(run), Some(stage)) = (at["run"].as_str(), at["stage"].as_str()) else {
            return false;
        };
        let item = at["item"].as_u64().and_then(|n| usize::try_from(n).ok());
        self.view(run)
            .and_then(|r| r.stage(stage, item).map(|s| s.paused.is_some()))
            .unwrap_or(false)
    }

    /// The answer to a session's turn in progress (or its last one, if it
    /// is already over), within `timeout_s` (default 30 minutes). A turn
    /// that paused at `max_steps` (nobody answered its continue ask) puts
    /// the stage (`at`: `{run, stage, item}`) in `waiting` and waits, its
    /// clock stopped, for the person to answer its "Continue?": a yes
    /// (`pipeline.stage.resumed`) starts the clock again with the time it
    /// had left and goes on to the continuation's answer, a no fails as
    /// `incomplete`.
    async fn wait_turn(
        &self,
        at: &Value,
        session: &str,
        timeout_s: Option<u64>,
        turn: Option<u64>,
    ) -> Result<String, String> {
        let total = timeout_s.unwrap_or(1800);
        let mut deadline = Instant::now() + Duration::from_secs(total);
        let sessions = self.service("sessions@1")?;
        // The pause it waits past, and the time the stage had left then.
        let mut paused: Option<(u64, Duration)> = None;
        // Logged as waiting before a restart: running again unless the
        // session says it is still paused.
        let mut stale = self.stage_paused(at);
        let resumed = |pause: Option<u64>| {
            self.emit(
                "pipeline.stage.resumed",
                with(at, json!({ "session": session, "pause": pause })),
            );
        };
        loop {
            let ask = match paused {
                Some((pause, _)) => {
                    json!({ "id": session, "timeout_s": PAUSED_POLL_S, "paused": pause })
                }
                None => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(format!("no answer within {total} s"));
                    }
                    let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
                    json!({ "id": session, "timeout_s": secs.clamp(1, 3600), "turn": turn })
                }
            };
            let mut v = sessions
                .call("wait", ask)
                .await
                .map_err(|e| e.to_string())?;
            // Still past the pause: answered yet? A plain wait says
            // `paused` while its question is open; after a yes, the
            // continuation is the turn, on the stage's clock again.
            if let Some((pause, left)) = paused
                && v["status"] == "timeout"
            {
                v = sessions
                    .call("wait", json!({ "id": session, "timeout_s": 1 }))
                    .await
                    .map_err(|e| e.to_string())?;
                if v["status"] == "paused" && v["pause"].as_u64() == Some(pause) {
                    continue;
                }
                paused = None;
                deadline = Instant::now() + left;
                resumed(Some(pause));
            }
            match v["status"].as_str() {
                Some("paused") => {
                    let pause = v["pause"]
                        .as_u64()
                        .ok_or_else(|| format!("sessions@1.wait: paused with no pause: {v}"))?;
                    match paused {
                        Some((p, _)) if p == pause => {}
                        _ => {
                            self.emit(
                                "pipeline.stage.waiting",
                                with(
                                    at,
                                    json!({ "session": session, "reason": v["reason"],
                                            "steps": v["steps"], "pause": pause }),
                                ),
                            );
                            // A pause right after another (never seen
                            // running) keeps the time left at the first.
                            let left = paused.map_or_else(
                                || deadline.saturating_duration_since(Instant::now()),
                                |(_, left)| left,
                            );
                            paused = Some((pause, left));
                        }
                    }
                    stale = false;
                }
                Some("timeout") if stale => {
                    stale = false;
                    resumed(None);
                }
                Some("finished") => return Ok(v["text"].as_str().unwrap_or_default().to_owned()),
                Some("incomplete") => {
                    return Err(format!(
                        "the session's turn failed to finish: {}",
                        v["error"].as_str().unwrap_or("no final answer")
                    ));
                }
                Some("failed") => {
                    return Err(format!(
                        "the session's turn failed: {}",
                        v["error"].as_str().unwrap_or("unknown error")
                    ));
                }
                Some("idle") => {
                    let r = sessions
                        .call("read", json!({ "id": session, "turns": 1 }))
                        .await
                        .map_err(|e| e.to_string())?;
                    if !turn_finished(&r[0]) {
                        return Err("the session's turn failed to finish".into());
                    }
                    return r[0]["answered"]
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| "the session ended without an answer".into());
                }
                Some("timeout") => {}
                _ => return Err(format!("sessions@1.wait: {v}")),
            }
        }
    }
}

fn turn_finished(turn: &Value) -> bool {
    turn["ended"] == "finished" && turn.get("error").is_none()
}

#[cfg(test)]
#[test]
fn retry_rejects_partial_answers_from_unsuccessful_turns() {
    assert!(!turn_finished(&json!({
        "ended": "finished", "error": "stopped", "answered": "partial"
    })));
    assert!(!turn_finished(&json!({
        "ended": "incomplete", "answered": "partial"
    })));
    assert!(turn_finished(
        &json!({"ended": "finished", "answered": "done"})
    ));
}

/// An agent stage's result: its answer, and its JSON when asked for.
fn agent_result(st: &Stage, session: String, text: String) -> Result<Value, Failed> {
    let mut result = json!({ "text": text, "session": session });
    if st.output == Output::Json {
        match last_json(&text) {
            Some(j) => result["json"] = j,
            None => return Err((result, "the answer has no fenced JSON block".into())),
        }
    }
    Ok(result)
}

/// The tasks a stage acts on: its fan-out item's, or every implement
/// stage's.
fn tasks_for(view: &RunView, idx: Option<usize>) -> Vec<String> {
    let implements: Vec<&str> = view
        .def
        .stages
        .iter()
        .filter(|s| s.kind == Kind::Implement)
        .map(|s| s.id.as_str())
        .collect();
    let mut out: Vec<(Option<usize>, String)> = view
        .stages
        .iter()
        .filter(|s| implements.contains(&s.stage.as_str()) && (idx.is_none() || s.item == idx))
        .filter_map(|s| s.task.clone().map(|t| (s.item, t)))
        .collect();
    out.sort();
    out.dedup();
    out.into_iter().map(|(_, t)| t).collect()
}

/// `base` with `extra`'s fields.
fn with(base: &Value, extra: Value) -> Value {
    let mut out = base.clone();
    if let (Some(o), Some(e)) = (out.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            o.insert(k.clone(), v.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn answers_give_their_last_json_block_and_branches_their_task() {
        let text =
            "x\n```json\n{\"tasks\": [\"a\"]}\n```\nthen\n```\n{\"tasks\": [\"b\", \"c\"]}\n```";
        assert_eq!(last_json(text).unwrap()["tasks"][1], "c");
        assert!(last_json("none").is_none());
        assert_eq!(task_id("pdh/sub-1234abcd"), "sub-1234abcd");
        assert_eq!(
            with(&json!({ "a": 1 }), json!({ "b": 2 })),
            json!({ "a": 1, "b": 2 })
        );
    }
}
