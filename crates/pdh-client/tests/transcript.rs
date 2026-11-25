//! The transcript fold on a real (Phase 3) session log.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use pdh_client::{Item, Transcript, TurnStatus};
use pdh_protocol::Event;
use proptest::prelude::*;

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

#[test]
fn folds_the_sample_repo_session() {
    let t = Transcript::from_events(&fixture());
    assert_eq!(t.turns.len(), 1);
    let turn = &t.turns[0];
    assert_eq!(turn.user, "Fix the failing test");
    assert_eq!(turn.status, TurnStatus::Finished);
    let tools: Vec<_> = turn
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Tool(c) => Some(c),
            _ => None,
        })
        .collect();
    let names: Vec<_> = tools.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["fs.read", "fs.write", "shell.exec"]);
    assert!(tools.iter().all(|c| c.status.as_deref() == Some("ok")));
    let shell = tools[2];
    assert_eq!(shell.policy.as_ref().unwrap().0, "ask");
    assert_eq!(shell.approval.as_ref().unwrap().approved, Some(true));
    assert!(!shell.output.is_empty(), "streamed shell output is kept");
    assert!(t.pending.is_empty());
    // The final answer is the last text item, and nothing is left streaming.
    let texts: Vec<_> = turn
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Text {
                text, streaming, ..
            } => Some((text.as_str(), *streaming)),
            _ => None,
        })
        .collect();
    assert!(texts.iter().all(|(_, s)| !s));
    assert!(texts.last().unwrap().0.contains("calc.sh"), "{texts:?}");
}

#[test]
fn session_started_sets_started() {
    assert_eq!(Transcript::default().started, None);
    let mut start = fixture().remove(0);
    start.topic = "session.started".into();
    start.payload = serde_json::json!({ "profile": "default", "workspace": "/w" });
    start.ts += chrono::Duration::seconds(-3600);
    let t = Transcript::from_events(std::slice::from_ref(&start));
    assert_eq!(t.started, Some(start.ts));
    assert_eq!(t.workspace.as_deref(), Some("/w"));
}

#[test]
fn replayed_events_are_ignored() {
    let events = fixture();
    let whole = Transcript::from_events(&events);
    let mut t = Transcript::new();
    for e in &events[..60] {
        t.apply(e);
    }
    // A reattach backfills from an earlier seq than it needs: overlap.
    for e in &events[40..] {
        t.apply(e);
    }
    assert_eq!(t, whole);
}

#[test]
fn a_pending_approval_is_visible_until_answered() {
    let events = fixture();
    let ask = events
        .iter()
        .position(|e| e.topic == "tool.call.approval.requested")
        .unwrap();
    let t = Transcript::from_events(&events[..=ask]);
    assert_eq!(t.pending.len(), 1);
    assert!(t.running());
    let approval = t.pending.values().next().unwrap();
    assert_eq!(approval.name, "shell.exec");
}

proptest! {
    /// Backlog + live, split anywhere with any overlap, equals the whole.
    #[test]
    fn split_and_overlap_never_change_the_result(cut in 0usize..109, back in 0usize..30) {
        let events = fixture();
        let cut = cut.min(events.len());
        let whole = Transcript::from_events(&events);
        let mut t = Transcript::from_events(&events[..cut]);
        for e in &events[cut.saturating_sub(back)..] {
            t.apply(e);
        }
        prop_assert_eq!(t, whole);
    }
}

/// Codemax (ADR 0029): a handback, a delegation and a review are dividers
/// in the turn, and `model.selected {by: codemax}` says who drives.
#[test]
fn codemax_handbacks_and_reviews_are_dividers_and_the_driver_follows() {
    use pdh_client::Driver;
    use serde_json::json;
    let events = std::cell::RefCell::new(fixture());
    let push = |topic: &str, payload: serde_json::Value| {
        let mut events = events.borrow_mut();
        let mut e = events[0].clone();
        e.seq = events.last().unwrap().seq + 1;
        e.topic = topic.into();
        e.payload = payload;
        events.push(e);
    };
    push("session.user", json!({ "text": "fix it" }));
    push(
        "model.routed",
        json!({ "provider": "local", "model": "inkling" }),
    );
    push(
        "codemax.escalated",
        json!({ "turn": 2, "signal": "repeat", "evidence": { "tool": "edit.replace", "times": 3 }, "step": 4 }),
    );
    push(
        "model.selected",
        json!({ "provider": "claude-plan", "model": "claude-opus-5-5", "by": "codemax" }),
    );
    let t = Transcript::from_events(events.borrow().iter());
    assert_eq!(
        t.codemax,
        Driver::TookOver("claude-plan/claude-opus-5-5".into())
    );
    assert_eq!(t.routed.as_deref(), Some("local/inkling"));
    push(
        "codemax.delegated",
        json!({ "turn": 2, "instructions": "\nChange fn a in src/lib.rs\nthen test" }),
    );
    push(
        "model.selected",
        json!({ "provider": null, "cleared": true, "by": "codemax" }),
    );
    push(
        "model.selected",
        json!({ "provider": "claude-plan", "model": "claude-opus-5-5", "by": "codemax", "purpose": "review" }),
    );
    push(
        "codemax.reviewed",
        json!({ "turn": 3, "of": 2, "round": 1, "verdict": "changes", "findings": [{}, {}] }),
    );
    let t = Transcript::from_events(events.borrow().iter());
    assert_eq!(
        t.codemax,
        Driver::Reviewing("claude-plan/claude-opus-5-5".into())
    );
    let dividers: Vec<&str> = t
        .turns
        .last()
        .unwrap()
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Codemax(line) => Some(line.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        dividers,
        [
            "Handed to the plan model · repeat: times 3, tool edit.replace",
            "Handed back to the implement model · Change fn a in src/lib.rs",
            "Review 1 of 2 · changes · 2 findings",
        ]
    );
}
