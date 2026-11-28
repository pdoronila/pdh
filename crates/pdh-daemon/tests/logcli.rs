//! `pdh log` renderers on the checked-in Phase 3 session.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;

use serde_json::json;

use pdh_daemon::logcli::{TreeRoot, read, stats, stats_json, tree, verify};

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
    assert!(
        text.contains("model=4 (1027 in / 0 cached / 36 out"),
        "{text}"
    );
    assert!(text.contains("tools=3 (0 not ok)"), "{text}");
    assert!(
        verify(&log)
            .unwrap()
            .starts_with("ok: 109 events, 0 blob refs")
    );
}

/// The numbers in one `stats` text row, in order: events, log bytes, chunks,
/// model calls, tokens in, tokens cached, tokens out, model ms, tool calls, tool errors
/// (and blob bytes on the total row).
fn row_numbers(line: &str) -> Vec<u64> {
    let body = &line[line.find("events=").unwrap()..];
    body.split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().unwrap())
        .collect()
}

#[test]
fn stats_json_matches_the_text_numbers() {
    let log = fixture();
    let events = read(&log).unwrap();
    let json = stats_json(&log, &events).unwrap();
    let turns = json["turns"].as_array().unwrap();

    let turn1 = turns.iter().find(|t| t["turn"] == 1).unwrap();
    assert_eq!(turn1["events"], 87);
    assert_eq!(turn1["model_calls"], 4);
    assert_eq!(turn1["tokens_in"], 1027);
    assert_eq!(turn1["tokens_cached"], 0);
    assert_eq!(turn1["tokens_out"], 36);
    assert_eq!(turn1["tool_calls"], 3);
    assert_eq!(turn1["tool_errors"], 0);
    assert_eq!(json["total"]["events"], 109);

    const ROW: [&str; 10] = [
        "events",
        "log_bytes",
        "chunks",
        "model_calls",
        "tokens_in",
        "tokens_cached",
        "tokens_out",
        "model_ms",
        "tool_calls",
        "tool_errors",
    ];
    let text = stats(&log, &events).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let (total_line, turn_lines) = lines.split_last().unwrap();
    assert_eq!(turns.len(), turn_lines.len(), "{text}");
    for (line, turn) in turn_lines.iter().zip(turns) {
        let label = line.split("events=").next().unwrap().trim();
        let n = turn["turn"].as_u64().unwrap();
        assert_eq!(
            label,
            if n == 0 {
                "boot".into()
            } else {
                format!("turn {n}")
            }
        );
        let from_json: Vec<u64> = ROW.iter().map(|k| turn[k].as_u64().unwrap()).collect();
        assert_eq!(row_numbers(line), from_json, "{line}");
    }
    assert!(total_line.starts_with("total "), "{text}");
    let mut from_json: Vec<u64> = ROW
        .iter()
        .map(|k| json["total"][k].as_u64().unwrap())
        .collect();
    from_json.push(json["total"]["blob_bytes"].as_u64().unwrap());
    assert_eq!(row_numbers(total_line), from_json, "{total_line}");
}

#[test]
fn stats_totals_carry_the_cached_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("session.jsonl");
    let mut sink = pdh_log::JsonlSink::create(&log, pdh_log::SessionId::new()).unwrap();
    for payload in [
        json!({ "text": "go" }),
        json!({ "usage": { "input_tokens": 100, "output_tokens": 10, "cached_tokens": 80 } }),
        json!({ "usage": { "input_tokens": 50, "output_tokens": 2 } }),
    ] {
        sink.append(pdh_log::EventDraft::new(
            if payload.get("text").is_some() {
                "session.user"
            } else {
                "model.response"
            },
            pdh_log::PluginRef::new("test", "0"),
            pdh_log::ScopeId(0),
            payload,
        ))
        .unwrap();
    }
    sink.close().unwrap();
    let events = read(&log).unwrap();
    let json = stats_json(&log, &events).unwrap();
    let turn = &json["turns"][0];
    assert_eq!(turn["tokens_in"], 150);
    assert_eq!(turn["tokens_cached"], 80);
    assert_eq!(turn["tokens_out"], 12);
    let text = stats(&log, &events).unwrap();
    assert!(
        text.contains("model=2 (150 in / 80 cached / 12 out"),
        "{text}"
    );
}
