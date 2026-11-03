//! Random mount/unmount/replace sequences must keep the kernel's invariants:
//! no disposer runs twice, no plugin is Active with an unmet require, and log
//! order equals dispatch order.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Echo, plugin, read_log, svc};
use pdh_kernel::{KernelBuilder, Manifest, Plugin, PluginId, PluginState, Snapshot};
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use serde_json::{Value, json};
use tempfile::TempDir;

const SERVICES: [&str; 4] = ["s0@1", "s1@1", "s2@1", "tool@1"];
const COLLECTION: &str = "tool@1";
const PLUGINS: usize = 6;

#[derive(Debug, Clone)]
struct Spec {
    provide: Vec<usize>,
    require: Vec<usize>,
    handler: bool,
    task: bool,
}

#[derive(Debug, Clone)]
enum Op {
    Mount(usize),
    Unmount(usize),
    Replace(usize),
    Settle,
    Sleep(u64),
    Emit,
}

fn spec() -> impl Strategy<Value = Spec> {
    let services = || prop::sample::subsequence(vec![0, 1, 2, 3], 0..=2);
    (services(), services(), any::<bool>(), any::<bool>()).prop_map(
        |(provide, require, handler, task)| Spec {
            provide,
            require,
            handler,
            task,
        },
    )
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..PLUGINS).prop_map(Op::Mount),
        2 => (0..PLUGINS).prop_map(Op::Unmount),
        2 => (0..PLUGINS).prop_map(Op::Replace),
        1 => Just(Op::Settle),
        2 => (0u64..250).prop_map(Op::Sleep),
        1 => Just(Op::Emit),
    ]
}

/// Every disposer ever registered, and how many times it ran.
#[derive(Default)]
struct Disposers {
    next: AtomicU64,
    runs: Mutex<BTreeMap<u64, u32>>,
}

impl Disposers {
    fn register(&self) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.runs.lock().unwrap().insert(id, 0);
        id
    }

    fn run(&self, id: u64) {
        *self.runs.lock().unwrap().entry(id).or_default() += 1;
    }
}

fn pid(i: usize) -> PluginId {
    PluginId::new(format!("p{i}"))
}

fn manifest(i: usize, spec: &Spec, version: u32) -> Manifest {
    let mut m = Manifest::new(pid(i), format!("v{version}"));
    m.provide = spec.provide.iter().map(|&s| svc(SERVICES[s])).collect();
    m.require = spec.require.iter().map(|&s| svc(SERVICES[s])).collect();
    m
}

fn make(i: usize, spec: &Spec, version: u32, disposers: &Arc<Disposers>) -> Arc<dyn Plugin> {
    let (spec, disposers) = (spec.clone(), Arc::clone(disposers));
    plugin(manifest(i, &spec, version), move |ctx| {
        for service in ctx.manifest().provide.clone() {
            ctx.provide(service, Arc::new(Echo(ctx.plugin_id().to_string())))?;
        }
        for _ in 0..2 {
            let (d, id) = (Arc::clone(&disposers), disposers.register());
            ctx.on_dispose(move || d.run(id))?;
        }
        if spec.handler {
            ctx.on("*", |_| async {})?;
        }
        if spec.task {
            let token = ctx.cancel_token();
            ctx.spawn(async move { token.cancelled().await })?;
        }
        Ok(())
    })
}

/// No Active plugin has an unmet require; only Active plugins provide.
fn check_snapshot(snap: &Snapshot) -> Result<(), TestCaseError> {
    let active: BTreeSet<&PluginId> = snap
        .plugins
        .iter()
        .filter(|p| p.state == PluginState::Active)
        .map(|p| &p.id)
        .collect();
    for p in snap
        .plugins
        .iter()
        .filter(|p| p.state == PluginState::Active)
    {
        for s in &p.require {
            prop_assert!(
                snap.providers.get(s).is_some_and(|v| !v.is_empty()),
                "{} is Active without a provider for {}",
                p.id,
                s
            );
        }
    }
    for (service, providers) in &snap.providers {
        for p in providers {
            prop_assert!(
                active.contains(p),
                "{} provides {} but is not Active",
                p,
                service
            );
        }
    }
    Ok(())
}

/// Replays lifecycle events: at every `plugin.mounted` the plugin's requires
/// are provided, and no provider disappears while an Active plugin needs it.
fn check_log_replay(events: &[pdh_log::Event], specs: &[Spec]) -> Result<(), TestCaseError> {
    let requires = |plugin: &str| -> Vec<&'static str> {
        let i: usize = plugin[1..].parse().unwrap();
        specs[i].require.iter().map(|&s| SERVICES[s]).collect()
    };
    let name = |v: &Value| v["plugin"].as_str().map(str::to_owned);
    let mut providers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut active: BTreeSet<String> = BTreeSet::new();
    for e in events {
        let p = &e.payload;
        match e.topic.as_str() {
            "service.provider.changed" => {
                let service = p["service"].as_str().unwrap().to_owned();
                let set = providers.entry(service.clone()).or_default();
                if let Some(old) = name(&p["old"]) {
                    set.remove(&old);
                }
                if let Some(new) = name(&p["new"]) {
                    set.insert(new);
                }
                if set.is_empty() {
                    for a in &active {
                        prop_assert!(
                            !requires(a).contains(&service.as_str()),
                            "seq {}: {} lost its last provider while {} was Active",
                            e.seq,
                            service,
                            a
                        );
                    }
                }
            }
            "plugin.mounted" => {
                let plugin = p["plugin"].as_str().unwrap().to_owned();
                for s in requires(&plugin) {
                    prop_assert!(
                        providers.get(s).is_some_and(|v| !v.is_empty()),
                        "seq {}: {} mounted without {}",
                        e.seq,
                        plugin,
                        s
                    );
                }
                active.insert(plugin);
            }
            "plugin.unmounted" => {
                active.remove(p["plugin"].as_str().unwrap());
            }
            _ => {}
        }
    }
    prop_assert!(
        active.is_empty(),
        "still active after shutdown: {:?}",
        active
    );
    Ok(())
}

fn run(specs: Vec<Spec>, ops: Vec<Op>) -> Result<(), TestCaseError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("session.jsonl");
        let kernel = KernelBuilder::new(&path)
            .collection(svc(COLLECTION))
            .start()
            .unwrap();
        let mut all = kernel.subscribe("*", 1 << 20).unwrap();
        let disposers = Arc::new(Disposers::default());
        let mut versions = [0u32; PLUGINS];

        for op in ops {
            // Rejections (conflicts, cycles, unknown ids) are expected; only invariants matter.
            match op {
                Op::Mount(i) => {
                    let _ = kernel
                        .mount(make(i, &specs[i], versions[i], &disposers))
                        .await;
                }
                Op::Unmount(i) => {
                    let _ = kernel.unmount(&pid(i)).await;
                }
                Op::Replace(i) => {
                    versions[i] += 1;
                    let _ = kernel
                        .replace(&pid(i), make(i, &specs[i], versions[i], &disposers))
                        .await;
                }
                Op::Settle => kernel.settle().await.unwrap(),
                Op::Sleep(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                Op::Emit => {
                    kernel.emit("test.tick", json!(null)).unwrap();
                }
            }
            check_snapshot(&kernel.snapshot().await.unwrap())?;
            let runs = disposers.runs.lock().unwrap();
            prop_assert!(
                runs.values().all(|&n| n <= 1),
                "a disposer ran twice: {:?}",
                runs
            );
        }
        kernel.settle().await.unwrap();
        check_snapshot(&kernel.snapshot().await.unwrap())?;
        kernel.shutdown().await.unwrap();

        let runs = disposers.runs.lock().unwrap().clone();
        prop_assert!(
            runs.values().all(|&n| n == 1),
            "after shutdown every disposer runs exactly once: {:?}",
            runs
        );

        let events = read_log(&path);
        let mut received = Vec::new();
        while let Some(e) = all.try_recv() {
            received.push((e.seq, e.topic.clone()));
        }
        let logged: Vec<_> = events.iter().map(|e| (e.seq, e.topic.clone())).collect();
        prop_assert_eq!(&received, &logged, "dispatch order differs from log order");
        prop_assert!(pdh_log::verify(&path).is_ok());

        check_log_replay(&events, &specs)
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn random_operations_keep_kernel_invariants(
        specs in prop::collection::vec(spec(), PLUGINS),
        ops in prop::collection::vec(op(), 1..40),
    ) {
        run(specs, ops)?;
    }
}
