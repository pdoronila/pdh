//! The transcript is folded from the log and survives remounts and resumes.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use pdh_kernel::{BoxError, Context, KernelBuilder, Manifest, Plugin, ServiceName};
use pdh_native::SessionStore;
use serde_json::{Value, json};
use tempfile::TempDir;

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap()
}

struct Probe(Manifest, Arc<Mutex<Option<Context>>>);
impl Plugin for Probe {
    fn manifest(&self) -> &Manifest {
        &self.0
    }
    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        *self.1.lock().unwrap() = Some(ctx.clone());
        Ok(())
    }
}

fn probe(slot: &Arc<Mutex<Option<Context>>>) -> Arc<dyn Plugin> {
    Arc::new(Probe(
        Manifest::new("probe", "1").requires(svc("session-store@1")),
        Arc::clone(slot),
    ))
}

async fn messages(slot: &Arc<Mutex<Option<Context>>>) -> Value {
    let ctx = slot.lock().unwrap().clone().unwrap();
    let store = ctx.inject(&svc("session-store@1")).unwrap().unwrap();
    store.call("messages", json!({})).await.unwrap()
}

fn expected() -> Value {
    json!([
        { "role": "user", "content": [{ "type": "text", "text": "fix it" }] },
        { "role": "assistant", "content": [
            { "type": "text", "text": "reading" },
            { "type": "tool_call", "call_id": "c1", "name": "fs.read", "input": { "path": "a" } },
        ] },
        { "role": "tool", "content": [{ "type": "tool_result", "call_id": "c1", "output": "hi", "is_error": false }] },
    ])
}

#[tokio::test(flavor = "multi_thread")]
async fn transcript_survives_remount_and_resume() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("log.jsonl");
    let kernel = KernelBuilder::new(&path).start().unwrap();
    let store = || Arc::new(SessionStore::new(kernel.clone(), path.clone())) as Arc<dyn Plugin>;
    kernel.mount(store()).await.unwrap();
    let slot = Arc::default();
    kernel.mount(probe(&slot)).await.unwrap();

    let ctx = slot.lock().unwrap().clone().unwrap();
    ctx.emit("session.user", json!({ "text": "fix it" }))
        .unwrap();
    // Seen immediately: no waiting for a handler task.
    assert_eq!(messages(&slot).await.as_array().unwrap().len(), 1);
    ctx.emit(
        "session.assistant",
        json!({ "text": "reading", "tool_calls": [{ "call_id": "c1", "name": "fs.read", "input": { "path": "a" } }] }),
    )
    .unwrap();
    ctx.emit(
        "session.tool_result",
        json!({ "call_id": "c1", "output": "hi", "is_error": false }),
    )
    .unwrap();
    assert_eq!(messages(&slot).await, expected());

    // Remount the store: it rebuilds from the log.
    kernel
        .replace(&"pdh.session-store".into(), store())
        .await
        .unwrap();
    kernel.settle().await.unwrap();
    assert_eq!(messages(&slot).await, expected());
    kernel.shutdown().await.unwrap();

    // A new process resuming the same log sees the same transcript.
    let kernel = KernelBuilder::new(&path).resume(true).start().unwrap();
    kernel
        .mount(Arc::new(SessionStore::new(kernel.clone(), path.clone())))
        .await
        .unwrap();
    let slot = Arc::default();
    kernel.mount(probe(&slot)).await.unwrap();
    assert_eq!(messages(&slot).await, expected());
    kernel.shutdown().await.unwrap();
}
