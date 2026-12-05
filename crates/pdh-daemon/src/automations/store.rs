//! Automations and their store, `$PDH_HOME/automations/<id>.json` (ADR 0041).

use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};

use crate::tasks::Category;

/// What starts an automation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Trigger {
    /// A cron expression, in local time.
    Cron { cron: String },
    /// A todo proposed after the automation was switched on.
    Todo {
        #[serde(default)]
        categories: Vec<Category>,
        #[serde(default)]
        repo_match: String,
    },
}

/// `matches` (a substring of the workspace path) picks `agent`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentRule {
    pub matches: String,
    pub agent: String,
}

/// One time an automation fired.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub at: DateTime<Utc>,
    pub session: Option<String>,
    pub target: String,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Automation {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// When it was last switched on: only todos created after it trigger.
    pub enabled_at: Option<DateTime<Utc>>,
    pub trigger: Trigger,
    /// "session" (default) or "pipeline".
    pub action: String,
    pub pipeline: Option<String>,
    /// Cron: the task. Todo: instructions after the todo (default TODO_PROMPT).
    pub prompt: String,
    /// Cron: where the session runs (required to enable a cron automation).
    pub workspace: Option<PathBuf>,
    /// "auto" (rules, then .pdh/automation.toml, then default) or an agent
    /// name; "default" = no agent.
    pub agent: String,
    pub agent_rules: Vec<AgentRule>,
    pub codemax: bool,
    pub code_mode: bool,
    /// Its session may approve its own self.merge / task.merge (needs
    /// Settings' automation_auto_merge too).
    pub auto_merge: bool,
    /// "auto" | "ask" | "plan" (crate::mode::MODES).
    pub mode: String,
    pub max_per_day: u32,
    pub next_run: Option<DateTime<Utc>>,
    /// Newest last, at most 20.
    pub runs: Vec<Run>,
    /// Todo ids already handled (at most 500, oldest dropped).
    pub handled: Vec<String>,
    pub created: Option<DateTime<Utc>>,
}

impl Default for Automation {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            enabled: false,
            enabled_at: None,
            trigger: Trigger::Todo {
                categories: Vec::new(),
                repo_match: String::new(),
            },
            action: "session".into(),
            pipeline: None,
            prompt: String::new(),
            workspace: None,
            agent: "auto".into(),
            agent_rules: Vec::new(),
            codemax: false,
            code_mode: false,
            auto_merge: false,
            mode: "auto".into(),
            max_per_day: 3,
            next_run: None,
            runs: Vec::new(),
            handled: Vec::new(),
            created: None,
        }
    }
}

/// What a todo automation's session is told after the todo.
pub const TODO_PROMPT: &str = "Work this todo through to the end on your own: plan it, implement it in a worktree (agent.run with worktree: true), run the repo's checks (for PDH itself: self.check, then self.eval), fix what fails, then merge it (self.merge for PDH, task.merge otherwise) and mark the todo done. If the todo is unclear or not worth doing, say why and stop.";

/// Runs kept per automation.
const MAX_RUNS: usize = 20;
/// Handled todo ids kept per automation.
pub const MAX_HANDLED: usize = 500;

/// `$PDH_HOME/automations/<id>.json`.
#[derive(Debug, Clone)]
pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    pub fn new(home: &Path) -> Self {
        Self {
            dir: home.join("automations"),
        }
    }

    fn path(&self, id: &str) -> Option<PathBuf> {
        let ok = !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        ok.then(|| self.dir.join(format!("{id}.json")))
    }

    /// Every automation, oldest first.
    pub fn all(&self) -> Vec<Automation> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<Automation> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .filter_map(|p| {
                let read = std::fs::read_to_string(&p)
                    .map_err(|e| e.to_string())
                    .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()));
                read.map_err(|error| {
                    tracing::warn!(%error, path = %p.display(), "automations: unreadable");
                })
                .ok()
            })
            .collect();
        out.sort_by(|a: &Automation, b: &Automation| {
            a.created.cmp(&b.created).then(a.id.cmp(&b.id))
        });
        out
    }

    pub fn get(&self, id: &str) -> Option<Automation> {
        let text = std::fs::read_to_string(self.path(id)?).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Writes `a` atomically.
    pub fn put(&self, a: &Automation) -> Result<(), String> {
        let path = self.path(&a.id).ok_or("bad automation id")?;
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let tmp = self
            .dir
            .join(format!(".{}.{}.tmp", a.id, uuid::Uuid::now_v7().simple()));
        let text = serde_json::to_string_pretty(a).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
    }

    pub fn delete(&self, id: &str) -> Result<(), String> {
        let path = self.path(id).ok_or("bad automation id")?;
        std::fs::remove_file(path).map_err(|e| e.to_string())
    }

    /// A fresh id: `auto-<millis>`.
    pub fn new_id(&self) -> String {
        let mut n = Utc::now().timestamp_millis();
        loop {
            let id = format!("auto-{n}");
            if self.path(&id).is_none_or(|p| !p.exists()) {
                return id;
            }
            n += 1;
        }
    }
}

/// Runs that started a session on `now`'s local date.
pub fn runs_today(a: &Automation, now: DateTime<Utc>) -> usize {
    let today = now.with_timezone(&Local).date_naive();
    a.runs
        .iter()
        .filter(|r| r.session.is_some() && r.at.with_timezone(&Local).date_naive() == today)
        .count()
}

/// Records a run, keeping the last 20.
pub fn push_run(a: &mut Automation, run: Run) {
    a.runs.push(run);
    let extra = a.runs.len().saturating_sub(MAX_RUNS);
    a.runs.drain(..extra);
}

/// `match=agent` entries split on `;` or newlines.
pub fn parse_rules(text: &str) -> Vec<AgentRule> {
    text.split([';', '\n'])
        .filter_map(|entry| {
            let (m, agent) = entry.split_once('=')?;
            let (m, agent) = (m.trim(), agent.trim());
            (!m.is_empty() && !agent.is_empty()).then(|| AgentRule {
                matches: m.to_owned(),
                agent: agent.to_owned(),
            })
        })
        .collect()
}

pub fn rules_text(rules: &[AgentRule]) -> String {
    rules
        .iter()
        .map(|r| format!("{}={}", r.matches, r.agent))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The agent an automation's session runs as in `repo`, and why: an
/// explicit name, the first matching rule, `<repo>/.pdh/automation.toml`'s
/// `agent`, else none (the default).
pub fn pick_agent(
    a: &Automation,
    repo: &Path,
    home: &Path,
) -> Result<(Option<String>, String), String> {
    let (agent, why) = if a.agent != "auto" {
        let name = (a.agent != "default" && !a.agent.trim().is_empty()).then(|| a.agent.clone());
        (name, "chosen".to_owned())
    } else {
        let path = repo.display().to_string().to_lowercase();
        let rule = a.agent_rules.iter().find(|r| {
            let m = r.matches.trim().to_lowercase();
            !m.is_empty() && path.contains(&m)
        });
        if let Some(rule) = rule {
            (
                Some(rule.agent.clone()),
                format!("rule {}={}", rule.matches, rule.agent),
            )
        } else if let Some(name) = repo_agent(repo) {
            (Some(name), ".pdh/automation.toml".to_owned())
        } else {
            (None, "default".to_owned())
        }
    };
    if let Some(name) = &agent {
        let found = crate::agent::locate(name, home, Some(repo)).is_ok_and(|p| p.is_file());
        if !found {
            return Err(format!("agent `{name}` not found for {}", repo.display()));
        }
    }
    Ok((agent, why))
}

/// `<repo>/.pdh/automation.toml`'s top-level `agent`.
fn repo_agent(repo: &Path) -> Option<String> {
    let text = std::fs::read_to_string(repo.join(".pdh").join("automation.toml")).ok()?;
    let table = toml::from_str::<toml::Table>(&text).ok()?;
    table
        .get("agent")?
        .as_str()
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_owned)
}

/// The agent chips: `auto`, `default`, then the agents found.
pub fn agent_names(home: &Path, workspace: Option<&Path>) -> Vec<String> {
    let mut out = vec!["auto".to_owned(), "default".to_owned()];
    for (agent, _) in crate::agent::listed(home, workspace) {
        if !out.contains(&agent.name) {
            out.push(agent.name);
        }
    }
    out
}
