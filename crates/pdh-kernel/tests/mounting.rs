#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::time::Duration;

use common::{Trail, harness, provider, svc};
use pdh_kernel::{KernelError, Manifest, PluginState};
use tokio::time::sleep;

fn manifest(id: &str, version: &str) -> Manifest {
    Manifest::new(id, version)
}

/// Acceptance: swapping a provider remounts exactly its dependents, and the
/// log shows unmount -> provider change -> mount.
#[tokio::test(start_paused = true)]
async fn replacing_a_provider_remounts_only_its_dependents() {
    let h = harness();
    let trail = Trail::default();
    let k = &h.kernel;
    k.mount(provider(
        manifest("a", "0.1").provides(svc("model@1")),
        &trail,
    ))
    .await
    .unwrap();
    k.mount(provider(
        manifest("b", "0.1").requires(svc("model@1")),
        &trail,
    ))
    .await
    .unwrap();
    k.mount(provider(manifest("c", "0.1"), &trail))
        .await
        .unwrap();
    k.settle().await.unwrap();
    let before = h.lifecycle().len();

    let state = k
        .replace(
            &"a".into(),
            provider(manifest("a", "0.2").provides(svc("model@1")), &trail),
        )
        .await
        .unwrap();
    assert_eq!(state, PluginState::Active);
    sleep(Duration::from_millis(150)).await; // let the debounced wave run

    assert_eq!(trail.count("apply b"), 2);
    assert_eq!(trail.count("apply c"), 1);
    assert_eq!(trail.count("dispose c"), 0);
    assert_eq!(
        h.lifecycle()[before..],
        [
            "unmounted b dependency",
            "unmounted a replace",
            "changed model@1 a@0.1->a@0.2",
            "mounted a@0.2",
            "mounted b@0.1",
        ]
    );
    let snap = k.snapshot().await.unwrap();
    assert_eq!(snap.state("b"), Some(PluginState::Active));
    assert_eq!(snap.state("c"), Some(PluginState::Active));
}

#[tokio::test(start_paused = true)]
async fn pending_plugin_mounts_after_debounce_once_provider_appears() {
    let h = harness();
    let trail = Trail::default();
    let k = &h.kernel;
    let state = k
        .mount(provider(
            manifest("b", "1").requires(svc("model@1")),
            &trail,
        ))
        .await
        .unwrap();
    assert_eq!(state, PluginState::Pending);

    k.mount(provider(
        manifest("a", "1").provides(svc("model@1")),
        &trail,
    ))
    .await
    .unwrap();
    sleep(Duration::from_millis(50)).await;
    assert_eq!(
        k.snapshot().await.unwrap().state("b"),
        Some(PluginState::Pending)
    );
    sleep(Duration::from_millis(100)).await;
    assert_eq!(
        k.snapshot().await.unwrap().state("b"),
        Some(PluginState::Active)
    );
}

#[tokio::test(start_paused = true)]
async fn remounts_are_debounced_into_one_wave() {
    let h = harness();
    let trail = Trail::default();
    let k = &h.kernel;
    let a = |v: &str| provider(manifest("a", v).provides(svc("model@1")), &trail);
    k.mount(a("1")).await.unwrap();
    k.mount(provider(
        manifest("b", "1").requires(svc("model@1")),
        &trail,
    ))
    .await
    .unwrap();

    k.replace(&"a".into(), a("2")).await.unwrap();
    sleep(Duration::from_millis(60)).await;
    k.replace(&"a".into(), a("3")).await.unwrap();
    sleep(Duration::from_millis(60)).await;
    // 120ms after the first change but only 60ms after the second: still waiting.
    assert_eq!(
        k.snapshot().await.unwrap().state("b"),
        Some(PluginState::Pending)
    );
    sleep(Duration::from_millis(60)).await;
    assert_eq!(
        k.snapshot().await.unwrap().state("b"),
        Some(PluginState::Active)
    );
    assert_eq!(trail.count("apply b"), 2);
}

#[tokio::test(start_paused = true)]
async fn unmount_disposes_transitive_dependents_in_reverse_order() {
    let h = harness();
    let trail = Trail::default();
    let k = &h.kernel;
    let a = || provider(manifest("a", "1").provides(svc("model@1")), &trail);
    k.mount(a()).await.unwrap();
    k.mount(provider(
        manifest("b", "1")
            .requires(svc("model@1"))
            .provides(svc("registry@1")),
        &trail,
    ))
    .await
    .unwrap();
    k.settle().await.unwrap();
    k.mount(provider(
        manifest("c", "1").requires(svc("registry@1")),
        &trail,
    ))
    .await
    .unwrap();
    k.settle().await.unwrap();
    trail.take();

    k.unmount(&"a".into()).await.unwrap();
    assert_eq!(trail.take(), ["dispose c", "dispose b", "dispose a"]);
    let snap = k.snapshot().await.unwrap();
    assert_eq!(snap.state("a"), Some(PluginState::Disposed));
    assert_eq!(snap.state("b"), Some(PluginState::Pending));
    assert_eq!(snap.state("c"), Some(PluginState::Pending));
    assert!(snap.providers.is_empty());

    // A disposed plugin can be mounted again; dependents come back in order.
    k.mount(a()).await.unwrap();
    k.settle().await.unwrap();
    assert_eq!(trail.take(), ["apply a", "apply b", "apply c"]);
}

#[tokio::test(start_paused = true)]
async fn shutdown_disposes_in_reverse_dependency_order() {
    let h = harness();
    let trail = Trail::default();
    let k = &h.kernel;
    k.mount(provider(
        manifest("z", "1").requires(svc("model@1")),
        &trail,
    ))
    .await
    .unwrap();
    k.mount(provider(
        manifest("a", "1").provides(svc("model@1")),
        &trail,
    ))
    .await
    .unwrap();
    k.settle().await.unwrap();
    trail.take();
    k.shutdown().await.unwrap();
    assert_eq!(trail.take(), ["dispose z", "dispose a"]);
    assert!(matches!(k.snapshot().await, Err(KernelError::Shutdown)));
    pdh_log::verify(&h.path).unwrap();
}

#[tokio::test(start_paused = true)]
async fn duplicate_and_unknown_plugins_are_rejected() {
    let h = harness();
    let trail = Trail::default();
    let k = &h.kernel;
    k.mount(provider(manifest("a", "1"), &trail)).await.unwrap();
    assert!(matches!(
        k.mount(provider(manifest("a", "2"), &trail)).await,
        Err(KernelError::DuplicatePlugin(_))
    ));
    assert!(matches!(
        k.unmount(&"nope".into()).await,
        Err(KernelError::UnknownPlugin(_))
    ));
}
