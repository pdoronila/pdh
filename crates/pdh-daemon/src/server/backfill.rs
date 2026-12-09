//! The compact attach backfill (ADR 0036): what a client needs to draw a
//! session, not every event it logged.
//!
//! A long session is mostly streaming: `model.chunk` per token batch,
//! `tool.call.output` per line, and `ui.view.updated` per re-render (each a
//! whole view tree, offloaded to a blob). Folded, those come to a few texts
//! and one tree per view. [`compact`] folds them on the daemon, so the
//! client's transcript ends up the same while the backfill shrinks by
//! orders of magnitude:
//!
//! - a run of consecutive `model.chunk` events becomes one (texts joined);
//! - a call's `tool.call.output` events become one, at the last one's place
//!   (each text ends in a newline, as the fold adds one);
//! - only each view's latest tree is kept: its last `ui.view.updated` with
//!   the `ui.view.patched` after it folded in (ADR 0042), sent as one
//!   `ui.view.updated` at the last patch's place;
//! - `model.request` payloads keep their blob references (clients read only
//!   the model name; `log.read` still returns everything hydrated).
//!
//! Merged events carry the seq of the last event they stand for, so seqs
//! stay increasing and `from_seq = last + 1` still continues the stream.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use pdh_log::{BlobStore, Event};
use serde_json::Value;

/// Folds `events` (in log order, not hydrated) for a client; see the module
/// docs. Hydrates what it keeps, except `model.request` payloads.
pub fn compact(events: Vec<Event>, log: &Path) -> Vec<Event> {
    let blobs = BlobStore::for_log(log);
    // Which ui.view.updated is the latest of its view, and where each
    // call's output ends.
    let mut last_view: HashMap<(String, String), usize> = HashMap::new();
    let mut last_output: HashMap<String, usize> = HashMap::new();
    for (i, e) in events.iter().enumerate() {
        match e.topic.as_str() {
            "ui.view.updated" | "ui.view.patched" => {
                last_view.insert(view_key(&e.payload), i);
            }
            "tool.call.output" => {
                if let Some(id) = e.payload["call_id"].as_str() {
                    last_output.insert(id.to_owned(), i);
                }
            }
            _ => {}
        }
    }
    let keep_views: HashSet<usize> = last_view.into_values().collect();
    // Each view's tree so far and the seq it is from, while folding.
    let mut trees: HashMap<(String, String), (pdh_protocol::view::Node, u64)> = HashMap::new();
    let mut outputs: HashMap<String, String> = HashMap::new();
    let mut out: Vec<Event> = Vec::with_capacity(events.len() / 4);
    for (i, mut e) in events.into_iter().enumerate() {
        match e.topic.as_str() {
            "ui.view.updated" => {
                hydrate(&mut e, &blobs);
                let key = view_key(&e.payload);
                trees.insert(
                    key,
                    (pdh_protocol::view::Node::parse(&e.payload["tree"]), e.seq),
                );
                if !keep_views.contains(&i) {
                    continue;
                }
                out.push(e);
                continue;
            }
            "ui.view.patched" => {
                hydrate(&mut e, &blobs);
                let key = view_key(&e.payload);
                let folded = match (
                    trees.remove(&key),
                    pdh_protocol::view_patch::ops_of(&e.payload),
                ) {
                    (Some((mut tree, seq)), Some(ops))
                        if e.payload["base"].as_u64() == Some(seq) =>
                    {
                        pdh_protocol::view_patch::apply(&mut tree, &ops)
                            .is_ok()
                            .then_some(tree)
                    }
                    _ => None,
                };
                if let Some(tree) = &folded {
                    trees.insert(key, (tree.clone(), e.seq));
                }
                if !keep_views.contains(&i) {
                    continue;
                }
                // The latest: the folded tree, whole. A patch that didn't
                // fold goes as it is (the client asks for the view again).
                if let Some(tree) = folded {
                    e.topic = "ui.view.updated".into();
                    let mut p = e.payload.clone();
                    if let Some(m) = p.as_object_mut() {
                        m.remove("base");
                        m.remove("ops");
                        m.insert(
                            "tree".into(),
                            serde_json::to_value(&tree).unwrap_or(Value::Null),
                        );
                    }
                    e.payload = p;
                }
                out.push(e);
                continue;
            }
            "tool.call.output" => {
                let Some(id) = e.payload["call_id"].as_str().map(str::to_owned) else {
                    out.push(e);
                    continue;
                };
                hydrate(&mut e, &blobs);
                let text = outputs.entry(id.clone()).or_default();
                if let Some(t) = e.payload["text"].as_str() {
                    text.push_str(t);
                    if !t.ends_with('\n') {
                        text.push('\n');
                    }
                }
                if last_output.get(&id) != Some(&i) {
                    continue;
                }
                e.payload["text"] = Value::String(outputs.remove(&id).unwrap_or_default());
                out.push(e);
                continue;
            }
            "model.chunk" => {
                hydrate(&mut e, &blobs);
                if let Some(prev) = out.last_mut()
                    && prev.topic == "model.chunk"
                {
                    for field in ["text", "thinking"] {
                        if let Some(more) = e.payload[field].as_str() {
                            let joined =
                                format!("{}{more}", prev.payload[field].as_str().unwrap_or(""));
                            prev.payload[field] = Value::String(joined);
                        }
                    }
                    prev.seq = e.seq;
                    prev.ts = e.ts;
                    continue;
                }
                out.push(e);
                continue;
            }
            "model.request" => {}
            _ => hydrate(&mut e, &blobs),
        }
        out.push(e);
    }
    out
}

fn view_key(payload: &Value) -> (String, String) {
    let s = |k: &str| payload[k].as_str().unwrap_or_default().to_owned();
    (s("plugin"), s("view"))
}

fn hydrate(event: &mut Event, blobs: &BlobStore) {
    if let Err(error) = pdh_log::hydrate(&mut event.payload, blobs) {
        tracing::warn!(seq = event.seq, %error, "blob missing");
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use pdh_client::Transcript;
    use pdh_log::{PluginRef, SessionId};
    use serde_json::json;

    fn events(raw: &[(&str, Value)]) -> Vec<Event> {
        let session = SessionId::new();
        raw.iter()
            .enumerate()
            .map(|(i, (topic, payload))| Event {
                seq: i as u64,
                ts: chrono::Utc::now(),
                session,
                topic: (*topic).to_owned(),
                source: PluginRef::new("t", "0"),
                scope: pdh_log::ScopeId(0),
                cause: None,
                span: None,
                payload: payload.clone(),
                prev_hash: Default::default(),
            })
            .collect()
    }

    fn sample() -> Vec<Event> {
        let view = |n: u64| json!({"plugin": "p", "view": "v", "region": "right", "tree": {"type": "text", "text": format!("tree {n}")}});
        events(&[
            (
                "session.started",
                json!({"profile": "p", "workspace": "/w"}),
            ),
            ("ui.view.updated", view(1)),
            ("session.user", json!({"text": "hi"})),
            ("model.request", json!({"model": "m"})),
            ("model.chunk", json!({"thinking": "hm"})),
            ("model.chunk", json!({"text": "Hel"})),
            ("model.chunk", json!({"text": "lo", "thinking": "!"})),
            ("ui.view.updated", view(2)),
            (
                "tool.call.requested",
                json!({"call_id": "a", "name": "shell.exec", "input": {}}),
            ),
            (
                "tool.call.requested",
                json!({"call_id": "b", "name": "shell.exec", "input": {}}),
            ),
            ("tool.call.started", json!({"call_id": "a"})),
            ("tool.call.started", json!({"call_id": "b"})),
            ("tool.call.output", json!({"call_id": "a", "text": "one"})),
            ("tool.call.output", json!({"call_id": "b", "text": "x\n"})),
            ("tool.call.output", json!({"call_id": "a", "text": "two\n"})),
            (
                "tool.call.finished",
                json!({"call_id": "a", "status": "ok", "output": "done"}),
            ),
            ("tool.call.output", json!({"call_id": "b", "text": "y"})),
            (
                "tool.call.finished",
                json!({"call_id": "b", "status": "ok", "output": "done"}),
            ),
            ("model.request", json!({"model": "m"})),
            ("model.chunk", json!({"text": "Bye"})),
            ("session.assistant", json!({"text": "Bye"})),
            ("ui.view.updated", view(3)),
            ("turn.finished", json!({})),
        ])
    }

    #[test]
    fn the_folded_transcript_is_the_same() {
        let raw = sample();
        let compacted = compact(raw.clone(), Path::new("/nonexistent/session.jsonl"));
        assert!(compacted.len() < raw.len());
        assert_eq!(
            Transcript::from_events(&compacted),
            Transcript::from_events(&raw)
        );
    }

    /// ADR 0042: patches fold into the latest tree, the same a full
    /// render gives, as one `ui.view.updated` at the last patch's seq.
    #[test]
    fn view_patches_fold_into_the_same_tree() {
        use pdh_protocol::view::Node;
        use pdh_protocol::view_patch::diff;
        let tree = |n: usize| {
            let rows: Vec<Value> = (0..n)
                .map(|i| json!({ "type": "entry", "id": format!("r{i}"), "tag": "T", "text": format!("row {i}") }))
                .collect();
            json!({ "type": "panel", "children": [
                { "type": "text", "id": "sum", "text": format!("{n} rows") },
                { "type": "scroll", "id": "steps", "children": rows }] })
        };
        let ops = |a: usize, b: usize| {
            serde_json::to_value(diff(&Node::parse(&tree(a)), &Node::parse(&tree(b))).unwrap())
                .unwrap()
        };
        let raw = events(&[
            (
                "session.started",
                json!({"profile": "p", "workspace": "/w"}),
            ),
            (
                "ui.view.updated",
                json!({"plugin": "p", "view": "v", "region": "main", "title": "T", "tree": tree(2)}),
            ),
            (
                "ui.view.patched",
                json!({"plugin": "p", "view": "v", "region": "main", "title": "T", "base": 1, "ops": ops(2, 3)}),
            ),
            ("session.user", json!({"text": "hi"})),
            (
                "ui.view.patched",
                json!({"plugin": "p", "view": "v", "region": "main", "title": "T", "base": 2, "ops": ops(3, 5)}),
            ),
        ]);
        let compacted = compact(raw.clone(), Path::new("/nonexistent/session.jsonl"));
        let views: Vec<&Event> = compacted
            .iter()
            .filter(|e| e.topic.starts_with("ui.view."))
            .collect();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].topic, "ui.view.updated");
        assert_eq!(views[0].seq, 4);
        assert_eq!(
            Node::parse(&views[0].payload["tree"]),
            Node::parse(&tree(5))
        );
        assert_eq!(views[0].payload["title"], "T");
        // A client folding the raw events gets the same.
        assert_eq!(
            Transcript::from_events(&compacted),
            Transcript::from_events(&raw)
        );
    }

    #[test]
    fn streams_merge_and_only_the_latest_view_stays() {
        let compacted = compact(sample(), Path::new("/nonexistent/session.jsonl"));
        let topics = |t: &str| compacted.iter().filter(|e| e.topic == t).count();
        assert_eq!(topics("ui.view.updated"), 1);
        assert_eq!(topics("tool.call.output"), 2);
        // Two runs of chunks: one per model request.
        assert_eq!(topics("model.chunk"), 2);
        let a = compacted
            .iter()
            .find(|e| e.topic == "tool.call.output" && e.payload["call_id"] == "a")
            .unwrap();
        assert_eq!(a.payload["text"], "one\ntwo\n");
        assert_eq!(a.seq, 14);
        // Seqs still increase, so a client continues from the last one.
        assert!(compacted.windows(2).all(|w| w[0].seq < w[1].seq));
        assert_eq!(compacted.last().unwrap().seq, 22);
    }
}
