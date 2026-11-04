#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use pdh_index::{Filter, Index, index_path};
use pdh_log::{EventDraft, JsonlSink, PluginRef, ScopeId, SessionId};
use serde_json::json;
use tempfile::TempDir;

fn phase3_fixture(dir: &Path) -> PathBuf {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/sessions/phase3-mock/session.jsonl");
    let path = dir.join("session.jsonl");
    std::fs::copy(src, &path).unwrap();
    path
}

#[test]
fn indexes_a_phase3_session_and_filters() {
    let dir = TempDir::new().unwrap();
    let log = phase3_fixture(dir.path());
    let index = Index::open(&log).unwrap();
    assert_eq!(index.count().unwrap(), pdh_log::verify(&log).unwrap().count);

    let finished = index
        .list(&Filter {
            topic: Some("tool.call.finished".into()),
            ..Filter::default()
        })
        .unwrap();
    assert_eq!(finished.len(), 3);
    let shell = finished[2].call_id.clone().unwrap();
    let lifecycle = index
        .list(&Filter {
            call_id: Some(shell),
            topic: Some("tool.call.*".into()),
            ..Filter::default()
        })
        .unwrap();
    let topics: Vec<_> = lifecycle.iter().map(|r| r.topic.as_str()).collect();
    assert_eq!(topics.first(), Some(&"tool.call.requested"));
    assert!(topics.contains(&"tool.call.approval.requested"));
    assert_eq!(topics.last(), Some(&"tool.call.finished"));

    let registry = index
        .list(&Filter {
            plugin: Some("pdh.tool-registry".into()),
            limit: Some(2),
            ..Filter::default()
        })
        .unwrap();
    assert_eq!(registry.len(), 2);
    assert!(registry.iter().all(|r| r.source == "pdh.tool-registry"));

    let hits = index.search("PASS", 10).unwrap();
    assert!(
        hits.iter().any(|r| r.topic == "tool.call.output"),
        "{hits:?}"
    );
}

#[test]
fn updates_incrementally_and_rebuilds_when_stale() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("session.jsonl");
    let mut sink = JsonlSink::create(&log, SessionId::new()).unwrap();
    let emit = |sink: &mut JsonlSink, i: u64| {
        let draft = EventDraft::new(
            "test.event",
            PluginRef::new("p", "1"),
            ScopeId(0),
            json!({ "call_id": format!("c{i}"), "text": format!("needle{i}") }),
        );
        sink.append(draft).unwrap();
    };
    for i in 0..3 {
        emit(&mut sink, i);
    }
    sink.flush().unwrap();
    let mut index = Index::open(&log).unwrap();
    assert_eq!(index.count().unwrap(), 3);
    for i in 3..5 {
        emit(&mut sink, i);
    }
    sink.flush().unwrap();
    assert_eq!(index.update().unwrap(), 2, "only the new events");
    assert_eq!(index.search("needle4", 5).unwrap()[0].seq, 4);
    drop(index);

    // Deleting the index loses nothing.
    std::fs::remove_file(index_path(&log)).unwrap();
    let index = Index::open(&log).unwrap();
    assert_eq!(index.count().unwrap(), 5);
    drop(index);

    // A different log at the same path triggers a rebuild.
    std::fs::remove_file(&log).unwrap();
    let mut sink = JsonlSink::create(&log, SessionId::new()).unwrap();
    emit(&mut sink, 9);
    sink.flush().unwrap();
    let index = Index::open(&log).unwrap();
    assert_eq!(index.count().unwrap(), 1);
    assert_eq!(
        index.list(&Filter::default()).unwrap()[0]
            .call_id
            .as_deref(),
        Some("c9")
    );
}
