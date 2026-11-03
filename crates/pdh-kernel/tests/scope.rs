#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Trail, harness, plugin, topics};
use pdh_kernel::{Context, KernelError, Manifest, ScopeState};
use serde_json::json;
use tokio::time::Instant;

#[tokio::test(start_paused = true)]
async fn disposers_run_in_reverse_and_panics_are_skipped() {
    let h = harness();
    let trail = Trail::default();
    let t = trail.clone();
    let p = plugin(Manifest::new("p", "1"), move |ctx| {
        let (t1, t3) = (t.clone(), t.clone());
        ctx.on_dispose(move || t1.push("first"))?;
        ctx.on_dispose(|| panic!("bad disposer"))?;
        ctx.on_dispose(move || t3.push("third"))?;
        Ok(())
    });
    h.kernel.mount(p).await.unwrap();
    h.kernel.unmount(&"p".into()).await.unwrap();
    assert_eq!(trail.take(), ["third", "first"]);
    let panicked = topics(&h.log(), "disposer.panicked");
    assert_eq!(panicked.len(), 1);
    assert_eq!(panicked[0].payload["message"], "bad disposer");
}

#[tokio::test(start_paused = true)]
async fn cooperative_tasks_finish_within_grace() {
    let h = harness();
    let trail = Trail::default();
    let t = trail.clone();
    let p = plugin(Manifest::new("p", "1"), move |ctx| {
        let token = ctx.cancel_token();
        let t = t.clone();
        ctx.spawn(async move {
            token.cancelled().await;
            t.push("task saw cancel");
        })?;
        Ok(())
    });
    h.kernel.mount(p).await.unwrap();
    let start = Instant::now();
    h.kernel.unmount(&"p".into()).await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(trail.take(), ["task saw cancel"]);
    assert!(topics(&h.log(), "scope.dispose.timeout").is_empty());
}

#[tokio::test(start_paused = true)]
async fn stubborn_tasks_are_aborted_after_grace() {
    let h = harness();
    let p = plugin(Manifest::new("p", "1"), |ctx| {
        ctx.spawn(async {
            loop {
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        })?;
        Ok(())
    });
    h.kernel.mount(p).await.unwrap();
    let start = Instant::now();
    h.kernel.unmount(&"p".into()).await.unwrap();
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(3),
        "{elapsed:?}"
    );
    let timeouts = topics(&h.log(), "scope.dispose.timeout");
    assert_eq!(timeouts.len(), 1);
    assert_eq!(timeouts[0].payload["aborted"], 1);
}

#[tokio::test(start_paused = true)]
async fn child_scopes_dispose_before_their_parent() {
    let h = harness();
    let trail = Trail::default();
    let t = trail.clone();
    let p = plugin(Manifest::new("p", "1"), move |ctx| {
        let (tp, tc, tg) = (t.clone(), t.clone(), t.clone());
        ctx.on_dispose(move || tp.push("parent"))?;
        let child = ctx.child("child")?;
        child.on_dispose(move || tc.push("child"))?;
        let grandchild = child.child("grandchild")?;
        grandchild.on_dispose(move || tg.push("grandchild"))?;
        Ok(())
    });
    h.kernel.mount(p).await.unwrap();
    h.kernel.unmount(&"p".into()).await.unwrap();
    assert_eq!(trail.take(), ["grandchild", "child", "parent"]);
}

#[tokio::test(start_paused = true)]
async fn child_context_can_be_disposed_early() {
    let h = harness();
    let trail = Trail::default();
    let slot: Arc<Mutex<Option<Context>>> = Arc::default();
    let (t, s) = (trail.clone(), slot.clone());
    let p = plugin(Manifest::new("p", "1"), move |ctx| {
        let (tp, tc) = (t.clone(), t.clone());
        ctx.on_dispose(move || tp.push("parent"))?;
        let child = ctx.child("child")?;
        child.on_dispose(move || tc.push("child"))?;
        *s.lock().unwrap() = Some(child);
        Ok(())
    });
    h.kernel.mount(p).await.unwrap();
    let child = slot.lock().unwrap().take().unwrap();
    child.clone().dispose().await.unwrap();
    assert_eq!(trail.take(), ["child"]);
    assert_eq!(child.scope_state(), ScopeState::Disposed);
    assert!(matches!(
        child.on_dispose(|| {}),
        Err(KernelError::ScopeClosed(_))
    ));

    h.kernel.unmount(&"p".into()).await.unwrap();
    assert_eq!(trail.take(), ["parent"]);
}

#[tokio::test(start_paused = true)]
async fn root_context_is_closed_after_unmount() {
    let h = harness();
    let slot: Arc<Mutex<Option<Context>>> = Arc::default();
    let s = slot.clone();
    let p = plugin(Manifest::new("p", "1"), move |ctx| {
        *s.lock().unwrap() = Some(ctx.clone());
        Ok(())
    });
    h.kernel.mount(p).await.unwrap();
    let ctx = slot.lock().unwrap().take().unwrap();
    ctx.emit("p.hello", json!(1)).unwrap();
    h.kernel.unmount(&"p".into()).await.unwrap();
    assert!(matches!(
        ctx.emit("p.late", json!(2)),
        Err(KernelError::ScopeClosed(_))
    ));
    assert!(matches!(
        ctx.spawn(async {}),
        Err(KernelError::ScopeClosed(_))
    ));
    assert!(matches!(
        ctx.clone().dispose().await,
        Err(KernelError::RootDispose)
    ));
}
