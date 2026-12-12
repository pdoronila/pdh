//! Render and key-handling tests on a real (Phase 3) session's events.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pdh_client::app::{Change, Set, Update};
use pdh_client::pdh_protocol::{self as proto, Event};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use crate::app::{Action, App, Focus, Tab};
use crate::ui;

const ID: &str = "0199aaaa-0000-7000-8000-000000000001";

fn fixture() -> Vec<Event> {
    let text = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/sessions/phase3-mock/session.jsonl"),
    )
    .unwrap();
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn app_with(events: &[Event]) -> App {
    let mut app = App::new("mock", "/ws");
    app.sessions = vec![proto::SessionInfo {
        session_id: ID.into(),
        title: Some("Fix the failing test".into()),
        profile: None,
        workspace: None,
        state: proto::SessionState::Idle,
        head: None,
        updated: None,
        turns: 1,
        forked_from: None,
        parent: None,
        doing: None,
        ended: None,
        outcome: None,
        role: None,
        delegated_by: None,
    }];
    app.switch_to(ID);
    for e in events {
        app.apply(ID, e);
    }
    app
}

fn screen(app: &App, w: u16, h: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| ui::draw(f, app)).unwrap();
    let buf = term.backend().buffer().clone();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

#[test]
fn the_transcript_shows_turns_tool_calls_and_the_answer() {
    let app = app_with(&fixture());
    let s = screen(&app, 120, 40);
    assert!(s.contains("› Fix the failing test"), "{s}");
    assert!(s.contains("▸ fs.read calc.sh"), "{s}");
    assert!(s.contains("▸ shell.exec"), "{s}");
    assert!(s.contains("✓"), "{s}");
    assert!(s.contains("sh test.sh passes"), "{s}");
    assert!(s.contains("── turn 1"), "{s}");
    assert!(!s.contains("┌ output"), "collapsed by default:\n{s}");
}

#[test]
fn a_selected_tool_call_expands_with_rendered_output() {
    let mut app = app_with(&fixture());
    app.focus = Focus::Main;
    // Picks: turn 1, fs.read, fs.write, shell.exec.
    for _ in 0..3 {
        app.on_key(key(KeyCode::Down));
    }
    app.on_key(key(KeyCode::Enter));
    let s = screen(&app, 120, 50);
    assert!(s.contains("▾ shell.exec"), "{s}");
    assert!(s.contains("policy: ask"), "{s}");
    assert!(s.contains("approval: approved"), "{s}");
    assert!(s.contains("┌ output"), "{s}");
    assert!(s.contains("│ PASS"), "{s}");
}

#[test]
fn a_pending_approval_pops_up_and_y_answers_it() {
    let events = fixture();
    let ask = events
        .iter()
        .position(|e| e.topic == "tool.call.approval.requested")
        .unwrap();
    let mut app = app_with(&events[..=ask]);
    let s = screen(&app, 120, 40);
    assert!(s.contains("Approval needed"), "{s}");
    assert!(s.contains("shell.exec"), "{s}");
    assert!(s.contains("runs a command without a sandbox"), "{s}");
    let call_id = events[ask].payload["call_id"].as_str().unwrap().to_owned();
    assert_eq!(
        app.on_key(key(KeyCode::Char('y'))),
        vec![Action::Approve {
            session: ID.into(),
            call_id: call_id.clone(),
            approved: true,
            stop: false
        }]
    );
    // Esc puts it off; it no longer captures keys.
    app.on_key(key(KeyCode::Esc));
    assert!(app.approval().is_none());
    assert!(!screen(&app, 120, 40).contains("Approval needed"));
}

#[test]
fn rebuilding_from_a_backlog_draws_the_same_screen() {
    let events = fixture();
    let live = app_with(&events);
    // A restarted TUI gets the backlog in one go, overlapping what it saw.
    let mut restarted = app_with(&events[..50]);
    for e in &events[30..] {
        restarted.apply(ID, e);
    }
    assert_eq!(screen(&restarted, 100, 40), screen(&live, 100, 40));
}

#[test]
fn the_plugin_table_lists_slots_and_activity() {
    let mut app = app_with(&fixture());
    app.tab = Tab::Plugins;
    app.plugins = vec![proto::PluginInfo {
        slot: Some("fs".into()),
        plugin: "pdh.tool.fs".into(),
        version: "0.1.0".into(),
        state: "active".into(),
        source: Some(proto::PluginSource::Wasm("/dist/tool-fs".into())),
        config: serde_json::json!({}),
        artifact_hash: Some("ab12cd34ef56ab12cd34".into()),
        provides: vec!["tool@1".into()],
        requires: vec![],
    }];
    let s = screen(&app, 120, 30);
    assert!(s.contains("pdh.tool.fs"), "{s}");
    assert!(s.contains("ab12cd34ef56"), "{s}");
    assert!(s.contains("tool@1"), "{s}");
    assert!(s.contains("activity (live)"), "{s}");
    app.focus = Focus::Main;
    assert_eq!(
        app.on_key(key(KeyCode::Char('r'))),
        vec![Action::Reload {
            session: ID.into(),
            slot: "fs".into()
        }]
    );
}

#[test]
fn keys_drive_the_composer_focus_and_turns() {
    let events = fixture();
    let mut app = app_with(&events);
    assert_eq!(app.focus, Focus::Composer);
    for c in "hello".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        vec![Action::Submit {
            session: ID.into(),
            text: "hello".into(),
            images: vec![],
            when: None,
        }]
    );
    assert!(app.composer.is_empty());
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.focus, Focus::Sessions);
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.focus, Focus::Main);
    // `f` on the turn header forks at turn 1.
    assert_eq!(
        app.on_key(key(KeyCode::Char('f'))),
        vec![Action::Fork {
            session: ID.into(),
            turn: 1
        }]
    );
    // Ctrl-C on a running turn cancels; twice quits.
    let user = events
        .iter()
        .position(|e| e.topic == "session.user")
        .unwrap();
    let mut running = app_with(&events[..user + 3]);
    assert!(running.transcript().unwrap().running());
    assert_eq!(running.on_key(ctrl('c')), vec![Action::Cancel(ID.into())]);
    assert_eq!(running.on_key(ctrl('c')), vec![Action::Quit]);
    assert_eq!(app.on_key(ctrl('t')), vec![]);
    assert_eq!(app.tab, Tab::Panels);
    assert_eq!(
        app.on_key(ctrl('t')),
        vec![Action::RefreshPlugins(ID.into())]
    );
    assert_eq!(app.tab, Tab::Plugins);
}

#[test]
fn notifications_fire_only_when_you_are_not_watching() {
    let events = fixture();
    let ask = events
        .iter()
        .position(|e| e.topic == "tool.call.approval.requested")
        .unwrap();
    let mut app = app_with(&events[..ask]);
    app.focused = false;
    let note = app.apply(ID, &events[ask]);
    assert_eq!(
        note.as_deref(),
        Some("Fix the failing test: approve shell.exec?")
    );
    let mut watching = app_with(&events[..ask]);
    assert!(watching.apply(ID, &events[ask]).is_none());
}

#[test]
fn pasting_an_image_path_attaches_it() {
    let dir = std::env::temp_dir().join(format!("pdh-tui-paste-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("shot.png");
    std::fs::write(&path, b"\x89PNG fake").unwrap();
    let mut app = App::new("mock", "/ws");
    assert_eq!(
        app.on_paste(&format!("'{}'\n", path.display())),
        Some(path.clone())
    );
    assert_eq!(app.on_paste("plain text"), None);
    assert_eq!(app.composer.text(), "plain text");
    let _ = std::fs::remove_dir_all(dir);
}

/// Acceptance (TUI half): the cost-panel tree renders in the Panels tab,
/// and its button sends the plugin's command.
#[test]
fn the_panels_tab_renders_a_view_tree_and_runs_its_button() {
    let golden: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/views/cost-panel.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let mut events = fixture();
    let mut view = events.last().unwrap().clone();
    view.seq += 1;
    view.topic = "ui.view.updated".into();
    view.payload = golden;
    events.push(view);
    let mut app = app_with(&events);
    app.tab = Tab::Panels;
    app.focus = Focus::Main;
    let s = screen(&app, 120, 30);
    for want in [
        "pdh.ui.cost-panel · cost",
        "Cost",
        "Spend $0.0123",
        "Model calls 4",
        "deepseek-chat",
        "[ Reset view ]",
        "[unsupported view node: sparkle]",
    ] {
        assert!(s.contains(want), "missing {want:?}:\n{s}");
    }
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        vec![Action::UiCommand {
            session: ID.into(),
            plugin: "pdh.ui.cost-panel".into(),
            command: "reset".into(),
            args: serde_json::Value::Null,
        }]
    );
}

/// ADR 0032: the Panels tab lists todos (the golden tree) with their
/// buttons.
#[test]
fn the_panels_tab_lists_todos() {
    let golden: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/views/todos.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let mut events = fixture();
    let mut view = events.last().unwrap().clone();
    view.seq += 1;
    view.topic = "ui.view.updated".into();
    view.payload = golden;
    events.push(view);
    let mut app = app_with(&events);
    app.tab = Tab::Panels;
    app.focus = Focus::Main;
    let s = screen(&app, 120, 60);
    for want in [
        "Suggested · 2",
        "Sandbox test fails under load",
        "[regression]",
        "Start",
        "Plan",
        "Deny",
        "Idea elsewhere",
    ] {
        assert!(s.contains(want), "missing {want:?}:\n{s}");
    }
}

/// ADR 0035: the status line shows the context meter with its tone.
#[test]
fn the_status_line_shows_the_context_meter() {
    let mut events = fixture();
    let mut view = events.last().unwrap().clone();
    view.seq += 1;
    view.topic = "ui.view.updated".into();
    view.payload = serde_json::json!({ "plugin": "pdh.ui.context", "view": "meter", "region": "prompt",
        "tree": { "type": "gauge", "value": 52000, "max": 160000, "tone": "ok", "label": "32%" } });
    events.push(view);
    let app = app_with(&events);
    let s = screen(&app, 140, 30);
    assert!(s.contains("[ctx 52k/160k]"), "{s}");
}

/// A scroll region (ADR 0033) draws its rows inline in the Panels tab, and
/// its buttons stay selectable.
#[test]
fn a_scroll_region_draws_inline() {
    let mut events = fixture();
    let mut view = events.last().unwrap().clone();
    view.seq += 1;
    view.topic = "ui.view.updated".into();
    view.payload = serde_json::json!({ "plugin": "p", "view": "v", "tree": {
        "type": "panel", "title": "Steps", "children": [
            { "type": "text", "text": "fixed header" },
            { "type": "scroll", "id": "rows", "follow": "end", "children": [
                { "type": "entry", "tag": "TOOL", "text": "step one" },
                { "type": "button", "label": "Retry", "command": "retry" },
            ] },
        ] } });
    events.push(view);
    let mut app = app_with(&events);
    app.tab = Tab::Panels;
    app.focus = Focus::Main;
    let s = screen(&app, 100, 30);
    for want in ["fixed header", "[TOOL] step one", "Retry"] {
        assert!(s.contains(want), "missing {want:?}:\n{s}");
    }
    assert!(!s.contains("unsupported"), "{s}");
}

/// The trajectory golden tree (region `main`, ADR 0017) shows in the Panels
/// tab: timeline lanes, tagged rows and toolbar chips that run commands.
#[test]
fn the_panels_tab_renders_the_trajectory_view() {
    let golden: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/views/trajectory.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let mut events = fixture();
    let mut view = events.last().unwrap().clone();
    view.seq += 1;
    view.topic = "ui.view.updated".into();
    view.payload = golden;
    events.push(view);
    let mut app = app_with(&events);
    app.tab = Tab::Panels;
    app.focus = Focus::Main;
    let s = screen(&app, 120, 40);
    for want in [
        "pdh.ui.trajectory · trajectory",
        "Trajectory",
        "[● All]",
        "[○ Calls]",
        "Input",
        "Model",
        "Tools",
        "█",
        "Turn 1",
        "[USER] Fix the test",
        "[SYSTEM] System prompt · 2 sections · 315 tokens",
        "[TOOL] fs.read",
        "100ms",
        "[SUBAGENT] Do the thing",
        "[ERROR] Turn failed: no key",
    ] {
        assert!(s.contains(want), "missing {want:?}:\n{s}");
    }
    // Chips are actions: Down, Down selects "Calls".
    app.on_key(key(KeyCode::Down));
    app.on_key(key(KeyCode::Down));
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        vec![Action::UiCommand {
            session: ID.into(),
            plugin: "pdh.ui.trajectory".into(),
            command: "filter".into(),
            args: serde_json::json!({ "show": "calls" }),
        }]
    );
}

#[test]
fn subagent_sessions_nest_under_their_parent() {
    let info = |id: &str, parent: Option<&str>| proto::SessionInfo {
        session_id: id.into(),
        title: Some(id.into()),
        profile: None,
        workspace: None,
        state: proto::SessionState::Idle,
        head: None,
        updated: None,
        turns: 0,
        forked_from: None,
        parent: parent.map(Into::into),
        doing: None,
        ended: None,
        outcome: None,
        role: None,
        delegated_by: None,
    };
    let list = vec![
        info("c1", Some("p")),
        info("other", None),
        info("p", None),
        info("g", Some("c1")),
        info("c2", Some("p")),
    ];
    let nested = crate::app::nest(list);
    let order: Vec<&str> = nested.iter().map(|s| s.session_id.as_str()).collect();
    assert_eq!(order, ["other", "p", "c1", "g", "c2"]);
    assert_eq!(crate::app::depth(&nested, &nested[3]), 2);
    assert_eq!(crate::app::depth(&nested, &nested[0]), 0);
}

#[test]
fn slash_commands_parse() {
    use crate::app::{Slash, parse_slash};
    assert_eq!(
        parse_slash("/agent planner"),
        Some(Slash::Agent("planner".into()))
    );
    assert_eq!(parse_slash("/agent"), Some(Slash::Agents));
    assert_eq!(parse_slash(" /agents "), Some(Slash::Agents));
    assert_eq!(parse_slash("/models"), Some(Slash::Models));
    assert_eq!(
        parse_slash("/model openrouter/deepseek/deepseek-v4-flash"),
        Some(Slash::Model(
            "openrouter".into(),
            Some("deepseek/deepseek-v4-flash".into())
        ))
    );
    assert_eq!(
        parse_slash("/model bedrock"),
        Some(Slash::Model("bedrock".into(), None))
    );
    assert_eq!(parse_slash("/unknown thing"), None);
    assert_eq!(parse_slash("fix the /agent bug"), None);
}

#[test]
fn a_subagent_approval_pops_up_in_its_parent() {
    const CHILD: &str = "0199aaaa-0000-7000-8000-0000000000c1";
    let events = fixture();
    let ask = events
        .iter()
        .position(|e| e.topic == "tool.call.approval.requested")
        .unwrap();
    // Nothing is pending in the parent; its subagent is asking.
    let mut app = app_with(&[]);
    let mut child = app.sessions[0].clone();
    child.session_id = CHILD.into();
    child.title = Some("worker".into());
    child.parent = Some(ID.into());
    app.sessions.push(child);
    for e in &events[..=ask] {
        app.apply(CHILD, e);
    }
    let s = screen(&app, 120, 40);
    assert!(s.contains("Approval needed"), "{s}");
    assert!(s.contains("Subagent worker wants to run"), "{s}");
    let call_id = events[ask].payload["call_id"].as_str().unwrap().to_owned();
    assert_eq!(
        app.on_key(key(KeyCode::Char('y'))),
        vec![Action::Approve {
            session: CHILD.into(),
            call_id,
            approved: true,
            stop: false
        }]
    );
}

#[test]
fn a_finished_subagent_is_marked_done_in_the_parent() {
    const CHILD: &str = "0199aaaa-0000-7000-8000-0000000000c1";
    let events = fixture();
    let done = events
        .iter()
        .position(|e| e.topic == "session.turn.finished")
        .unwrap();
    let mut app = app_with(&events);
    let mut child = app.sessions[0].clone();
    child.session_id = CHILD.into();
    child.title = Some("worker".into());
    child.parent = Some(ID.into());
    app.sessions.push(child);
    // The parent is done; its subagent is still working.
    let ask = events
        .iter()
        .position(|e| e.topic == "tool.call.approval.requested")
        .unwrap();
    for e in &events[..ask] {
        app.apply(CHILD, e);
    }
    let s = screen(&app, 140, 40);
    assert!(s.contains("subagent worker working"), "{s}");
    for e in &events[ask..=done] {
        app.apply(CHILD, e);
    }
    let s = screen(&app, 140, 40);
    assert!(s.contains("✓ subagent worker finished"), "{s}");
    assert!(s.contains("✓ worker"), "{s}");
    assert!(s.contains("Fix the failing test: done"), "{s}");
    assert!(!s.contains("working"), "{s}");
    // Looking at it clears the mark.
    app.switch_to(CHILD);
    assert!(app.unread.is_empty());
}

#[test]
fn plugin_commands_run_and_their_results_become_actions() {
    let mut app = app_with(&fixture());
    for c in "/retry".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    let actions = app.on_key(key(KeyCode::Enter));
    let [
        Action::RunCommand {
            session,
            name,
            args,
            context,
        },
    ] = &actions[..]
    else {
        panic!("{actions:?}")
    };
    assert_eq!(
        (session.as_str(), name.as_str(), args.as_str()),
        (ID, "retry", "")
    );
    assert_eq!(context["turns"][0]["user"], "Fix the failing test");
    assert!(
        context["last_answer"]
            .as_str()
            .is_some_and(|a| !a.is_empty())
    );
    assert!(app.composer.is_empty());

    // /retry's result: fork before the turn, then resend it in the fork.
    let fork = serde_json::json!({ "action": { "kind": "fork", "turn": 0, "submit": "Fix the failing test" } });
    assert_eq!(
        app.answered(Update::CommandResult(fork)),
        vec![Action::Fork {
            session: ID.into(),
            turn: 0
        }]
    );
    assert_eq!(
        app.answered(Update::Forked("fork-id".into())),
        vec![Action::Submit {
            session: "fork-id".into(),
            text: "Fix the failing test".into(),
            images: vec![],
            when: None,
        }]
    );
    // Insert fills the composer; a note shows in the status line.
    assert!(
        app.answered(Update::CommandResult(
            serde_json::json!({ "insert": "Hello, there!" })
        ))
        .is_empty()
    );
    assert_eq!(app.composer.text(), "Hello, there!");
    app.answered(Update::CommandResult(
        serde_json::json!({ "note": "**Commands**\n\n- `/new`: start" }),
    ));
    assert_eq!(app.status, "Commands · /new: start");
    // `//` sends a literal slash; /agent keeps its built-in handling.
    app.composer = crate::input::TextInput::new("//etc/hosts");
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        vec![Action::Submit {
            session: ID.into(),
            text: "/etc/hosts".into(),
            images: vec![],
            when: None,
        }]
    );
    assert_eq!(
        crate::app::parse_command("/title  Calc fix "),
        Some(("title".into(), "Calc fix".into()))
    );
    assert_eq!(crate::app::parse_command("//x"), None);
}

/// ADR 0045 phase 1: a plan's Approve is one request, and what was typed
/// meanwhile comes back; `/new` keeps the agent and modes.
#[test]
fn approving_a_plan_is_one_request_and_new_keeps_the_agent() {
    use serde_json::json;
    let mut app = app_with(&fixture());
    app.composer = crate::input::TextInput::new("half a thought");
    let approve = || {
        Update::CommandResult(json!([
            { "action": { "kind": "mode", "mode": "auto" } },
            { "submit": "The plan is approved." }
        ]))
    };
    let mode_submit = Action::Change(Change::ModeSubmit {
        session: ID.into(),
        mode: "auto".into(),
        text: "The plan is approved.".into(),
    });
    assert_eq!(app.answered(approve()), vec![mode_submit.clone()]);
    // Refused: no turn is submitted, the text and the reason are there.
    let refused = app.answered(Update::NotSubmitted {
        session: ID.into(),
        text: "The plan is approved.".into(),
        why: "A turn is running: stop it.".into(),
    });
    assert_eq!(refused, vec![]);
    assert!(app.status.contains("A turn is running"), "{}", app.status);
    assert!(app.composer.text().starts_with("The plan is approved."));
    // Again, and taken: the draft is back.
    assert_eq!(app.answered(approve()), vec![mode_submit]);
    app.answered(Update::Submitted {
        session: ID.into(),
        text: "The plan is approved.".into(),
    });
    assert_eq!(app.composer.text(), "half a thought");

    app.sessions[0].profile = Some("/p/coding.toml".into());
    app.sessions[0].workspace = Some("/w".into());
    app.answered(Update::Configured {
        session: ID.into(),
        settings: json!({ "mode": "plan", "agent": "planner", "codemax": true }),
    });
    let actions = app.answered(Update::CommandResult(
        json!({ "action": { "kind": "new", "title": "Next" } }),
    ));
    let [Action::Create(new)] = &actions[..] else {
        panic!("{actions:?}")
    };
    assert_eq!(new.agent.as_deref(), Some("planner"));
    assert_eq!(new.title.as_deref(), Some("Next"));
    assert_eq!((new.codemax, new.code_mode), (Some(true), Some(false)));
}

#[test]
fn while_a_turn_runs_enter_steers_ctrl_l_queues_and_slash_unqueue_works() {
    let events = fixture();
    let user = events
        .iter()
        .position(|e| e.topic == "session.user")
        .unwrap();
    let mut app = app_with(&events[..user + 3]);
    assert!(app.transcript().unwrap().running());
    let typed = |app: &mut App, text: &str| {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
    };
    typed(&mut app, "use b.rs");
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        vec![Action::Submit {
            session: ID.into(),
            text: "use b.rs".into(),
            images: vec![],
            when: Some(proto::When::Steer),
        }]
    );
    typed(&mut app, "then docs");
    assert_eq!(
        app.on_key(ctrl('l')),
        vec![Action::Submit {
            session: ID.into(),
            text: "then docs".into(),
            images: vec![],
            when: Some(proto::When::Queue),
        }]
    );
    // The daemon's events: the queue shows in the status bar.
    let mut queued = events[user].clone();
    queued.seq = 10_000;
    queued.topic = "session.queued".into();
    queued.payload = serde_json::json!({ "id": "q1", "text": "then docs" });
    app.apply(ID, &queued);
    assert!(screen(&app, 120, 30).contains("[1 queued]"));
    typed(&mut app, "/send 1");
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        vec![Action::Unqueue {
            session: ID.into(),
            id: "q1".into(),
            send: true
        }]
    );
    typed(&mut app, "/unqueue 2");
    assert_eq!(app.on_key(key(KeyCode::Enter)), vec![]);
    assert!(app.status.contains("no queued message 2"), "{}", app.status);
}

#[test]
fn slash_tasks_shows_the_panels_and_open_session_attaches() {
    let events = fixture();
    let mut app = app_with(&events);
    for c in "/tasks".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert_eq!(app.on_key(key(KeyCode::Enter)), vec![]);
    assert_eq!(app.tab, Tab::Panels);
    let actions = app.answered(Update::CommandResult(
        serde_json::json!({ "action": { "kind": "open-session", "session": "child-1" } }),
    ));
    assert_eq!(actions, vec![Action::Attach("child-1".into())]);
    assert_eq!(app.current.as_deref(), Some("child-1"));
    assert_eq!(app.tab, Tab::Transcript);
}

#[test]
fn slash_main_opens_the_main_session_and_agents_show_under_sessions() {
    let events = fixture();
    let mut app = app_with(&events);
    for c in "/main".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert_eq!(app.on_key(key(KeyCode::Enter)), vec![Action::OpenMain]);
    for c in "/main new".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert_eq!(app.on_key(key(KeyCode::Enter)), vec![Action::NewMain]);
    {
        use crate::app::{Slash, parse_slash};
        assert_eq!(parse_slash("/main new"), Some(Slash::MainNew));
        assert_eq!(parse_slash("/main"), Some(Slash::Main));
        assert_eq!(parse_slash("/main old"), None);
    }
    // A delegated session at work shows in the Agents box, from Main.
    let mut main = app.sessions[0].clone();
    main.session_id = "main-1".into();
    main.role = Some("main".into());
    let mut working = app.sessions[0].clone();
    working.session_id = "w-1".into();
    working.title = Some("fix tests".into());
    working.state = proto::SessionState::Running;
    working.doing = Some("cargo.test".into());
    working.delegated_by = Some("main-1".into());
    app.sessions.push(main);
    app.sessions.push(working);
    let screen = screen(&app, 120, 40);
    assert!(screen.contains("Agents"), "{screen}");
    assert!(screen.contains("fix tests"), "{screen}");
    assert!(screen.contains("from Main"), "{screen}");
    assert!(screen.contains("◆ Main"), "{screen}");
}

#[test]
fn slash_settings_asks_for_the_page_and_sums_it_up() {
    let events = fixture();
    let mut app = app_with(&events);
    for c in "/settings".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert_eq!(app.on_key(key(KeyCode::Enter)), vec![Action::ShowSettings]);
    let line = crate::app::settings_summary(&serde_json::json!({
        "clis": [{ "name": "claude", "installed": true, "logged_in": false },
                 { "name": "devin", "installed": false }],
        "providers": [{ "id": "openrouter", "stored": true }],
        "plugins": [{ "slot": "web-search", "enabled": false }, { "slot": "fs", "enabled": true }],
        "models": ["openrouter/a"],
        "codemax": { "plan": "claude-plan/claude-opus-5-5", "implement": "openrouter/a", "on_by_default": true,
                     "review": false, "handback": true },
        "codemax_stats": { "turns": 5, "models": [{ "implement": "openrouter/a", "with_handback": 2 }] },
    }));
    assert_eq!(
        line,
        "claude NOT logged in, devin not installed · 1 provider key(s) saved · plugins off: web-search · models shown: 1 · codemax claude-plan/claude-opus-5-5 → openrouter/a (on by default) · codemax stages off: review · handed back 2 of 5 turns (pdh codemax stats) · edit in the GUI (Cmd-,)"
    );
    assert_eq!(
        crate::app::codemax_status(
            "auto",
            &pdh_client::Driver::TookOver("claude-plan/claude-opus-5-5".into())
        ),
        "codemax · claude-opus-5-5 took over"
    );
    assert_eq!(
        crate::app::parse_slash("/codemax on"),
        Some(crate::app::Slash::Codemax(Some(true)))
    );
    assert_eq!(
        crate::app::parse_slash("/codemax"),
        Some(crate::app::Slash::Codemax(None))
    );
}

/// `/codemode [on|off]` (ADR 0030): no argument flips the session's code
/// mode, as does commands-core's `code_mode` action; the status line shows
/// it.
#[test]
fn slash_codemode_switches_code_mode() {
    use serde_json::json;
    assert_eq!(
        crate::app::parse_slash("/codemode off"),
        Some(crate::app::Slash::CodeMode(Some(false)))
    );
    assert_eq!(
        crate::app::parse_slash("/codemode"),
        Some(crate::app::Slash::CodeMode(None))
    );
    assert_eq!(crate::app::parse_slash("/codemode maybe"), None);
    let configure = |on: bool| Action::Change(Change::configure(ID, Set::CodeMode(on)));
    let mut app = app_with(&fixture());
    let send = |app: &mut App, text: &str| {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        app.on_key(key(KeyCode::Enter))
    };
    assert_eq!(send(&mut app, "/codemode"), vec![configure(true)]);
    assert!(!screen(&app, 120, 40).contains("[code mode]"));
    let mut e = fixture().remove(0);
    e.topic = "session.settings.changed".into();
    e.seq = 10_000;
    e.payload = json!({ "mode": "ask", "patches": [], "code_mode": true });
    app.apply(ID, &e);
    let s = screen(&app, 120, 40);
    assert!(s.contains("[code mode]"), "{s}");
    assert_eq!(send(&mut app, "/codemode"), vec![configure(false)]);
    assert_eq!(send(&mut app, "/codemode on"), vec![configure(true)]);
    assert_eq!(
        app.answered(Update::CommandResult(
            json!({ "action": { "kind": "code_mode" } })
        )),
        vec![configure(false)]
    );
    assert_eq!(
        app.answered(Update::CommandResult(
            json!({ "action": { "kind": "code_mode", "on": true } })
        )),
        vec![configure(true)]
    );
}

/// A code-mode turn (ADR 0030): code.run run1 with nested run1:1 (fs.read,
/// done) and run1:2 (shell.exec, asking, with the script). The same shape
/// as pdh-client's `code_mode_log` and the GUI's `code_mode`.
fn code_mode_log() -> Vec<Event> {
    use serde_json::json;
    let script =
        "const a = await tools.fs.read({path: \"a\"});\nawait tools.shell.exec({cmd: \"ls\"});";
    let base = fixture().remove(0);
    let steps = [
        ("session.user", json!({ "text": "count it" })),
        ("model.request", json!({ "model": "m" })),
        (
            "session.assistant",
            json!({ "text": "", "tool_calls": [{ "call_id": "run1", "name": "code.run" }] }),
        ),
        (
            "tool.call.requested",
            json!({ "call_id": "run1", "name": "code.run", "input": { "script": script } }),
        ),
        ("tool.call.started", json!({ "call_id": "run1" })),
        (
            "tool.call.requested",
            json!({ "call_id": "run1:1", "name": "fs.read", "input": { "path": "a" }, "parent": "run1" }),
        ),
        ("tool.call.started", json!({ "call_id": "run1:1" })),
        (
            "tool.call.finished",
            json!({ "call_id": "run1:1", "status": "ok", "output": "a\nb" }),
        ),
        (
            "tool.call.requested",
            json!({ "call_id": "run1:2", "name": "shell.exec", "input": { "cmd": "ls" }, "parent": "run1" }),
        ),
        (
            "tool.call.approval.requested",
            json!({ "call_id": "run1:2", "name": "shell.exec", "input": { "cmd": "ls" }, "parent": "run1", "script": script }),
        ),
    ];
    steps
        .into_iter()
        .enumerate()
        .map(|(i, (topic, payload))| {
            let mut e = base.clone();
            e.seq = i as u64 + 1;
            e.ts = base.ts + chrono::Duration::milliseconds(i as i64 * 100);
            e.topic = topic.into();
            e.payload = payload;
            e
        })
        .collect()
}

#[test]
fn a_script_call_folds_its_nested_calls_until_expanded() {
    let mut app = app_with(&code_mode_log());
    // Put the approval off so the transcript is not under the modal.
    app.on_key(key(KeyCode::Esc));
    assert!(app.approval().is_none());
    let s = screen(&app, 120, 40);
    assert!(s.contains("▸ code.run script · 2 calls"), "{s}");
    assert!(!s.contains("fs.read"), "nested calls hidden:\n{s}");
    app.expanded.insert("run1".into());
    let s = screen(&app, 120, 40);
    assert!(s.contains("▾ code.run script · 2 calls"), "{s}");
    assert!(s.contains("  ▸ fs.read"), "{s}");
    assert!(s.contains("  ▸ shell.exec"), "{s}");
}

#[test]
fn a_nested_approval_shows_the_script_and_s_denies_and_stops() {
    let mut app = app_with(&code_mode_log());
    let s = screen(&app, 120, 40);
    assert!(s.contains("Approval needed"), "{s}");
    assert!(s.contains("from script `const a = await"), "{s}");
    assert!(s.contains("deny and stop"), "{s}");
    assert_eq!(
        app.on_key(key(KeyCode::Char('s'))),
        vec![Action::Approve {
            session: ID.into(),
            call_id: "run1:2".into(),
            approved: false,
            stop: true
        }]
    );
}

#[test]
fn a_plain_approval_has_no_deny_and_stop() {
    let events = fixture();
    let ask = events
        .iter()
        .position(|e| e.topic == "tool.call.approval.requested")
        .unwrap();
    let mut app = app_with(&events[..=ask]);
    let s = screen(&app, 120, 40);
    assert!(s.contains("Approval needed"), "{s}");
    assert!(!s.contains("deny and stop"), "{s}");
    assert!(!s.contains("from script"), "{s}");
    let actions = app.on_key(key(KeyCode::Char('s')));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Approve { stop: true, .. })),
        "{actions:?}"
    );
    assert!(
        app.approval().is_some(),
        "s does not answer a plain approval"
    );
}

fn typed(app: &mut App, text: &str) -> Vec<Action> {
    for c in text.chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    app.on_key(key(KeyCode::Enter))
}

fn archived(id: &str, title: &str, folder: &str) -> proto::ArchivedSession {
    let mut info = app_with(&[]).sessions.remove(0);
    info.session_id = id.into();
    info.title = Some(title.into());
    info.workspace = Some(format!("/src/{folder}").into());
    proto::ArchivedSession {
        info,
        archived_at: "2026-11-01T00:00:00Z".into(),
        by: "auto".into(),
        hits: Vec::new(),
    }
}

/// ADR 0036: `/archive` archives this session, `/archived [query]` lists
/// the archive, `/unarchive <n|id>` brings one back.
#[test]
fn slash_archive_lists_and_unarchives() {
    let mut app = app_with(&fixture());
    assert_eq!(
        typed(&mut app, "/archive"),
        vec![Action::Archive(ID.into())]
    );
    assert_eq!(
        typed(&mut app, "/archived"),
        vec![Action::ListArchived(String::new())]
    );
    assert_eq!(
        typed(&mut app, "/archived old work"),
        vec![Action::ListArchived("old work".into())]
    );
    app.archived = vec![
        archived("01a00000-0000-7000-8000-00000000000a", "Old work", "api"),
        archived("01a00000-0000-7000-8000-00000000000b", "Older work", "web"),
    ];
    assert_eq!(
        crate::app::archived_summary(&app.archived),
        "archived: 1: Old work [api] · 2: Older work [web] · /unarchive <n>"
    );
    assert_eq!(
        crate::app::archived_summary(&[]),
        "nothing archived matches"
    );
    assert_eq!(
        typed(&mut app, "/unarchive 2"),
        vec![Action::Unarchive(
            "01a00000-0000-7000-8000-00000000000b".into()
        )]
    );
    assert_eq!(
        typed(&mut app, "/unarchive 01a00000-0000-7000-8000-00000000000a"),
        vec![Action::Unarchive(
            "01a00000-0000-7000-8000-00000000000a".into()
        )]
    );
    assert!(typed(&mut app, "/unarchive 7").is_empty());
    assert!(
        app.status.contains("/archived lists them"),
        "{}",
        app.status
    );
    assert_eq!(crate::app::parse_slash("/unarchive"), None);
}

#[test]
fn a_message_to_a_session_still_opening_waits_for_the_attach() {
    let mut app = app_with(&[]);
    app.attach_started(ID);
    assert_eq!(typed(&mut app, "hello"), vec![]);
    assert!(app.composer.is_empty());
    assert_eq!(app.status, "sending when the session is ready…");
    assert_eq!(typed(&mut app, "again"), vec![]);
    assert_eq!(app.pending_submits.len(), 2);
    // Another session's attach sends nothing held for this one.
    assert_eq!(app.attach_answered("other"), vec![]);
    // Held messages go out as one ordered batch.
    assert_eq!(
        app.attach_answered(ID),
        vec![Action::SubmitHeld {
            session: ID.into(),
            batch_id: 1,
            messages: vec![
                ("hello".into(), vec![], None),
                ("again".into(), vec![], None)
            ],
        }]
    );
    // The batch's messages stay held until it reports what it sent.
    assert_eq!(app.pending_submits.len(), 2);
    assert!(app.batch_in_flight.contains(ID));
    assert!(app.batch_outcome(ID, 1, 2));
    assert!(app.pending_submits.is_empty());
    assert!(app.batch_in_flight.is_empty());
    assert_eq!(app.take_followup_batch(ID), None);
    // Attached and no batch running: messages go straight out again, one
    // at a time.
    assert_eq!(
        typed(&mut app, "now"),
        vec![Action::Submit {
            session: ID.into(),
            text: "now".into(),
            images: vec![],
            when: None,
        }]
    );
}

#[test]
fn a_failed_attach_sends_nothing_and_gives_the_message_back() {
    let mut app = app_with(&[]);
    app.attach_started(ID);
    assert_eq!(typed(&mut app, "hello"), vec![]);
    app.attach_failed(ID, "boom");
    assert!(app.pending_submits.is_empty());
    assert_eq!(app.composer.text(), "hello");
    assert!(app.status.contains("boom"), "{}", app.status);
    // A background session keeps its message for the next attach.
    app.composer.take();
    app.attach_started("bg");
    app.answered(Update::CommandResult(serde_json::json!({
        "action": { "kind": "fork", "turn": 0, "submit": "resend" }
    })));
    assert_eq!(app.answered(Update::Forked("bg".into())), vec![]);
    app.attach_failed("bg", "boom");
    assert_eq!(app.pending_submits.len(), 1);
    assert!(app.status.contains("not sent"), "{}", app.status);
    assert!(app.composer.is_empty());
    app.attach_started("bg");
    assert_eq!(
        app.attach_answered("bg"),
        vec![Action::SubmitHeld {
            session: "bg".into(),
            batch_id: 1,
            messages: vec![("resend".into(), vec![], None)],
        }]
    );
}

#[test]
fn held_messages_for_other_sessions_keep_their_place() {
    let mut app = app_with(&[]);
    for (s, t) in [("a", "1"), ("b", "2"), ("a", "3"), ("b", "4")] {
        app.pending_submits.push((s.into(), t.into(), vec![], None));
    }
    assert_eq!(
        app.attach_answered("a"),
        vec![Action::SubmitHeld {
            session: "a".into(),
            batch_id: 1,
            messages: vec![("1".into(), vec![], None), ("3".into(), vec![], None)],
        }]
    );
    assert!(app.batch_outcome("a", 1, 2));
    let rest: Vec<&str> = app
        .pending_submits
        .iter()
        .map(|(_, t, ..)| t.as_str())
        .collect();
    assert_eq!(rest, ["2", "4"]);
}

#[test]
fn backoff_delay_doubles_up_to_a_minute() {
    use crate::app::backoff_delay;
    use std::time::Duration;
    let secs: Vec<u64> = (1..=7).map(|n| backoff_delay(n).as_secs()).collect();
    assert_eq!(secs, [5, 10, 20, 40, 60, 60, 60]);
    assert_eq!(backoff_delay(1), Duration::from_secs(5));
}

#[test]
fn a_failed_attach_backs_the_session_off_until_it_succeeds() {
    use std::time::{Duration, Instant};
    let mut app = app_with(&[]);
    app.attach_started("bg");
    app.pending_submits
        .push(("bg".into(), "hi".into(), vec![], None));
    let before = Instant::now();
    app.attach_failed("bg", "boom");
    assert_eq!(app.attach_fails.get("bg"), Some(&1));
    let deadline = app.gated_till("bg", before).expect("gated");
    assert!(deadline >= before + Duration::from_secs(5));
    assert!(app.status.contains("retrying in 5s"), "{}", app.status);
    assert_eq!(app.gated_till("bg", deadline), None);
    assert_eq!(app.gated_till("other", before), None);
    app.attach_started("bg");
    app.attach_failed("bg", "boom");
    assert_eq!(app.attach_fails.get("bg"), Some(&2));
    assert!(app.status.contains("retrying in 10s"), "{}", app.status);
    app.attach_succeeded("bg");
    assert!(app.attach_fails.is_empty());
    assert!(app.attach_retry_at.is_empty());
    assert_eq!(app.gated_till("bg", Instant::now()), None);
}

#[test]
fn held_not_reopening_names_stopped_and_backed_off_sessions() {
    use std::collections::BTreeSet;
    use std::time::Instant;
    let mut app = app_with(&[]);
    for s in ["stopped", "gated", "stopped", "live", "busy", "open"] {
        app.pending_submits
            .push((s.into(), "m".into(), vec![], None));
    }
    app.attach_failed("gated", "boom");
    app.attach_started("open");
    let attached: BTreeSet<String> = ["live".to_owned()].into();
    let attaching: BTreeSet<String> = ["busy".to_owned()].into();
    assert_eq!(
        app.held_not_reopening(&attached, &attaching, Instant::now()),
        vec![
            ("stopped".to_owned(), 2, "stopped"),
            ("gated".to_owned(), 1, "backing off"),
        ]
    );
}

#[test]
fn a_reconnect_returns_the_current_sessions_held_messages() {
    use std::collections::BTreeSet;
    use std::time::Instant;
    let mut app = app_with(&[]);
    app.pending_submits
        .push((ID.into(), "mine".into(), vec![], None));
    app.pending_submits.push((
        "01b00000-0000-7000-8000-000000000002".into(),
        "x".into(),
        vec![],
        None,
    ));
    app.pending_submits.push((
        "01b00000-0000-7000-8000-000000000002".into(),
        "y".into(),
        vec![],
        None,
    ));
    let none = BTreeSet::new();
    let notices = app.reconnect_notices(&none, &none, Instant::now());
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert_eq!(notices[0], "returned 1 held message to the composer");
    assert!(
        notices[1].starts_with("not sent: 2 messages for "),
        "{}",
        notices[1]
    );
    assert!(notices[1].ends_with("(stopped)"), "{}", notices[1]);
    assert_eq!(app.composer.text(), "mine");
    assert_eq!(app.pending_submits.len(), 2);
    // Nothing held: nothing to say.
    let mut quiet = app_with(&[]);
    assert!(
        quiet
            .reconnect_notices(&none, &none, Instant::now())
            .is_empty()
    );
}

#[test]
fn a_read_folds_only_on_its_own_connection_while_opening() {
    use crate::peek_folds;
    // Same connection, opening, neither attached nor attaching: fold and attach.
    assert!(peek_folds(true, false, true, false));
    // A stale connection's read is dropped.
    assert!(!peek_folds(false, false, true, false));
    // Attached meanwhile (you opened it yourself).
    assert!(!peek_folds(true, true, true, false));
    // Already being attached (open_now raced a background batch).
    assert!(!peek_folds(true, false, true, true));
    // No longer opening (a reconnect cleared it).
    assert!(!peek_folds(true, false, false, false));
}

#[test]
fn an_attach_result_settles_only_on_its_own_connection() {
    use crate::{AttachedDecision, attached_action};
    assert_eq!(attached_action(false, true), AttachedDecision::Ignore);
    assert_eq!(attached_action(false, false), AttachedDecision::Ignore);
    assert_eq!(attached_action(true, true), AttachedDecision::SettleOk);
    assert_eq!(attached_action(true, false), AttachedDecision::SettleErr);
}

#[test]
fn a_read_folds_into_the_transcript_and_the_attach_goes_on_from_it() {
    let events = fixture();
    let last = events.iter().map(|e| e.seq).max().unwrap();
    let mut app = app_with(&[]);
    let fresh = "0199aaaa-0000-7000-8000-000000000002";
    let read = crate::peek_request(fresh);
    assert!(read.compact && read.from_seq == 0 && read.topics.is_empty());
    // A failed read attaches from 0.
    assert_eq!(crate::fold_read(&mut app, fresh, None), 0);
    assert_eq!(
        crate::fold_read(&mut app, fresh, Some(events.clone())),
        last + 1
    );
    assert!(app.transcripts.contains_key(fresh));
    // A session this TUI already has is not refolded.
    assert_eq!(
        crate::fold_read(&mut app, fresh, Some(Vec::new())),
        last + 1
    );
}

/// A turn with `items` tool calls (ids `c{number}-{i}`).
fn windowed_turn(number: usize, items: usize) -> pdh_client::Turn {
    let call = |i: usize| pdh_client::ToolCall {
        call_id: format!("c{number}-{i}"),
        name: "fs.read".into(),
        input: serde_json::json!({ "path": format!("f{i}") }),
        requested: chrono::Utc::now(),
        policy: None,
        approval: None,
        started: None,
        output: String::new(),
        status: Some("ok".into()),
        result: serde_json::Value::Null,
        finished: None,
        replayed: false,
        hooks_ms: None,
        parent: None,
        children: Vec::new(),
    };
    pdh_client::Turn {
        number,
        user: format!("message {number}"),
        images: 0,
        items: (0..items)
            .map(|i| pdh_client::Item::Tool(Box::new(call(i))))
            .collect(),
        status: pdh_client::TurnStatus::Finished,
        started: chrono::Utc::now(),
        finished: None,
        seq: number as u64,
    }
}

#[test]
fn the_window_keeps_the_newest_steps() {
    use crate::app::{Shown, window};
    let turns = [
        windowed_turn(1, 9),
        windowed_turn(2, 4),
        windowed_turn(3, 4),
    ];
    // 20 steps in all: under and exactly at the budget, everything shows.
    assert_eq!(window(&turns, 100), Shown::default());
    assert_eq!(window(&turns, 20), Shown::default());
    // 12: the last two turns (10), turn 1's message and its newest item.
    assert_eq!(
        window(&turns, 12),
        Shown {
            first: 0,
            skip: 8,
            hidden: 8
        }
    );
    // 3: the newest turn's message and its two newest items.
    assert_eq!(
        window(&turns, 3),
        Shown {
            first: 2,
            skip: 2,
            hidden: 17
        }
    );
    // 1: the newest turn alone is over budget and still shows one item.
    assert_eq!(
        window(&turns, 1),
        Shown {
            first: 2,
            skip: 3,
            hidden: 18
        }
    );
    // A turn with no message (number 0) and no items costs nothing; with
    // the budget used up at a turn boundary, the next older turn still
    // shows its message (like the GUI).
    let mut with_empty = vec![windowed_turn(0, 0)];
    with_empty.extend(turns.iter().cloned());
    assert_eq!(
        window(&with_empty, 10),
        Shown {
            first: 1,
            skip: 9,
            hidden: 9
        }
    );
    assert_eq!(window(&with_empty, 20), Shown::default());
}

fn long_app(turns: usize, items: usize) -> App {
    let mut app = app_with(&[]);
    let t = app.transcripts.entry(ID.into()).or_default();
    t.turns = (1..=turns).map(|n| windowed_turn(n, items)).collect();
    app.focus = Focus::Main;
    app
}

#[test]
fn a_long_transcript_draws_only_the_newest_steps() {
    use crate::app::{Pick, WINDOW};
    // 30 turns of 6 steps = 180: the newest 80 are drawn.
    let app = long_app(30, 5);
    let shown = app.shown();
    assert_eq!(shown.hidden, 100);
    assert_eq!(shown.first, 16);
    let picks = app.picks();
    assert_eq!(picks[0], Pick::Earlier);
    assert_eq!(picks.len(), 1 + WINDOW);
    let t = app.transcript().unwrap();
    let (lines, starts) = ui::transcript_lines(&app, t, 120);
    assert_eq!(starts.len(), picks.len());
    let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    assert_eq!(
        text[starts[0]],
        "▴ 100 earlier steps · Enter to show 80 more"
    );
    // One step is singular: a window that leaves a single step hidden.
    // 30 turns of 6 steps = 180; a window of 179 hides exactly one step.
    let mut one = long_app(30, 5);
    one.shown_steps.insert(ID.into(), 179);
    assert_eq!(one.shown().hidden, 1, "budget 179 leaves 1 hidden step");
    let (lines, starts) = ui::transcript_lines(&one, one.transcript().unwrap(), 120);
    let one_text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    assert_eq!(
        one_text[starts[0]],
        "▴ 1 earlier step · Enter to show 1 more"
    );
    // A single skipped item is also singular: budget 5 cuts the newest
    // turn to 4 of its 5 items.
    let mut one_item = long_app(30, 5);
    one_item.shown_steps.insert(ID.into(), 5);
    let shown = one_item.shown();
    assert_eq!(shown.first, 29, "{shown:?}");
    assert_eq!(shown.skip, 1, "{shown:?}");
    let (lines, _) = ui::transcript_lines(&one_item, one_item.transcript().unwrap(), 120);
    let one_item_text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    assert!(
        one_item_text
            .iter()
            .any(|l| l.contains("… 1 earlier step of this turn is not shown")),
        "{one_item_text:#?}"
    );
    assert!(text.iter().any(|l| l.contains("message 30")));
    assert!(text.iter().any(|l| l.contains("message 17")));
    assert!(!text.iter().any(|l| l.contains("message 16")));
    assert!(
        text.iter()
            .any(|l| l.contains("… 4 earlier steps of this turn are not shown")),
        "{text:#?}"
    );
}

#[test]
fn enter_on_show_earlier_widens_the_window_until_all_shows() {
    use crate::app::{Pick, WINDOW};
    let mut app = long_app(30, 5);
    app.on_key(key(KeyCode::Home));
    assert_eq!(app.picks()[app.pick], Pick::Earlier);
    app.on_key(key(KeyCode::Enter));
    assert_eq!(app.shown_steps.get(ID), Some(&(2 * WINDOW)));
    // The cursor stays on the row that was selected (not reset to the row).
    assert_eq!(app.picks()[app.pick], Pick::Earlier);
    assert_eq!(app.shown().hidden, 20);
    let (_, starts) = ui::transcript_lines(&app, app.transcript().unwrap(), 120);
    assert_eq!(starts.len(), app.picks().len());
    app.on_key(key(KeyCode::Enter));
    assert_eq!(app.shown().hidden, 0);
    assert_ne!(app.picks()[0], Pick::Earlier);
    assert_eq!(app.picks().len(), 180);
    // Fork ignores the row.
    let mut app = long_app(30, 5);
    app.on_key(key(KeyCode::Home));
    assert!(app.on_key(key(KeyCode::Char('f'))).is_empty());
}

#[test]
fn the_selected_call_stays_selected_as_the_window_moves() {
    use crate::app::Pick;
    let mut app = long_app(30, 5);
    // Select the last drawn call (rposition finds the last `Pick::Call` in the window).
    let i = app
        .picks()
        .iter()
        .rposition(|p| matches!(p, Pick::Call(_)))
        .expect("a call");
    let wanted = app.picks()[i].clone();
    app.pick = i;
    // Stream a turn in (its items are drawn, so the window shifts and the
    // cursor must stay on the same call).
    let seq = 900_001u64;
    let user = fixture()
        .into_iter()
        .find(|e| e.topic == "session.user")
        .unwrap();
    let user = Event { seq, ..user };
    let call = fixture()
        .into_iter()
        .find(|e| e.topic == "tool.call.requested")
        .unwrap();
    let call = Event {
        seq: seq + 1,
        payload: serde_json::json!({ "call_id": "call-9", "name": "fs.read", "input": { "path": "f" } }),
        ..call
    };
    for e in [user, call] {
        app.apply(ID, &e);
    }
    assert_eq!(
        app.picks().get(app.pick),
        Some(&wanted),
        "the selected call fell out of the window: {:?}",
        app.picks().get(app.pick)
    );
}

#[test]
fn the_cursor_falls_to_the_earlier_row_when_its_whole_turn_scrolls_off() {
    use crate::app::Pick;
    // Directly: a call in turn 1, which a 30-turn transcript hides whole.
    let mut app = long_app(30, 5);
    assert!(!app.picks().contains(&Pick::Turn(0)));
    app.pick = 5;
    app.fix_selection(Pick::Call("c1-0".into()));
    assert_eq!(app.picks()[app.pick], Pick::Earlier);

    // Streamed: 13 turns of 6 steps fit the window; select a call in the
    // first turn, then stream turns until that turn is gone.
    let mut app = long_app(13, 5);
    let picks = app.picks();
    assert_ne!(picks[0], Pick::Earlier);
    app.pick = picks
        .iter()
        .position(|p| p == &Pick::Call("c1-0".into()))
        .expect("turn 1's first call is drawn");
    let user = fixture()
        .into_iter()
        .find(|e| e.topic == "session.user")
        .unwrap();
    let call = fixture()
        .into_iter()
        .find(|e| e.topic == "tool.call.requested")
        .unwrap();
    let mut seq = 900_001u64;
    for n in 0..20 {
        let u = Event {
            seq,
            ..user.clone()
        };
        let c = Event {
            seq: seq + 1,
            payload: serde_json::json!({ "call_id": format!("s{n}"), "name": "fs.read", "input": { "path": "f" } }),
            ..call.clone()
        };
        seq += 2;
        app.apply(ID, &u);
        app.apply(ID, &c);
    }
    let picks = app.picks();
    assert!(!picks.contains(&Pick::Turn(0)), "turn 1 is still drawn");
    assert_eq!(picks.get(app.pick), Some(&Pick::Earlier));
}

#[test]
fn an_event_already_applied_leaves_the_cursor_alone() {
    let events = fixture();
    let mut app = app_with(&events);
    app.focus = Focus::Main;
    let n = app.picks().len();
    assert!(n > 1);
    app.pick = n - 1;
    for e in &events[..10] {
        assert!(app.apply(ID, e).is_none());
    }
    assert_eq!(app.pick, n - 1);
    // Out of range stays out of range: nothing re-anchors it.
    app.pick = 999;
    app.apply(ID, &events[events.len() - 1]);
    assert_eq!(app.pick, 999);
}

#[test]
fn pick_at_agrees_with_picks_row_for_row() {
    let check = |app: &App| {
        let picks = app.picks();
        for (i, p) in picks.iter().enumerate() {
            assert_eq!(app.pick_at(i).as_ref(), Some(p), "row {i}");
        }
        assert_eq!(app.pick_at(picks.len()), None);
    };
    check(&long_app(30, 5));
    check(&long_app(3, 2));
    // An expanded code.run with nested calls.
    let mut app = app_with(&code_mode_log());
    app.expanded.insert("run1".into());
    check(&app);
}

/// Two messages held for `ID` while it opens, then the attach answers:
/// batch 1 is in flight with both.
fn app_with_a_batch() -> App {
    let mut app = app_with(&[]);
    app.attach_started(ID);
    typed(&mut app, "one");
    typed(&mut app, "two");
    assert_eq!(app.attach_answered(ID).len(), 1);
    assert_eq!(app.batch_id_for.get(ID), Some(&1));
    app
}

fn held_texts(app: &App) -> Vec<&str> {
    app.pending_submits
        .iter()
        .map(|(_, t, ..)| t.as_str())
        .collect()
}

#[test]
fn advance_batch_removes_only_sent_and_keeps_post_batch_messages() {
    let mut app = app_with_a_batch();
    // Typed while the batch runs: waits behind it.
    assert_eq!(typed(&mut app, "three"), vec![]);
    assert_eq!(app.status, "sending when the session is ready…");
    app.pending_submits
        .push(("other".into(), "x".into(), vec![], None));
    assert!(app.batch_outcome(ID, 1, 2));
    assert_eq!(held_texts(&app), ["three", "x"]);
    // The same result again is a duplicate: dropped.
    assert!(!app.batch_outcome(ID, 1, 2));
    assert_eq!(held_texts(&app), ["three", "x"]);
}

#[test]
fn a_successful_batch_sends_only_the_post_batch_messages_as_a_follow_up() {
    let mut app = app_with_a_batch();
    typed(&mut app, "three");
    assert!(app.batch_outcome(ID, 1, 2));
    assert_eq!(
        app.take_followup_batch(ID),
        Some(Action::SubmitHeld {
            session: ID.into(),
            batch_id: 2,
            messages: vec![("three".into(), vec![], None)],
        })
    );
    // The follow-up is a gate of its own.
    assert!(app.batch_in_flight.contains(ID));
    assert!(app.batch_outcome(ID, 2, 1));
    assert!(app.pending_submits.is_empty());
    assert_eq!(app.take_followup_batch(ID), None);
    assert!(app.batch_in_flight.is_empty());
}

#[test]
fn a_failed_batch_leaves_unsent_messages_pending() {
    let mut app = app_with_a_batch();
    assert!(app.batch_outcome(ID, 1, 1));
    assert_eq!(held_texts(&app), ["two"]);
    assert!(app.batch_in_flight.is_empty());
    assert!(app.batch_id_for.is_empty());
    // The current session's unsent message goes back to the composer.
    let status = crate::batch_failed_status(&mut app, ID, "boom", true);
    assert_eq!(
        status,
        "submit failed: boom; 1 held message returned to the composer (the first may have been delivered)"
    );
    assert!(app.pending_submits.is_empty());
    assert_eq!(app.composer.text(), "two");
}

#[test]
fn after_a_failed_background_batch_a_new_message_cannot_overtake_the_held_ones() {
    let mut app = app_with(&[]);
    app.attach_started("bg");
    app.submit("bg".into(), "one".into(), vec![], None);
    app.submit("bg".into(), "two".into(), vec![], None);
    app.submit("bg".into(), "three".into(), vec![], None);
    assert_eq!(app.attach_answered("bg").len(), 1);
    // "one" went out; the call for "two" failed.
    assert!(app.batch_outcome("bg", 1, 1));
    let status = crate::batch_failed_status(&mut app, "bg", "boom", true);
    // "two" may have reached the daemon: let go, never sent again.
    assert!(
        status.contains("1 message for bg may have been delivered (not sent again)"),
        "{status}"
    );
    assert!(status.contains("1 held message not sent for"), "{status}");
    assert_eq!(held_texts(&app), ["three"]);
    // The next message to it goes out behind the held one, in one batch.
    assert_eq!(
        app.submit("bg".into(), "four".into(), vec![], None),
        vec![Action::SubmitHeld {
            session: "bg".into(),
            batch_id: 2,
            messages: vec![
                ("three".into(), vec![], None),
                ("four".into(), vec![], None)
            ],
        }]
    );
    assert!(app.batch_outcome("bg", 2, 2));
    assert!(app.pending_submits.is_empty());
}

#[test]
fn a_reconnect_mid_batch_never_sends_the_batch_again() {
    let mut app = app_with_a_batch();
    // Typed while the batch runs: not part of it.
    typed(&mut app, "three");
    let notices = app.clear_opening_state();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].starts_with("2 messages for "), "{}", notices[0]);
    // Only the message the old batch never carried is still held.
    assert_eq!(held_texts(&app), ["three"]);
    // Reattached: just that one goes out.
    assert_eq!(
        app.attach_answered(ID),
        vec![Action::SubmitHeld {
            session: ID.into(),
            batch_id: 2,
            messages: vec![("three".into(), vec![], None)],
        }]
    );
    // The old batch's late result is not the live batch's.
    assert!(!app.batch_outcome(ID, 1, 1));
    // It failed after "one": "two" may have been delivered, so it comes
    // back to the composer and is never held or sent again.
    let status = app.orphan_result(1, Some(1), true).unwrap();
    assert!(status.contains("may have been delivered"), "{status}");
    assert_eq!(app.composer.text(), "two");
    assert_eq!(held_texts(&app), ["three"]);
    assert!(app.batch_outcome(ID, 2, 1));
    assert!(app.pending_submits.is_empty());
}

#[test]
fn a_batch_let_go_by_a_reconnect_gives_back_what_it_did_not_send() {
    let mut app = app_with_a_batch();
    app.clear_opening_state();
    assert!(app.pending_submits.is_empty());
    // The old task's call for "two" failed after "one" went out: "two"
    // may have been delivered, so it comes back to the composer.
    let status = app.orphan_result(1, Some(1), true).unwrap();
    assert_eq!(
        status,
        "1 message not sent before the reconnect: returned to the composer (the first may have been delivered)"
    );
    assert_eq!(app.composer.text(), "two");
    assert!(app.pending_submits.is_empty());
    // Reported once only.
    assert_eq!(app.orphan_result(1, Some(1), true), None);

    // A background session: the batch stopped at its failed call, so only
    // that one ("one") may have been delivered; it is named and let go.
    // "two" was never sent: held again, ahead of what came later.
    let bg_batch = || {
        let mut app = app_with(&[]);
        app.attach_started("bg");
        app.submit("bg".into(), "one".into(), vec![], None);
        app.submit("bg".into(), "two".into(), vec![], None);
        assert_eq!(app.attach_answered("bg").len(), 1);
        app.submit("bg".into(), "three".into(), vec![], None);
        app.clear_opening_state();
        assert_eq!(held_texts(&app), ["three"]);
        app
    };
    let mut app = bg_batch();
    assert_eq!(
        app.orphan_result(1, Some(0), true).unwrap(),
        "1 message for bg may have been delivered before the reconnect: not sent again; \
         1 message for bg not sent before the reconnect: held again"
    );
    assert_eq!(held_texts(&app), ["two", "three"]);
    assert!(app.composer.is_empty());
    // A daemon refusal delivered nothing: both are held again, in order.
    let mut app = bg_batch();
    assert_eq!(
        app.orphan_result(1, Some(0), false).unwrap(),
        "2 messages for bg not sent before the reconnect: held again"
    );
    assert_eq!(held_texts(&app), ["one", "two", "three"]);

    // A batch that finished sends nothing back.
    let mut app = app_with_a_batch();
    app.clear_opening_state();
    assert_eq!(app.orphan_result(1, None, false), None);
    assert!(app.orphan_batches.is_empty());
}

#[test]
fn a_stale_batch_result_is_dropped() {
    let mut app = app_with_a_batch();
    app.attach_failed("gone", "boom");
    // A reconnect: the old connection's batch no longer counts, and
    // backoff from it does not delay the new one.
    assert_eq!(app.clear_opening_state().len(), 1);
    assert!(app.batch_in_flight.is_empty() && app.batch_id_for.is_empty());
    assert!(app.attach_fails.is_empty() && app.attach_retry_at.is_empty());
    assert!(!app.batch_outcome(ID, 1, 2));
    // Handed to the old connection: let go, never sent again.
    assert!(held_texts(&app).is_empty());
}

#[test]
fn held_not_reopening_skips_a_session_with_a_batch_in_flight() {
    use std::collections::BTreeSet;
    use std::time::Instant;
    let app = app_with_a_batch();
    let none = BTreeSet::new();
    assert!(
        app.held_not_reopening(&none, &none, Instant::now())
            .is_empty()
    );
}

#[test]
fn settling_an_open_updates_attaching_attached_and_the_backoff() {
    use std::collections::BTreeSet;
    let events = fixture();
    let last = events.iter().map(|e| e.seq).max().unwrap();
    let fresh = "0199aaaa-0000-7000-8000-000000000003";
    let mut app = app_with(&[]);
    let mut attached = BTreeSet::new();
    let mut attaching = BTreeSet::new();
    app.attach_started(fresh);
    assert_eq!(
        crate::peek_bookkeeping(&mut attaching, &mut app, fresh, Some(events)),
        last + 1
    );
    assert!(attaching.contains(fresh));
    assert!(app.transcripts.contains_key(fresh));

    // A failure: no longer attaching, backed off, not attached.
    app.pending_submits
        .push((fresh.into(), "hi".into(), vec![], None));
    crate::fail_attach(&mut attaching, &mut app, fresh, "boom");
    assert!(attaching.is_empty() && attached.is_empty());
    assert_eq!(app.attach_fails.get(fresh), Some(&1));
    assert!(app.attach_retry_at.contains_key(fresh));
    assert!(app.status.contains("retrying"), "{}", app.status);

    // Opened again and attached: held messages go out as a batch.
    app.attach_started(fresh);
    attaching.insert(fresh.to_owned());
    app.status = "opening the session…".into();
    let actions = crate::settle_attach(&mut attached, &mut attaching, &mut app, fresh);
    assert!(attaching.is_empty());
    assert!(attached.contains(fresh));
    assert!(app.status.is_empty(), "{}", app.status);
    assert!(app.attach_fails.is_empty() && app.attach_retry_at.is_empty());
    assert!(!app.opening.contains(fresh));
    assert_eq!(
        actions,
        vec![Action::SubmitHeld {
            session: fresh.into(),
            batch_id: 1,
            messages: vec![("hi".into(), vec![], None)],
        }]
    );
}

/// Adds a session `id` in `state` to the app's session list.
fn add_session(app: &mut App, id: &str, state: proto::SessionState) {
    let mut info = app.sessions[0].clone();
    info.session_id = id.into();
    info.state = state;
    app.sessions.push(info);
}

#[test]
fn a_reconnect_clears_the_backoff_so_only_stopped_sessions_are_named() {
    use std::collections::BTreeSet;
    use std::time::Instant;
    let mut app = app_with(&[]);
    add_session(&mut app, "gated", proto::SessionState::Stopped);
    app.pending_submits
        .push(("gated".into(), "m".into(), vec![], None));
    app.attach_failed("gated", "boom");
    let none = BTreeSet::new();
    assert_eq!(
        app.held_not_reopening(&none, &none, Instant::now()),
        vec![("gated".to_owned(), 1, "backing off")]
    );
    app.clear_opening_state();
    // The gate is gone: a live session would be opened again; one the new
    // connection does not reopen is stopped.
    assert_eq!(app.gated_till("gated", Instant::now()), None);
    assert_eq!(
        app.held_not_reopening(&none, &none, Instant::now()),
        vec![("gated".to_owned(), 1, "stopped")]
    );
}

#[test]
fn reopen_held_batches_sends_only_for_attached_live_sessions() {
    use std::collections::BTreeSet;
    use std::time::Instant;
    let mut app = app_with(&[]);
    for (id, state) in [
        ("live", proto::SessionState::Idle),
        ("opening", proto::SessionState::Idle),
        ("gated", proto::SessionState::Idle),
        ("stopped", proto::SessionState::Stopped),
    ] {
        add_session(&mut app, id, state);
    }
    for (s, t) in [
        ("live", "a"),
        ("opening", "o"),
        ("gated", "g"),
        ("live", "b"),
        ("stopped", "s"),
        ("missing", "m"),
    ] {
        app.pending_submits.push((s.into(), t.into(), vec![], None));
    }
    app.attach_started("opening");
    app.attach_failed("gated", "boom");
    let attached: BTreeSet<String> = ["live", "gated", "stopped", "missing"]
        .map(str::to_owned)
        .into();
    let none = BTreeSet::new();
    assert_eq!(
        app.reopen_held_batches(&attached, &none, Instant::now()),
        vec![Action::SubmitHeld {
            session: "live".into(),
            batch_id: 1,
            messages: vec![("a".into(), vec![], None), ("b".into(), vec![], None)],
        }]
    );
    assert!(app.batch_in_flight.contains("live"));
    // Its batch is in flight: not sent twice.
    assert!(
        app.reopen_held_batches(&attached, &none, Instant::now())
            .is_empty()
    );
    // The others keep their messages.
    assert_eq!(held_texts(&app), ["a", "o", "g", "b", "s", "m"]);
    // A session still attaching waits for its attach to answer.
    let attaching: BTreeSet<String> = ["live".to_owned()].into();
    app.advance_batch("live", 0);
    assert!(
        app.reopen_held_batches(&attached, &attaching, Instant::now())
            .is_empty()
    );
}

/// The reconnect sequence as the main loop runs it on `Connected`:
/// clear_opening_state, refresh (opens what is live), reconnect_notices;
/// then the attaches answer and the old batch reports.
#[test]
fn the_reconnect_sequence_end_to_end() {
    use std::collections::BTreeSet;
    use std::time::Instant;
    let bg = "01c00000-0000-7000-8000-0000000000bb";
    let st = "01c00000-0000-7000-8000-0000000000cc";
    let gt = "01c00000-0000-7000-8000-0000000000dd";
    // The current session has batch 1 (one, two) in flight and "three"
    // typed behind it.
    let mut app = app_with_a_batch();
    typed(&mut app, "three");
    add_session(&mut app, bg, proto::SessionState::Idle);
    add_session(&mut app, st, proto::SessionState::Stopped);
    add_session(&mut app, gt, proto::SessionState::Stopped);
    // A background session attached with a message left held by an
    // earlier failure; a stopped one; one backed off by a failed attach.
    app.pending_submits
        .push((bg.into(), "x".into(), vec![], None));
    app.pending_submits
        .push((st.into(), "s".into(), vec![], None));
    app.pending_submits
        .push((gt.into(), "g".into(), vec![], None));
    app.attach_failed(gt, "boom");

    // Connected.
    let notices = app.clear_opening_state();
    assert_eq!(
        notices,
        vec![format!(
            "2 messages for {} may not have been sent (the connection dropped while sending)",
            crate::app::short(ID)
        )]
    );
    assert_eq!(held_texts(&app), ["three", "x", "s", "g"]);
    // refresh: the live sessions open again on the new connection, whose
    // attached set starts empty (stopped sessions are not opened).
    app.attach_started(ID);
    app.attach_started(bg);
    let attached: BTreeSet<String> = BTreeSet::new();
    let attaching = BTreeSet::new();
    let now = Instant::now();
    let notices = app.reconnect_notices(&attached, &attaching, now);
    assert_eq!(
        notices,
        vec![
            format!(
                "not sent: 1 message for {} (stopped)",
                crate::app::short(st)
            ),
            format!(
                "not sent: 1 message for {} (stopped)",
                crate::app::short(gt)
            ),
        ]
    );
    // bg attaches: its held message goes out.
    assert_eq!(
        app.attach_answered(bg),
        vec![Action::SubmitHeld {
            session: bg.into(),
            batch_id: 2,
            messages: vec![("x".into(), vec![], None)],
        }]
    );
    // The current session attaches: only "three" goes out.
    assert_eq!(
        app.attach_answered(ID),
        vec![Action::SubmitHeld {
            session: ID.into(),
            batch_id: 3,
            messages: vec![("three".into(), vec![], None)],
        }]
    );
    // The old batch reports late: "one" went out, "two" failed. "two"
    // comes back to the composer and is never sent again.
    assert!(!app.batch_outcome(ID, 1, 1));
    let status = app.orphan_result(1, Some(1), true).unwrap();
    assert!(status.contains("returned to the composer"), "{status}");
    assert_eq!(app.composer.text(), "two");
    assert!(app.batch_outcome(ID, 3, 1));
    assert!(app.batch_outcome(bg, 2, 1));
    assert_eq!(held_texts(&app), ["s", "g"]);

    // The current session not reopening (stopped): its held messages go
    // back to the composer.
    let mut app = app_with(&[]);
    app.sessions[0].state = proto::SessionState::Stopped;
    app.pending_submits
        .push((ID.into(), "mine".into(), vec![], None));
    app.clear_opening_state();
    let none = BTreeSet::new();
    assert!(
        app.reopen_held_batches(&none, &none, Instant::now())
            .is_empty()
    );
    assert_eq!(
        app.reconnect_notices(&none, &none, Instant::now()),
        vec!["returned 1 held message to the composer".to_owned()]
    );
    assert_eq!(app.composer.text(), "mine");
    assert!(app.pending_submits.is_empty());
}

#[test]
fn a_batch_refused_by_the_daemon_keeps_the_failed_message_held() {
    let mut app = app_with(&[]);
    app.attach_started("bg");
    app.submit("bg".into(), "one".into(), vec![], None);
    app.submit("bg".into(), "two".into(), vec![], None);
    assert_eq!(app.attach_answered("bg").len(), 1);
    // "one" went out; the daemon refused "two" (e.g. busy upgrading):
    // it was not delivered, so it stays held, in order.
    assert!(app.batch_outcome("bg", 1, 1));
    let status = crate::batch_failed_status(&mut app, "bg", "busy", false);
    assert!(!status.contains("may have been delivered"), "{status}");
    assert_eq!(held_texts(&app), ["two"]);
    // The current session's go back to the composer without the note.
    let mut app = app_with_a_batch();
    assert!(app.batch_outcome(ID, 1, 1));
    assert_eq!(
        crate::batch_failed_status(&mut app, ID, "busy", false),
        "submit failed: busy; 1 held message returned to the composer"
    );
}

#[test]
fn a_late_orphan_result_sends_its_unsent_messages_once_the_session_is_attached() {
    use std::collections::BTreeSet;
    use std::time::Instant;
    let mut app = app_with(&[]);
    add_session(&mut app, "bg", proto::SessionState::Idle);
    app.attach_started("bg");
    app.submit("bg".into(), "one".into(), vec![], None);
    app.submit("bg".into(), "two".into(), vec![], None);
    assert_eq!(app.attach_answered("bg").len(), 1);
    app.clear_opening_state();
    // Reattached on the new connection with nothing held; then the old
    // batch reports: "one" refused by the daemon, "two" never sent.
    assert!(app.attach_answered("bg").is_empty());
    assert!(app.orphan_result(1, Some(0), false).is_some());
    let attached: BTreeSet<String> = ["bg".to_owned()].into();
    let none = BTreeSet::new();
    assert_eq!(
        app.reopen_held_batches(&attached, &none, Instant::now()),
        vec![Action::SubmitHeld {
            session: "bg".into(),
            batch_id: 2,
            messages: vec![("one".into(), vec![], None), ("two".into(), vec![], None)],
        }]
    );
}

#[test]
fn re_held_messages_go_behind_the_batch_in_flight_but_ahead_of_later_ones() {
    let mut app = app_with(&[]);
    app.attach_started("bg");
    app.submit("bg".into(), "one".into(), vec![], None);
    assert_eq!(app.attach_answered("bg").len(), 1);
    app.clear_opening_state();
    // The new connection's batch (a, b) is in flight, "c" typed behind it.
    app.attach_started("bg");
    app.submit("bg".into(), "a".into(), vec![], None);
    app.submit("bg".into(), "b".into(), vec![], None);
    assert_eq!(app.attach_answered("bg").len(), 1);
    app.submit("bg".into(), "c".into(), vec![], None);
    assert!(app.orphan_result(1, Some(0), false).is_some());
    assert_eq!(held_texts(&app), ["a", "b", "one", "c"]);
}

/// ADR 0042: the gallery draws, and its `copy` and `insert` buttons run on
/// the client; a `confirm` one asks first.
#[test]
fn the_gallery_draws_and_runs_copy_insert_and_confirm() {
    let golden: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/views/gallery.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let mut events = fixture();
    let mut view = events.last().unwrap().clone();
    view.seq += 1;
    view.topic = "ui.view.updated".into();
    view.payload = golden;
    events.push(view);
    let mut app = app_with(&events);
    app.tab = Tab::Panels;
    app.focus = Focus::Main;
    let s = screen(&app, 120, 200);
    for want in [
        "View tree gallery",
        "Tokens 52k",
        "Auto",
        "API key",
        "no such folder",
        "fs.read src/lib.rs",
        "(a node this client does not know, drawn as its fallback)",
        "[unsupported view node: sparkline]",
    ] {
        assert!(s.contains(want), "missing {want:?}:\n{s}");
    }
    assert!(!s.contains("sk-secret"), "secrets are masked:\n{s}");
    let actions = pdh_client::view_model::actions(&app.transcript().unwrap().views);
    let at = |label: &str| actions.iter().position(|a| a.label == label).unwrap();
    app.panel_sel = at("Copy");
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        vec![Action::Copy("copied from the gallery".into())]
    );
    app.panel_sel = at("Insert");
    assert_eq!(app.on_key(key(KeyCode::Enter)), vec![]);
    assert_eq!(app.composer.text(), "/plan the gallery");
    app.focus = Focus::Main;
    app.tab = Tab::Panels;
    app.panel_sel = at("Delete");
    assert_eq!(app.on_key(key(KeyCode::Enter)), vec![], "asks first");
    let ran = app.on_key(key(KeyCode::Char('y')));
    assert!(
        matches!(&ran[..], [Action::UiCommand { command, .. }] if command == "echo"),
        "{ran:?}"
    );
    app.panel_sel = at("Disabled");
    assert_eq!(app.on_key(key(KeyCode::Enter)), vec![]);
}

/// ADR 0042 phase B: columns stack when narrow; Enter opens a `details`
/// and picks a tab, and the selection skips what is hidden.
#[test]
fn gallery_layout_stacks_when_narrow_and_details_open_with_enter() {
    let golden: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/views/gallery.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let mut events = fixture();
    let mut view = events.last().unwrap().clone();
    view.seq += 1;
    view.topic = "ui.view.updated".into();
    view.payload = golden;
    events.push(view);
    let mut app = app_with(&events);
    app.tab = Tab::Panels;
    app.focus = Focus::Main;
    let line_of = |s: &str, want: &str| s.lines().position(|l| l.contains(want)).unwrap();
    let wide = screen(&app, 140, 260);
    assert_eq!(line_of(&wide, "Wide"), line_of(&wide, "Narrow"), "{wide}");
    let narrow = screen(&app, 70, 260);
    assert!(
        line_of(&narrow, "Narrow") > line_of(&narrow, "Wide"),
        "{narrow}"
    );
    assert!(!wide.contains("hidden until opened"));
    let actions = pdh_client::view_model::actions(&app.transcript().unwrap().views);
    let at = |label: &str| actions.iter().position(|a| a.label == label).unwrap();
    // From the details' toggle, Down skips its hidden button.
    app.panel_sel = at("More details");
    app.on_key(key(KeyCode::Down));
    assert_eq!(app.panel_sel, at("First"));
    app.panel_sel = at("More details");
    assert_eq!(app.on_key(key(KeyCode::Enter)), vec![]);
    let s = screen(&app, 140, 260);
    assert!(s.contains("hidden until opened"), "{s}");
    app.on_key(key(KeyCode::Down));
    assert_eq!(app.panel_sel, at("Inside"), "now shown, so selectable");
    app.panel_sel = at("Second");
    app.on_key(key(KeyCode::Enter));
    let s = screen(&app, 140, 260);
    assert!(
        s.contains("the second tab") && !s.contains("the first tab"),
        "{s}"
    );
    // A row with a command runs it.
    app.panel_sel = actions.iter().position(|a| a.id == "r1").unwrap();
    let ran = app.on_key(key(KeyCode::Enter));
    assert!(
        matches!(&ran[..], [Action::UiCommand { args, .. }] if args["row"] == "r1"),
        "{ran:?}"
    );
}

/// ADR 0042 decision 9: a `settings`-region view (Skills) in the global
/// host's Panels tab: ←/→ pick a toggle, Space switches it and the live
/// form submits; the host takes no turns.
#[test]
fn settings_view_toggles_submit_as_they_change() {
    let mut events = fixture();
    let mut view = events.last().unwrap().clone();
    view.seq += 1;
    view.topic = "ui.view.updated".into();
    view.payload = serde_json::json!({
        "plugin": "pdh.settings.skills", "view": "skills", "region": "settings", "title": "Skills",
        "tree": { "type": "form", "id": "skills", "submit": "set", "submit_on": "change", "fields": [
            { "name": "grilling", "label": "grilling", "kind": "toggle", "value": "false", "id": "skill-grilling" },
            { "name": "tdd", "label": "tdd", "kind": "toggle", "value": "true", "id": "skill-tdd" }] }
    });
    events.push(view);
    let mut app = app_with(&events);
    app.global = app.current.clone();
    let session = app.current.clone().unwrap();
    app.tab = Tab::Panels;
    app.focus = Focus::Main;
    let actions = pdh_client::view_model::actions(&app.transcript().unwrap().views);
    app.panel_sel = actions
        .iter()
        .position(|a| a.plugin == "pdh.settings.skills")
        .unwrap();
    // Space on the first toggle submits the form with it switched on.
    let sent = app.on_key(key(KeyCode::Char(' ')));
    assert_eq!(
        sent,
        vec![Action::UiCommand {
            session: session.clone(),
            plugin: "pdh.settings.skills".into(),
            command: "set".into(),
            args: serde_json::json!({ "grilling": true, "tdd": true }),
        }]
    );
    // → then Space: the second one, switched off.
    app.on_key(key(KeyCode::Right));
    assert!(app.status.starts_with("tdd: on"), "{}", app.status);
    let sent = app.on_key(key(KeyCode::Char(' ')));
    assert!(
        matches!(&sent[..], [Action::UiCommand { args, .. }]
            if args["tdd"] == false && args["grilling"] == false),
        "{sent:?}"
    );
    // The global host takes no turns.
    assert!(app.submit(session, "hi".into(), vec![], None).is_empty());
    assert!(app.status.contains("takes no turns"), "{}", app.status);
}

/// A view event for `plugin`/`view` with `tree`.
fn view_event(after: &Event, plugin: &str, view: &str, tree: serde_json::Value) -> Event {
    let mut e = after.clone();
    e.seq += 1;
    e.topic = "ui.view.updated".into();
    e.payload = serde_json::json!({"plugin": plugin, "view": view, "tree": tree});
    e
}

fn with_two_views() -> Vec<Event> {
    let mut events = fixture();
    let last = events.last().unwrap().clone();
    let a = view_event(
        &last,
        "pdh.alpha",
        "main",
        serde_json::json!({"type": "panel", "title": "Alpha", "children": [
            {"type": "text", "text": "alpha body"},
            {"type": "button", "label": "Go", "command": "go"}
        ]}),
    );
    let b = view_event(
        &a,
        "pdh.beta",
        "main",
        serde_json::json!({"type": "panel", "title": "Beta", "children": [
            {"type": "text", "text": "beta body"},
            {"type": "button", "label": "Stop", "command": "stop"}
        ]}),
    );
    events.push(a);
    events.push(b);
    events
}

/// ADR 0044: `--pane view <id>` draws that one view full-screen, and its
/// keys act on that view's actions only.
#[test]
fn a_view_pane_draws_and_acts_on_one_view() {
    let mut app = app_with(&with_two_views());
    app.pane = Some(crate::app::Pane::View {
        id: "pdh.beta".into(),
        global: false,
    });
    let s = screen(&app, 80, 20);
    assert!(s.contains("pdh.beta · Fix the failing test"), "{s}");
    assert!(s.contains("beta body"), "{s}");
    assert!(!s.contains("alpha body"), "{s}");
    // No composer or session list.
    assert!(!s.contains("Sessions"), "{s}");
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        vec![Action::UiCommand {
            session: ID.into(),
            plugin: "pdh.beta".into(),
            command: "stop".into(),
            args: serde_json::Value::Null,
        }]
    );
}

#[test]
fn a_view_pane_names_the_views_there_when_its_view_is_missing() {
    let mut app = app_with(&with_two_views());
    app.pane = Some(crate::app::Pane::View {
        id: "nope".into(),
        global: false,
    });
    let s = screen(&app, 80, 20);
    assert!(s.contains("No view nope here."), "{s}");
    assert!(s.contains("Views: pdh.alpha, pdh.beta"), "{s}");
}

/// A pane answers no approvals and cancels no turn: typing y in it is a
/// key for the view, and Ctrl-C only arms quitting.
#[test]
fn a_pane_leaves_turns_and_approvals_to_the_chat() {
    let mut app = app_with(&with_two_views());
    app.pane = Some(crate::app::Pane::Log);
    assert_eq!(app.on_key(key(KeyCode::Char('y'))), Vec::<Action>::new());
    assert!(
        !app.on_key(ctrl('c'))
            .iter()
            .any(|a| matches!(a, Action::Cancel(_)))
    );
    assert_eq!(app.on_key(ctrl('c')), vec![Action::Quit]);
}

#[test]
fn pane_arguments_parse() {
    use crate::app::Pane;
    let args = |s: &str| -> Vec<String> { s.split_whitespace().map(String::from).collect() };
    let ok = crate::parse_args(&args("--pane view pdh.tasks --global --no-status")).unwrap();
    assert_eq!(
        ok.pane,
        Some(Pane::View {
            id: "pdh.tasks".into(),
            global: true
        })
    );
    assert!(ok.no_status);
    let ok = crate::parse_args(&args("--pane log --session abc --home /h")).unwrap();
    assert_eq!(ok.pane, Some(Pane::Log));
    assert_eq!(ok.session.as_deref(), Some("abc"));
    assert_eq!(ok.home, Some(std::path::PathBuf::from("/h")));
    assert_eq!(crate::parse_args(&[]).unwrap(), crate::Opts::default());
    assert_eq!(
        crate::parse_args(&args("--pane daemon")).unwrap().pane,
        Some(Pane::Daemon)
    );
    assert_eq!(
        crate::parse_args(&args("--pane settings")).unwrap().pane,
        Some(Pane::Settings)
    );
    assert_eq!(
        crate::parse_args(&args("--pane tasks")).unwrap().pane,
        Some(Pane::View {
            id: "pdh.tasks".into(),
            global: true
        })
    );
    for bad in [
        "--pane",
        "--pane view",
        "--pane nope",
        "--global",
        "--group g",
        "--pane chat --group g --session s",
        "--pane log --global",
        "--session x",
        "--pane view a --global --session x",
        "--bogus",
    ] {
        assert!(crate::parse_args(&args(bad)).is_err(), "{bad}");
    }
}

/// `--session` finds a session by id, prefix or suffix, and only one.
#[test]
fn a_pinned_session_resolves_by_unique_prefix_or_suffix() {
    let mut app = app_with(&[]);
    app.pin = Some("0199aaaa".into());
    assert_eq!(app.pinned().as_deref(), Some(ID));
    app.pin = Some("00000001".into());
    assert_eq!(app.pinned().as_deref(), Some(ID));
    app.pin = Some("zzz".into());
    assert_eq!(app.pinned(), None);
}

/// OSC 7501 (ADR 0044): the session on screen is the root record; the
/// fixture's finished turn is idle, and `done` once it ended unseen.
#[test]
fn status_records_follow_the_session_on_screen() {
    use crate::rex_osc::{Scope, State, records};
    let app = app_with(&fixture());
    let r = records(&app, false, Scope::All);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].id, None);
    assert_eq!(r[0].state, State::Idle);
    assert_eq!(r[0].title.as_deref(), Some("Fix the failing test"));
    let r = records(&app, true, Scope::All);
    assert_eq!(r[0].state, State::Done);
    assert!(r[0].msg.is_some());
}

/// A turn still running reports `working` with the running call's tool;
/// an approval waiting reports `blocked: permission` with the tool and
/// its target.
#[test]
fn status_records_report_working_and_blocked() {
    use crate::rex_osc::{Kind, Scope, State, records};
    let events = fixture();
    // Cut the fixture where the first tool call has been requested, so the
    // turn is still running.
    let cut = events
        .iter()
        .position(|e| e.topic == "tool.call.requested")
        .unwrap();
    let app = app_with(&events[..=cut]);
    let r = records(&app, false, Scope::All);
    assert_eq!(r[0].state, State::Working, "{r:?}");
    let mut app = app_with(&events[..=cut]);
    let t = app.transcripts.get_mut(ID).unwrap();
    t.pending.insert(
        "c1".into(),
        pdh_client::Approval {
            call_id: "c1".into(),
            name: "shell.exec".into(),
            input: serde_json::json!({"command": "rm -rf build\nmore"}),
            reason: None,
            seq: 1,
            approved: None,
            guarded: false,
            parent: None,
            script: None,
        },
    );
    let r = records(&app, false, Scope::All);
    assert_eq!(r[0].state, State::Blocked(Kind::Permission), "{r:?}");
    assert_eq!(r[0].msg.as_deref(), Some("shell.exec: rm -rf build"));
}

#[test]
fn sidebar_and_chat_panes_parse_with_a_group() {
    use crate::app::Pane;
    let args = |s: &str| -> Vec<String> { s.split_whitespace().map(String::from).collect() };
    let o = crate::parse_args(&args("--pane sidebar --group rex-1")).unwrap();
    assert_eq!(o.pane, Some(Pane::Sidebar));
    assert_eq!(o.group.as_deref(), Some("rex-1"));
    let o = crate::parse_args(&args("--pane chat --group rex-1")).unwrap();
    assert_eq!(o.pane, Some(Pane::Chat));
}

fn second_session(app: &mut App, id: &str, title: &str) {
    let mut other = app.sessions[0].clone();
    other.session_id = id.into();
    other.title = Some(title.into());
    app.sessions.push(other);
}

/// ADR 0044, decision 3: the sidebar picks a session and the group hears
/// of it once; a pane following the group switches when told; a pinned
/// or global pane doesn't move.
#[test]
fn panes_choose_and_follow_the_groups_session() {
    use crate::app::Pane;
    let mut side = app_with(&[]);
    side.pane = Some(Pane::Sidebar);
    side.group = Some("g".into());
    side.focus = Focus::Sessions;
    second_session(&mut side, "other-session", "Other");
    // It shows the fixture's session, which the group hasn't heard of.
    assert_eq!(side.to_announce().as_deref(), Some(ID));
    side.announced = Some(ID.into());
    assert_eq!(side.to_announce(), None);
    // Down, Enter: the other session, announced next.
    side.on_key(key(KeyCode::Down));
    let actions = side.on_key(key(KeyCode::Enter));
    assert_eq!(actions, vec![Action::Attach("other-session".into())]);
    assert_eq!(side.focus, Focus::Sessions);
    assert_eq!(side.to_announce().as_deref(), Some("other-session"));

    let mut chat = app_with(&[]);
    chat.pane = Some(Pane::Chat);
    chat.group = Some("g".into());
    second_session(&mut chat, "other-session", "Other");
    chat.group_selected("other-session");
    assert_eq!(chat.current.as_deref(), Some("other-session"));
    assert_eq!(chat.to_announce(), None);

    // A view pane follows but never announces.
    let mut view = app_with(&[]);
    view.pane = Some(Pane::View {
        id: "x".into(),
        global: false,
    });
    view.group = Some("g".into());
    assert_eq!(view.to_announce(), None);
    view.group_selected("other-session");
    assert_eq!(view.current.as_deref(), Some("other-session"));

    // Global and pinned panes stay put.
    let mut global = app_with(&[]);
    global.pane = Some(Pane::View {
        id: "pdh.tasks".into(),
        global: true,
    });
    global.group = Some("g".into());
    global.group_selected("other-session");
    assert_eq!(global.current.as_deref(), Some(ID));
    let mut pinned = app_with(&[]);
    pinned.pane = Some(Pane::Chat);
    pinned.pin = Some(ID.into());
    pinned.group = Some("g".into());
    pinned.group_selected("other-session");
    assert_eq!(pinned.current.as_deref(), Some(ID));
}

#[test]
fn the_sidebar_pane_draws_sessions_and_agents_only() {
    let mut app = app_with(&fixture());
    app.pane = Some(crate::app::Pane::Sidebar);
    app.focus = Focus::Sessions;
    let s = screen(&app, 50, 20);
    assert!(s.contains("Fix the failing test"), "{s}");
    assert!(s.contains("Enter open"), "{s}");
    assert!(!s.contains("› Fix the failing test"), "no transcript: {s}");
}

/// The chat pane is the transcript and the composer; Tab moves between
/// them only, and it takes turns.
#[test]
fn the_chat_pane_draws_the_transcript_and_takes_turns() {
    let mut app = app_with(&fixture());
    app.pane = Some(crate::app::Pane::Chat);
    let s = screen(&app, 100, 30);
    assert!(s.contains("› Fix the failing test"), "{s}");
    assert!(!s.contains("Sessions"), "{s}");
    app.focus = Focus::Composer;
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.focus, Focus::Main);
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.focus, Focus::Composer);
    for c in "again".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    let actions = app.on_key(key(KeyCode::Enter));
    assert!(
        actions.iter().any(|a| matches!(a, Action::Submit { .. })),
        "{actions:?}"
    );
}

/// The chat reports the session shown, the sidebar the others busy.
#[test]
fn status_scopes_split_the_records_between_chat_and_sidebar() {
    use crate::rex_osc::{Scope, State, records};
    let events = fixture();
    let cut = events
        .iter()
        .position(|e| e.topic == "tool.call.requested")
        .unwrap();
    let mut app = app_with(&events);
    // A second session, running, by the session list.
    second_session(&mut app, "busy-session-0001", "Busy");
    app.sessions[1].state = proto::SessionState::Running;
    let all = records(&app, false, Scope::All);
    assert_eq!(all.len(), 2, "{all:?}");
    let root = records(&app, false, Scope::Root);
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].id, None);
    let children = records(&app, false, Scope::Children);
    assert!(children.iter().all(|r| r.id.is_some()), "{children:?}");
    assert_eq!(children.len(), 1, "{children:?}");
    assert_eq!(children[0].state, State::Working);
    // The sidebar covers the shown session too when it is busy.
    let app = app_with(&events[..=cut]);
    let children = records(&app, false, Scope::Children);
    assert_eq!(children.len(), 1, "{children:?}");
    assert!(records(&app, false, Scope::Off).is_empty());
}

#[test]
fn rex_launcher_arguments_parse() {
    let args = |s: &str| -> Vec<String> { s.split_whitespace().map(String::from).collect() };
    let o = crate::parse_args(&args("--rex --workspace /w --home /h")).unwrap();
    assert!(o.rex);
    assert_eq!(o.workspace, Some(std::path::PathBuf::from("/w")));
    assert!(
        crate::parse_args(&args("--pane chat --group rex --no-steal-focus"))
            .unwrap()
            .no_steal_focus
    );
    for bad in [
        "--rex --pane chat",
        "--rex --group g",
        "--workspace /w",
        "--rex --session s",
    ] {
        assert!(crate::parse_args(&args(bad)).is_err(), "{bad}");
    }
}

/// ADR 0044, decision 6: in a Rex pane, a view's `open` goes to Rex.
#[test]
fn open_actions_in_a_rex_pane_go_to_rex() {
    let mut events = fixture();
    let last = events.last().unwrap().clone();
    events.push(view_event(
        &last,
        "pdh.alpha",
        "main",
        serde_json::json!({"type": "panel", "children": [
            {"type": "button", "label": "Trajectory", "open": {"kind": "view", "plugin": "pdh.beta", "view": "main"}},
            {"type": "button", "label": "Docs", "open": {"kind": "url", "url": "https://example.com/x"}},
            {"type": "button", "label": "Edit", "open": {"kind": "file", "path": "src/a.rs", "line": 7}},
            {"type": "button", "label": "Self", "open": {"kind": "view", "plugin": "pdh.alpha", "view": "main"}}
        ]}),
    ));
    let b = view_event(
        events.last().unwrap(),
        "pdh.beta",
        "main",
        serde_json::json!({"type": "text", "text": "b"}),
    );
    events.push(b);
    let mut app = app_with(&events);
    app.pane = Some(crate::app::Pane::View {
        id: "pdh.alpha".into(),
        global: false,
    });
    app.rex = true;
    let press = |app: &mut App| {
        let out = app.on_key(key(KeyCode::Enter));
        app.on_key(key(KeyCode::Down));
        out
    };
    assert_eq!(
        press(&mut app),
        vec![Action::RexPane {
            spec: crate::rex::PaneSpec::View {
                id: "pdh.beta".into(),
                global: false
            },
            cwd: None
        }]
    );
    assert_eq!(
        press(&mut app),
        vec![Action::RexOpen("https://example.com/x".into())]
    );
    assert_eq!(
        press(&mut app),
        vec![Action::RexEdit {
            path: "src/a.rs".into(),
            line: Some(7)
        }]
    );
    // Its own view: nothing to open.
    assert_eq!(press(&mut app), Vec::<Action>::new());
}

#[test]
fn titles_name_the_pane_and_the_session() {
    let mut app = app_with(&[]);
    assert_eq!(crate::pane_title(&app), "PDH · Fix the failing test");
    app.pane = Some(crate::app::Pane::Chat);
    assert_eq!(crate::pane_title(&app), "PDH · chat · Fix the failing test");
    app.pane = Some(crate::app::Pane::View {
        id: "pdh.tasks".into(),
        global: true,
    });
    assert_eq!(crate::pane_title(&app), "PDH · pdh.tasks · global");
}

/// `/pane` (ADR 0044): brings a pane back in Rex; it needs no session, and
/// a shell opens in the session's workspace.
#[test]
fn slash_pane_opens_a_pane() {
    use crate::rex::PaneSpec;
    let send = |app: &mut App, text: &str| {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        app.on_key(key(KeyCode::Enter))
    };
    let mut app = app_with(&[]);
    app.sessions[0].workspace = Some("/ws".into());
    app.focus = Focus::Composer;
    assert_eq!(
        send(&mut app, "/pane shell"),
        vec![Action::RexPane {
            spec: PaneSpec::Shell,
            cwd: Some("/ws".into())
        }]
    );
    assert_eq!(
        send(&mut app, "/pane pdh.tasks global"),
        vec![Action::RexPane {
            spec: PaneSpec::View {
                id: "pdh.tasks".into(),
                global: true
            },
            cwd: Some("/ws".into())
        }]
    );
    assert_eq!(send(&mut app, "/pane"), Vec::<Action>::new());
    assert!(app.status.starts_with("/pane sidebar"), "{}", app.status);
    // No session at all: still works.
    let mut bare = App::new("mock", "/ws");
    bare.focus = Focus::Composer;
    assert_eq!(
        send(&mut bare, "/pane sidebar"),
        vec![Action::RexPane {
            spec: PaneSpec::Sidebar,
            cwd: None
        }]
    );
}

fn settings_page() -> serde_json::Value {
    serde_json::json!({
        "clis": [{"name": "claude", "installed": true, "logged_in": false}],
        "providers": [{"id": "anthropic", "title": "Anthropic", "stored": true}],
        "custom_providers": [],
        "web": true,
        "plugins": [
            {"slot": "model", "source": "claude-plan", "enabled": true, "required": true},
            {"slot": "cost", "source": "cost-panel", "enabled": true, "required": false},
            {"slot": "web_search", "source": "", "enabled": false, "required": false}
        ],
        "patches": [{"name": "factory", "about": "checks and review", "on": false}],
        "models": [],
        "codemax": {"plan": "opus", "implement": "sonnet"},
        "general": {"default_profile": "coding", "default_mode": "ask", "code_mode": false,
                    "automation_auto_merge": false, "archive_after_days": 14},
        "file": "/h/settings.toml"
    })
}

#[test]
fn settings_rows_follow_the_gui_page() {
    use crate::native::{SettingsAct, settings_rows};
    let rows = settings_rows(&settings_page());
    let find = |label: &str| rows.iter().find(|r| r.label == label).unwrap().clone();
    assert_eq!(
        find("Default mode").act,
        Some(SettingsAct::General(
            serde_json::json!({"default_mode": "auto"})
        ))
    );
    assert_eq!(
        find("Code mode for new sessions").act,
        Some(SettingsAct::General(serde_json::json!({"code_mode": true})))
    );
    // A required plugin can't be switched off; the others flip.
    assert_eq!(find("model").act, None);
    assert_eq!(find("model").value, "on (required)");
    assert_eq!(
        find("cost").act,
        Some(SettingsAct::Plugin {
            slot: "cost".into(),
            enabled: false
        })
    );
    assert_eq!(
        find("web_search").act,
        Some(SettingsAct::Plugin {
            slot: "web_search".into(),
            enabled: true
        })
    );
    assert_eq!(
        find("factory").act,
        Some(SettingsAct::Patch {
            name: "factory".into(),
            on: true
        })
    );
    assert_eq!(find("claude").value, "not logged in");
    assert!(find("claude").note.unwrap().contains("claude auth login"));
    assert_eq!(find("Anthropic").value, "key saved");
    assert_eq!(
        find("Web search & fetch").act,
        Some(SettingsAct::General(serde_json::json!({"web": false})))
    );
    assert_eq!(
        find("Skills").act,
        Some(SettingsAct::Pane("pdh.settings.skills global".into()))
    );
    // Sections come in the GUI's order.
    let mut sections: Vec<&str> = rows.iter().map(|r| r.section).collect();
    sections.dedup();
    assert_eq!(
        sections,
        [
            "General",
            "Agent CLIs",
            "Providers & keys",
            "Models",
            "Plugins",
            "Patches",
            "More"
        ]
    );
}

#[test]
fn the_settings_pane_changes_the_selected_row() {
    use crate::app::Pane;
    use crate::native::{SettingsAct, settings_rows};
    let mut app = App::new("mock", "/ws");
    app.pane = Some(Pane::Settings);
    assert!(app.session_less());
    app.group = Some("rex-1".into());
    assert!(!app.follows_group(), "settings follows no session");
    app.settings_page = Some(settings_page());
    let rows = settings_rows(&settings_page());
    let cost = rows.iter().position(|r| r.label == "cost").unwrap();
    for _ in 0..cost {
        app.on_key(key(KeyCode::Down));
    }
    assert_eq!(app.settings_sel, cost);
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        vec![Action::SettingsChange(SettingsAct::Plugin {
            slot: "cost".into(),
            enabled: false
        })]
    );
    assert_eq!(
        app.on_key(key(KeyCode::Char('r'))),
        vec![Action::SettingsReload]
    );
    // A row without an action says how to change it instead.
    app.settings_sel = 0;
    assert!(app.on_key(key(KeyCode::Enter)).is_empty());
    assert!(app.status.contains("Default profile"));
    // A section drawn as a view opens as a pane.
    app.settings_sel = rows.iter().position(|r| r.label == "Skills").unwrap();
    assert!(matches!(
        app.on_key(key(KeyCode::Enter)).as_slice(),
        [Action::RexPane {
            spec: crate::rex::PaneSpec::View { global: true, .. },
            ..
        }]
    ));
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| ui::draw(f, &app)).unwrap();
    let screen = format!("{:?}", term.backend().buffer());
    assert!(screen.contains("Providers & keys"));
    assert!(screen.contains("factory"));
}

#[test]
fn the_daemon_pane_restarts_on_a_second_r() {
    use crate::app::Pane;
    use crate::native::Health;
    let mut app = App::new("mock", "/ws");
    app.pane = Some(Pane::Daemon);
    assert!(app.on_key(key(KeyCode::Char('R'))).is_empty());
    assert!(app.daemon_pane.armed);
    assert!(app.on_key(key(KeyCode::Esc)).is_empty());
    assert!(!app.daemon_pane.armed, "any other key cancels");
    app.on_key(key(KeyCode::Char('R')));
    assert_eq!(
        app.on_key(key(KeyCode::Char('R'))),
        vec![Action::DaemonRestart]
    );

    assert_eq!(app.daemon_pane.health(false).0, Health::Down);
    assert_eq!(
        app.daemon_pane.health(true).0,
        Health::Warn,
        "no details yet"
    );
    app.daemon_pane.status = Some(proto::DaemonStatus {
        pid: 42,
        version: "1.2.3".into(),
        protocol: proto::PROTOCOL_VERSION,
        binary_hash: None,
        binary: None,
        started: "2026-12-11T10:00:00Z".into(),
        upgraded_from: None,
        upgrading: false,
        sessions: 3,
    });
    app.daemon_pane.latency_ms = Some(4);
    assert_eq!(app.daemon_pane.health(true), (Health::Ok, Vec::new()));
    app.daemon_pane.latency_ms = Some(crate::native::SLOW_MS + 1);
    assert_eq!(app.daemon_pane.health(true).0, Health::Warn);
    app.connected = true;
    let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
    term.draw(|f| ui::draw(f, &app)).unwrap();
    let screen = format!("{:?}", term.backend().buffer());
    assert!(screen.contains("1.2.3"));
    assert!(screen.contains("3 loaded"));
}
