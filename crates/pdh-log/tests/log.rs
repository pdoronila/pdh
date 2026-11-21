#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};

use pdh_log::{
    ChainHash, Event, EventDraft, JsonlSink, LogError, PluginRef, Reader, ScopeId, SessionId,
    SpanId, event_hash, verify, verify_with_head,
};
use proptest::prelude::*;
use serde_json::{Value, json};
use tempfile::TempDir;

fn draft(i: u64) -> EventDraft {
    EventDraft::new(
        "test.event",
        PluginRef::new("pdh.test", "0.1.0").with_artifact_hash([7; 32]),
        ScopeId(1),
        json!({ "i": i, "nested": { "b": [1, 2, 3], "a": "x" } }),
    )
}

/// Writes `n` events to a fresh log and returns (dir guard, path, events, head).
fn write_log(n: u64) -> (TempDir, PathBuf, Vec<Event>, ChainHash) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("session.jsonl");
    let mut sink = JsonlSink::create(&path, SessionId::new()).unwrap();
    let events = (0..n)
        .map(|i| {
            let d = draft(i);
            let d = if i > 0 { d.with_cause(i - 1) } else { d };
            sink.append(d.with_span(SpanId(i))).unwrap()
        })
        .collect();
    sink.flush().unwrap();
    let head = sink.head();
    (dir, path, events, head)
}

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn write_lines(path: &Path, lines: &[String]) {
    fs::write(path, lines.join("\n") + "\n").unwrap();
}

/// Replaces the payload of line `idx` with `payload`, keeping everything else.
fn tamper_payload(path: &Path, idx: usize, payload: Value) {
    let mut ls = lines(path);
    let mut v: Value = serde_json::from_str(&ls[idx]).unwrap();
    v["payload"] = payload;
    ls[idx] = serde_json::to_string(&v).unwrap();
    write_lines(path, &ls);
}

#[test]
fn round_trip() {
    let (_dir, path, written, _) = write_log(5);
    let read: Vec<Event> = Reader::open(&path).unwrap().map(Result::unwrap).collect();
    assert_eq!(read, written);
    assert_eq!(read[0].prev_hash, [0; 32]);
    assert_eq!(read[3].cause, Some(2));
    assert_eq!(read[0].source.artifact_hash, Some([7; 32]));
}

#[test]
fn chain_verifies_and_links() {
    let (_dir, path, events, head) = write_log(6);
    for pair in events.windows(2) {
        assert_eq!(pair[1].prev_hash, event_hash(&pair[0]).unwrap().0);
    }
    let report = verify(&path).unwrap();
    assert_eq!(report.count, 6);
    assert_eq!(report.head, head);
    assert_eq!(report.session, Some(events[0].session));
    verify_with_head(&path, head).unwrap();
}

#[test]
fn empty_log_verifies() {
    let (_dir, path, _, head) = write_log(0);
    assert_eq!(head, ChainHash::GENESIS);
    let report = verify(&path).unwrap();
    assert_eq!(report.count, 0);
    assert_eq!(report.session, None);
    assert!(matches!(JsonlSink::open(&path), Err(LogError::Empty)));
}

#[test]
fn tampered_line_reports_its_seq() {
    let (_dir, path, _, _) = write_log(6);
    tamper_payload(&path, 3, json!({ "i": 999 }));
    let err = verify(&path).unwrap_err();
    assert!(matches!(err, LogError::ChainBroken { seq: 3 }), "{err:?}");
}

#[test]
fn tampered_first_line_reports_seq_zero() {
    let (_dir, path, _, _) = write_log(3);
    tamper_payload(&path, 0, json!(null));
    let err = verify(&path).unwrap_err();
    assert!(matches!(err, LogError::ChainBroken { seq: 0 }), "{err:?}");
}

#[test]
fn tampered_metadata_is_detected() {
    let (_dir, path, _, _) = write_log(4);
    let mut ls = lines(&path);
    ls[1] = ls[1].replace("test.event", "evil.event");
    write_lines(&path, &ls);
    let err = verify(&path).unwrap_err();
    assert!(matches!(err, LogError::ChainBroken { seq: 1 }), "{err:?}");
}

#[test]
fn tampered_last_line_needs_head() {
    let (_dir, path, _, head) = write_log(6);
    tamper_payload(&path, 5, json!("edited"));
    verify(&path).unwrap();
    let err = verify_with_head(&path, head).unwrap_err();
    assert!(
        matches!(err, LogError::HeadMismatch { last_seq: Some(5) }),
        "{err:?}"
    );
}

#[test]
fn truncated_tail_needs_head() {
    let (_dir, path, _, head) = write_log(4);
    let ls = lines(&path);
    write_lines(&path, &ls[..3]);
    let err = verify_with_head(&path, head).unwrap_err();
    assert!(
        matches!(err, LogError::HeadMismatch { last_seq: Some(2) }),
        "{err:?}"
    );
}

#[test]
fn injected_field_is_rejected() {
    let (_dir, path, _, _) = write_log(3);
    let mut ls = lines(&path);
    let mut v: Value = serde_json::from_str(&ls[1]).unwrap();
    v["extra"] = json!(true);
    ls[1] = serde_json::to_string(&v).unwrap();
    write_lines(&path, &ls);
    let err = verify(&path).unwrap_err();
    assert!(matches!(err, LogError::Parse { line: 2, .. }), "{err:?}");
}

#[test]
fn missing_line_is_a_gap() {
    let (_dir, path, _, _) = write_log(5);
    let mut ls = lines(&path);
    ls.remove(2);
    write_lines(&path, &ls);
    let err = verify(&path).unwrap_err();
    assert!(
        matches!(
            err,
            LogError::Gap {
                expected: 2,
                found: 3
            }
        ),
        "{err:?}"
    );
}

#[test]
fn duplicated_line_is_a_gap() {
    let (_dir, path, _, _) = write_log(4);
    let mut ls = lines(&path);
    ls.insert(2, ls[1].clone());
    write_lines(&path, &ls);
    let err = verify(&path).unwrap_err();
    assert!(
        matches!(
            err,
            LogError::Gap {
                expected: 2,
                found: 1
            }
        ),
        "{err:?}"
    );
}

#[test]
fn foreign_session_line_is_rejected() {
    let (_dir, path, _, _) = write_log(3);
    let (_dir2, other, _, _) = write_log(3);
    let mut ls = lines(&path);
    ls[2] = lines(&other)[2].clone();
    write_lines(&path, &ls);
    let err = verify(&path).unwrap_err();
    assert!(
        matches!(err, LogError::SessionMismatch { seq: 2, .. }),
        "{err:?}"
    );
}

#[test]
fn verifying_reader_stops_after_first_error() {
    let (_dir, path, _, _) = write_log(6);
    tamper_payload(&path, 2, json!(0));
    let results: Vec<_> = Reader::open(&path).unwrap().verifying().collect();
    // seq 0..=3 parse; the break is found while checking seq 3.
    assert_eq!(results.len(), 4);
    assert!(results[..3].iter().all(Result::is_ok));
    assert!(matches!(results[3], Err(LogError::ChainBroken { seq: 2 })));
}

#[test]
fn reopen_resumes_chain() {
    let (_dir, path, events, head) = write_log(3);
    let mut sink = JsonlSink::open(&path).unwrap();
    assert_eq!(sink.next_seq(), 3);
    assert_eq!(sink.head(), head);
    assert_eq!(sink.session(), events[0].session);
    let e = sink.append(draft(3)).unwrap();
    assert_eq!(e.seq, 3);
    assert_eq!(e.prev_hash, head.0);
    sink.flush().unwrap();
    let report = verify_with_head(&path, sink.head()).unwrap();
    assert_eq!(report.count, 4);
}

#[test]
fn a_second_writer_waits_for_the_first_and_continues_its_chain() {
    let (_dir, path, _, _) = write_log(2);
    let mut first = JsonlSink::open(&path).unwrap();
    let busy = JsonlSink::open_waiting(&path, std::time::Duration::from_millis(100));
    assert!(
        matches!(busy, Err(LogError::Busy { .. })),
        "{:?}",
        busy.err()
    );

    // The first writer's last events (a daemon still shutting down) land
    // before the second reads the head, so seqs never clash.
    let waiter = {
        let path = path.clone();
        std::thread::spawn(move || JsonlSink::open(&path).unwrap())
    };
    std::thread::sleep(std::time::Duration::from_millis(200));
    first.append(draft(2)).unwrap();
    first.append(draft(3)).unwrap();
    drop(first);
    let mut second = waiter.join().unwrap();
    assert_eq!(second.next_seq(), 4);
    assert_eq!(second.append(draft(4)).unwrap().seq, 4);
    second.flush().unwrap();
    assert_eq!(verify(&path).unwrap().count, 5);
}

#[test]
fn a_closed_sink_lets_go_and_refuses_appends() {
    let (_dir, path, _, _) = write_log(1);
    let mut first = JsonlSink::open(&path).unwrap();
    first.append(draft(1)).unwrap();
    first.close().unwrap();
    first.close().unwrap();
    assert!(matches!(first.append(draft(9)), Err(LogError::Closed)));
    // Still alive, yet another writer gets the log at once.
    let second = JsonlSink::open_waiting(&path, std::time::Duration::ZERO).unwrap();
    assert_eq!(second.next_seq(), 2);
}

#[test]
fn create_refuses_existing_file() {
    let (_dir, path, _, _) = write_log(1);
    assert!(matches!(
        JsonlSink::create(&path, SessionId::new()),
        Err(LogError::Io(_))
    ));
}

#[test]
fn canonical_json_ignores_key_order() {
    let (_dir, _path, events, _) = write_log(1);
    let mut a = events[0].clone();
    let mut b = events[0].clone();
    a.payload = serde_json::from_str(r#"{"z":1,"a":{"y":2,"b":3}}"#).unwrap();
    b.payload = serde_json::from_str(r#"{"a":{"b":3,"y":2},"z":1}"#).unwrap();
    assert_eq!(event_hash(&a).unwrap(), event_hash(&b).unwrap());
}

fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        (-1e12f64..1e12).prop_map(Value::from),
        ".{0,12}".prop_map(Value::from),
    ];
    leaf.prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::btree_map(".{0,6}", inner, 0..4)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

proptest! {
    #[test]
    fn arbitrary_payloads_round_trip_and_verify(payloads in prop::collection::vec(json_value(), 1..8)) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("p.jsonl");
        let mut sink = JsonlSink::create(&path, SessionId::new()).unwrap();
        let written: Vec<Event> = payloads
            .into_iter()
            .map(|p| sink.append(EventDraft::new("p", PluginRef::new("p", "1"), ScopeId(0), p)).unwrap())
            .collect();
        sink.flush().unwrap();
        let read: Vec<Event> = Reader::open(&path).unwrap().map(Result::unwrap).collect();
        prop_assert_eq!(&read, &written);
        prop_assert_eq!(verify_with_head(&path, sink.head()).unwrap().count, written.len() as u64);
    }

    #[test]
    fn any_tampered_non_final_line_is_blamed(n in 2u64..10, pick in any::<prop::sample::Index>()) {
        let (_dir, path, _, _) = write_log(n);
        let idx = pick.index(n as usize - 1);
        tamper_payload(&path, idx, json!({ "tampered": idx }));
        let err = verify(&path).unwrap_err();
        prop_assert!(matches!(err, LogError::ChainBroken { seq } if seq == idx as u64), "{:?}", err);
    }
}
