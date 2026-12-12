//! `plugin_trial`: mount a build in a throwaway child kernel (its own temp
//! log), with a mock provider for every service it requires, then health
//! check it by world and run the given test calls. The live session's
//! kernel is never touched.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use pdh_kernel::{
    BoxError, BoxFuture, Context, KernelBuilder, Manifest, Plugin, PluginState, ServiceError,
    ServiceName, ServiceObj,
};
use pdh_wasm_host::{HostConfig, LoadOptions, WasmHost};
use serde_json::{Value, json};

use crate::CreatorError;
use crate::build::Build;

/// The outcome, returned to the model as is.
pub struct TrialReport {
    pub passed: bool,
    pub report: Value,
    /// Tool names (for the post-promote health check).
    pub tools: Vec<String>,
    pub world: String,
}

/// A service that answers every call with `{}` (records what was called).
struct Mock {
    calls: Arc<Mutex<Vec<String>>>,
    name: String,
}

impl ServiceObj for Mock {
    fn call<'a>(
        &'a self,
        method: &'a str,
        _args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("{}.{method}", self.name));
        Box::pin(async move { Ok(json!({})) })
    }
}

struct MockPlugin {
    manifest: Manifest,
    calls: Arc<Mutex<Vec<String>>>,
}

impl Plugin for MockPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        for s in &self.manifest.provide {
            ctx.provide(
                s.clone(),
                Arc::new(Mock {
                    calls: Arc::clone(&self.calls),
                    name: s.as_str().to_owned(),
                }),
            )?;
        }
        Ok(())
    }
}

/// Holds a context that may call the plugin's services.
struct Probe {
    manifest: Manifest,
    ctx: Arc<Mutex<Option<Context>>>,
}

impl Plugin for Probe {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        *self.ctx.lock().unwrap_or_else(PoisonError::into_inner) = Some(ctx.clone());
        Ok(())
    }
}

fn svc(name: &str) -> Result<ServiceName, CreatorError> {
    ServiceName::new(name).map_err(|e| CreatorError::Invalid(e.to_string()))
}

/// A build mounted in a throwaway kernel, with a probe that can call it.
pub(crate) struct Mount {
    pub kernel: pdh_kernel::Kernel,
    /// The probe's context; `None` when the build failed to load or mount
    /// (`checks` says why).
    pub ctx: Option<Context>,
    pub world: String,
    pub checks: Vec<Value>,
    pub calls: Arc<Mutex<Vec<String>>>,
    pub log: std::path::PathBuf,
    _tmp: tempfile::TempDir,
}

impl Mount {
    /// Calls the first provider of `service` (the build).
    pub async fn call(&self, service: &str, method: &str, args: Value) -> Result<Value, String> {
        let ctx = self.ctx.as_ref().ok_or("the build is not mounted")?;
        let name = ServiceName::new(service).map_err(|e| e.to_string())?;
        let all = ctx.inject_all(&name).map_err(|e| e.to_string())?;
        let target = match all.into_iter().next() {
            Some(t) => t,
            None => ctx
                .inject(&name)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("{service} not provided"))?,
        };
        target.call(method, args).await.map_err(|e| e.to_string())
    }

    /// Emits an event on the trial bus and waits for it to be handled.
    pub async fn emit(&self, topic: &str, payload: Value) -> Result<(), String> {
        let ctx = self.ctx.as_ref().ok_or("the build is not mounted")?;
        let seq = ctx.emit(topic, payload).map_err(|e| e.to_string())?;
        let _ = self.kernel.settle().await;
        // A UI plugin takes events in the background: without this a render
        // right after could still show the state before.
        if self.world == "ui-plugin" {
            self.call("ui@1", "handled", json!({ "seq": seq })).await?;
        }
        Ok(())
    }

    fn calls_now(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub async fn shutdown(self) -> Vec<Value> {
        let _ = self.kernel.shutdown().await;
        pdh_log::Reader::open(&self.log)
            .map(|r| {
                r.filter_map(Result::ok)
                    .filter(|e| {
                        !e.topic.starts_with("service.") && e.topic != "plugin.capabilities"
                    })
                    .map(|e| json!({ "seq": e.seq, "topic": e.topic, "payload": e.payload }))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Mounts `package` read-only in a throwaway kernel with a mock for every
/// service it requires.
pub(crate) async fn mount(package_dir: &Path, workspace: &Path) -> Result<Mount, CreatorError> {
    let tmp = tempfile::TempDir::new().map_err(|e| CreatorError::Io(e.to_string()))?;
    let log = tmp.path().join("trial.jsonl");
    let mut builder = KernelBuilder::new(&log);
    for c in ["tool@1", "ui@1", "prompt-section@1", "skill@1"] {
        builder = builder.collection(svc(c)?);
    }
    let kernel = builder
        .start()
        .map_err(|e| CreatorError::Io(e.to_string()))?;

    // Load under the ceiling, read-only: a trial never writes the workspace.
    let host =
        WasmHost::new(HostConfig::new(workspace)).map_err(|e| CreatorError::Io(e.to_string()))?;
    // A trial never writes the workspace: load a copy whose manifest is
    // downgraded to read-only.
    let package = tmp.path().join("package");
    std::fs::create_dir_all(&package).map_err(|e| CreatorError::Io(e.to_string()))?;
    for entry in std::fs::read_dir(package_dir)
        .map_err(|e| CreatorError::Io(e.to_string()))?
        .flatten()
    {
        if entry.path().is_file() {
            std::fs::copy(entry.path(), package.join(entry.file_name()))
                .map_err(|e| CreatorError::Io(e.to_string()))?;
        }
    }
    let manifest_path = package.join("pdh-plugin.toml");
    let text =
        std::fs::read_to_string(&manifest_path).map_err(|e| CreatorError::Io(e.to_string()))?;
    std::fs::write(&manifest_path, text.replace("workspace:rw", "workspace:ro"))
        .map_err(|e| CreatorError::Io(e.to_string()))?;
    let world = loaded_world(package_dir)?;
    let mut m = Mount {
        kernel,
        ctx: None,
        world,
        checks: Vec::new(),
        calls: Arc::default(),
        log,
        _tmp: tmp,
    };
    let loaded = match tokio::task::spawn_blocking(move || {
        host.load(&package, LoadOptions::from(json!({})))
    })
    .await
    {
        Ok(Ok(l)) => l,
        Ok(Err(e)) => {
            m.checks
                .push(json!({ "check": "load", "ok": false, "error": e.to_string() }));
            return Ok(m);
        }
        Err(e) => return Err(CreatorError::Io(e.to_string())),
    };
    m.checks.push(json!({ "check": "load", "ok": true }));
    let manifest = loaded.manifest().clone();

    // Mock everything it depends on.
    let mut mocked = Manifest::new("trial.mocks", "0");
    for s in manifest.require.iter().chain(&manifest.optional) {
        mocked = mocked.provides(s.clone());
    }
    if !mocked.provide.is_empty() {
        let _ = m
            .kernel
            .mount(Arc::new(MockPlugin {
                manifest: mocked,
                calls: Arc::clone(&m.calls),
            }))
            .await;
    }
    let id = manifest.id.clone();
    let mounted = m.kernel.mount(loaded.into_plugin()).await;
    let _ = m.kernel.settle().await;
    let state = m
        .kernel
        .snapshot()
        .await
        .ok()
        .and_then(|s| s.state(id.as_str()));
    let active = matches!(state, Some(PluginState::Active));
    m.checks.push(json!({
        "check": "mount",
        "ok": active,
        "state": format!("{state:?}"),
        "error": mounted.err().map(|e| e.to_string()),
    }));
    if !active {
        return Ok(m);
    }

    // A probe that can call what the plugin provides.
    let ctx_slot: Arc<Mutex<Option<Context>>> = Arc::default();
    let mut probe = Manifest::new("trial.probe", "0");
    for s in &manifest.provide {
        probe = probe.optionally(s.clone());
    }
    let _ = m
        .kernel
        .mount(Arc::new(Probe {
            manifest: probe,
            ctx: Arc::clone(&ctx_slot),
        }))
        .await;
    m.ctx = ctx_slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if m.ctx.is_none() {
        return Err(CreatorError::Io("trial probe did not mount".into()));
    }
    Ok(m)
}

pub async fn run(
    build: &Build,
    workspace: &Path,
    tests: &[Value],
) -> Result<TrialReport, CreatorError> {
    let m = mount(&build.package, workspace).await?;
    let world = m.world.clone();
    let mut checks = m.checks.clone();
    let finish = |m: Mount, passed: bool, checks: Vec<Value>, tools: Vec<String>| async move {
        let world = m.world.clone();
        let calls = m.calls_now();
        let events = m.shutdown().await;
        TrialReport {
            passed,
            report: json!({
                "passed": passed,
                "checks": checks,
                "mock_calls": calls,
                "events": events.into_iter().rev().take(40).rev().collect::<Vec<_>>(),
            }),
            tools,
            world,
        }
    };
    if m.ctx.is_none() {
        return Ok(finish(m, false, checks, Vec::new()).await);
    }
    let call = |service: &str, method: &str, args: Value| {
        let (service, method) = (service.to_owned(), method.to_owned());
        let m = &m;
        async move { m.call(&service, &method, args).await }
    };
    let mut passed = true;
    let mut tools = Vec::new();
    match world.as_str() {
        "tool-plugin" => match call("tool@1", "specs", json!({})).await {
            Ok(specs) => {
                tools = specs
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s["name"].as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                checks.push(json!({ "check": "specs", "ok": !tools.is_empty(), "tools": tools }));
                passed &= !tools.is_empty();
            }
            Err(e) => {
                checks.push(json!({ "check": "specs", "ok": false, "error": e }));
                passed = false;
            }
        },
        "prompt-plugin" => {
            match call("prompt-section@1", "sections", json!({ "context": {} })).await {
                Ok(sections) => {
                    let ok = sections.as_array().is_some_and(|a| !a.is_empty());
                    checks.push(json!({ "check": "sections", "ok": ok, "sections": sections }));
                    passed &= ok;
                }
                Err(e) => {
                    checks.push(json!({ "check": "sections", "ok": false, "error": e }));
                    passed = false;
                }
            }
        }
        "ui-plugin" => match call("ui@1", "views", json!({})).await {
            Ok(views) => {
                let mut ok = views.as_array().is_some_and(|a| !a.is_empty());
                for v in views.as_array().into_iter().flatten() {
                    let rendered = call("ui@1", "render", json!({ "view": v, "state": {} })).await;
                    ok &= rendered.is_ok();
                    checks.push(json!({ "check": "render", "view": v, "ok": rendered.is_ok(), "tree": rendered.as_ref().ok(), "error": rendered.err() }));
                }
                passed &= ok;
            }
            Err(e) => {
                checks.push(json!({ "check": "views", "ok": false, "error": e }));
                passed = false;
            }
        },
        "command-plugin" => match call("command@1", "available", json!({})).await {
            Ok(list) => {
                let ok = list.as_array().is_some_and(|a| !a.is_empty());
                checks.push(json!({ "check": "commands", "ok": ok, "commands": list }));
                passed &= ok;
            }
            Err(e) => {
                checks.push(json!({ "check": "commands", "ok": false, "error": e }));
                passed = false;
            }
        },
        "policy-plugin" => {
            let r = call(
                "policy@1",
                "decide",
                json!({ "call": { "call_id": "trial", "name": "fs.read", "input": {} } }),
            )
            .await;
            checks.push(json!({ "check": "decide", "ok": r.is_ok(), "decision": r.as_ref().ok(), "error": r.as_ref().err() }));
            passed &= r.is_ok();
        }
        other => {
            checks.push(json!({ "check": "health", "ok": true, "note": format!("no health check for {other}") }));
        }
    }
    for (i, t) in tests.iter().enumerate() {
        // A ui-plugin's preview test (ADR 0042): steps must all pass, and
        // the end's text render must contain `expect_contains`.
        if let Some(p) = t.get("preview") {
            let req = crate::preview::Request {
                image: false,
                ..crate::preview::Request::parse(p)
            };
            let plugin = crate::preview::plugin_id(&build.package)?;
            let view = if req.view.is_empty() {
                match m.call("ui@1", "views", json!({})).await {
                    Ok(v) => v[0].as_str().unwrap_or_default().to_owned(),
                    Err(_) => String::new(),
                }
            } else {
                req.view.clone()
            };
            let mut note = None;
            let r =
                crate::preview::preview_view(&m, &plugin, &view, &req, &req.steps, None, &mut note)
                    .await;
            let mut ok = r["ok"].as_bool().unwrap_or(false);
            let failed: Vec<&Value> = r["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|s| s["ok"] != true)
                .collect();
            let mut check =
                json!({ "check": "preview", "view": view, "ok": ok, "steps": r["steps"] });
            if let Some(f) = failed.first() {
                check["failed_step"] = (*f).clone();
            }
            if let Some(want) = p["expect_contains"].as_str() {
                let found = r["text"].as_str().is_some_and(|t| t.contains(want));
                if !found {
                    ok = false;
                    check["ok"] = json!(false);
                    check["text"] = r["text"].clone();
                    check["error"] = json!(format!("the text render has no {want:?}"));
                }
            }
            passed &= ok;
            checks.push(check);
            continue;
        }
        let tool = t["tool"].as_str().unwrap_or_default();
        let r = call(
            "tool@1",
            "invoke",
            json!({ "call_id": format!("trial-{i}"), "name": tool, "input": t.get("input").cloned().unwrap_or(json!({})) }),
        )
        .await;
        let (ok, detail) = match &r {
            Ok(v) => {
                let status = v["result"]["status"].as_str().unwrap_or("?");
                let mut ok = status == "ok";
                if let Some(want) = t["expect_contains"].as_str() {
                    ok &= v["result"].to_string().contains(want);
                }
                (ok, v.clone())
            }
            Err(e) => (false, json!({ "error": e })),
        };
        passed &= ok;
        checks.push(json!({ "check": "test", "tool": tool, "ok": ok, "result": detail }));
    }
    Ok(finish(m, passed, checks, tools).await)
}

fn loaded_world(package: &Path) -> Result<String, CreatorError> {
    let text = std::fs::read_to_string(package.join("pdh-plugin.toml"))
        .map_err(|e| CreatorError::Io(e.to_string()))?;
    let t: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| CreatorError::Invalid(e.to_string()))?;
    Ok(t.get("plugin")
        .and_then(|p| p.get("world"))
        .and_then(|w| w.as_str())
        .unwrap_or("")
        .to_owned())
}
