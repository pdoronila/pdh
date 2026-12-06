//! What automations do (ADR 0041), without a plugin Context: scan new
//! todos, fire due schedules, start their sessions.

use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Local, Utc};
use serde_json::json;

use super::cron;
use super::store::{
    Automation, MAX_HANDLED, Run, Store, TODO_PROMPT, Trigger, pick_agent, push_run, runs_today,
};
use crate::orchestrator::{Orchestrator, Start};
use crate::tasks::{Kind, Resolution, Status};

pub struct Engine {
    pub home: PathBuf,
    pub store: Store,
    pub tasks: crate::tasks::Store,
    pub orchestrator: Arc<dyn Orchestrator>,
    /// The session starting them (the global host).
    pub from: String,
}

/// What one automation did: logged as `automation.fired`.
#[derive(Debug, Clone, PartialEq)]
pub struct Fired {
    pub automation: String,
    pub target: String,
    pub session: Option<String>,
    pub note: String,
}

impl Engine {
    /// Starts sessions on new todos, for every enabled todo automation.
    pub async fn scan_todos(&self, now: DateTime<Utc>) -> Vec<Fired> {
        let mut out = Vec::new();
        for a in self.store.all() {
            if a.enabled && matches!(a.trigger, Trigger::Todo { .. }) {
                out.extend(self.scan_one(a, now).await);
            }
        }
        out
    }

    /// One todo automation's scan: at most one launch.
    async fn scan_one(&self, mut a: Automation, now: DateTime<Utc>) -> Option<Fired> {
        let Trigger::Todo {
            categories,
            repo_match,
        } = a.trigger.clone()
        else {
            return None;
        };
        let repo_match = repo_match.trim().to_lowercase();
        let enabled_at = a.enabled_at?;
        let todo = self.tasks.all().into_iter().find(|t| {
            t.kind == Kind::Todo
                && t.status == Status::Proposed
                && t.created.is_some_and(|c| c >= enabled_at)
                && !a.handled.contains(&t.id)
                && (categories.is_empty() || categories.contains(&t.category.unwrap_or_default()))
                && (repo_match.is_empty()
                    || t.repo.as_ref().is_some_and(|r| {
                        r.display().to_string().to_lowercase().contains(&repo_match)
                    }))
        })?;
        if runs_today(&a, now) >= a.max_per_day as usize {
            let note = "daily limit reached";
            if a.runs
                .last()
                .is_some_and(|r| r.note == note && r.target == todo.id)
            {
                return None;
            }
            push_run(
                &mut a,
                Run {
                    at: now,
                    session: None,
                    target: todo.id.clone(),
                    note: note.into(),
                },
            );
            self.save(&a);
            return Some(self.fired(&a, &todo.id, None, note));
        }
        if self.busy(&a).await {
            return None;
        }
        a.handled.push(todo.id.clone());
        let extra = a.handled.len().saturating_sub(MAX_HANDLED);
        a.handled.drain(..extra);
        let repo = todo.repo.clone().filter(|r| r.is_dir());
        let (session, note) = match repo {
            None => (None, "repo missing".to_owned()),
            Some(repo) => {
                let instructions = if a.prompt.trim().is_empty() {
                    TODO_PROMPT
                } else {
                    a.prompt.as_str()
                };
                let task = format!(
                    "{}\n\n{instructions}",
                    crate::tasks::todo_task(&todo, false)
                );
                match self.launch(&a, repo, todo.title.clone(), task).await {
                    Ok(id) => {
                        if let Some(mut t) = self.tasks.get(&todo.id) {
                            t.status = Status::Accepted;
                            t.child_session = Some(id.clone());
                            t.resolution = Some(Resolution {
                                action: format!("automation:{}", a.id),
                                by: self.from.clone(),
                                at: Some(now),
                                reason: Some(a.name.clone()),
                            });
                            if let Err(error) = self.tasks.put(&mut t) {
                                tracing::warn!(%error, "automations: marking the todo started");
                            }
                        }
                        (Some(id), "started".to_owned())
                    }
                    Err(error) => (None, error),
                }
            }
        };
        push_run(
            &mut a,
            Run {
                at: now,
                session: session.clone(),
                target: todo.id.clone(),
                note: note.clone(),
            },
        );
        self.save(&a);
        Some(self.fired(&a, &todo.id, session, &note))
    }

    /// Fires the due schedules (each once, however many runs were missed).
    pub async fn tick(&self, now: DateTime<Utc>) -> Vec<Fired> {
        let mut out = Vec::new();
        for mut a in self.store.all() {
            let Trigger::Cron { cron: expr } = &a.trigger else {
                continue;
            };
            if !a.enabled {
                continue;
            }
            let schedule = match cron::parse(expr) {
                Ok(c) => c,
                Err(error) => {
                    tracing::warn!(%error, id = a.id, "automations: bad cron");
                    continue;
                }
            };
            let next = |after: DateTime<Utc>| {
                schedule
                    .next_after(&after.with_timezone(&Local))
                    .map(|t| t.with_timezone(&Utc))
            };
            let Some(due) = a.next_run else {
                a.next_run = next(now);
                self.save(&a);
                continue;
            };
            if now < due {
                continue;
            }
            if let Some(fired) = self.fire_cron(&mut a, now).await {
                out.push(fired);
            }
            a.next_run = next(now);
            self.save(&a);
        }
        out
    }

    /// A schedule's launch, capped and one at a time: records its run.
    async fn fire_cron(&self, a: &mut Automation, now: DateTime<Utc>) -> Option<Fired> {
        let (session, note) = if self.busy(a).await {
            (
                None,
                "skipped: its last session is still running".to_owned(),
            )
        } else if runs_today(a, now) >= a.max_per_day as usize {
            (None, "daily limit reached".to_owned())
        } else {
            match a.workspace.clone().filter(|w| w.is_dir()) {
                None => (None, "set a workspace".to_owned()),
                Some(w) => match self.launch(a, w, a.name.clone(), a.prompt.clone()).await {
                    Ok(id) => (Some(id), "started".to_owned()),
                    Err(error) => (None, error),
                },
            }
        };
        push_run(
            a,
            Run {
                at: now,
                session: session.clone(),
                target: "schedule".into(),
                note: note.clone(),
            },
        );
        Some(self.fired(a, "schedule", session, &note))
    }

    /// Run now: a schedule fires (still capped), a todo automation scans.
    pub async fn run_now(&self, id: &str, now: DateTime<Utc>) -> Result<Fired, String> {
        let mut a = self
            .store
            .get(id)
            .ok_or_else(|| format!("no automation {id}"))?;
        match a.trigger {
            Trigger::Cron { .. } => {
                if self.busy(&a).await {
                    return Err("its last session is still running".into());
                }
                let fired = self.fire_cron(&mut a, now).await;
                self.save(&a);
                fired.ok_or_else(|| "nothing started".to_owned())
            }
            Trigger::Todo { .. } => self
                .scan_one(a, now)
                .await
                .ok_or_else(|| "no new todo matches".to_owned()),
        }
    }

    /// Whether one of its sessions is still running or waiting.
    async fn busy(&self, a: &Automation) -> bool {
        let ours: Vec<&str> = a.runs.iter().filter_map(|r| r.session.as_deref()).collect();
        if ours.is_empty() {
            return false;
        }
        self.orchestrator.list().await.into_iter().any(|info| {
            ours.iter().any(|s| info.session_id == *s)
                && matches!(
                    info.state,
                    pdh_protocol::SessionState::Running | pdh_protocol::SessionState::Waiting
                )
        })
    }

    /// Starts its session (or pipeline run): the session's id.
    async fn launch(
        &self,
        a: &Automation,
        workspace: PathBuf,
        title: String,
        task: String,
    ) -> Result<String, String> {
        let (agent, _) = pick_agent(a, &workspace, &self.home)?;
        let auto_merge = a.auto_merge.then(|| a.id.clone());
        if a.action == "pipeline" {
            let name = a
                .pipeline
                .clone()
                .filter(|p| !p.trim().is_empty())
                .unwrap_or_else(|| "fix".into());
            let id = self
                .orchestrator
                .start(
                    &self.from,
                    Start {
                        workspace: workspace.clone(),
                        task: String::new(),
                        title: Some(format!("Pipeline: {name}")),
                        profile: None,
                        agent,
                        notify: false,
                        child: false,
                        mode: Some(a.mode.clone()),
                        patches: vec!["factory".into()],
                        codemax: Some(a.codemax),
                        code_mode: Some(a.code_mode),
                        auto_merge,
                    },
                )
                .await?;
            let answer = self
                .orchestrator
                .command(
                    &id,
                    crate::pipeline::ID,
                    "run",
                    json!({ "pipeline": name, "repo": workspace, "input": task }),
                )
                .await?;
            let answer = if answer.get("result").is_some() {
                &answer["result"]
            } else {
                &answer
            };
            if answer["run"].as_str().is_none() {
                return Err(format!(
                    "the session {id} did not start the pipeline: {}",
                    answer["note"].as_str().unwrap_or("no answer")
                ));
            }
            return Ok(id);
        }
        self.orchestrator
            .start(
                &self.from,
                Start {
                    workspace,
                    task,
                    title: Some(title),
                    profile: None,
                    agent,
                    notify: false,
                    child: false,
                    mode: Some(a.mode.clone()),
                    patches: Vec::new(),
                    codemax: Some(a.codemax),
                    code_mode: Some(a.code_mode),
                    auto_merge,
                },
            )
            .await
    }

    fn save(&self, a: &Automation) {
        if let Err(error) = self.store.put(a) {
            tracing::warn!(%error, id = a.id, "automations: saving");
        }
    }

    fn fired(&self, a: &Automation, target: &str, session: Option<String>, note: &str) -> Fired {
        Fired {
            automation: a.id.clone(),
            target: target.to_owned(),
            session,
            note: note.to_owned(),
        }
    }
}
