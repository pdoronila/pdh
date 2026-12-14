//! `pdh.creator`: lets PDH write, test and load its own plugins.
//!
//! Tools (docs/design.md, "Creator mode"): `pdh_inspect`, `pdh_log_query`,
//! `plugin_scaffold`, `plugin_build`, `plugin_trial`, `plugin_promote`,
//! `plugin_rollback`, `mode_save`. Also a prompt section describing the
//! loop: inspect → scaffold → build (fix) → trial (fix) → ask → promote →
//! use. Guardrails are in docs/adr/0009-self-modification.md: created
//! plugins are WASM only, clamped to a capability ceiling, promoted only
//! after a passing trial *and* a human's approval (the specs mark
//! `plugin_promote` and `plugin_rollback` `requires_approval`), traced by
//! provenance, and rolled back automatically when they fail to come up.

mod build;
pub mod preview;
mod trial;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

pub use build::{clamp_capabilities, source_hash};

#[derive(Debug, thiserror::Error)]
pub enum CreatorError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Io(String),
}

/// What Creator needs from the session that hosts it (the daemon
/// implements this over its `Session`).
pub trait CreatorHost: Send + Sync {
    fn session_id(&self) -> String;
    /// `$PDH_HOME`.
    fn home(&self) -> PathBuf;
    fn workspace(&self) -> PathBuf;
    fn log_path(&self) -> PathBuf;
    fn flush_log(&self);
    /// Plugins, states, providers and slots, as JSON.
    fn inspect(&self) -> BoxFuture<'_, Result<Value, String>>;
    /// The profile entry filling `slot`, as JSON, if any.
    fn slot(&self, slot: &str) -> BoxFuture<'_, Option<Value>>;
    /// Puts a profile entry (JSON: `{slot, wasm, config, env}`) in its slot,
    /// mounting it; returns the plugin id.
    fn put_slot(&self, entry: Value) -> BoxFuture<'_, Result<String, String>>;
    fn remove_slot(&self, slot: &str) -> BoxFuture<'_, Result<(), String>>;
    /// The session's effective profile as TOML.
    fn profile_toml(&self) -> Result<String, String>;
    /// Runs the eval gate (Phase 10, ADR 0012) with `entry` (the candidate
    /// slot, as for `put_slot`) layered over the suite's profile. `None`
    /// when no suite is configured; otherwise the gate report as JSON
    /// (`passed`, `regressions`, `summary`).
    fn eval_gate(&self, _entry: Value) -> BoxFuture<'_, Result<Option<Value>, String>> {
        Box::pin(async { Ok(None) })
    }
    /// Asks an attached GUI to draw a view and capture it (ADR 0042,
    /// layer 3): `{tree, plugin, view, width, height, steps}` → `{png}`
    /// (base64) or an error saying why there is no image.
    fn capture(&self, _request: Value) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async { Err("no GUI is attached".to_owned()) })
    }
}

/// Slots whose replacement is always guarded (policy, the prompt, Creator).
pub const GUARDED_SLOT_SERVICES: &[&str] = &["policy@1", "prompt@1"];

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

pub struct Creator {
    manifest: Manifest,
    host: Arc<dyn CreatorHost>,
    target: Option<PathBuf>,
}

impl Creator {
    /// `target`: where builds compile (default `$PDH_HOME/creator/target`).
    pub fn new(host: Arc<dyn CreatorHost>, target: Option<PathBuf>) -> Self {
        Self {
            manifest: Manifest::new("pdh.creator", env!("CARGO_PKG_VERSION"))
                .provides(svc("tool@1"))
                .provides(svc("prompt-section@1"))
                .optionally(svc("tool-registry@1"))
                .optionally(svc("prompt@1")),
            host,
            target,
        }
    }
}

impl Plugin for Creator {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let service = Arc::new(Service {
            ctx: ctx.clone(),
            tree: build::Tree::new(&self.host.home(), self.target.clone()),
            host: Arc::clone(&self.host),
            trials: Mutex::new(BTreeMap::new()),
        });
        ctx.provide(svc("tool@1"), Arc::clone(&service) as _)?;
        ctx.provide(svc("prompt-section@1"), service)?;
        Ok(())
    }
}

/// A passing trial, by artifact hash.
#[derive(Debug, Clone)]
struct Passed {
    seq: u64,
    tools: Vec<String>,
    world: String,
}

struct Service {
    ctx: Context,
    tree: build::Tree,
    host: Arc<dyn CreatorHost>,
    trials: Mutex<BTreeMap<String, Passed>>,
}

const SECTION: &str = "You are in Creator mode: you can extend PDH itself by writing plugins. \
Load the \"pdh-plugin-authoring\" skill before writing one. The tools: pdh_inspect shows \
what exists; plugin_scaffold {name, world} creates a plugin; plugin_build {name, files} builds it \
and returns compiler errors; plugin_trial {build_id, tests} runs it in a throwaway kernel (for a \
ui-plugin, plugin_preview {build_id, steps} shows what it draws and its lint problems); \
plugin_promote {build_id, slot} installs it and needs a passing trial and a human's approval, \
after which you can use the new capability right away. Created plugins are \
WASM only and limited to reading or writing the workspace; if one needs more (network, env, \
exec, reading the session log or its events), say why and pass it as `widen` to plugin_promote so the human sees it. If a promoted plugin \
misbehaves, plugin_rollback {slot}. mode_save {name} saves the current setup as a profile.";

fn tool(name: &str, description: &str, schema: Value, guarded: bool) -> Value {
    let mut spec = json!({ "name": name, "description": description, "input_schema": schema });
    if guarded {
        spec["requires_approval"] = json!(true);
    }
    spec
}

fn specs() -> Value {
    let obj = |props: Value, required: &[&str]| json!({ "type": "object", "properties": props, "required": required });
    json!([
        tool(
            "pdh_inspect",
            "List mounted plugins, their states, the services they provide and require, and each profile slot's plugin and config.",
            obj(json!({}), &[]),
            false
        ),
        tool(
            "pdh_log_query",
            "Search this session's log: full-text `query` (FTS5), or filter by `topic` glob / `call_id`.",
            obj(
                json!({ "query": {"type":"string"}, "topic": {"type":"string"}, "call_id": {"type":"string"}, "limit": {"type":"integer"} }),
                &[]
            ),
            false
        ),
        tool(
            "plugin_scaffold",
            "Create a new plugin from the template for a world; returns its files. Worlds: tool-plugin, prompt-plugin, ui-plugin, command-plugin, service-plugin, policy-plugin, model-plugin, loop-plugin.",
            obj(
                json!({ "name": {"type":"string", "description": "kebab-case"}, "world": {"type":"string"} }),
                &["name", "world"]
            ),
            false
        ),
        tool(
            "plugin_build",
            "Write files into a scaffolded plugin (paths relative to it, e.g. src/lib.rs) and build it. Returns compiler errors to fix, or a build_id.",
            obj(
                json!({ "name": {"type":"string"}, "files": {"type":"object", "additionalProperties": {"type":"string"}} }),
                &["name"]
            ),
            false
        ),
        tool(
            "plugin_trial",
            "Mount a build (build_id, or a plugin name for its latest build) in a throwaway kernel with mock services, health-check it and run tests: tool calls ({tool, input, expect_contains?}) or, for a ui-plugin, previews ({preview: {view?, steps, expect_contains?}}; every step must pass). Nothing touches the live session.",
            obj(
                json!({ "build_id": {"type":"string"}, "tests": {"type":"array", "items": {"type":"object"}} }),
                &["build_id"]
            ),
            false
        ),
        tool(
            "plugin_preview",
            "See what a UI plugin build draws (ADR 0042): mounts it as plugin_trial does, feeds `events` ({topic, payload}), runs `steps` ({click: id}, {type: {id, text}}, {toggle: id}, {select: {id, value}}, {submit: id}, {event: {topic, payload}}, {capture: label}) and returns per view the tree, lint problems, a text render `width` columns wide and, when a GUI is attached, a PNG. Read-only.",
            obj(
                json!({ "build_id": {"type":"string"}, "view": {"type":"string"}, "events": {"type":"array", "items": {"type":"object"}}, "state": {"type":"object"}, "steps": {"type":"array", "items": {"type":"object"}}, "width": {"type":"integer"}, "image": {"type":"boolean"} }),
                &["build_id"]
            ),
            false
        ),
        tool(
            "plugin_promote",
            "Install a build (build_id or plugin name) that passed its trial and load it into this session in `slot`. Always asks the human. `widen` requests capabilities beyond the ceiling ({net, env, fs, exec, log, events}).",
            obj(
                json!({ "build_id": {"type":"string"}, "slot": {"type":"string"}, "config": {"type":"object"}, "widen": {"type":"object"} }),
                &["build_id", "slot"]
            ),
            true
        ),
        tool(
            "plugin_rollback",
            "Restore the plugin that filled `slot` before the last promote (or remove the slot). Always asks the human.",
            obj(json!({ "slot": {"type":"string"} }), &["slot"]),
            true
        ),
        tool(
            "mode_save",
            "Save this session's current plugin set and config as a profile named `name` ($PDH_HOME/profiles/<name>.toml).",
            obj(json!({ "name": {"type":"string"} }), &["name"]),
            false
        ),
    ])
}

impl ServiceObj for Service {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "specs" => Ok(specs()),
                "sections" => Ok(
                    json!([{ "plugin": "pdh.creator", "id": "creator", "order": 300, "priority": 95, "optional": false, "text": SECTION }]),
                ),
                "invoke" => {
                    let name = args["name"].as_str().unwrap_or_default().to_owned();
                    let input = args.get("input").cloned().unwrap_or(json!({}));
                    let cause = args["cause"].as_u64();
                    let result = match self.invoke(&name, &input, cause).await {
                        Ok(output) => json!({ "status": "ok", "output": output }),
                        Err(e) => json!({ "status": "error", "message": e.to_string() }),
                    };
                    Ok(json!({ "result": result }))
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

impl Service {
    fn emit(&self, topic: &str, payload: Value, cause: Option<u64>) -> Option<u64> {
        match cause {
            Some(c) => self.ctx.emit_caused(topic, payload, c),
            None => self.ctx.emit(topic, payload),
        }
        .ok()
    }

    async fn invoke(
        &self,
        name: &str,
        input: &Value,
        cause: Option<u64>,
    ) -> Result<Value, CreatorError> {
        let s = |k: &str| {
            input[k]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| CreatorError::Invalid(format!("{name} needs `{k}`")))
        };
        match name {
            "pdh_inspect" => self.host.inspect().await.map_err(CreatorError::Io),
            "pdh_log_query" => self.log_query(input),
            "plugin_scaffold" => self.tree.scaffold(&s("name")?, &s("world")?),
            "plugin_build" => {
                let files: BTreeMap<String, String> =
                    serde_json::from_value(input["files"].clone()).unwrap_or_default();
                let out = self.tree.build(&s("name")?, &files).await?;
                self.emit("creator.built", json!({ "name": s("name")?, "ok": out["ok"], "build_id": out["build_id"], "artifact_hash": out["artifact_hash"], "source_hash": out["source_hash"], "errors": out["errors"].as_array().map(Vec::len) }), cause);
                Ok(out)
            }
            "plugin_trial" => {
                let build = self.tree.build_record(&s("build_id")?)?;
                let tests = input["tests"].as_array().cloned().unwrap_or_default();
                let report = trial::run(&build, &self.host.workspace(), &tests).await?;
                let seq = self.emit(
                    "creator.trial",
                    json!({ "build_id": build.build_id, "artifact_hash": build.artifact_hash, "passed": report.passed, "world": report.world }),
                    cause,
                );
                if report.passed {
                    self.trials.lock().await.insert(
                        build.artifact_hash.clone(),
                        Passed {
                            seq: seq.unwrap_or(0),
                            tools: report.tools.clone(),
                            world: report.world.clone(),
                        },
                    );
                }
                Ok(report.report)
            }
            "plugin_preview" => {
                let build = self.tree.build_record(&s("build_id")?)?;
                let req = preview::Request::parse(input);
                let host: &dyn CreatorHost = &*self.host;
                let capture = move |r: Value| host.capture(r);
                let out =
                    preview::run(&build.package, &self.host.workspace(), &req, Some(&capture))
                        .await?;
                let mut out = out;
                preview::images_to_parts(&mut out);
                self.emit(
                    "creator.previewed",
                    json!({ "build_id": build.build_id, "ok": out["ok"], "images": out["images"].as_array().map_or(0, Vec::len) }),
                    cause,
                );
                Ok(out)
            }
            "plugin_promote" => {
                self.promote(&s("build_id")?, &s("slot")?, input, cause)
                    .await
            }
            "plugin_rollback" => self.rollback(&s("slot")?, cause).await,
            "mode_save" => {
                let name = s("name")?;
                if !pdh_templates::valid_name(&name) {
                    return Err(CreatorError::Invalid(format!(
                        "mode name {name:?} must be kebab-case"
                    )));
                }
                let text = self.host.profile_toml().map_err(CreatorError::Io)?;
                let dir = self.host.home().join("profiles");
                std::fs::create_dir_all(&dir).map_err(|e| CreatorError::Io(e.to_string()))?;
                let path = dir.join(format!("{name}.toml"));
                let header = format!(
                    "# Mode \"{name}\", saved by Creator from session {}.\n",
                    self.host.session_id()
                );
                std::fs::write(&path, header + &text)
                    .map_err(|e| CreatorError::Io(e.to_string()))?;
                self.emit(
                    "creator.mode_saved",
                    json!({ "name": name, "path": path }),
                    cause,
                );
                Ok(json!({ "name": name, "path": path }))
            }
            other => Err(CreatorError::Invalid(format!("unknown tool {other}"))),
        }
    }

    fn log_query(&self, input: &Value) -> Result<Value, CreatorError> {
        self.host.flush_log();
        let index = pdh_index::Index::open(&self.host.log_path())
            .map_err(|e| CreatorError::Io(e.to_string()))?;
        let limit = input["limit"].as_u64().unwrap_or(30) as usize;
        let rows = match input["query"].as_str() {
            Some(q) => index
                .search(q, limit)
                .map_err(|e| CreatorError::Invalid(e.to_string()))?,
            None => index
                .list(&pdh_index::Filter {
                    topic: input["topic"].as_str().map(str::to_owned),
                    call_id: input["call_id"].as_str().map(str::to_owned),
                    limit: Some(limit),
                    ..Default::default()
                })
                .map_err(|e| CreatorError::Io(e.to_string()))?,
        };
        Ok(json!(rows
            .iter()
            .map(|r| {
                let event = index.event(r.seq).ok().flatten();
                json!({ "seq": r.seq, "topic": r.topic, "source": r.source, "call_id": r.call_id, "payload": event.map(|e| truncate(&e.payload)) })
            })
            .collect::<Vec<_>>()))
    }

    async fn promote(
        &self,
        build_id: &str,
        slot: &str,
        input: &Value,
        cause: Option<u64>,
    ) -> Result<Value, CreatorError> {
        let build = self.tree.build_record(build_id)?;
        let passed = self
            .trials
            .lock()
            .await
            .get(&build.artifact_hash)
            .cloned()
            .ok_or_else(|| {
                CreatorError::Invalid(format!(
                    "{build_id} has no passing trial in this session; run plugin_trial first"
                ))
            })?;
        if !valid_slot(slot) {
            return Err(CreatorError::Invalid(format!(
                "slot {slot:?} must be kebab-case"
            )));
        }
        // Install: $PDH_HOME/plugins/<name>/<hash>/ with provenance.
        let dir = self
            .host
            .home()
            .join("plugins")
            .join(&build.name)
            .join(&build.artifact_hash[..12]);
        copy_dir(&build.package, &dir)?;
        if let Some(widen) = input.get("widen").filter(|w| w.is_object()) {
            let manifest = std::fs::read_to_string(dir.join("pdh-plugin.toml"))
                .map_err(|e| CreatorError::Io(e.to_string()))?;
            std::fs::write(dir.join("pdh-plugin.toml"), build::widen(&manifest, widen)?)
                .map_err(|e| CreatorError::Io(e.to_string()))?;
        }
        let provenance = Provenance {
            plugin: build.name.clone(),
            slot: slot.to_owned(),
            source_hash: build.source_hash.clone(),
            artifact_hash: build.artifact_hash.clone(),
            session: self.host.session_id(),
            trial_seq: passed.seq,
            widened: input.get("widen").cloned().unwrap_or(Value::Null),
            promoted_at: unix_time(),
        };
        std::fs::write(
            dir.join("provenance.json"),
            serde_json::to_string_pretty(&provenance).unwrap_or_default(),
        )
        .map_err(|e| CreatorError::Io(e.to_string()))?;

        let entry = json!({ "slot": slot, "wasm": dir, "config": input.get("config").cloned().unwrap_or(json!({})), "env": [] });
        // The eval gate, before the live kernel is touched.
        let subject = format!("creator:{}@{}", build.name, &build.artifact_hash[..12]);
        match self.host.eval_gate(entry.clone()).await {
            Ok(None) => {}
            Ok(Some(gate)) => {
                let passed = gate["passed"].as_bool().unwrap_or(false);
                self.emit(
                    "eval.gate",
                    json!({ "subject": subject, "passed": passed, "regressions": gate["regressions"], "warnings": gate["warnings"], "pass_rate": gate["pass_rate"], "slot": slot, "artifact_hash": build.artifact_hash }),
                    cause,
                );
                if !passed {
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(CreatorError::Invalid(format!(
                        "blocked by the eval gate; nothing was promoted.\n{}",
                        gate["summary"].as_str().unwrap_or_default()
                    )));
                }
            }
            Err(reason) => {
                let _ = std::fs::remove_dir_all(&dir);
                self.emit(
                    "eval.gate",
                    json!({ "subject": subject, "passed": false, "error": reason, "slot": slot, "artifact_hash": build.artifact_hash }),
                    cause,
                );
                return Err(CreatorError::Invalid(format!(
                    "the eval gate could not run, so nothing was promoted: {reason}"
                )));
            }
        }
        let previous = self.host.slot(slot).await;
        self.push_history(slot, previous.clone())?;
        let mounted = self.host.put_slot(entry).await;
        let health = match &mounted {
            Ok(id) => self.health(id, &passed).await,
            Err(e) => Err(e.clone()),
        };
        if let Err(reason) = health {
            // Auto-rollback: restore what was there.
            let restored = match &previous {
                Some(prev) => self.host.put_slot(prev.clone()).await.map(|_| ()),
                None => self.host.remove_slot(slot).await,
            };
            self.pop_history(slot)?;
            self.emit("creator.rolled_back", json!({ "slot": slot, "plugin": build.name, "artifact_hash": build.artifact_hash, "reason": reason, "restored": restored.is_ok(), "automatic": true }), cause);
            return Err(CreatorError::Invalid(format!(
                "promote failed its health check and was rolled back: {reason}"
            )));
        }
        let plugin = mounted.unwrap_or_default();
        self.emit(
            "creator.promoted",
            json!({
                "slot": slot, "plugin": plugin, "name": build.name, "path": dir,
                "source_hash": build.source_hash, "artifact_hash": build.artifact_hash,
                "session": provenance.session, "trial_seq": passed.seq, "widened": provenance.widened,
            }),
            cause,
        );
        Ok(
            json!({ "promoted": plugin, "slot": slot, "tools": passed.tools, "path": dir, "artifact_hash": build.artifact_hash }),
        )
    }

    /// After a promote: the plugin is Active and does its job in the live
    /// session (its tools are listed by the registry, or its sections are
    /// in the assembled prompt).
    async fn health(&self, plugin: &str, passed: &Passed) -> Result<(), String> {
        let inspect = self.host.inspect().await?;
        let state = inspect["plugins"]
            .as_array()
            .and_then(|p| p.iter().find(|x| x["id"] == plugin))
            .and_then(|x| x["state"].as_str())
            .unwrap_or("missing")
            .to_owned();
        if state != "active" {
            return Err(format!("{plugin} is {state}"));
        }
        match passed.world.as_str() {
            "tool-plugin" => {
                let registry = self
                    .ctx
                    .inject(&svc("tool-registry@1"))
                    .ok()
                    .flatten()
                    .ok_or("no tool-registry@1")?;
                let specs = registry
                    .call("specs", json!({}))
                    .await
                    .map_err(|e| e.to_string())?;
                let names: Vec<&str> = specs
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|s| s["name"].as_str())
                    .collect();
                for t in &passed.tools {
                    if !names.contains(&t.as_str()) {
                        return Err(format!("tool {t} is not listed after the promote"));
                    }
                }
                Ok(())
            }
            "prompt-plugin" => {
                let Some(prompt) = self.ctx.inject(&svc("prompt@1")).ok().flatten() else {
                    return Ok(());
                };
                let out = prompt
                    .call("assemble", json!({}))
                    .await
                    .map_err(|e| e.to_string())?;
                let found = out["sections"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|s| s["plugin"] == plugin)
                    || out["dropped"].as_array().is_some_and(|d| !d.is_empty());
                if found {
                    Ok(())
                } else {
                    Err(format!("{plugin} contributed no prompt section"))
                }
            }
            _ => Ok(()),
        }
    }

    async fn rollback(&self, slot: &str, cause: Option<u64>) -> Result<Value, CreatorError> {
        let previous = self.pop_history(slot)?.ok_or_else(|| {
            CreatorError::Invalid(format!("no promote to roll back in slot {slot}"))
        })?;
        let (to, result) = match previous {
            Some(entry) => (entry.clone(), self.host.put_slot(entry).await.map(|_| ())),
            None => (Value::Null, self.host.remove_slot(slot).await),
        };
        result.map_err(CreatorError::Io)?;
        self.emit(
            "creator.rolled_back",
            json!({ "slot": slot, "to": to, "automatic": false }),
            cause,
        );
        Ok(json!({ "slot": slot, "restored": to }))
    }

    fn history_path(&self) -> PathBuf {
        self.tree.root.join("history.json")
    }

    /// Per slot, a stack of what each promote replaced (`None`: empty slot).
    fn history(&self) -> BTreeMap<String, Vec<Option<Value>>> {
        std::fs::read_to_string(self.history_path())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn push_history(&self, slot: &str, previous: Option<Value>) -> Result<(), CreatorError> {
        let mut h = self.history();
        h.entry(slot.to_owned()).or_default().push(previous);
        self.save_history(&h)
    }

    /// `Some(previous)` if there was a promote to undo.
    fn pop_history(&self, slot: &str) -> Result<Option<Option<Value>>, CreatorError> {
        let mut h = self.history();
        let popped = h.get_mut(slot).and_then(Vec::pop);
        self.save_history(&h)?;
        Ok(popped)
    }

    fn save_history(&self, h: &BTreeMap<String, Vec<Option<Value>>>) -> Result<(), CreatorError> {
        std::fs::create_dir_all(&self.tree.root).map_err(|e| CreatorError::Io(e.to_string()))?;
        std::fs::write(
            self.history_path(),
            serde_json::to_string_pretty(h).unwrap_or_default(),
        )
        .map_err(|e| CreatorError::Io(e.to_string()))
    }
}

/// Recorded next to every promoted artifact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Provenance {
    pub plugin: String,
    pub slot: String,
    pub source_hash: String,
    pub artifact_hash: String,
    pub session: String,
    pub trial_seq: u64,
    pub widened: Value,
    pub promoted_at: u64,
}

fn valid_slot(slot: &str) -> bool {
    pdh_templates::valid_name(slot)
}

fn unix_time() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn copy_dir(from: &Path, to: &Path) -> Result<(), CreatorError> {
    std::fs::create_dir_all(to).map_err(|e| CreatorError::Io(e.to_string()))?;
    for entry in std::fs::read_dir(from)
        .map_err(|e| CreatorError::Io(e.to_string()))?
        .flatten()
    {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target).map_err(|e| CreatorError::Io(e.to_string()))?;
        }
    }
    Ok(())
}

fn truncate(v: &Value) -> Value {
    let s = v.to_string();
    if s.len() > 2000 {
        Value::String(format!(
            "{}…",
            &s[..s
                .char_indices()
                .map(|(i, _)| i)
                .take_while(|i| *i < 2000)
                .last()
                .unwrap_or(0)]
        ))
    } else {
        v.clone()
    }
}
