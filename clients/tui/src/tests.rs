//! Render and key-handling tests on a real (Phase 3) session's events.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pdh_client::app::{Call, Change, Request, Set, Update};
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
    app.ctl.sessions = vec![proto::SessionInfo {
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

/// Connects `app` and opens what it wants, as the daemon's answers would.
fn online(app: &mut App) {
    app.answered(Update::Connected);
    let mut asked = app.open_live();
    while let Some(action) = asked.pop() {
        asked.extend(match action {
            Action::Daemon(Request::Call(Call::Read { conn, session })) => {
                app.answered(Update::Read {
                    conn,
                    session,
                    events: None,
                })
            }
            Action::Daemon(Request::Call(Call::Attach { conn, session, .. })) => {
                app.answered(Update::Attached {
                    conn,
                    session,
                    result: Ok(()),
                })
            }
            _ => Vec::new(),
        });
    }
}

/// The requests tied to the connection: `read s`, `attach s 0`,
/// `submit s text Steer`.
fn calls(actions: &[Action]) -> Vec<String> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Daemon(Request::Call(c)) => Some(match c {
                Call::Read { session, .. } => format!("read {session}"),
                Call::Attach {
                    session, from_seq, ..
                } => format!("attach {session} {from_seq}"),
                Call::Submit {
                    session,
                    text,
                    when,
                    ..
                } => format!("submit {session} {text} {when:?}"),
            }),
            _ => None,
        })
        .collect()
}

/// The daemon took the message in `actions`; what that leads to.
fn delivered(app: &mut App, actions: &[Action]) -> Vec<Action> {
    let id = actions
        .iter()
        .find_map(|a| match a {
            Action::Daemon(Request::Call(Call::Submit { id, .. })) => Some(*id),
            _ => None,
        })
        .expect("a message");
    app.answered(Update::Delivered(id))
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
        vec![Action::Daemon(Request::Approve {
            session: ID.into(),
            call_id: call_id.clone(),
            approved: true,
            stop: false
        })]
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
    online(&mut app);
    assert_eq!(app.focus, Focus::Composer);
    for c in "hello".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert_eq!(
        calls(&app.on_key(key(KeyCode::Enter))),
        [format!("submit {} hello Steer", ID)]
    );
    assert!(app.composer.is_empty());
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.focus, Focus::Sessions);
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.focus, Focus::Main);
    // `f` on the turn header forks at turn 1.
    assert_eq!(
        app.on_key(key(KeyCode::Char('f'))),
        vec![Action::Daemon(Request::Fork {
            session: ID.into(),
            turn: 1
        })]
    );
    // Ctrl-C on a running turn cancels; twice quits.
    let user = events
        .iter()
        .position(|e| e.topic == "session.user")
        .unwrap();
    let mut running = app_with(&events[..user + 3]);
    assert!(running.transcript().unwrap().running());
    assert_eq!(
        running.on_key(ctrl('c')),
        vec![Action::Daemon(Request::Cancel(ID.into()))]
    );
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
    let nested = pdh_client::sessions::nest(list);
    let order: Vec<&str> = nested.iter().map(|s| s.session_id.as_str()).collect();
    assert_eq!(order, ["other", "p", "c1", "g", "c2"]);
    assert_eq!(pdh_client::sessions::depth(&nested, &nested[3]), 2);
    assert_eq!(pdh_client::sessions::depth(&nested, &nested[0]), 0);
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
    let mut child = app.ctl.sessions[0].clone();
    child.session_id = CHILD.into();
    child.title = Some("worker".into());
    child.parent = Some(ID.into());
    app.ctl.sessions.push(child);
    for e in &events[..=ask] {
        app.apply(CHILD, e);
    }
    let s = screen(&app, 120, 40);
    assert!(s.contains("Approval needed"), "{s}");
    assert!(s.contains("Subagent worker wants to run"), "{s}");
    let call_id = events[ask].payload["call_id"].as_str().unwrap().to_owned();
    assert_eq!(
        app.on_key(key(KeyCode::Char('y'))),
        vec![Action::Daemon(Request::Approve {
            session: CHILD.into(),
            call_id,
            approved: true,
            stop: false
        })]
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
    let mut child = app.ctl.sessions[0].clone();
    child.session_id = CHILD.into();
    child.title = Some("worker".into());
    child.parent = Some(ID.into());
    app.ctl.sessions.push(child);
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
    app.open_sessions.insert(ID.into());
    let s = screen(&app, 140, 40);
    assert!(s.contains("✓ subagent worker finished"), "{s}");
    assert!(s.contains("✓ worker"), "{s}");
    assert!(s.contains("Fix the failing test: done"), "{s}");
    assert!(!s.contains("working"), "{s}");
    // Looking at it clears the mark.
    app.switch_to(CHILD);
    assert!(app.ctl.unread.is_empty());
}

#[test]
fn plugin_commands_run_and_their_results_become_actions() {
    let mut app = app_with(&fixture());
    online(&mut app);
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
        vec![Action::Daemon(Request::Fork {
            session: ID.into(),
            turn: 0
        })]
    );
    // It opens first; then the message goes to it.
    let opening = app.answered(Update::Forked("fork-id".into()));
    assert_eq!(calls(&opening), ["read fork-id"]);
    assert_eq!(app.current.as_deref(), Some("fork-id"));
    let conn = app.ctl.conn();
    app.answered(Update::Read {
        conn,
        session: "fork-id".into(),
        events: None,
    });
    let open = app.answered(Update::Attached {
        conn,
        session: "fork-id".into(),
        result: Ok(()),
    });
    assert_eq!(calls(&open), ["submit fork-id Fix the failing test Queue"]);
    app.switch_to(ID);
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
        calls(&app.on_key(key(KeyCode::Enter))),
        [format!("submit {} /etc/hosts Steer", ID)]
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
    let mode_submit = Action::Daemon(Request::Change(Change::ModeSubmit {
        session: ID.into(),
        mode: "auto".into(),
        text: "The plan is approved.".into(),
    }));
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

    app.ctl.sessions[0].profile = Some("/p/coding.toml".into());
    app.ctl.sessions[0].workspace = Some("/w".into());
    app.answered(Update::Configured {
        session: ID.into(),
        settings: json!({ "mode": "plan", "agent": "planner", "codemax": true }),
    });
    let actions = app.answered(Update::CommandResult(
        json!({ "action": { "kind": "new", "title": "Next" } }),
    ));
    let [Action::Daemon(Request::Create(new))] = &actions[..] else {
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
    online(&mut app);
    assert!(app.transcript().unwrap().running());
    let typed = |app: &mut App, text: &str| {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
    };
    typed(&mut app, "use b.rs");
    let steered = app.on_key(key(KeyCode::Enter));
    assert_eq!(calls(&steered), [format!("submit {} use b.rs Steer", ID)]);
    delivered(&mut app, &steered);
    typed(&mut app, "then docs");
    assert_eq!(
        calls(&app.on_key(ctrl('l'))),
        [format!("submit {} then docs Queue", ID)]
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
        vec![Action::Daemon(Request::Unqueue {
            session: ID.into(),
            id: "q1".into(),
            send: true
        })]
    );
    typed(&mut app, "/unqueue 2");
    assert_eq!(app.on_key(key(KeyCode::Enter)), vec![]);
    assert!(app.status.contains("no queued message 2"), "{}", app.status);
}

#[test]
fn slash_tasks_shows_the_panels_and_open_session_attaches() {
    let events = fixture();
    let mut app = app_with(&events);
    online(&mut app);
    for c in "/tasks".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert_eq!(app.on_key(key(KeyCode::Enter)), vec![]);
    assert_eq!(app.tab, Tab::Panels);
    let actions = app.answered(Update::CommandResult(
        serde_json::json!({ "action": { "kind": "open-session", "session": "child-1" } }),
    ));
    assert_eq!(calls(&actions), ["read child-1"]);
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
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        vec![Action::Daemon(Request::Main(None))]
    );
    for c in "/main new".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        vec![Action::Daemon(Request::NewMain(None))]
    );
    {
        use crate::app::{Slash, parse_slash};
        assert_eq!(parse_slash("/main new"), Some(Slash::MainNew));
        assert_eq!(parse_slash("/main"), Some(Slash::Main));
        assert_eq!(parse_slash("/main old"), None);
    }
    // A delegated session at work shows in the Agents box, from Main.
    let mut main = app.ctl.sessions[0].clone();
    main.session_id = "main-1".into();
    main.role = Some("main".into());
    let mut working = app.ctl.sessions[0].clone();
    working.session_id = "w-1".into();
    working.title = Some("fix tests".into());
    working.state = proto::SessionState::Running;
    working.doing = Some("cargo.test".into());
    working.delegated_by = Some("main-1".into());
    app.ctl.sessions.push(main);
    app.ctl.sessions.push(working);
    let screen = screen(&app, 120, 40);
    assert!(screen.contains("Agents"), "{screen}");
    assert!(screen.contains("fix tests"), "{screen}");
    assert!(screen.contains("from Main"), "{screen}");
    assert!(screen.contains("◆ Main"), "{screen}");
}

#[test]
fn slash_settings_shows_the_page() {
    let events = fixture();
    let mut app = app_with(&events);
    for c in "/settings".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert_eq!(app.on_key(key(KeyCode::Enter)), vec![Action::ShowSettings]);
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
    let configure =
        |on: bool| Action::Daemon(Request::Change(Change::configure(ID, Set::CodeMode(on))));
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
        vec![Action::Daemon(Request::Approve {
            session: ID.into(),
            call_id: "run1:2".into(),
            approved: false,
            stop: true
        })]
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
            .any(|a| matches!(a, Action::Daemon(Request::Approve { stop: true, .. }))),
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
    let mut info = app_with(&[]).ctl.sessions.remove(0);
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
    online(&mut app);
    assert_eq!(
        typed(&mut app, "/archive"),
        vec![Action::Daemon(Request::Archive(ID.into()))]
    );
    assert!(app.current.is_none() && app.ctl.sessions.is_empty());
    app = app_with(&fixture());
    assert_eq!(
        typed(&mut app, "/archived"),
        vec![Action::Daemon(Request::Archived(String::new()))]
    );
    assert_eq!(
        typed(&mut app, "/archived old work"),
        vec![Action::Daemon(Request::Archived("old work".into()))]
    );
    app.ctl.archive.list = vec![
        archived("01a00000-0000-7000-8000-00000000000a", "Old work", "api"),
        archived("01a00000-0000-7000-8000-00000000000b", "Older work", "web"),
    ];
    assert_eq!(
        crate::app::archived_summary(&app.ctl.archive.list),
        "archived: 1: Old work [api] · 2: Older work [web] · /unarchive <n>"
    );
    assert_eq!(
        crate::app::archived_summary(&[]),
        "nothing archived matches"
    );
    assert_eq!(
        typed(&mut app, "/unarchive 2"),
        vec![Action::Daemon(Request::Unarchive(
            "01a00000-0000-7000-8000-00000000000b".into()
        ))]
    );
    assert_eq!(
        typed(&mut app, "/unarchive 01a00000-0000-7000-8000-00000000000a"),
        vec![Action::Daemon(Request::Unarchive(
            "01a00000-0000-7000-8000-00000000000a".into()
        ))]
    );
    assert!(typed(&mut app, "/unarchive 7").is_empty());
    assert!(
        app.status.contains("/archived lists them"),
        "{}",
        app.status
    );
    // Alone it restores the archived session on screen: here there is none.
    assert!(typed(&mut app, "/unarchive").is_empty());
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
    let t = app.ctl.transcripts.entry(ID.into()).or_default();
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
/// host's Panels tab: ↑↓ pick a toggle, Space switches it and the live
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
    // ↓ then Space: the second one, switched off.
    app.on_key(key(KeyCode::Down));
    assert!(app.status.starts_with("tdd:"), "{}", app.status);
    let sent = app.on_key(key(KeyCode::Char(' ')));
    assert!(
        matches!(&sent[..], [Action::UiCommand { args, .. }]
            if args["tdd"] == false && args["grilling"] == false),
        "{sent:?}"
    );
    // The global host takes no turns.
    assert!(
        app.submit(session, "hi".into(), vec![], proto::When::Steer)
            .is_empty()
    );
    assert!(app.status.contains("takes no turns"), "{}", app.status);
}

/// ADR 0045 phase 4: ↑↓ walk a form's fields and its submit button, Enter
/// types into a field, Esc drops what was typed, and the panel scrolls to
/// what is selected.
#[test]
fn a_form_is_filled_in_with_the_keys() {
    let mut events = fixture();
    let last = events.last().unwrap().clone();
    let long: Vec<serde_json::Value> = (0..60)
        .map(|i| serde_json::json!({ "type": "text", "text": format!("line {i}") }))
        .collect();
    let mut children = long;
    children.push(serde_json::json!({ "type": "form", "submit": "save", "submit_label": "Save", "fields": [
        { "name": "dollars", "label": "Dollars", "kind": "number", "value": "5" },
        { "name": "how", "label": "How", "kind": "select", "value": "b", "options": ["a", "b", "c"] },
        { "name": "key", "label": "Key", "kind": "secret" }] }));
    children.push(serde_json::json!({ "type": "button", "label": "After", "command": "after" }));
    let mut e = view_event(
        &last,
        "zz",
        "form",
        serde_json::json!({ "type": "panel", "children": children }),
    );
    e.seq = last.seq + 1;
    events.push(e);
    let mut app = app_with(&events);
    app.tab = Tab::Panels;
    app.focus = Focus::Main;
    app.panel_sel = pdh_client::view_model::actions(&app.transcript().unwrap().views)
        .iter()
        .position(|a| a.plugin == "zz")
        .unwrap();
    let s = screen(&app, 100, 24);
    assert!(s.contains("Dollars: 5") && !s.contains("line 1 "), "{s}");

    // → is the GUI's +.
    app.on_key(key(KeyCode::Right));
    assert!(screen(&app, 100, 24).contains("Dollars: 6"));
    app.on_key(key(KeyCode::Left));
    app.on_key(key(KeyCode::Enter));
    app.on_key(key(KeyCode::Backspace));
    for c in "7.5jq".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert!(screen(&app, 100, 24).contains("Dollars: 7.5jq▏"));
    app.on_key(key(KeyCode::Esc));
    assert!(screen(&app, 100, 24).contains("Dollars: 5"), "Esc drops it");
    app.on_key(key(KeyCode::Enter));
    app.on_key(key(KeyCode::Backspace));
    app.on_key(key(KeyCode::Char('9')));
    app.on_key(key(KeyCode::Enter));
    // On the select now: ← goes back one.
    app.on_key(key(KeyCode::Left));
    app.on_key(key(KeyCode::Down));
    app.on_key(key(KeyCode::Enter));
    app.on_paste("s3cret");
    let s = screen(&app, 100, 24);
    assert!(s.contains("••••") && !s.contains("s3cret"), "{s}");
    assert!(!app.status.contains("s3cret"));
    assert!(app.on_key(key(KeyCode::Enter)).is_empty());
    // On Save: the button, not a field, is what Enter runs.
    let sent = app.on_key(key(KeyCode::Enter));
    assert!(
        matches!(&sent[..], [Action::UiCommand { command, args, .. }] if command == "save"
            && *args == serde_json::json!({ "dollars": 9, "how": "a", "key": "s3cret" })),
        "{sent:?}"
    );
    // ↓ leaves the form; ↑ comes back to its button, then its fields.
    app.on_key(key(KeyCode::Down));
    let sent = app.on_key(key(KeyCode::Enter));
    assert!(matches!(&sent[..], [Action::UiCommand { command, .. }] if command == "after"));
    app.on_key(key(KeyCode::Up));
    assert_eq!(app.panel_field, 3);
    app.on_key(key(KeyCode::Up));
    assert!(app.status.starts_with("Key:"), "{}", app.status);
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
            .any(|a| matches!(a, Action::Daemon(Request::Cancel(_))))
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
    let t = app.ctl.transcripts.get_mut(ID).unwrap();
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
    let mut other = app.ctl.sessions[0].clone();
    other.session_id = id.into();
    other.title = Some(title.into());
    app.ctl.sessions.push(other);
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
    assert_eq!(calls(&actions), Vec::<String>::new(), "open already");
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
    online(&mut app);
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
    assert!(calls(&actions)[0].starts_with("submit"), "{actions:?}");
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
    app.ctl.sessions[1].state = proto::SessionState::Running;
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
    app.ctl.sessions[0].workspace = Some("/ws".into());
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
    // No session at all: still works, and so does `/settings`.
    let mut bare = App::new("mock", "/ws");
    bare.focus = Focus::Composer;
    assert_eq!(send(&mut bare, "/settings"), vec![Action::ShowSettings]);
    assert_eq!(
        send(&mut bare, "/pane sidebar"),
        vec![Action::RexPane {
            spec: PaneSpec::Sidebar,
            cwd: None
        }]
    );
}

/// ADR 0045 phase 4: a view names a CLI to log in to, never a command: in
/// Rex it runs beside the pane, elsewhere it is copied.
#[test]
fn a_login_button_runs_pdh_s_own_command_for_the_cli() {
    let mut events = fixture();
    let last = events.last().unwrap().clone();
    let button = |id: &str| serde_json::json!({ "type": "button", "label": id, "open": { "kind": "login", "id": id } });
    events.push(view_event(
        &last,
        "zz",
        "login",
        serde_json::json!({ "type": "panel", "children": [button("claude"), button("rm -rf /")] }),
    ));
    let mut app = app_with(&events);
    app.tab = Tab::Panels;
    app.focus = Focus::Main;
    app.panel_sel = pdh_client::view_model::actions(&app.transcript().unwrap().views)
        .iter()
        .position(|a| a.plugin == "zz")
        .unwrap();
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        vec![Action::Copy("claude auth login".into())]
    );
    app.rex = true;
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        vec![Action::RexLogin("claude auth login".into())]
    );
    app.on_key(key(KeyCode::Down));
    assert_eq!(app.on_key(key(KeyCode::Enter)), vec![]);
    assert!(app.status.contains("no login"), "{}", app.status);
}

/// ADR 0045: a key typed into one of PDH's own pages goes to the keychain,
/// not to the page's plugin; another view's can't be filled in.
#[test]
fn a_key_is_saved_from_pdh_s_own_pages_only() {
    let mut events = fixture();
    let last = events.last().unwrap().clone();
    events.push(view_event(
        &last,
        "zz",
        "keys",
        serde_json::json!({ "type": "form", "submit": "saved", "fields": [
            { "name": "key", "label": "Key", "kind": "secret", "credential": "EXA_API_KEY" },
            { "name": "url", "label": "Url", "value": "http://x" }] }),
    ));
    let mut app = app_with(&events);
    app.tab = Tab::Panels;
    app.focus = Focus::Main;
    app.panel_sel = pdh_client::view_model::actions(&app.transcript().unwrap().views)
        .iter()
        .position(|a| a.plugin == "zz")
        .unwrap();
    app.on_key(key(KeyCode::Enter));
    assert!(app.panel_edit.is_none());
    assert!(screen(&app, 100, 60).contains("Only PDH's own pages"));

    app.global = app.current.clone();
    let fill = |app: &mut App| {
        app.on_key(key(KeyCode::Enter));
        app.on_paste("s3cret");
        app.on_key(key(KeyCode::Enter));
    };
    fill(&mut app);
    app.on_key(key(KeyCode::Down));
    let sent = app.on_key(key(KeyCode::Enter));
    assert!(
        matches!(&sent[..], [Action::Daemon(Request::Credential(k)), Action::UiCommand { args, .. }]
            if k.name == "EXA_API_KEY" && k.value.as_deref() == Some("s3cret")
                && *args == serde_json::json!({ "url": "http://x" })),
        "{sent:?}"
    );
    assert!(!format!("{sent:?}{}", app.status).contains("s3cret"));
    assert!(app.panel_values.is_empty());
    // Typed and not saved: gone with the page.
    app.panel_field = 0;
    fill(&mut app);
    assert!(!app.panel_values.is_empty());
    app.switch_to("elsewhere");
    assert!(app.panel_values.is_empty());
}

/// A Settings view of the global host.
fn settings_view(seq: u64, plugin: &str, view: &str, title: &str) -> Event {
    let mut e = fixture().remove(0);
    e.seq = seq;
    e.topic = "ui.view.updated".into();
    e.payload = serde_json::json!({ "plugin": plugin, "view": view, "region": "settings", "title": title,
        "tree": { "type": "form", "submit": view, "submit_on": "change", "fields": [
            { "name": "on", "label": format!("{title} switch"), "kind": "toggle", "value": "false" }] } });
    e
}

/// ADR 0045 phase 4: Settings is the global host's sections one at a time,
/// in their order, in its pane and in the whole TUI's Panels tab.
#[test]
fn settings_shows_one_section_at_a_time() {
    use crate::app::Pane;
    let mut app = App::new("mock", "/ws");
    app.pane = Some(Pane::Settings);
    app.group = Some("rex-1".into());
    assert!(!app.follows_group(), "settings follows no session");
    assert!(app.pane_global());
    app.global = Some("g".into());
    app.switch_to("g");
    app.apply("g", &settings_view(1, "pdh.settings", "budgets", "Budgets"));
    app.apply("g", &settings_view(2, "pdh.settings", "general", "General"));
    app.apply(
        "g",
        &settings_view(3, "pdh.settings.skills", "skills", "Skills"),
    );
    let s = screen(&app, 100, 20);
    assert!(
        s.contains("General switch") && !s.contains("Budgets switch"),
        "{s}"
    );
    assert!(
        s.contains("Budgets") && s.contains("Skills"),
        "its sections: {s}"
    );
    let sent = app.on_key(key(KeyCode::Char(' ')));
    assert!(
        matches!(&sent[..], [Action::UiCommand { session, plugin, command, .. }]
            if session == "g" && plugin == "pdh.settings" && command == "general"),
        "{sent:?}"
    );
    app.on_key(key(KeyCode::Tab));
    assert!(screen(&app, 100, 20).contains("Budgets switch"));
    app.on_key(key(KeyCode::BackTab));
    app.on_key(key(KeyCode::BackTab));
    assert!(
        screen(&app, 100, 20).contains("Skills switch"),
        "around the end"
    );
    assert_eq!(
        app.on_key(key(KeyCode::Char('r'))),
        vec![Action::SettingsReload]
    );

    // The whole TUI: `/settings`, then `[` and `]`.
    let mut app = app_with(&fixture());
    app.apply("g", &settings_view(1, "pdh.settings", "budgets", "Budgets"));
    app.apply("g", &settings_view(2, "pdh.settings", "general", "General"));
    app.show_settings("g");
    assert!(screen(&app, 140, 30).contains("General switch"));
    app.on_key(key(KeyCode::Char('[')));
    assert!(screen(&app, 140, 30).contains("Budgets switch"));
    app.switch_to(ID);
    assert!(
        !app.settings_shown(),
        "another session's panels are its own"
    );
}

#[test]
fn the_daemon_pane_restarts_on_a_second_r() {
    use crate::app::Pane;
    use pdh_client::health::{self, Health};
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
    app.daemon_pane.info.status = Some(proto::DaemonStatus {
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
    app.daemon_pane.info.latency_ms = Some(4);
    assert_eq!(app.daemon_pane.health(true), (Health::Ok, Vec::new()));
    app.daemon_pane.info.latency_ms = Some(health::SLOW_MS + 1);
    assert_eq!(app.daemon_pane.health(true).0, Health::Warn);
    app.connected = true;
    let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
    term.draw(|f| ui::draw(f, &app)).unwrap();
    let screen = format!("{:?}", term.backend().buffer());
    assert!(screen.contains("1.2.3"));
    assert!(screen.contains("3 loaded"));
}

/// ADR 0045 phase 2: what `pdh_client::app` decides about opening and
/// sending, as this TUI does it (its own tests cover the rest).
#[test]
fn messages_wait_for_their_session_and_come_back_when_it_does_not_open() {
    let mut app = app_with(&[]);
    app.images.push(proto::Image {
        media_type: "image/png".into(),
        data: "x".into(),
    });
    app.answered(Update::Connected);
    let asked = app.open_live();
    assert_eq!(calls(&asked), [format!("read {ID}")]);
    typed(&mut app, "one");
    typed(&mut app, "two");
    assert!(app.composer.is_empty() && app.images.is_empty());
    assert_eq!(app.status, "sending when the session is ready…");
    // The read is folded; the attach goes on from it.
    let events = fixture();
    let next = events.last().unwrap().seq + 1;
    let conn = app.ctl.conn();
    let asked = app.answered(Update::Read {
        conn,
        session: ID.into(),
        events: Some(events),
    });
    assert_eq!(calls(&asked), [format!("attach {ID} {next}")]);
    assert!(!app.transcript().unwrap().turns.is_empty());
    assert!(!app.log_events().is_empty());
    let failing = |app: &mut App| {
        app.answered(Update::Attached {
            conn,
            session: ID.into(),
            result: Err("boom".into()),
        })
    };
    app.composer = crate::input::TextInput::new("draft");
    failing(&mut app);
    assert_eq!(app.composer.text(), "one\n\ntwo\n\ndraft");
    assert_eq!(app.images.len(), 1, "with the image of the first");
    assert!(app.status.contains("boom"), "{}", app.status);

    // Open: one at a time, in order.
    let mut app = app_with(&[]);
    online(&mut app);
    let first = typed(&mut app, "one");
    assert_eq!(calls(&first), [format!("submit {ID} one Steer")]);
    assert!(calls(&typed(&mut app, "two")).is_empty());
    let next = delivered(&mut app, &first);
    assert_eq!(calls(&next), [format!("submit {ID} two Steer")]);
}

#[test]
fn opening_a_session_shows_until_it_is_open() {
    let mut app = app_with(&[]);
    online(&mut app);
    second_session(&mut app, "other-session", "Other");
    app.tab = Tab::Plugins;
    let actions = app.open("other-session");
    assert_eq!(app.status, "opening the session…");
    assert_eq!(calls(&actions), ["read other-session"]);
    assert!(actions.contains(&Action::RefreshPlugins("other-session".into())));
    let conn = app.ctl.conn();
    app.answered(Update::Read {
        conn,
        session: "other-session".into(),
        events: None,
    });
    app.answered(Update::Attached {
        conn,
        session: "other-session".into(),
        result: Ok(()),
    });
    assert!(app.status.is_empty(), "{}", app.status);
}

/// Sessions `a` (with a subagent) and `b` in the workspace `app`, `s`
/// outside, in the list of a connected TUI that looks at it.
fn listed() -> App {
    let mut app = app_with(&[]);
    let info = |id: &str, folder: &str, parent: Option<&str>| proto::SessionInfo {
        session_id: id.into(),
        title: Some(format!("work {id}")),
        workspace: Some(folder.into()),
        parent: parent.map(Into::into),
        ..app.ctl.sessions[0].clone()
    };
    let list = vec![
        info("a", "/w", None),
        info("a1", "/w", Some("a")),
        info("b", "/w", None),
        info("s", "/stray", None),
    ];
    online(&mut app);
    app.current = None;
    let workspace = serde_json::json!([{ "name": "app", "path": "/w", "added": "" }]);
    app.answered(Update::Workspaces(serde_json::from_value(workspace).ok()));
    app.answered(Update::Sessions(list));
    app.focus = Focus::Sessions;
    app
}

/// The first request of `actions`.
fn request(actions: Vec<Action>) -> Option<Request> {
    actions.into_iter().find_map(|a| match a {
        Action::Daemon(r) => Some(r),
        _ => None,
    })
}

/// ADR 0045 phase 3: the list groups sessions by workspace, folds, and
/// keeps its chosen row while the daemon's order changes.
#[test]
fn the_session_list_groups_by_workspace_and_folds() {
    let mut app = listed();
    assert_eq!(app.current.as_deref(), Some("a"), "the first live one");
    let drawn = screen(&app, 120, 40);
    for text in ["◆ Main", "▾ app  2", "work a ▸ 1", "▾ Other  1", "work s"] {
        assert!(drawn.contains(text), "{text}: {drawn}");
    }
    assert!(!drawn.contains("work a1"), "{drawn}");
    // Space unfolds a session's subagents, and Enter a workspace.
    app.on_key(key(KeyCode::Char(' ')));
    assert!(screen(&app, 120, 40).contains("└ ○ work a1"));
    app.on_key(key(KeyCode::Char('k')));
    app.on_key(key(KeyCode::Enter));
    let drawn = screen(&app, 120, 40);
    assert!(
        drawn.contains("▸ app  3") && !drawn.contains("work b"),
        "{drawn}"
    );
    app.on_key(key(KeyCode::Enter));
    // The chosen row is a session, not a place in the list.
    for _ in 0..3 {
        app.on_key(key(KeyCode::Down));
    }
    let chosen = |app: &App| app.rows().0[app.rows().1].key();
    let b = pdh_client::sessions::RowKey::Session("b".into());
    assert_eq!(chosen(&app), b);
    let mut list = app.ctl.sessions.clone();
    list.reverse();
    app.answered(Update::Sessions(list));
    assert_eq!(chosen(&app), b);
}

#[test]
fn deleting_asks_first_and_opens_the_next_session() {
    let mut app = listed();
    assert!(app.on_key(key(KeyCode::Char('d'))).is_empty());
    let drawn = screen(&app, 120, 40);
    assert!(
        drawn.contains("Delete \"work a\" and its subagent?"),
        "{drawn}"
    );
    // Anything but y keeps it.
    assert!(app.on_key(key(KeyCode::Enter)).is_empty());
    assert_eq!(app.ctl.sessions.len(), 4);
    app.on_key(key(KeyCode::Char('d')));
    let out = app.on_key(key(KeyCode::Char('y')));
    assert_eq!(request(out), Some(Request::Delete("a".into())));
    assert_eq!(app.ctl.sessions.len(), 2, "its subagent goes with it");
    assert_eq!(app.current.as_deref(), Some("b"));
    // Archiving can be undone, so it doesn't ask.
    let out = app.on_key(key(KeyCode::Char('a')));
    assert_eq!(request(out), Some(Request::Archive("b".into())));
    assert_eq!(app.current.as_deref(), Some("s"));
    // Main can't be deleted from here.
    app.row = pdh_client::sessions::RowKey::Main;
    assert!(app.on_key(key(KeyCode::Char('d'))).is_empty());
    assert!(app.modal.is_none() && app.status.contains("/main new"));
}

#[test]
fn workspaces_are_added_renamed_and_removed() {
    let mut app = listed();
    let write = |app: &mut App, text: &str| {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
    };
    // Only a folder that exists.
    app.on_key(key(KeyCode::Char('w')));
    write(&mut app, "/no/such/folder");
    assert!(app.on_key(key(KeyCode::Enter)).is_empty());
    assert!(app.modal.is_some() && app.status.starts_with("not a folder"));
    app.on_key(key(KeyCode::Esc));
    app.on_key(key(KeyCode::Char('w')));
    write(&mut app, env!("CARGO_MANIFEST_DIR"));
    let out = app.on_key(key(KeyCode::Enter));
    assert_eq!(
        request(out),
        Some(Request::AddWorkspace {
            path: env!("CARGO_MANIFEST_DIR").into(),
            name: None
        })
    );
    // On its heading: a new session there, r renames, d removes.
    app.on_key(key(KeyCode::Up));
    app.on_key(key(KeyCode::Char('n')));
    assert!(
        matches!(&app.modal, Some(crate::app::Modal::NewSession { workspace, .. })
            if workspace.text() == "/w"),
        "{:?}",
        app.modal
    );
    app.on_key(key(KeyCode::Esc));
    app.on_key(key(KeyCode::Char('r')));
    write(&mut app, "2");
    let out = app.on_key(key(KeyCode::Enter));
    assert_eq!(
        request(out),
        Some(Request::RenameWorkspace {
            path: "/w".into(),
            name: "app2".into()
        })
    );
    app.on_key(key(KeyCode::Char('d')));
    let out = app.on_key(key(KeyCode::Char('y')));
    assert_eq!(request(out), Some(Request::RemoveWorkspace("/w".into())));
    assert_eq!(app.ctl.sessions.len(), 4, "its sessions stay");
}

#[test]
fn a_search_opens_an_archived_session_to_read() {
    let mut app = listed();
    app.on_key(key(KeyCode::Char('/')));
    let out = typed(&mut app, "parser");
    assert_eq!(request(out), Some(Request::Search("parser".into())));
    app.answered(Update::Found {
        query: "parser".into(),
        hits: Vec::new(),
        pending: 0,
        archived: vec![archived("old", "The parser", "api")],
    });
    let drawn = screen(&app, 120, 40);
    assert!(drawn.contains("The parser  archived · api"), "{drawn}");
    let out = app.on_key(key(KeyCode::Enter));
    assert_eq!(request(out), Some(Request::ReadArchived("old".into())));
    let events = fixture();
    let count = events.len();
    app.answered(Update::ArchivedRead {
        session: "old".into(),
        events,
    });
    assert_eq!(app.current.as_deref(), Some("old"));
    assert_eq!(app.log_events().len(), count);
    assert!(app.open_live().is_empty(), "read, never attached");
    // It takes no messages; what was typed stays. /unarchive restores it.
    assert!(typed(&mut app, "hello").is_empty());
    assert_eq!(app.composer.text(), "hello");
    assert!(app.status.contains("restore it"), "{}", app.status);
    app.composer.take();
    let out = typed(&mut app, "/unarchive");
    assert_eq!(request(out), Some(Request::Unarchive("old".into())));
}
