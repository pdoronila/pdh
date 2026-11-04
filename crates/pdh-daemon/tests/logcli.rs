//! `pdh log` renderers on the checked-in Phase 3 session.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;

use pdh_daemon::logcli::{TreeRoot, read, stats, tree, verify};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/sessions/phase3-mock/session.jsonl")
}

/// Drops the `+0.123s` offsets so the shape can be compared exactly.
fn shape(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| {
            let mut parts: Vec<&str> = l.split(' ').collect();
            parts.retain(|p| {
                !(p.starts_with('+') && p.ends_with('s'))
                    && !(p.starts_with('[') && p.ends_with("ms]"))
            });
            parts.join(" ")
        })
        .collect()
}

#[test]
fn shell_call_renders_as_a_causal_tree() {
    let events = read(&fixture()).unwrap();
    let text = tree(&events, &TreeRoot::Call("mock-2-0".into())).unwrap();
    assert_eq!(
        shape(&text),
        [
            r#"#63 tool.call.requested shell.exec {"cmd":"sh test.sh"}"#,
            "└─ #64 tool.call.policy ask runs a command without a sandbox",
            "   └─ #65 tool.call.approval.requested runs a command without a sandbox",
            "      └─ #66 tool.call.approval.resolved approved",
            r#"         └─ #67 tool.call.started shell.exec {"cmd":"sh test.sh"}"#,
            "            ├─ #68 tool.call.output stdout ok   add 2 3⏎",
            "            ├─ #69 tool.call.output stdout ok   mul 4 5⏎",
            "            ├─ #70 tool.call.output stdout PASS⏎",
            "            ├─ #71 tool.call.output exit 0⏎",
            "            └─ #72 tool.call.finished ok exit_code=0",
            "               └─ #73 context.injected tool_result 104 bytes",
        ]
    );
}

#[test]
fn turn_tree_lists_model_and_tool_calls_in_order() {
    let events = read(&fixture()).unwrap();
    let text = tree(&events, &TreeRoot::Turn(1)).unwrap();
    let tops: Vec<String> = shape(&text)
        .into_iter()
        .filter(|l| l.starts_with("├─") || l.starts_with("└─") || l.starts_with("turn"))
        .collect();
    let kinds: Vec<&str> = tops
        .iter()
        .map(|l| l.split(' ').nth(2).unwrap_or(l))
        .collect();
    assert_eq!(tops[0], "turn 1: Fix the failing test");
    assert_eq!(
        &kinds[1..],
        [
            "model.request",
            "tool.call.requested",
            "model.request",
            "tool.call.requested",
            "model.request",
            "tool.call.requested",
            "model.request",
            "session.turn.finished",
        ]
    );
    assert!(text.contains("→ end in=407 out=16"), "{text}");
    assert!(tree(&events, &TreeRoot::Turn(2)).is_err());
}

#[test]
fn stats_and_verify_summarise_the_session() {
    let log = fixture();
    let events = read(&log).unwrap();
    let text = stats(&log, &events).unwrap();
    assert!(text.contains("turn 1   events=87"), "{text}");
    assert!(text.contains("model=4 (1027 in / 36 out"), "{text}");
    assert!(text.contains("tools=3 (0 not ok)"), "{text}");
    assert!(
        verify(&log)
            .unwrap()
            .starts_with("ok: 109 events, 0 blob refs")
    );
}
