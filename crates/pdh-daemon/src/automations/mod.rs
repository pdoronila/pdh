//! Automations (ADR 0041): agents that start on a cron schedule or when a
//! todo is proposed. A native plugin mounted only in the daemon's global
//! host (ADR 0038); its `global`-region view is the GUI's Automations page.
//! The store is `$PDH_HOME/automations/<id>.json`; each firing is logged as
//! `automation.fired`.

pub mod cron;
pub mod engine;
pub mod store;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{Local, Utc};
use notify::{RecursiveMode, Watcher};
use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use serde_json::{Value, json};

pub use engine::{Engine, Fired};
pub use store::{Automation, Store, TODO_PROMPT, Trigger};

use crate::orchestrator::Orchestrator;

/// The plugin id buttons are routed by.
pub const ID: &str = "pdh.automations";
pub const VIEW: &str = "automations";

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

pub struct AutomationsPlugin {
    manifest: Manifest,
    session: String,
    home: PathBuf,
    orchestrator: Option<Arc<dyn Orchestrator>>,
}

impl AutomationsPlugin {
    pub fn new(
        session: String,
        home: PathBuf,
        orchestrator: Option<Arc<dyn Orchestrator>>,
    ) -> Self {
        Self {
            manifest: Manifest::new(ID, env!("CARGO_PKG_VERSION")).provides(svc("ui@1")),
            session,
            home,
            orchestrator,
        }
    }
}

/// Forms open on the page: automation id → `edit` | `delete`.
type Forms = HashMap<String, String>;

pub(crate) struct Shared {
    ctx: Option<Context>,
    engine: Option<Engine>,
    store: Store,
    home: PathBuf,
    forms: Mutex<Forms>,
    last: Mutex<String>,
    /// Held while automations fire (the loop and Run now): a todo or a
    /// schedule is recorded before the other path looks at it.
    firing: tokio::sync::Mutex<()>,
}

impl Plugin for AutomationsPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let shared = Arc::new(Shared::new(
            Some(ctx.clone()),
            &self.home,
            self.orchestrator.clone(),
            self.session.clone(),
        ));
        ctx.provide(svc("ui@1"), Arc::new(Ui(Arc::clone(&shared))))?;
        // Look again when a todo, an automation or the Settings change.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let tasks_dir = crate::tasks::Store::new(&self.home).dir;
        let _ = std::fs::create_dir_all(&tasks_dir);
        let _ = std::fs::create_dir_all(&shared.store.dir);
        let mut watcher = notify::recommended_watcher(move |_: notify::Result<notify::Event>| {
            let _ = tx.send(());
        })?;
        watcher.watch(&tasks_dir, RecursiveMode::NonRecursive)?;
        watcher.watch(&shared.store.dir, RecursiveMode::NonRecursive)?;
        if let Err(error) = watcher.watch(
            &self.home.join("settings.toml"),
            RecursiveMode::NonRecursive,
        ) {
            tracing::debug!(%error, "automations: not watching settings.toml");
        }
        let keep = Mutex::new(Some(watcher));
        ctx.on_dispose(move || drop(keep.lock().unwrap_or_else(PoisonError::into_inner).take()))?;
        let s = Arc::clone(&shared);
        let cancel = ctx.cancel_token();
        ctx.spawn(async move {
            loop {
                s.round().await;
                tokio::select! {
                    () = cancel.cancelled() => break,
                    got = rx.recv() => if got.is_none() { break },
                    () = tokio::time::sleep(Duration::from_secs(30)) => {}
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
                while rx.try_recv().is_ok() {}
            }
        })?;
        Ok(())
    }
}

impl Shared {
    pub(crate) fn new(
        ctx: Option<Context>,
        home: &Path,
        orchestrator: Option<Arc<dyn Orchestrator>>,
        from: String,
    ) -> Self {
        let engine = orchestrator.map(|orchestrator| Engine {
            home: home.to_path_buf(),
            store: Store::new(home),
            tasks: crate::tasks::Store::new(home),
            orchestrator,
            from,
        });
        Self {
            ctx,
            engine,
            store: Store::new(home),
            home: home.to_path_buf(),
            forms: Mutex::new(Forms::new()),
            last: Mutex::new(String::new()),
            firing: tokio::sync::Mutex::new(()),
        }
    }

    /// Fires what is due, then redraws.
    async fn round(&self) {
        if let Some(engine) = &self.engine {
            let _firing = self.firing.lock().await;
            let mut fired = engine.scan_todos(Utc::now()).await;
            fired.extend(engine.tick(Utc::now()).await);
            for f in fired {
                self.log_fired(&f);
            }
        }
        self.publish();
    }

    fn emit(&self, topic: &str, payload: Value) {
        if let Some(ctx) = &self.ctx
            && let Err(error) = ctx.emit(topic, payload)
        {
            tracing::warn!(%error, topic, "automations: could not log");
        }
    }

    fn log_fired(&self, f: &Fired) {
        self.emit(
            "automation.fired",
            json!({ "automation": f.automation, "target": f.target, "session": f.session, "note": f.note }),
        );
    }

    fn forms(&self) -> Forms {
        self.forms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn form(&self, id: &str, form: Option<&str>) {
        let mut forms = self.forms.lock().unwrap_or_else(PoisonError::into_inner);
        match form {
            Some(f) => forms.insert(id.to_owned(), f.to_owned()),
            None => forms.remove(id),
        };
    }

    pub(crate) fn render(&self) -> Value {
        let on = crate::user_settings::UserSettings::load_or_default(&self.home)
            .unwrap_or_default()
            .automation_auto_merge;
        tree(&self.store.all(), &self.forms(), &self.home, on)
    }

    /// Emits the view if it changed.
    fn publish(&self) {
        let tree = self.render();
        let key = tree.to_string();
        {
            let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
            if *last == key {
                return;
            }
            *last = key;
        }
        self.emit(
            "ui.view.updated",
            json!({ "plugin": ID, "view": VIEW, "tree": tree, "region": "global", "title": "Automations" }),
        );
    }

    fn get(&self, args: &Value) -> Result<Automation, String> {
        let id = args["id"].as_str().ok_or("needs `id`")?;
        self.store
            .get(id)
            .ok_or_else(|| format!("no automation {id}"))
    }

    /// A button or form: `{note}`, `{action}` or null (redraw).
    pub(crate) async fn command(&self, name: &str, args: &Value) -> Result<Value, String> {
        if name == "open" {
            let session = args["session"].as_str().ok_or("needs `session`")?;
            return Ok(json!({ "action": { "kind": "open-session", "session": session } }));
        }
        // Page edits wait for a launch in flight, so the engine's save of
        // the same automation cannot undo them (Run now takes it itself).
        let _firing = if name == "run_now" {
            None
        } else {
            Some(self.firing.lock().await)
        };
        let now = Utc::now();
        let answer = match name.split_once(':') {
            Some(("save", id)) => {
                let mut a = self
                    .store
                    .get(id)
                    .ok_or_else(|| format!("no automation {id}"))?;
                save(&mut a, args)?;
                self.store.put(&a)?;
                self.form(id, None);
                Value::Null
            }
            Some((other, _)) => return Err(format!("unknown command {other}")),
            None => match name {
                "new_cron" | "new_todo" => {
                    let cron = name == "new_cron";
                    let a = Automation {
                        id: self.store.new_id(),
                        name: if cron { "Nightly" } else { "Work new todos" }.into(),
                        trigger: if cron {
                            Trigger::Cron {
                                cron: "0 3 * * *".into(),
                            }
                        } else {
                            Trigger::Todo {
                                categories: Vec::new(),
                                repo_match: String::new(),
                            }
                        },
                        auto_merge: !cron,
                        mode: "auto".into(),
                        created: Some(now),
                        ..Automation::default()
                    };
                    self.store.put(&a)?;
                    self.form(&a.id, Some("edit"));
                    Value::Null
                }
                "edit" | "delete" => {
                    let a = self.get(args)?;
                    self.form(&a.id, Some(name));
                    Value::Null
                }
                "cancel" => {
                    let id = args["id"].as_str().ok_or("needs `id`")?;
                    self.form(id, None);
                    Value::Null
                }
                "delete_yes" => {
                    let a = self.get(args)?;
                    self.store.delete(&a.id)?;
                    self.form(&a.id, None);
                    Value::Null
                }
                "toggle" => {
                    let mut a = self.get(args)?;
                    match args["field"].as_str().unwrap_or_default() {
                        "enabled" => {
                            if !a.enabled
                                && matches!(a.trigger, Trigger::Cron { .. })
                                && a.workspace.is_none()
                            {
                                return Err("set a workspace first (Edit)".into());
                            }
                            a.enabled = !a.enabled;
                            if a.enabled {
                                a.enabled_at = Some(now);
                                a.next_run = None;
                            }
                        }
                        "codemax" => a.codemax = !a.codemax,
                        "code_mode" => a.code_mode = !a.code_mode,
                        "auto_merge" => a.auto_merge = !a.auto_merge,
                        other => return Err(format!("unknown field {other}")),
                    }
                    self.store.put(&a)?;
                    Value::Null
                }
                "mode" => {
                    let mut a = self.get(args)?;
                    let mode = args["mode"].as_str().unwrap_or_default();
                    if !crate::mode::MODES.contains(&mode) {
                        return Err(format!("mode is ask, auto or plan, not {mode}"));
                    }
                    a.mode = mode.to_owned();
                    self.store.put(&a)?;
                    Value::Null
                }
                "agent" => {
                    let mut a = self.get(args)?;
                    let agent = args["agent"].as_str().map(str::trim).unwrap_or_default();
                    if agent.is_empty() {
                        return Err("needs `agent`".into());
                    }
                    a.agent = agent.to_owned();
                    self.store.put(&a)?;
                    Value::Null
                }
                "run_now" => {
                    let a = self.get(args)?;
                    let engine = self.engine.as_ref().ok_or("needs the daemon")?;
                    let fired = {
                        let _firing = self.firing.lock().await;
                        engine.run_now(&a.id, now).await?
                    };
                    self.log_fired(&fired);
                    let note = match &fired.session {
                        Some(s) => format!("started {}: session {s}", fired.target),
                        None => format!("started nothing: {}", fired.note),
                    };
                    json!({ "note": note })
                }
                other => return Err(format!("unknown command {other}")),
            },
        };
        self.publish();
        Ok(answer)
    }
}

/// A Save from the edit form.
fn save(a: &mut Automation, args: &Value) -> Result<(), String> {
    let text = |k: &str| args[k].as_str().map(str::trim);
    if let Some(name) = text("name").filter(|n| !n.is_empty()) {
        name.clone_into(&mut a.name);
    }
    match &mut a.trigger {
        Trigger::Cron { cron } => {
            if let Some(expr) = text("cron") {
                cron::parse(expr)?;
                if expr != cron.as_str() {
                    expr.clone_into(cron);
                    a.next_run = None;
                }
            }
        }
        Trigger::Todo {
            categories,
            repo_match,
        } => {
            if let Some(list) = text("categories") {
                *categories = list
                    .split(',')
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .map(|c| {
                        crate::tasks::Category::parse(c).ok_or_else(|| {
                            format!("unknown category `{c}` (regression, finding, follow_up, idea)")
                        })
                    })
                    .collect::<Result<_, _>>()?;
            }
            if let Some(m) = text("repo_match") {
                m.clone_into(repo_match);
            }
        }
    }
    if let Some(w) = text("workspace") {
        a.workspace = if w.is_empty() {
            None
        } else {
            let path = PathBuf::from(w);
            if !path.is_dir() {
                return Err(format!("workspace {w} is not a folder"));
            }
            Some(path)
        };
    }
    if let Some(p) = args["prompt"].as_str() {
        let p = p.trim();
        a.prompt = if p == TODO_PROMPT {
            String::new()
        } else {
            p.to_owned()
        };
    }
    if let Some(r) = args["agent_rules"].as_str() {
        a.agent_rules = store::parse_rules(r);
    }
    if let Some(action) = text("action") {
        if action == "session" || action.is_empty() {
            a.action = "session".into();
            a.pipeline = None;
        } else if let Some(name) = action.strip_prefix("pipeline:").map(str::trim) {
            if name.is_empty() {
                return Err("name the pipeline: pipeline:<name>".into());
            }
            a.action = "pipeline".into();
            a.pipeline = Some(name.to_owned());
        } else if action == "pipeline" {
            return Err("name the pipeline: pipeline:<name>".into());
        } else {
            return Err(format!(
                "action is `session` or `pipeline:<name>`, not `{action}`"
            ));
        }
    }
    if let Some(n) = text("max_per_day") {
        a.max_per_day = n
            .parse()
            .map_err(|_| format!("max per day is a whole number, not `{n}`"))?;
    }
    Ok(())
}

/// The page.
pub fn tree(list: &[Automation], forms: &Forms, home: &Path, auto_merge_setting: bool) -> Value {
    let setting = if auto_merge_setting {
        "Auto-approve merges is **on** (Settings → General): automations with Auto-merge merge their own work once checks, eval and review pass."
    } else {
        "Auto-approve merges is **off** (Settings → General): merges ask you."
    };
    let mut children = vec![
        json!({ "type": "markdown", "text": format!("Run agents on a schedule or when a todo is proposed. {setting}") }),
        json!({ "type": "button", "label": "+ Schedule", "command": "new_cron", "tone": "primary" }),
        json!({ "type": "button", "label": "+ On new todo", "command": "new_todo", "tone": "" }),
    ];
    if list.is_empty() {
        children.push(json!({ "type": "text", "text": "No automations yet." }));
    }
    for a in list {
        children.push(card(a, forms, home, auto_merge_setting));
    }
    json!({ "type": "panel", "title": "Automations", "children": children })
}

fn card(a: &Automation, forms: &Forms, home: &Path, setting: bool) -> Value {
    let id = json!({ "id": a.id });
    let button = |label: &str, command: &str, tone: &str| json!({ "type": "button", "label": label, "command": command, "args": id, "tone": tone });
    let local = |t: chrono::DateTime<Utc>| t.with_timezone(&Local);
    // Its name is the panel's title.
    let mut lines = Vec::new();
    let mut badges = vec![if a.enabled {
        json!({ "label": "on", "tone": "ok" })
    } else {
        json!({ "label": "off", "tone": "warn" })
    }];
    let trigger = match &a.trigger {
        Trigger::Cron { cron } => {
            let next = a.next_run.map_or_else(String::new, |t| {
                format!(" · next {}", local(t).format("%a %H:%M"))
            });
            format!("cron {cron}{next}")
        }
        Trigger::Todo {
            categories,
            repo_match,
        } => {
            let cats = if categories.is_empty() {
                "all".to_owned()
            } else {
                categories
                    .iter()
                    .map(|c| c.label())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let repo = if repo_match.trim().is_empty() {
                String::new()
            } else {
                format!(" · repo ~ {repo_match}")
            };
            format!("new todo · {cats}{repo}")
        }
    };
    badges.push(json!({ "label": trigger, "tone": "" }));
    let action = match (&a.action[..], &a.pipeline) {
        ("pipeline", Some(p)) => format!("pipeline {p}"),
        ("pipeline", None) => "pipeline fix".to_owned(),
        _ => "session".to_owned(),
    };
    badges.push(json!({ "label": action, "tone": "" }));
    if a.auto_merge {
        badges.push(if setting {
            json!({ "label": "auto-merge", "tone": "warn" })
        } else {
            json!({ "label": "auto-merge (off in Settings)", "tone": "" })
        });
    }
    badges.push(json!({
        "label": format!("today {}/{}", store::runs_today(a, Utc::now()), a.max_per_day),
        "tone": ""
    }));
    lines.push(json!({ "type": "badges", "items": badges }));
    let rules = if a.agent_rules.is_empty() {
        String::new()
    } else {
        format!(" (rules: {})", store::rules_text(&a.agent_rules))
    };
    lines.push(json!({ "type": "text", "text": format!("Agent: {}{rules}", a.agent) }));
    let chip = |label: &str, field: &str, on: bool| json!({ "label": label, "command": "toggle", "args": { "id": a.id, "field": field }, "on": on });
    let mut chips = vec![
        chip("On", "enabled", a.enabled),
        chip("Codemax", "codemax", a.codemax),
        chip("Code mode", "code_mode", a.code_mode),
        chip("Auto-merge", "auto_merge", a.auto_merge),
    ];
    for mode in ["auto", "ask", "plan"] {
        chips.push(json!({ "label": mode, "command": "mode", "args": { "id": a.id, "mode": mode }, "on": a.mode == mode }));
    }
    lines.push(json!({ "type": "toolbar", "items": chips }));
    let workspace = match a.trigger {
        Trigger::Cron { .. } => a.workspace.as_deref(),
        Trigger::Todo { .. } => None,
    };
    let agents: Vec<Value> = store::agent_names(home, workspace)
        .into_iter()
        .map(|name| {
            let on = a.agent == name;
            json!({ "label": name, "command": "agent", "args": { "id": a.id, "agent": name }, "on": on })
        })
        .collect();
    lines.push(json!({ "type": "toolbar", "items": agents }));
    match forms.get(&a.id).map(String::as_str) {
        Some("edit") => {
            let mut fields = vec![json!({ "name": "name", "label": "Name", "value": a.name })];
            match &a.trigger {
                Trigger::Cron { cron } => {
                    fields.push(json!({ "name": "cron", "label": "Cron (minute hour day month weekday)", "value": cron }));
                    fields.push(json!({ "name": "workspace", "label": "Workspace folder", "value": a.workspace.as_ref().map(|w| w.display().to_string()).unwrap_or_default() }));
                }
                Trigger::Todo {
                    categories,
                    repo_match,
                } => {
                    let cats = categories
                        .iter()
                        .map(|c| c.label())
                        .collect::<Vec<_>>()
                        .join(", ");
                    fields.push(json!({ "name": "categories", "label": "Categories (comma list; empty: all)", "value": cats }));
                    fields.push(json!({ "name": "repo_match", "label": "Repo path contains", "value": repo_match }));
                }
            }
            let prompt = match a.trigger {
                Trigger::Todo { .. } if a.prompt.trim().is_empty() => TODO_PROMPT.to_owned(),
                _ => a.prompt.clone(),
            };
            fields.push(json!({ "name": "prompt", "label": "Prompt", "value": prompt }));
            fields.push(json!({ "name": "agent_rules", "label": "Agent rules (path contains=agent; …)", "value": store::rules_text(&a.agent_rules) }));
            let action = match (&a.action[..], &a.pipeline) {
                ("pipeline", Some(p)) => format!("pipeline:{p}"),
                ("pipeline", None) => "pipeline:fix".to_owned(),
                _ => "session".to_owned(),
            };
            fields.push(json!({ "name": "action", "label": "Action (session or pipeline:<name>)", "value": action }));
            fields.push(json!({ "name": "max_per_day", "label": "Max per day", "value": a.max_per_day.to_string() }));
            lines.push(json!({ "type": "form", "submit": format!("save:{}", a.id), "submit_label": "Save", "fields": fields }));
            lines.push(button("Cancel", "cancel", ""));
        }
        Some("delete") => {
            lines.push(json!({ "type": "markdown", "text": "**Delete this automation?**" }));
            lines.push(button("Yes, delete", "delete_yes", "danger"));
            lines.push(button("Keep", "cancel", ""));
        }
        _ => {
            lines.push(button("Run now", "run_now", "primary"));
            lines.push(button("Edit", "edit", ""));
            lines.push(button("Delete", "delete", "danger"));
        }
    }
    for run in a.runs.iter().rev().take(5) {
        lines.push(json!({ "type": "entry", "tag": "RUN", "tone": "",
            "text": format!("{} · {}", run.target, run.note),
            "meta": local(run.at).format("%a %d %b %H:%M").to_string() }));
        if let Some(session) = &run.session {
            lines.push(json!({ "type": "button", "label": "Open", "command": "open", "args": { "session": session }, "tone": "quiet" }));
        }
    }
    json!({ "type": "panel", "title": a.name, "children": lines })
}

struct Ui(Arc<Shared>);

impl ServiceObj for Ui {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "views" => Ok(json!([VIEW])),
                "render" => Ok(self.0.render()),
                "state" => Ok(Value::Null),
                "command" => {
                    if args["plugin"] != ID {
                        return Ok(Value::Null);
                    }
                    let name = args["name"].as_str().unwrap_or_default();
                    let result = match self.0.command(name, &args["args"]).await {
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
