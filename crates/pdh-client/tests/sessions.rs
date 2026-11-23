//! What clients derive from sessions: activity, the subagent tree,
//! approvals, labels and notifications.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeSet, HashMap};

use pdh_client::Transcript;
use pdh_client::sessions::{self, Activity, Label};
use pdh_protocol::{Event, SessionInfo, SessionState};
use serde_json::json;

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

/// A fixture event with another topic and payload.
fn event(topic: &str, payload: serde_json::Value) -> Event {
    let mut e = fixture().remove(0);
    e.topic = topic.into();
    e.payload = payload;
    e
}

fn info(id: &str, parent: Option<&str>, state: SessionState) -> SessionInfo {
    SessionInfo {
        session_id: id.into(),
        title: None,
        profile: None,
        workspace: None,
        state,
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
    }
}

#[test]
fn subagents_nest_and_descend() {
    let list = vec![
        info(
            "grandchild-0001",
            Some("child-00000001"),
            SessionState::Running,
        ),
        info("root-000000001", None, SessionState::Idle),
        info("child-00000001", Some("root-000000001"), SessionState::Idle),
    ];
    let order: Vec<_> = sessions::nest(list.clone())
        .into_iter()
        .map(|s| s.session_id)
        .collect();
    assert_eq!(
        order,
        ["root-000000001", "child-00000001", "grandchild-0001"]
    );
    assert!(sessions::descends_from(
        &list,
        "grandchild-0001",
        "root-000000001"
    ));
    assert!(!sessions::descends_from(
        &list,
        "root-000000001",
        "child-00000001"
    ));
    assert_eq!(sessions::depth(&list, &list[0]), 2);
    // Untitled sessions show their short id.
    assert_eq!(sessions::title_of(&list, "root-000000001"), "00000001");
    // The daemon's state counts when no transcript is attached.
    let none = HashMap::new();
    let busy = sessions::busy_subagents(&list, &none, "root-000000001");
    assert_eq!(busy.len(), 1);
    assert_eq!(
        sessions::activity(&list, &none, "grandchild-0001"),
        Activity::Running
    );
    assert_eq!(
        sessions::activity(&list, &none, "missing"),
        Activity::Stopped
    );
}

#[test]
fn a_finished_transcript_is_idle_and_has_no_approval() {
    let list = vec![info("s", None, SessionState::Running)];
    let mut transcripts = HashMap::new();
    transcripts.insert("s".to_owned(), Transcript::from_events(&fixture()));
    // The live transcript wins over the daemon's (stale) state.
    assert_eq!(sessions::activity(&list, &transcripts, "s"), Activity::Idle);
    assert!(sessions::approval_in(&list, &transcripts, "s", &BTreeSet::new()).is_none());
}

#[test]
fn labels_and_notifications() {
    assert_eq!(
        sessions::label(&event("agent.switched", json!({ "to": "planner" }))),
        Some(Label::Agent("planner".into()))
    );
    assert_eq!(
        sessions::label(&event(
            "model.routed",
            json!({ "provider": "claude-plan", "model": "opus" })
        )),
        Some(Label::Model("claude-plan/opus".into()))
    );
    let approval = event(
        "tool.call.approval.requested",
        json!({ "name": "shell.exec" }),
    );
    assert_eq!(
        sessions::notification(&approval, "Fix it", false).as_deref(),
        Some("Fix it: approve shell.exec?")
    );
    assert_eq!(sessions::notification(&approval, "Fix it", true), None);
    let failed = event("session.turn.failed", json!({}));
    assert_eq!(sessions::turn_ended(&failed), Some(true));
}

#[test]
fn subagents_fold_under_their_parent_until_it_is_opened() {
    use std::collections::BTreeSet;
    let list = vec![
        info("p", None, SessionState::Idle),
        info("c", Some("p"), SessionState::Idle),
        info("g", Some("c"), SessionState::Idle),
        info("x", None, SessionState::Idle),
    ];
    let open: BTreeSet<String> = BTreeSet::new();
    assert_eq!(sessions::descendants(&list, "p"), 2);
    assert_eq!(sessions::descendants(&list, "x"), 0);
    let hidden = |open: &BTreeSet<String>| -> Vec<&str> {
        list.iter()
            .filter(|s| sessions::folded_away(&list, s, open))
            .map(|s| s.session_id.as_str())
            .collect()
    };
    assert_eq!(hidden(&open), ["c", "g"], "folded by default");
    let open: BTreeSet<String> = ["p".to_owned()].into();
    assert_eq!(
        hidden(&open),
        ["g"],
        "its child shows; the grandchild waits for c"
    );
    let open: BTreeSet<String> = ["p".to_owned(), "c".to_owned()].into();
    assert!(hidden(&open).is_empty());
}
