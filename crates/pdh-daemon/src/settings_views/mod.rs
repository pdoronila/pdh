//! Settings sections drawn as plugin views (ADR 0042, decision 9): native
//! plugins of the global host (ADR 0038) whose views are in region
//! `settings`, so the GUI's Settings page and the TUI's `/settings` draw
//! them with no session open and no Settings code of their own.
//!
//! [`sections`] holds the page's own (ADR 0045 phase 4). Here is
//! Settings → Skills (ADR 0035): which skills the prompt's
//! index lists (`[skills] allow` in settings.toml), one toggle per skill
//! that submits as it changes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use notify::{RecursiveMode, Watcher};
use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use serde_json::{Value, json};

use crate::user_settings::UserSettings;

mod claude_clis;
mod general;
mod keys;
mod models;
mod plugins;
pub mod sections;

/// The Skills section's plugin id.
pub const SKILLS: &str = "pdh.settings.skills";
pub const SKILLS_VIEW: &str = "skills";

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

/// `pdh.settings.skills`: Settings → Skills as a view.
pub struct SkillsPlugin {
    manifest: Manifest,
    home: PathBuf,
}

impl SkillsPlugin {
    pub fn new(home: PathBuf) -> Self {
        Self {
            manifest: Manifest::new(SKILLS, env!("CARGO_PKG_VERSION")).provides(svc("ui@1")),
            home,
        }
    }
}

struct Shared {
    ctx: Option<Context>,
    home: PathBuf,
    /// The last tree emitted, to skip repeats.
    last: Mutex<String>,
}

impl Plugin for SkillsPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let shared = Arc::new(Shared {
            ctx: Some(ctx.clone()),
            home: self.home.clone(),
            last: Mutex::new(String::new()),
        });
        ctx.provide(svc("ui@1"), Arc::new(Ui(Arc::clone(&shared))))?;
        // Redraw when settings.toml changes (another client, an edit by
        // hand), and now and then for skills added to a folder.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let mut watcher = notify::recommended_watcher(move |_: notify::Result<notify::Event>| {
            let _ = tx.send(());
        })?;
        if let Err(error) = watcher.watch(&self.home, RecursiveMode::NonRecursive) {
            tracing::debug!(%error, "settings views: not watching the home");
        }
        let keep = Mutex::new(Some(watcher));
        ctx.on_dispose(move || drop(keep.lock().unwrap_or_else(PoisonError::into_inner).take()))?;
        let cancel = ctx.cancel_token();
        ctx.spawn(async move {
            loop {
                shared.publish();
                tokio::select! {
                    () = cancel.cancelled() => break,
                    got = rx.recv() => if got.is_none() { break },
                    () = tokio::time::sleep(Duration::from_secs(60)) => {}
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
                while rx.try_recv().is_ok() {}
            }
        })?;
        Ok(())
    }
}

impl Shared {
    fn render(&self) -> Value {
        let s = UserSettings::load_or_default(&self.home).unwrap_or_default();
        tree(&skills(&self.home, &s))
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
        if let Some(ctx) = &self.ctx
            && let Err(error) = ctx.emit(
                "ui.view.updated",
                json!({ "plugin": SKILLS, "view": SKILLS_VIEW, "tree": tree,
                        "region": "settings", "title": "Skills" }),
            )
        {
            tracing::warn!(%error, "settings views: could not log");
        }
    }

    /// `set {name: bool, ...}`: the form's values as it changes.
    fn command(&self, name: &str, args: &Value) -> Result<Value, String> {
        if name != "set" {
            return Err(format!("unknown command {name}"));
        }
        let changes = args.as_object().ok_or("needs `{skill: on}`")?;
        // Strict, like the Settings page: a settings.toml that does not
        // parse is not overwritten with defaults.
        let mut s = UserSettings::load(&self.home).map_err(|e| e.to_string())?;
        let builtin: Vec<String> = skills_found(&self.home, &s)
            .into_iter()
            .filter(|f| f.builtin)
            .map(|f| f.name)
            .collect();
        for (skill, on) in changes {
            if builtin.contains(skill) {
                continue;
            }
            let on = match on {
                Value::Bool(b) => *b,
                Value::String(t) => t == "true",
                _ => false,
            };
            s.skills.set(skill, on);
        }
        s.save(&self.home).map_err(|e| e.to_string())?;
        self.publish();
        Ok(Value::Null)
    }
}

fn skills_found(home: &Path, s: &UserSettings) -> Vec<crate::skills::Found> {
    let profile_dirs: Vec<PathBuf> = crate::server::default_profile_path(home, s)
        .and_then(|p| crate::profile::compose(&p, home, &[]).ok())
        .and_then(|c| c.profile.plugins.into_iter().find(|e| e.slot == "skills"))
        .map(|e| e.dirs)
        .unwrap_or_default();
    let user_home = std::env::var_os("HOME").map(PathBuf::from);
    crate::skills::found(&profile_dirs, user_home.as_deref())
}

/// Every skill new sessions can see, whether the index lists it, and what
/// the index costs listed and in full.
pub(crate) fn skills(home: &Path, s: &UserSettings) -> Value {
    let mut listed = 0;
    let mut all = 0;
    let rows: Vec<Value> = skills_found(home, s)
        .iter()
        .map(|f| {
            let on = f.builtin || s.skills.allow.contains(&f.name);
            let tokens = f.tokens();
            all += tokens;
            if on {
                listed += tokens;
            }
            json!({ "name": f.name, "description": f.description,
                    "folder": f.folder.display().to_string(),
                    "builtin": f.builtin, "on": on, "tokens": tokens })
        })
        .collect();
    json!({ "skills": rows, "listed_tokens": listed, "all_tokens": all })
}

/// Where a skill came from, for its row: `PDH` or `~/.claude/skills`.
fn source(row: &Value) -> String {
    if row["builtin"] == true {
        return "PDH".into();
    }
    let folder = row["folder"].as_str().unwrap_or_default();
    folder
        .rsplit('/')
        .nth(1)
        .map_or_else(|| folder.to_owned(), |p| format!("~/{p}/skills"))
}

/// The section's view tree: the cost line, a toggle per skill (submitted
/// as it changes), and PDH's own, always listed, in a collapsed table.
pub(crate) fn tree(page: &Value) -> Value {
    let rows = page["skills"].as_array().cloned().unwrap_or_default();
    let (own, other): (Vec<Value>, Vec<Value>) =
        rows.into_iter().partition(|r| r["builtin"] == true);
    let mut children = vec![
        json!({ "type": "text", "text": "Which skills the prompt lists by name and description. PDH's own are always listed; switch others on to list them too. An agent can still load any skill by name." }),
        json!({ "type": "text", "id": "skills-total", "tone": "quiet", "text": format!(
            "about {} tokens per request now · {} with every skill listed",
            page["listed_tokens"].as_u64().unwrap_or(0),
            page["all_tokens"].as_u64().unwrap_or(0)) }),
    ];
    if other.is_empty() {
        children.push(json!({ "type": "text", "text": "No other skills found (~/.claude/skills, ~/.agents/skills, a workspace's .claude/skills)." }));
    } else {
        let fields: Vec<Value> = other
            .iter()
            .map(|r| {
                let name = r["name"].as_str().unwrap_or_default();
                json!({ "name": name, "label": name, "kind": "toggle", "id": format!("skill-{name}"),
                        "value": if r["on"] == true { "true" } else { "false" },
                        "help": format!("{} · {} tokens · {}", source(r),
                            r["tokens"].as_u64().unwrap_or(0),
                            r["description"].as_str().unwrap_or_default()) })
            })
            .collect();
        children.push(json!({ "type": "form", "id": "skills", "submit": "set",
                              "submit_label": "Save", "submit_on": "change", "fields": fields }));
    }
    if !own.is_empty() {
        let table: Vec<Value> = own
            .iter()
            .map(|r| {
                json!([
                    r["name"].as_str().unwrap_or_default(),
                    r["tokens"].as_u64().unwrap_or(0).to_string(),
                    r["description"].as_str().unwrap_or_default()
                ])
            })
            .collect();
        children.push(json!({ "type": "details", "id": "skills-own",
            "summary": format!("PDH's own skills ({}, always listed)", own.len()),
            "children": [{ "type": "table", "columns": ["Skill", "Tokens", "About"], "rows": table }] }));
    }
    json!({ "type": "panel", "title": "Skills in the prompt", "children": children })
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
                "views" => Ok(json!([SKILLS_VIEW])),
                "render" => Ok(self.0.render()),
                "state" => Ok(Value::Null),
                "command" => {
                    if args["plugin"] != SKILLS {
                        return Ok(Value::Null);
                    }
                    let name = args["name"].as_str().unwrap_or_default();
                    let result = match self.0.command(name, &args["args"]) {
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn the_tree_toggles_other_skills_and_tables_pdh_own() {
        let page = json!({ "listed_tokens": 40, "all_tokens": 90, "skills": [
            { "name": "pdh-self-hosting", "description": "the loop", "folder": "/repo/skills", "builtin": true, "on": true, "tokens": 40 },
            { "name": "grilling", "description": "stress-test a plan", "folder": "/Users/me/.claude/skills", "builtin": false, "on": false, "tokens": 50 },
        ] });
        let node: pdh_protocol::view::Node = serde_json::from_value(tree(&page)).unwrap();
        let text = pdh_client::preview::text(
            &node,
            "pdh.settings.skills/skills",
            100,
            &Default::default(),
            &Default::default(),
        );
        assert!(
            text.contains("about 40 tokens per request now · 90"),
            "{text}"
        );
        assert!(
            text.contains("PDH's own skills (1, always listed)"),
            "{text}"
        );
        let form = tree(&page)["children"][2].clone();
        assert_eq!(form["submit_on"], "change");
        assert_eq!(form["fields"][0]["name"], "grilling");
        assert_eq!(form["fields"][0]["value"], "false");
        assert!(
            form["fields"][0]["help"]
                .as_str()
                .unwrap()
                .starts_with("~/.claude/skills · 50 tokens"),
            "{form}"
        );
    }

    #[test]
    fn set_saves_the_allow_list_but_never_unlists_pdh_own() {
        let home = tempfile::TempDir::new().unwrap();
        let shared = Shared {
            ctx: None,
            home: home.path().to_owned(),
            last: Mutex::new(String::new()),
        };
        shared
            .command("set", &json!({ "grilling": true, "other": "false" }))
            .unwrap();
        let s = UserSettings::load(home.path()).unwrap();
        assert_eq!(s.skills.allow, vec!["grilling".to_owned()]);
        shared
            .command("set", &json!({ "grilling": false }))
            .unwrap();
        let s = UserSettings::load(home.path()).unwrap();
        assert!(s.skills.allow.is_empty());
        assert!(shared.command("nope", &json!({})).is_err());
    }
}
