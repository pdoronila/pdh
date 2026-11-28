//! Span mapping and the OTLP/JSON request, on the Phase 3 fixture session.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::path::Path;

use pdh_otel::{Attr, ROOT, Span};
use serde_json::Value;

#[test]
fn incomplete_turn_span_stops_before_idle_and_next_turn() {
    use serde_json::json;
    let events: Vec<_> = [
        ("session.user", json!({})),
        ("session.turn.incomplete", json!({"message": "Step limit"})),
        ("session.idle", json!({})),
        ("session.user", json!({})),
        ("session.turn.finished", json!({})),
    ].into_iter().enumerate().map(|(i, (topic, payload))| {
        json!({"seq": i + 1, "ts": format!("2026-01-01T00:00:0{i}Z"), "topic": topic, "payload": payload})
    }).collect();
    let spans = pdh_otel::spans("session", &events, events.len());
    let turns: Vec<_> = spans
        .iter()
        .filter(|s| s.name == "invoke_agent pdh")
        .collect();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].end - turns[0].start, 1_000_000_000);
    assert!(turns[0].end < turns[1].start);
    assert_eq!(turns[0].error.as_deref(), Some("Step limit"));
}

fn fixture() -> (String, Vec<Value>) {
    let log = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/sessions/phase3-mock/session.jsonl");
    let events: Vec<pdh_log::Event> = pdh_log::Reader::open(&log)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let session = events[0].session.to_string();
    let json = events
        .iter()
        .map(|e| {
            serde_json::json!({ "seq": e.seq, "ts": e.ts, "topic": e.topic, "source": e.source.id,
                                "cause": e.cause, "payload": e.payload })
        })
        .collect();
    (session, json)
}

#[test]
fn phase3_session_maps_to_a_genai_span_tree() {
    let (session, events) = fixture();
    let spans = pdh_otel::spans(&session, &events, events.len());
    let by_id: HashMap<u64, &Span> = spans.iter().map(|s| (s.id, s)).collect();
    assert_eq!(by_id.len(), spans.len(), "span ids are unique");

    let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names.iter().filter(|n| **n == "pdh.session").count(), 1);
    assert_eq!(
        names.iter().filter(|n| **n == "invoke_agent pdh").count(),
        1
    );
    assert_eq!(names.iter().filter(|n| n.starts_with("chat")).count(), 4);
    for tool in [
        "execute_tool fs.read",
        "execute_tool fs.write",
        "execute_tool shell.exec",
    ] {
        assert!(names.contains(&tool), "{names:?}");
    }

    let root = spans.iter().find(|s| s.name == "pdh.session").unwrap();
    assert_eq!((root.id, root.parent), (ROOT, None));
    let turn = spans.iter().find(|s| s.name == "invoke_agent pdh").unwrap();
    assert_eq!(turn.parent, Some(ROOT));
    assert_eq!(
        turn.attr("gen_ai.operation.name").and_then(Attr::as_str),
        Some("invoke_agent")
    );
    for child in spans
        .iter()
        .filter(|s| s.name.starts_with("chat") || s.name.starts_with("execute_tool"))
    {
        assert_eq!(
            child.parent,
            Some(turn.id),
            "{} is inside the turn",
            child.name
        );
        assert!(child.start >= turn.start && child.end <= turn.end);
    }

    let chat = spans.iter().find(|s| s.name.starts_with("chat")).unwrap();
    assert_eq!(
        chat.attr("gen_ai.provider.name").and_then(Attr::as_str),
        Some("pdh.model.mock")
    );
    assert_eq!(chat.attr("gen_ai.usage.input_tokens"), Some(&Attr::Int(91)));
    assert!(chat.attr("gen_ai.response.finish_reasons").is_some());

    let shell = spans
        .iter()
        .find(|s| s.name == "execute_tool shell.exec")
        .unwrap();
    assert_eq!(
        shell.attr("gen_ai.tool.call.id").and_then(Attr::as_str),
        Some("mock-2-0")
    );
    assert_eq!(
        shell.attr("pdh.tool.status").and_then(Attr::as_str),
        Some("ok")
    );
    let marks: Vec<&str> = shell.events.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        marks,
        ["policy: ask", "approval requested", "approved", "started"]
    );

    // A finished turn's own spans: the root, the turn and its children.
    let finished = events
        .iter()
        .find(|e| e["topic"] == "session.turn.finished")
        .unwrap()["seq"]
        .as_u64()
        .unwrap();
    let start = pdh_otel::turn_start(&events, finished).unwrap();
    assert_eq!(start, turn.id);
    assert_eq!(pdh_otel::turn(spans.clone(), start).len(), spans.len());
    assert_eq!(
        pdh_otel::spans(&session, &events, events.len()),
        spans,
        "deterministic"
    );
}

#[test]
fn otlp_json_carries_ids_times_and_attributes() {
    let (session, events) = fixture();
    let spans = pdh_otel::spans(&session, &events, events.len());
    let req = pdh_otel::otlp_json(&session, &spans);
    let resource = &req["resourceSpans"][0];
    assert_eq!(
        resource["resource"]["attributes"][0]["value"]["stringValue"],
        "pdh"
    );
    let out = resource["scopeSpans"][0]["spans"].as_array().unwrap();
    assert_eq!(out.len(), 9);
    let trace = out[0]["traceId"].as_str().unwrap();
    assert_eq!(trace.len(), 32);
    assert!(
        out.iter()
            .all(|s| s["traceId"] == trace && s["spanId"].as_str().unwrap().len() == 16)
    );
    let chat = out
        .iter()
        .find(|s| s["name"].as_str().unwrap().starts_with("chat"))
        .unwrap();
    assert_eq!(chat["kind"], 3);
    assert!(chat["parentSpanId"].is_string());
    let tokens = chat["attributes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["key"] == "gen_ai.usage.input_tokens")
        .unwrap();
    assert_eq!(tokens["value"]["intValue"], "91");
    assert_eq!(
        pdh_otel::traces_url("http://localhost:4318/"),
        "http://localhost:4318/v1/traces"
    );
}
