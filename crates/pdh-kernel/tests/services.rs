#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::{Arc, Mutex};

use common::{Echo, Trail, harness, plugin, provider, svc, topics};
use pdh_kernel::{KernelError, Manifest, PluginState, Service};
use serde_json::json;

#[tokio::test(start_paused = true)]
async fn provide_and_inject() {
    let h = harness();
    let trail = Trail::default();
    let k = &h.kernel;
    k.mount(provider(
        Manifest::new("a", "1").provides(svc("model@1")),
        &trail,
    ))
    .await
    .unwrap();

    let slot: Arc<Mutex<Option<Service>>> = Arc::default();
    let s = slot.clone();
    let consumer = plugin(
        Manifest::new("b", "1").requires(svc("model@1")),
        move |ctx| {
            *s.lock().unwrap() = ctx.inject(&svc("model@1"))?;
            Ok(())
        },
    );
    assert_eq!(k.mount(consumer).await.unwrap(), PluginState::Active);

    let service = slot.lock().unwrap().clone().expect("injected");
    let out = service.call("ping", json!(1)).await.unwrap();
    assert_eq!(out, json!({ "provider": "a", "method": "ping", "args": 1 }));
}

#[tokio::test(start_paused = true)]
async fn undeclared_provide_and_inject_fail_the_mount() {
    let h = harness();
    let k = &h.kernel;
    let bad_provide = plugin(Manifest::new("p", "1"), |ctx| {
        ctx.provide(svc("model@1"), Arc::new(Echo("p".into())))?;
        Ok(())
    });
    let bad_inject = plugin(Manifest::new("i", "1"), |ctx| {
        ctx.inject(&svc("model@1"))?;
        Ok(())
    });
    assert_eq!(k.mount(bad_provide).await.unwrap(), PluginState::Failed);
    assert_eq!(k.mount(bad_inject).await.unwrap(), PluginState::Failed);
    let failed = topics(&h.log(), "plugin.failed");
    assert_eq!(failed.len(), 2);
    assert!(
        failed[0].payload["error"]
            .as_str()
            .unwrap()
            .contains("does not declare model@1")
    );
}

#[tokio::test(start_paused = true)]
async fn child_contexts_cannot_provide() {
    let h = harness();
    let p = plugin(Manifest::new("p", "1").provides(svc("model@1")), |ctx| {
        let child = ctx.child("sub")?;
        match child.provide(svc("model@1"), Arc::new(Echo("p".into()))) {
            Err(KernelError::ChildProvide) => Ok(()),
            other => Err(format!("expected ChildProvide, got {other:?}").into()),
        }
    });
    assert_eq!(h.kernel.mount(p).await.unwrap(), PluginState::Active);
}

#[tokio::test(start_paused = true)]
async fn second_single_provider_is_rejected() {
    let h = harness();
    let trail = Trail::default();
    let k = &h.kernel;
    k.mount(provider(
        Manifest::new("a", "1").provides(svc("model@1")),
        &trail,
    ))
    .await
    .unwrap();
    let err = k
        .mount(provider(
            Manifest::new("b", "1").provides(svc("model@1")),
            &trail,
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, KernelError::ServiceConflict { existing, .. } if existing.as_str() == "a"),
        "{err}"
    );
}

#[tokio::test(start_paused = true)]
async fn cycles_are_rejected_with_their_path() {
    let h = harness();
    let trail = Trail::default();
    let k = &h.kernel;
    let a = Manifest::new("a", "1")
        .requires(svc("x@1"))
        .provides(svc("y@1"));
    let b = Manifest::new("b", "1")
        .requires(svc("y@1"))
        .provides(svc("x@1"));
    assert_eq!(
        k.mount(provider(a, &trail)).await.unwrap(),
        PluginState::Pending
    );
    let err = k.mount(provider(b, &trail)).await.unwrap_err();
    match err {
        KernelError::Cycle { path } => assert_eq!(path, ["a", "x@1", "b", "y@1", "a"]),
        other => panic!("expected a cycle, got {other}"),
    }
    let selfish = Manifest::new("s", "1")
        .requires(svc("z@1"))
        .provides(svc("z@1"));
    assert!(matches!(
        k.mount(provider(selfish, &trail)).await,
        Err(KernelError::Cycle { path }) if path == ["s", "z@1", "s"]
    ));
}

#[tokio::test(start_paused = true)]
async fn collection_dependents_survive_until_the_last_provider_leaves() {
    let h = harness();
    let trail = Trail::default();
    let k = &h.kernel;
    k.mount(provider(
        Manifest::new("t1", "1").provides(svc("tool@1")),
        &trail,
    ))
    .await
    .unwrap();
    k.mount(provider(
        Manifest::new("t2", "1").provides(svc("tool@1")),
        &trail,
    ))
    .await
    .unwrap();

    let seen: Arc<Mutex<usize>> = Arc::default();
    let s = seen.clone();
    let registry = plugin(
        Manifest::new("reg", "1").requires(svc("tool@1")),
        move |ctx| {
            *s.lock().unwrap() = ctx.inject_all(&svc("tool@1"))?.len();
            Ok(())
        },
    );
    k.mount(registry).await.unwrap();
    assert_eq!(*seen.lock().unwrap(), 2);

    k.unmount(&"t1".into()).await.unwrap();
    assert_eq!(
        k.snapshot().await.unwrap().state("reg"),
        Some(PluginState::Active)
    );
    k.unmount(&"t2".into()).await.unwrap();
    assert_eq!(
        k.snapshot().await.unwrap().state("reg"),
        Some(PluginState::Pending)
    );

    let changes = h
        .lifecycle()
        .into_iter()
        .filter(|l| l.starts_with("changed"))
        .collect::<Vec<_>>();
    assert_eq!(
        changes,
        [
            "changed tool@1 none->t1@1",
            "changed tool@1 none->t2@1",
            "changed tool@1 t1@1->none",
            "changed tool@1 t2@1->none",
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn failed_apply_undoes_partial_provides() {
    let h = harness();
    let trail = Trail::default();
    let k = &h.kernel;
    let t = trail.clone();
    let flaky = plugin(
        Manifest::new("f", "1").provides(svc("model@1")),
        move |ctx| {
            ctx.provide(svc("model@1"), Arc::new(Echo("f".into())))?;
            let t = t.clone();
            ctx.on_dispose(move || t.push("dispose f"))?;
            Err("boom".into())
        },
    );
    let panicky = plugin(Manifest::new("p", "1"), |_| panic!("kaboom"));
    assert_eq!(k.mount(flaky).await.unwrap(), PluginState::Failed);
    assert_eq!(k.mount(panicky).await.unwrap(), PluginState::Failed);
    assert_eq!(trail.take(), ["dispose f"]);
    assert!(k.snapshot().await.unwrap().providers.is_empty());
    // The provide and its undo net out: no provider change is logged.
    assert_eq!(h.lifecycle(), ["failed f", "failed p"]);
    let failed = topics(&h.log(), "plugin.failed");
    assert!(
        failed[1].payload["error"]
            .as_str()
            .unwrap()
            .contains("kaboom")
    );
}
