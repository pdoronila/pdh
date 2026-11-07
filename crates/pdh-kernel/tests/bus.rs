#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::time::Duration;

use common::{Trail, harness, plugin, topics};
use pdh_kernel::{KernelError, Manifest};
use serde_json::json;

#[tokio::test(start_paused = true)]
async fn handlers_receive_matching_events() {
    let h = harness();
    let trail = Trail::default();
    let t = trail.clone();
    let p = plugin(Manifest::new("p", "1"), move |ctx| {
        let t = t.clone();
        ctx.on("test.*", move |event| {
            let t = t.clone();
            async move { t.push(event.topic.clone()) }
        })?;
        Ok(())
    });
    h.kernel.mount(p).await.unwrap();
    for topic in ["test.a", "other.b", "test.c.d", "testing"] {
        h.kernel.emit(topic, json!(null)).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(trail.take(), ["test.a", "test.c.d"]);

    // After unmount the handler is gone.
    h.kernel.unmount(&"p".into()).await.unwrap();
    h.kernel.emit("test.e", json!(null)).unwrap();
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(trail.take().is_empty());
}

#[tokio::test(start_paused = true)]
async fn invalid_topics_and_patterns_are_rejected() {
    let h = harness();
    for bad in ["", "a..b", "a.*.b", "a*", ".a"] {
        assert!(
            matches!(
                h.kernel.subscribe(bad, 1),
                Err(KernelError::InvalidPattern(_))
            ),
            "{bad}"
        );
    }
    for bad in ["", "a.*", "a b"] {
        assert!(
            matches!(
                h.kernel.emit(bad, json!(null)),
                Err(KernelError::InvalidTopic(_))
            ),
            "{bad}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn slow_subscriber_lags_without_blocking() {
    let h = harness();
    let mut slow = h.kernel.subscribe("test.*", 2).unwrap();
    let mut lag = h.kernel.subscribe("bus.lagged", 16).unwrap();

    for i in 0..5 {
        h.kernel.emit("test.burst", json!(i)).unwrap(); // never blocks
    }
    assert_eq!(slow.try_recv().unwrap().payload, json!(0));
    assert_eq!(slow.try_recv().unwrap().payload, json!(1));
    assert!(slow.try_recv().is_none());
    assert!(
        lag.try_recv().is_none(),
        "reported once the subscriber catches up"
    );

    h.kernel.emit("test.after", json!(5)).unwrap();
    assert_eq!(slow.try_recv().unwrap().topic, "test.after");
    let notice = lag.try_recv().unwrap();
    assert_eq!(notice.payload["dropped"], 3);
    assert_eq!(notice.payload["pattern"], "test.*");
}

#[tokio::test(start_paused = true)]
async fn dropped_subscriber_reports_its_lag() {
    let h = harness();
    let slow = h.kernel.subscribe("test.*", 1).unwrap();
    let mut lag = h.kernel.subscribe("bus.lagged", 16).unwrap();
    h.kernel.emit("test.a", json!(0)).unwrap();
    h.kernel.emit("test.b", json!(1)).unwrap();
    drop(slow);
    h.kernel.emit("test.c", json!(2)).unwrap();
    assert_eq!(lag.try_recv().unwrap().payload["dropped"], 1);
}

#[tokio::test(start_paused = true)]
async fn events_are_logged_with_source_scope_and_cause() {
    let h = harness();
    let p = plugin(Manifest::new("p", "0.3"), |ctx| {
        let first = ctx.emit("p.first", json!({ "n": 1 }))?;
        ctx.emit_caused("p.second", json!({ "n": 2 }), first)?;
        Ok(())
    });
    h.kernel.mount(p).await.unwrap();
    let events = topics(&h.log(), "p.");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].source.id, "p");
    assert_eq!(events[0].source.version, "0.3");
    assert_ne!(events[0].scope.0, 0);
    assert_eq!(events[1].cause, Some(events[0].seq));
    pdh_log::verify(&h.path).unwrap();
}

#[tokio::test(start_paused = true)]
async fn head_seq_tracks_emits() {
    let h = harness();
    let before = h.kernel.head_seq();
    for i in 0..3 {
        let seq = h.kernel.emit("test.x", json!({})).unwrap();
        assert!(before.is_none_or(|b| seq > b), "{i}");
        assert_eq!(h.kernel.head_seq(), Some(seq));
    }
}

#[tokio::test(start_paused = true)]
async fn head_seq_survives_resume() {
    let h = harness();
    h.kernel.emit("test.x", json!({})).unwrap();
    let last = h.kernel.emit("test.x", json!({})).unwrap();
    h.kernel.shutdown().await.unwrap();

    let kernel = pdh_kernel::KernelBuilder::new(&h.path)
        .resume(true)
        .start()
        .unwrap();
    let head = kernel.head_seq().unwrap();
    assert!(head >= last);
    let seq = kernel.emit("test.x", json!({})).unwrap();
    assert_eq!(seq, head + 1);
    assert_eq!(kernel.head_seq(), Some(seq));
    kernel.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn resumed_kernel_continues_the_log() {
    let h = harness();
    h.kernel.emit("test.first", json!(1)).unwrap();
    h.kernel.shutdown().await.unwrap();

    let kernel = pdh_kernel::KernelBuilder::new(&h.path)
        .resume(true)
        .start()
        .unwrap();
    let seq = kernel.emit("test.second", json!(2)).unwrap();
    kernel.shutdown().await.unwrap();
    let report = pdh_log::verify(&h.path).unwrap();
    assert_eq!(report.count, seq + 1);
    let topics: Vec<_> = common::read_log(&h.path)
        .into_iter()
        .map(|e| e.topic)
        .collect();
    assert_eq!(topics, ["test.first", "test.second"]);
}
