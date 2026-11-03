#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use pdh_kernel::{
    BoxError, BoxFuture, Context, Event, Kernel, KernelBuilder, Manifest, Plugin, ServiceError,
    ServiceName, ServiceObj,
};
use serde_json::{Value, json};
use tempfile::TempDir;

pub fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap()
}

type ApplyFn = dyn Fn(&Context) -> Result<(), BoxError> + Send + Sync;

/// A plugin whose `apply` is a closure.
pub struct FnPlugin {
    manifest: Manifest,
    apply: Box<ApplyFn>,
}

impl Plugin for FnPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        (self.apply)(ctx)
    }
}

pub fn plugin(
    manifest: Manifest,
    apply: impl Fn(&Context) -> Result<(), BoxError> + Send + Sync + 'static,
) -> Arc<dyn Plugin> {
    Arc::new(FnPlugin {
        manifest,
        apply: Box::new(apply),
    })
}

/// Echoes its provider id, method and args.
pub struct Echo(pub String);

impl ServiceObj for Echo {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move { Ok(json!({ "provider": self.0, "method": method, "args": args })) })
    }
}

/// Provides every declared service with an [`Echo`], counts applies, and
/// records disposal order into `trail`.
pub fn provider(manifest: Manifest, trail: &Trail) -> Arc<dyn Plugin> {
    let trail = trail.clone();
    plugin(manifest, move |ctx| {
        let id = ctx.plugin_id().to_string();
        trail.push(format!("apply {id}"));
        for service in ctx.manifest().provide.clone() {
            ctx.provide(service, Arc::new(Echo(id.clone())))?;
        }
        let t = trail.clone();
        ctx.on_dispose(move || t.push(format!("dispose {id}")))?;
        Ok(())
    })
}

/// Shared, ordered record of what plugins did.
#[derive(Clone, Default)]
pub struct Trail(Arc<Mutex<Vec<String>>>);

impl Trail {
    pub fn push(&self, entry: impl Into<String>) {
        self.0.lock().unwrap().push(entry.into());
    }

    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }

    pub fn count(&self, entry: &str) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| *e == entry)
            .count()
    }
}

pub struct Harness {
    pub dir: TempDir,
    pub path: PathBuf,
    pub kernel: Kernel,
}

pub fn harness() -> Harness {
    harness_with(|b| b)
}

pub fn harness_with(configure: impl FnOnce(KernelBuilder) -> KernelBuilder) -> Harness {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("session.jsonl");
    let builder = KernelBuilder::new(&path).collection(svc("tool@1"));
    let kernel = configure(builder).start().unwrap();
    Harness { dir, path, kernel }
}

impl Harness {
    /// Every event in the log so far (flushes first).
    pub fn log(&self) -> Vec<Event> {
        self.kernel.flush_log().unwrap();
        read_log(&self.path)
    }

    /// `(topic, plugin, extra)` for kernel lifecycle events, in log order.
    pub fn lifecycle(&self) -> Vec<String> {
        lifecycle(&self.log())
    }
}

pub fn read_log(path: &Path) -> Vec<Event> {
    pdh_log::Reader::open(path)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Kernel lifecycle events rendered compactly, e.g. `unmounted b dependency`,
/// `changed model@1 a@0.1->a@0.2`, `mounted a@0.2`.
pub fn lifecycle(events: &[Event]) -> Vec<String> {
    let who = |v: &Value| match v {
        Value::Null => "none".to_owned(),
        v => format!(
            "{}@{}",
            v["plugin"].as_str().unwrap(),
            v["version"].as_str().unwrap()
        ),
    };
    events
        .iter()
        .filter_map(|e| {
            let p = &e.payload;
            let plugin = p["plugin"].as_str().unwrap_or_default();
            match e.topic.as_str() {
                "plugin.mounted" => Some(format!(
                    "mounted {plugin}@{}",
                    p["version"].as_str().unwrap()
                )),
                "plugin.unmounted" => Some(format!(
                    "unmounted {plugin} {}",
                    p["reason"].as_str().unwrap()
                )),
                "plugin.failed" => Some(format!("failed {plugin}")),
                "service.provider.changed" => Some(format!(
                    "changed {} {}->{}",
                    p["service"].as_str().unwrap(),
                    who(&p["old"]),
                    who(&p["new"])
                )),
                _ => None,
            }
        })
        .collect()
}

pub fn topics(events: &[Event], prefix: &str) -> Vec<Event> {
    events
        .iter()
        .filter(|e| e.topic.starts_with(prefix))
        .cloned()
        .collect()
}
