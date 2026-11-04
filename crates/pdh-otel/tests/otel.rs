//! Span mapping, offline OTLP export and the live exporter plugin.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use opentelemetry::Value as OtelValue;
use opentelemetry::trace::SpanId;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use pdh_kernel::{Event, KernelBuilder};
use prost::Message;
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn fixture() -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/sessions/phase3-mock/session.jsonl");
    let log = dir.path().join("session.jsonl");
    std::fs::copy(src, &log).unwrap();
    (dir, log)
}

fn attr<'a>(span: &'a opentelemetry_sdk::trace::SpanData, key: &str) -> Option<&'a OtelValue> {
    span.attributes
        .iter()
        .find(|kv| kv.key.as_str() == key)
        .map(|kv| &kv.value)
}

#[test]
fn phase3_session_maps_to_a_genai_span_tree() {
    let (_dir, log) = fixture();
    let events: Vec<Event> = pdh_log::Reader::open(&log)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let spans = pdh_otel::spans(&events);
    let by_id: HashMap<SpanId, &opentelemetry_sdk::trace::SpanData> = spans
        .iter()
        .map(|s| (s.span_context.span_id(), s))
        .collect();
    assert_eq!(by_id.len(), spans.len(), "span ids are unique");
    let trace = spans[0].span_context.trace_id();
    assert!(spans.iter().all(|s| s.span_context.trace_id() == trace));

    let names: Vec<&str> = spans.iter().map(|s| s.name.as_ref()).collect();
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
    assert_eq!(root.parent_span_id, SpanId::INVALID);
    let turn = spans.iter().find(|s| s.name == "invoke_agent pdh").unwrap();
    assert_eq!(turn.parent_span_id, root.span_context.span_id());
    assert_eq!(
        attr(turn, "gen_ai.operation.name").unwrap().as_str(),
        "invoke_agent"
    );
    for child in spans
        .iter()
        .filter(|s| s.name.starts_with("chat") || s.name.starts_with("execute_tool"))
    {
        assert_eq!(
            child.parent_span_id,
            turn.span_context.span_id(),
            "{} is inside the turn",
            child.name
        );
        assert!(child.start_time >= turn.start_time && child.end_time <= turn.end_time);
    }

    let chat = spans.iter().find(|s| s.name.starts_with("chat")).unwrap();
    assert_eq!(
        attr(chat, "gen_ai.operation.name").unwrap().as_str(),
        "chat"
    );
    assert_eq!(
        attr(chat, "gen_ai.provider.name").unwrap().as_str(),
        "pdh.model.mock"
    );
    assert_eq!(
        attr(chat, "gen_ai.usage.input_tokens"),
        Some(&OtelValue::I64(91))
    );
    assert!(attr(chat, "gen_ai.response.finish_reasons").is_some());

    let shell = spans
        .iter()
        .find(|s| s.name == "execute_tool shell.exec")
        .unwrap();
    assert_eq!(
        attr(shell, "gen_ai.tool.name").unwrap().as_str(),
        "shell.exec"
    );
    assert_eq!(
        attr(shell, "gen_ai.tool.call.id").unwrap().as_str(),
        "mock-2-0"
    );
    assert_eq!(attr(shell, "pdh.tool.status").unwrap().as_str(), "ok");
    let marks: Vec<&str> = shell
        .events
        .events
        .iter()
        .map(|e| e.name.as_ref())
        .collect();
    assert_eq!(
        marks,
        ["policy: ask", "approval requested", "approved", "started"]
    );

    // Deterministic: mapping twice gives the same ids.
    let again = pdh_otel::spans(&events);
    assert_eq!(
        spans
            .iter()
            .map(|s| s.span_context.span_id())
            .collect::<Vec<_>>(),
        again
            .iter()
            .map(|s| s.span_context.span_id())
            .collect::<Vec<_>>()
    );
}

/// A local OTLP/HTTP receiver that decodes and keeps every export.
async fn receiver() -> (String, Arc<Mutex<Vec<ExportTraceServiceRequest>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let got: Arc<Mutex<Vec<ExportTraceServiceRequest>>> = Arc::default();
    let keep = Arc::clone(&got);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let keep = Arc::clone(&keep);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 16384];
                loop {
                    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map_or(0, |v| v.trim().parse().unwrap());
                    while buf.len() < end + 4 + len {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body: Vec<u8> = buf.drain(..end + 4 + len).skip(end + 4).collect();
                    assert!(head.starts_with("post /v1/traces"), "{head}");
                    keep.lock()
                        .unwrap()
                        .push(ExportTraceServiceRequest::decode(body.as_slice()).unwrap());
                    let reply = "HTTP/1.1 200 OK\r\ncontent-type: application/x-protobuf\r\ncontent-length: 0\r\n\r\n";
                    if socket.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, got)
}

fn span_names(requests: &[ExportTraceServiceRequest]) -> Vec<String> {
    requests
        .iter()
        .flat_map(|r| &r.resource_spans)
        .flat_map(|rs| &rs.scope_spans)
        .flat_map(|ss| &ss.spans)
        .map(|s| s.name.clone())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn export_log_sends_otlp_protobuf() {
    let (_dir, log) = fixture();
    let (url, got) = receiver().await;
    let summary = pdh_otel::export_log(&log, &url).await.unwrap();
    assert_eq!(summary.spans, 9);
    let requests = got.lock().unwrap().clone();
    let names = span_names(&requests);
    assert_eq!(names.len(), 9);
    assert!(names.contains(&"execute_tool shell.exec".to_owned()));
    let resource = requests[0].resource_spans[0].resource.as_ref().unwrap();
    let service = resource
        .attributes
        .iter()
        .find(|kv| kv.key == "service.name")
        .unwrap();
    assert!(format!("{:?}", service.value).contains("pdh"));
}

#[tokio::test(flavor = "multi_thread")]
async fn live_exporter_can_be_unloaded_without_touching_the_log() {
    let (url, got) = receiver().await;
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("session.jsonl");
    let kernel = KernelBuilder::new(&log).start().unwrap();
    kernel
        .mount(Arc::new(pdh_otel::OtelExporter::new(url)))
        .await
        .unwrap();

    kernel
        .emit("session.user", json!({ "text": "hi" }))
        .unwrap();
    kernel
        .emit("session.turn.finished", json!({ "steps": 1 }))
        .unwrap();
    for _ in 0..50 {
        if !got.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(span_names(&got.lock().unwrap()).contains(&"invoke_agent pdh".to_owned()));

    kernel.unmount(&"pdh.otel-exporter".into()).await.unwrap();
    kernel
        .emit("session.user", json!({ "text": "after" }))
        .unwrap();
    kernel
        .emit("session.turn.finished", json!({ "steps": 1 }))
        .unwrap();
    kernel.shutdown().await.unwrap();

    let report = pdh_log::verify(&log).unwrap();
    let topics: Vec<String> = pdh_log::Reader::open(&log)
        .unwrap()
        .map(|e| e.unwrap().topic)
        .collect();
    assert_eq!(
        topics.iter().filter(|t| t.starts_with("session.")).count(),
        4,
        "nothing lost after unloading"
    );
    assert!(report.count >= 6);
}
