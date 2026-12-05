#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use pdh_kernel::BoxFuture;
use serde_json::{Value, json};

use super::store::{AgentRule, pick_agent};
use super::*;
use crate::orchestrator::Start;
use crate::tasks::{Category, Kind, Status, Task};

#[derive(Default)]
struct FakeOrch {
    started: Mutex<Vec<Start>>,
    commands: Mutex<Vec<(String, String, Value)>>,
    list: Mutex<Vec<pdh_protocol::SessionInfo>>,
}

impl Orchestrator for FakeOrch {
    fn list(&self) -> BoxFuture<'_, Vec<pdh_protocol::SessionInfo>> {
        let l = self.list.lock().unwrap().clone();
        Box::pin(async move { l })
    }
    fn start(&self, _from: &str, spec: Start) -> BoxFuture<'_, Result<String, String>> {
        let mut s = self.started.lock().unwrap();
        s.push(spec);
        let id = format!("s{}", s.len());
        Box::pin(async move { Ok(id) })
    }
    fn send(
        &self,
        _: &str,
        _: &str,
        _: String,
        _: bool,
        _: bool,
    ) -> BoxFuture<'_, Result<(String, u64), String>> {
        Box::pin(async { Err("no".into()) })
    }
    fn read(&self, _: &str, _: usize) -> Result<Value, String> {
        Err("no".into())
    }
    fn wait(
        &self,
        _: &str,
        _: std::time::Duration,
        _: Option<u64>,
    ) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async { Err("no".into()) })
    }
    fn command(
        &self,
        id: &str,
        plugin: &str,
        command: &str,
        args: Value,
    ) -> BoxFuture<'_, Result<Value, String>> {
        self.commands
            .lock()
            .unwrap()
            .push((id.to_owned(), format!("{plugin}/{command}"), args));
        Box::pin(async { Ok(json!({ "run": "r1" })) })
    }
}

fn info(id: &str, state: pdh_protocol::SessionState) -> pdh_protocol::SessionInfo {
    pdh_protocol::SessionInfo {
        session_id: id.into(),
        title: None,
        profile: None,
        workspace: None,
        state,
        head: None,
        updated: None,
        turns: 0,
        forked_from: None,
        parent: None,
        doing: None,
        ended: None,
        outcome: None,
        role: None,
        delegated_by: None,
    }
}

struct Fixture {
    home: tempfile::TempDir,
    repo: tempfile::TempDir,
    orch: Arc<FakeOrch>,
    engine: Engine,
}

fn fixture() -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let orch = Arc::new(FakeOrch::default());
    let engine = Engine {
        home: home.path().to_path_buf(),
        store: Store::new(home.path()),
        tasks: crate::tasks::Store::new(home.path()),
        orchestrator: Arc::clone(&orch) as Arc<dyn Orchestrator>,
        from: "g".into(),
    };
    Fixture {
        home,
        repo,
        orch,
        engine,
    }
}

fn todo(f: &Fixture, id: &str, created: DateTime<Utc>, category: Category) {
    let mut t = Task {
        id: id.into(),
        title: format!("Fix {id}"),
        kind: Kind::Todo,
        status: Status::Proposed,
        repo: Some(f.repo.path().to_path_buf()),
        context: "It breaks.".into(),
        category: Some(category),
        created: Some(created),
        ..Task::default()
    };
    f.engine.tasks.put(&mut t).unwrap();
}

fn todo_automation(f: &Fixture, enabled_at: DateTime<Utc>) -> Automation {
    let a = Automation {
        id: "auto-1".into(),
        name: "Work new todos".into(),
        enabled: true,
        enabled_at: Some(enabled_at),
        codemax: true,
        code_mode: true,
        auto_merge: true,
        ..Automation::default()
    };
    f.engine.store.put(&a).unwrap();
    a
}

fn agent_file(home: &Path, name: &str) {
    let dir = home.join("agents");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{name}.toml")),
        format!("name = \"{name}\"\n"),
    )
    .unwrap();
}

#[tokio::test]
async fn automations_start_a_session_for_a_new_todo_with_its_settings() {
    let f = fixture();
    let now = Utc::now();
    agent_file(f.home.path(), "self-improve");
    let mut a = todo_automation(&f, now - Duration::hours(1));
    a.agent_rules = vec![AgentRule {
        matches: f.repo.path().display().to_string(),
        agent: "self-improve".into(),
    }];
    f.engine.store.put(&a).unwrap();
    todo(&f, "t1", now, Category::Finding);
    let fired = f.engine.scan_todos(now).await;
    assert_eq!(fired.len(), 1, "{fired:?}");
    assert_eq!(fired[0].session.as_deref(), Some("s1"));
    {
        let started = f.orch.started.lock().unwrap();
        let s = &started[0];
        assert_eq!(s.workspace, f.repo.path());
        assert_eq!(s.agent.as_deref(), Some("self-improve"));
        assert_eq!(s.codemax, Some(true));
        assert_eq!(s.code_mode, Some(true));
        assert_eq!(s.mode.as_deref(), Some("auto"));
        assert_eq!(s.auto_merge.as_deref(), Some("auto-1"));
        assert!(s.task.contains("Fix t1"), "{}", s.task);
        assert!(s.task.contains(TODO_PROMPT));
    }
    let t = f.engine.tasks.get("t1").unwrap();
    assert_eq!(t.status, Status::Accepted);
    assert_eq!(t.child_session.as_deref(), Some("s1"));
    assert!(f.engine.scan_todos(now).await.is_empty());
    assert_eq!(f.orch.started.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn automations_without_the_chip_pass_no_auto_merge() {
    let f = fixture();
    let now = Utc::now();
    let mut a = todo_automation(&f, now - Duration::hours(1));
    a.auto_merge = false;
    f.engine.store.put(&a).unwrap();
    todo(&f, "t1", now, Category::Idea);
    f.engine.scan_todos(now).await;
    let started = f.orch.started.lock().unwrap();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].auto_merge, None);
    assert_eq!(started[0].agent, None, "no rule, no file: the default");
}

#[tokio::test]
async fn automations_skip_old_todos_other_categories_and_disabled() {
    let f = fixture();
    let now = Utc::now();
    let mut a = todo_automation(&f, now - Duration::hours(1));
    a.trigger = Trigger::Todo {
        categories: vec![Category::Regression],
        repo_match: String::new(),
    };
    f.engine.store.put(&a).unwrap();
    todo(&f, "old", now - Duration::hours(2), Category::Regression);
    todo(&f, "idea", now, Category::Idea);
    assert!(f.engine.scan_todos(now).await.is_empty());
    todo(&f, "reg", now, Category::Regression);
    a.enabled = false;
    f.engine.store.put(&a).unwrap();
    assert!(f.engine.scan_todos(now).await.is_empty());
    a.enabled = true;
    f.engine.store.put(&a).unwrap();
    let fired = f.engine.scan_todos(now).await;
    assert_eq!(fired[0].target, "reg");
    a.trigger = Trigger::Todo {
        categories: vec![],
        repo_match: "elsewhere".into(),
    };
    a.handled.clear();
    f.engine.store.put(&a).unwrap();
    todo(&f, "other", now, Category::Idea);
    assert!(
        f.engine.scan_todos(now).await.is_empty(),
        "repo does not match"
    );
}

#[tokio::test]
async fn automations_respect_the_daily_cap_and_a_busy_session() {
    let f = fixture();
    let now = Utc::now();
    let mut a = todo_automation(&f, now - Duration::hours(1));
    a.max_per_day = 1;
    f.engine.store.put(&a).unwrap();
    todo(&f, "t1", now, Category::Idea);
    todo(&f, "t2", now + Duration::seconds(1), Category::Idea);
    assert_eq!(f.engine.scan_todos(now).await.len(), 1);
    *f.orch.list.lock().unwrap() = vec![info("s1", pdh_protocol::SessionState::Running)];
    let fired = f.engine.scan_todos(now).await;
    assert_eq!(fired[0].note, "daily limit reached");
    assert!(f.engine.scan_todos(now).await.is_empty(), "noted once");
    // Raise the cap: still one live session at a time.
    let mut a = f.engine.store.get("auto-1").unwrap();
    a.max_per_day = 5;
    f.engine.store.put(&a).unwrap();
    assert!(f.engine.scan_todos(now).await.is_empty(), "busy");
    *f.orch.list.lock().unwrap() = vec![info("s1", pdh_protocol::SessionState::Idle)];
    let fired = f.engine.scan_todos(now).await;
    assert_eq!(fired[0].session.as_deref(), Some("s2"));
}

#[test]
fn automations_pick_agent_explicit_rule_repo_file_then_default() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    agent_file(home.path(), "self-improve");
    agent_file(home.path(), "fixer");
    let mut a = Automation::default();
    assert_eq!(pick_agent(&a, repo.path(), home.path()).unwrap().0, None);
    std::fs::create_dir_all(repo.path().join(".pdh")).unwrap();
    std::fs::write(
        repo.path().join(".pdh/automation.toml"),
        "agent = \"fixer\"\n",
    )
    .unwrap();
    assert_eq!(
        pick_agent(&a, repo.path(), home.path())
            .unwrap()
            .0
            .as_deref(),
        Some("fixer")
    );
    a.agent_rules = store::parse_rules("nowhere=x; ; \n");
    assert_eq!(
        a.agent_rules,
        vec![AgentRule {
            matches: "nowhere".into(),
            agent: "x".into()
        }]
    );
    let path = repo.path().display().to_string().to_uppercase();
    a.agent_rules = store::parse_rules(&format!("{path}=self-improve"));
    assert_eq!(
        pick_agent(&a, repo.path(), home.path())
            .unwrap()
            .0
            .as_deref(),
        Some("self-improve"),
        "case-insensitive rule"
    );
    a.agent = "default".into();
    assert_eq!(pick_agent(&a, repo.path(), home.path()).unwrap().0, None);
    a.agent = "missing".into();
    assert!(
        pick_agent(&a, repo.path(), home.path())
            .unwrap_err()
            .contains("not found")
    );
}

#[tokio::test]
async fn automations_cron_first_tick_schedules_then_fires_when_due() {
    let f = fixture();
    let now = Utc::now();
    let a = Automation {
        id: "auto-c".into(),
        name: "Nightly".into(),
        enabled: true,
        trigger: Trigger::Cron {
            cron: "* * * * *".into(),
        },
        workspace: Some(f.repo.path().to_path_buf()),
        prompt: "Tidy up.".into(),
        ..Automation::default()
    };
    f.engine.store.put(&a).unwrap();
    assert!(f.engine.tick(now).await.is_empty());
    let next = f.engine.store.get("auto-c").unwrap().next_run.unwrap();
    assert!(next > now);
    assert!(f.engine.tick(now).await.is_empty(), "not due yet");
    let later = next + Duration::minutes(5);
    let fired = f.engine.tick(later).await;
    assert_eq!(fired.len(), 1, "missed runs fire once");
    assert_eq!(fired[0].target, "schedule");
    let started = f.orch.started.lock().unwrap();
    assert_eq!(started[0].task, "Tidy up.");
    assert_eq!(started[0].title.as_deref(), Some("Nightly"));
    let a = f.engine.store.get("auto-c").unwrap();
    assert!(a.next_run.unwrap() > later);
    assert_eq!(a.runs.len(), 1);
}

#[tokio::test]
async fn automations_pipeline_action_starts_idle_and_runs_the_pipeline() {
    let f = fixture();
    let now = Utc::now();
    let mut a = todo_automation(&f, now - Duration::hours(1));
    a.action = "pipeline".into();
    a.pipeline = Some("fix".into());
    f.engine.store.put(&a).unwrap();
    todo(&f, "t1", now, Category::Idea);
    let fired = f.engine.scan_todos(now).await;
    assert_eq!(fired[0].session.as_deref(), Some("s1"));
    let started = f.orch.started.lock().unwrap();
    assert!(started[0].task.is_empty(), "idle");
    assert_eq!(started[0].patches, ["factory"]);
    assert_eq!(started[0].title.as_deref(), Some("Pipeline: fix"));
    let commands = f.orch.commands.lock().unwrap();
    assert_eq!(commands[0].0, "s1");
    assert_eq!(commands[0].1, "pdh.pipeline/run");
    assert_eq!(commands[0].2["pipeline"], "fix");
    assert!(commands[0].2["input"].as_str().unwrap().contains("Fix t1"));
}

fn shared(f: &Fixture) -> Shared {
    Shared::new(
        None,
        f.home.path(),
        Some(Arc::clone(&f.orch) as Arc<dyn Orchestrator>),
        "g".into(),
    )
}

#[tokio::test]
async fn automations_view_says_whether_the_setting_is_on() {
    let f = fixture();
    let s = shared(&f);
    todo_automation(&f, Utc::now());
    let text = s.render().to_string();
    assert!(text.contains("is **off**"), "{text}");
    assert!(text.contains("auto-merge (off in Settings)"), "{text}");
    std::fs::write(
        f.home.path().join("settings.toml"),
        "automation_auto_merge = true\n",
    )
    .unwrap();
    let text = s.render().to_string();
    assert!(text.contains("is **on**"), "{text}");
    assert!(text.contains("\"label\":\"auto-merge\""), "{text}");
    assert!(!text.contains("(off in Settings)"), "{text}");
}

#[tokio::test]
async fn automations_view_has_add_buttons_toggles_and_edit_form() {
    let f = fixture();
    let s = shared(&f);
    let text = s.render().to_string();
    assert!(text.contains("+ Schedule") && text.contains("+ On new todo"));
    assert!(text.contains("No automations yet."));
    s.command("new_todo", &Value::Null).await.unwrap();
    let a = s.store.all().pop().unwrap();
    assert!(a.auto_merge && !a.enabled);
    let text = s.render().to_string();
    assert!(
        text.contains(&format!("save:{}", a.id)),
        "the edit form is open: {text}"
    );
    assert!(text.contains("Agent rules"));
    for chip in [
        "\"On\"",
        "\"Codemax\"",
        "\"Code mode\"",
        "\"Auto-merge\"",
        "\"plan\"",
        "\"auto\"",
        "\"default\"",
    ] {
        assert!(text.contains(chip), "{chip}: {text}");
    }
    let id = json!({ "id": a.id });
    s.command("cancel", &id).await.unwrap();
    s.command("toggle", &json!({ "id": a.id, "field": "enabled" }))
        .await
        .unwrap();
    s.command("mode", &json!({ "id": a.id, "mode": "plan" }))
        .await
        .unwrap();
    let a = s.store.get(&a.id).unwrap();
    assert!(a.enabled && a.enabled_at.is_some());
    assert_eq!(a.mode, "plan");
    assert!(
        s.command("mode", &json!({ "id": a.id, "mode": "x" }))
            .await
            .is_err()
    );
    // A schedule needs a workspace before it can be switched on.
    s.command("new_cron", &Value::Null).await.unwrap();
    let c = s
        .store
        .all()
        .into_iter()
        .find(|x| x.name == "Nightly")
        .unwrap();
    let err = s
        .command("toggle", &json!({ "id": c.id, "field": "enabled" }))
        .await
        .unwrap_err();
    assert!(err.contains("workspace"), "{err}");
    s.command("delete", &json!({ "id": c.id })).await.unwrap();
    assert!(s.render().to_string().contains("Delete this automation?"));
    s.command("delete_yes", &json!({ "id": c.id }))
        .await
        .unwrap();
    assert!(s.store.get(&c.id).is_none());
}

#[tokio::test]
async fn automations_save_rejects_bad_cron_and_category() {
    let f = fixture();
    let s = shared(&f);
    s.command("new_cron", &Value::Null).await.unwrap();
    let c = s.store.all().pop().unwrap();
    let save = format!("save:{}", c.id);
    let err = s
        .command(&save, &json!({ "cron": "61 * * * *" }))
        .await
        .unwrap_err();
    assert!(err.contains("minute 61"), "{err}");
    let ws = f.repo.path().display().to_string();
    s.command(&save, &json!({ "cron": "0 4 * * *", "workspace": ws, "action": "pipeline:fix", "max_per_day": "2" }))
        .await
        .unwrap();
    let c = s.store.get(&c.id).unwrap();
    assert_eq!(
        c.trigger,
        Trigger::Cron {
            cron: "0 4 * * *".into()
        }
    );
    assert_eq!(
        (c.action.as_str(), c.pipeline.as_deref(), c.max_per_day),
        ("pipeline", Some("fix"), 2)
    );
    assert!(
        s.command(&save, &json!({ "action": "pipeline:" }))
            .await
            .is_err()
    );
    s.command("new_todo", &Value::Null).await.unwrap();
    let t = s
        .store
        .all()
        .into_iter()
        .find(|x| x.name == "Work new todos")
        .unwrap();
    let err = s
        .command(
            &format!("save:{}", t.id),
            &json!({ "categories": "regression, nonsense" }),
        )
        .await
        .unwrap_err();
    assert!(err.contains("nonsense"), "{err}");
    s.command(
        &format!("save:{}", t.id),
        &json!({ "categories": "regression, follow-up" }),
    )
    .await
    .unwrap();
    let t = s.store.get(&t.id).unwrap();
    assert_eq!(
        t.trigger,
        Trigger::Todo {
            categories: vec![Category::Regression, Category::FollowUp],
            repo_match: String::new()
        }
    );
}
