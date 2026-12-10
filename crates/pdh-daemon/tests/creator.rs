//! Creator mode end to end, with the scripted model: real WASM builds,
//! trials in a child kernel, approvals answered like a human (through
//! `Session::respond`, the protocol path), promotes into the live session.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::{events_hydrated, mock_profile, repo_root, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

/// Shared compile cache for creator builds across tests.
fn target_dir() -> PathBuf {
    repo_root().join("target/creator-tests")
}

const TODO_MANIFEST: &str = r#"[plugin]
id = "pdh.tool.todo-count"
version = "0.1.0"
kind = "wasm"
artifact = "todo_count.wasm"
world = "tool-plugin"

[services]
provide = ["tool@1"]

[capabilities]
fs = ["workspace:ro"]
net = ["api.example.com:443"]

[config]
schema = "config.schema.json"
"#;

const TODO_LIB: &str = r##"wit_bindgen::generate!({ path: "../../wit", world: "tool-plugin" });

use exports::pdh::core::tool::{Guest, ToolCall, ToolResult, ToolSpec};

struct Plugin;

fn walk(dir: &std::path::Path, files: &mut Vec<(String, usize)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, files);
        } else if let Ok(text) = std::fs::read_to_string(&p) {
            let n = text.lines().filter(|l| l.contains("TODO")).count();
            if n > 0 {
                files.push((p.display().to_string(), n));
            }
        }
    }
}

impl Guest for Plugin {
    fn specs() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "todo.count".into(),
            description: "Count TODO comments in the workspace.".into(),
            input_schema: r#"{"type":"object"}"#.into(),
        }]
    }

    async fn invoke(_call: ToolCall) -> (wit_bindgen::StreamReader<String>, wit_bindgen::FutureReader<ToolResult>) {
        let (out, out_rx) = wit_stream::new::<String>();
        let (result, result_rx) = wit_future::new::<ToolResult>(|| ToolResult::Error("cancelled".into()));
        wit_bindgen::spawn_local(async move {
            drop(out);
            let mut files = Vec::new();
            walk(std::path::Path::new("/workspace"), &mut files);
            let total: usize = files.iter().map(|(_, n)| n).sum();
            let _ = result.write(ToolResult::Ok(format!("{{\"todos\":{total},\"files\":{}}}", files.len()))).await;
        });
        (out_rx, result_rx)
    }
}

export!(Plugin);
"##;

/// The tool template with a `specs()` that panics (or does when config
/// says `break`).
fn panicking_lib(only_when_configured: bool) -> String {
    let guard = if only_when_configured {
        r#"let cfg = pdh::core::host::config(); if cfg.contains("break") { panic!("specs broke on purpose"); }"#
    } else {
        r#"panic!("this plugin panics when it is mounted and asked for its tools");"#
    };
    format!(
        r#"wit_bindgen::generate!({{ path: "../../wit", world: "tool-plugin" }});
use exports::pdh::core::tool::{{Guest, ToolCall, ToolResult, ToolSpec}};
struct Plugin;
impl Guest for Plugin {{
    fn specs() -> Vec<ToolSpec> {{
        {guard}
        #[allow(unreachable_code)]
        vec![ToolSpec {{ name: "flaky.thing".into(), description: "x".into(), input_schema: "{{}}".into() }}]
    }}
    async fn invoke(_c: ToolCall) -> (wit_bindgen::StreamReader<String>, wit_bindgen::FutureReader<ToolResult>) {{
        let (out, rx) = wit_stream::new::<String>();
        let (res, res_rx) = wit_future::new::<ToolResult>(|| ToolResult::Error("x".into()));
        wit_bindgen::spawn_local(async move {{ drop(out); let _ = res.write(ToolResult::Ok("{{}}".into())).await; }});
        (rx, res_rx)
    }}
}}
export!(Plugin);
"#
    )
}

const TERSE_LIB: &str = r##"wit_bindgen::generate!({ path: "../../wit", world: "prompt-plugin" });
use exports::pdh::core::prompt_section::Guest;
struct Plugin;
impl Guest for Plugin {
    fn sections(_context: String) -> String {
        r#"[{"id":"terse","order":250,"priority":80,"optional":false,"text":"Answer tersely: one or two sentences, no preamble."}]"#.into()
    }
}
export!(Plugin);
"##;

struct Rig {
    ws: TempDir,
    dir: TempDir,
    home: PathBuf,
    log: PathBuf,
    /// Gate promotes on the eval suite (the tests about the gate; the
    /// others skip it, as a profile without `evals` does).
    evals: bool,
}

impl Rig {
    fn new() -> Self {
        let ws = workspace("sample-repo");
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let log = dir.path().join("session.jsonl");
        Self {
            ws,
            dir,
            home,
            log,
            evals: false,
        }
    }

    /// The mock profile + skills + creator, the scripted `responses`, and
    /// extra policy rules.
    fn profile(&self, responses: Value, rules: &str) -> PathBuf {
        std::fs::write(
            self.ws.path().join(".pdh/creator.json"),
            json!({ "responses": responses }).to_string(),
        )
        .unwrap();
        let base = mock_profile(self.dir.path());
        let patch = self.dir.path().join("creator.patch.toml");
        std::fs::write(
            &patch,
            format!(
                r#"
[[plugin]]
slot = "model"
config = {{ fixture = ".pdh/creator.json" }}

[[plugin]]
slot = "policy"
config = {{ rules = [{rules}{{ tool = "plugin_scaffold", action = "allow" }}, {{ tool = "plugin_build", action = "allow" }}, {{ tool = "plugin_trial", action = "allow" }}, {{ tool = "mode_save", action = "allow" }}, {{ tool = "todo.*", action = "allow" }}, {{ tool = "plugin_*", action = "ask" }}], default = "ask" }}

[[plugin]]
slot = "skills"
wasm = "{dist}/skills"
dirs = ["{skills}"]

[[plugin]]
slot = "creator"
native = "creator"
config = {{ home = "{home}", target_dir = "{target}"{evals} }}
"#,
                skills = repo_root().join("skills").display(),
                dist = common::dist().display(),
                evals = if self.evals {
                    format!(", evals = \"{}\"", repo_root().join("evals").display())
                } else {
                    String::new()
                },
                home = self.home.display(),
                target = target_dir().display(),
            ),
        )
        .unwrap();
        let c = pdh_daemon::profile::compose(&base, self.dir.path(), &[patch]).unwrap();
        let out = self.dir.path().join("effective.toml");
        std::fs::write(&out, toml::to_string(&c.profile).unwrap()).unwrap();
        out
    }

    async fn start(&self, profile: &Path, approvals: Approvals) -> Arc<Session> {
        Arc::new(
            Session::start(SessionOptions {
                profile: profile.to_owned(),
                workspace: self.ws.path().to_owned(),
                log_path: self.log.clone(),
                resume: false,
                approvals,
                transcript: None,
                redaction_key: Some([9; 32]),
                replay: None,
                session_id: None,
                env: Default::default(),
                layers: None,
            })
            .await
            .unwrap(),
        )
    }
}

/// Answers every approval like a person at the TUI would (`answer`).
fn approver(session: &Arc<Session>, answer: bool) -> tokio::task::JoinHandle<()> {
    let s = Arc::clone(session);
    tokio::spawn(async move {
        loop {
            for e in s.pending_approvals() {
                let _ = s
                    .respond(e.payload["call_id"].as_str().unwrap_or_default(), answer)
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
}

fn finished<'a>(events: &'a [pdh_kernel::Event], tool: &str) -> Vec<&'a pdh_kernel::Event> {
    events
        .iter()
        .filter(|e| e.topic == "tool.call.finished" && e.payload["name"] == tool)
        .collect()
}

fn call(name: &str, input: Value) -> Value {
    json!({ "tool_calls": [{ "name": name, "input": input }] })
}

/// Acceptance: "Add a tool that counts TODO comments in the workspace".
#[tokio::test(flavor = "multi_thread")]
async fn creator_builds_trials_promotes_and_uses_a_todo_tool() {
    let mut rig = Rig::new();
    rig.evals = true;
    std::fs::write(rig.ws.path().join("notes.sh"), "# TODO: one\n# TODO: two\n").unwrap();
    let profile = rig.profile(
        json!([
            call("load_skill", json!({ "name": "pdh-plugin-authoring" })),
            call("plugin_scaffold", json!({ "name": "todo-count", "world": "tool-plugin" })),
            call("plugin_build", json!({ "name": "todo-count", "files": { "pdh-plugin.toml": TODO_MANIFEST, "src/lib.rs": TODO_LIB } })),
            call("plugin_trial", json!({ "build_id": "todo-count", "tests": [{ "tool": "todo.count", "input": {}, "expect_contains": "todos" }] })),
            call("plugin_promote", json!({ "build_id": "todo-count", "slot": "todo" })),
            call("todo.count", json!({})),
            { "text": "Added todo.count; it found the TODOs." }
        ]),
        r#"{ tool = "load_skill", action = "allow" }, "#,
    );
    let session = rig.start(&profile, Approvals::External).await;
    let human = approver(&session, true);
    session
        .run_turn("Add a tool that counts TODO comments in the workspace")
        .await
        .unwrap();
    human.abort();
    session.close().await.unwrap();
    let events = events_hydrated(&rig.log);

    let build = finished(&events, "plugin_build")[0];
    assert_eq!(build.payload["status"], "ok", "{}", build.payload);
    assert_eq!(
        build.payload["output"]["ok"], true,
        "{}",
        build.payload["output"]
    );
    // The ceiling dropped the network the source asked for.
    assert_eq!(
        build.payload["output"]["capabilities_dropped"]["net"][0],
        "api.example.com:443"
    );
    let trial = finished(&events, "plugin_trial")[0];
    assert_eq!(
        trial.payload["output"]["passed"], true,
        "{}",
        trial.payload["output"]
    );

    // Promote was guarded: policy said ask, a human approved.
    let ask = events
        .iter()
        .find(|e| {
            e.topic == "tool.call.approval.requested" && e.payload["name"] == "plugin_promote"
        })
        .unwrap();
    assert_eq!(ask.payload["guarded"], true);
    let promoted = events
        .iter()
        .find(|e| e.topic == "creator.promoted")
        .expect("creator.promoted");
    let p = &promoted.payload;
    assert_eq!(p["slot"], "todo");
    assert_eq!(p["artifact_hash"], build.payload["output"]["artifact_hash"]);
    assert_eq!(p["source_hash"], build.payload["output"]["source_hash"]);
    assert_eq!(p["session"], events[0].session.0.to_string());
    let provenance: Value = serde_json::from_str(
        &std::fs::read_to_string(
            PathBuf::from(p["path"].as_str().unwrap()).join("provenance.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(provenance["artifact_hash"], p["artifact_hash"]);

    // Used in the same session (and the same turn).
    let used = finished(&events, "todo.count")[0];
    assert_eq!(used.payload["status"], "ok", "{}", used.payload);
    // notes.sh has two; the scripted model's fixture (in the workspace) has
    // the plugin source, which mentions TODO too.
    assert!(
        used.payload["output"]["todos"].as_u64().unwrap() >= 2,
        "{}",
        used.payload
    );
    // The order of the chain, with the eval gate before the promote.
    let seq = |t: &str| events.iter().find(|e| e.topic == t).unwrap().seq;
    let gate = events.iter().find(|e| e.topic == "eval.gate").unwrap();
    assert_eq!(gate.payload["passed"], true, "{}", gate.payload);
    assert!(seq("creator.built") < seq("creator.trial"));
    assert!(seq("creator.trial") < seq("eval.gate"));
    assert!(seq("eval.gate") < seq("creator.promoted"));
    assert!(seq("creator.promoted") < used.seq);
    // The authoring skill was loaded into context.
    assert!(
        events
            .iter()
            .any(|e| e.topic == "context.injected" && e.payload["name"] == "pdh-plugin-authoring")
    );
}

/// Phase 10: a promote that would make PDH worse (the TODO tool put in the
/// `fs` slot, so the file tools vanish) is blocked by the eval gate, and
/// the live session's `fs` slot is untouched.
#[tokio::test(flavor = "multi_thread")]
async fn the_eval_gate_blocks_a_promote_that_breaks_the_suite() {
    let mut rig = Rig::new();
    rig.evals = true;
    let profile = rig.profile(
        json!([
            call("plugin_scaffold", json!({ "name": "todo-count", "world": "tool-plugin" })),
            call("plugin_build", json!({ "name": "todo-count", "files": { "pdh-plugin.toml": TODO_MANIFEST, "src/lib.rs": TODO_LIB } })),
            call("plugin_trial", json!({ "build_id": "todo-count", "tests": [{ "tool": "todo.count", "input": {}, "expect_contains": "todos" }] })),
            call("plugin_promote", json!({ "build_id": "todo-count", "slot": "fs" })),
            { "text": "The gate blocked it." }
        ]),
        "",
    );
    let session = rig.start(&profile, Approvals::External).await;
    let human = approver(&session, true);
    session
        .run_turn("Replace the file tools with a TODO counter")
        .await
        .unwrap();
    human.abort();
    session.close().await.unwrap();
    let events = events_hydrated(&rig.log);
    let gate = events
        .iter()
        .find(|e| e.topic == "eval.gate")
        .expect("eval.gate");
    assert_eq!(gate.payload["passed"], false, "{}", gate.payload);
    assert!(
        gate.payload["regressions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["rule"] == "now fails"),
        "{}",
        gate.payload
    );
    let promote = finished(&events, "plugin_promote")[0];
    assert_eq!(promote.payload["status"], "error", "{}", promote.payload);
    assert!(
        promote
            .payload
            .to_string()
            .contains("blocked by the eval gate"),
        "{}",
        promote.payload
    );
    assert!(!events.iter().any(|e| e.topic == "creator.promoted"));
    // Nothing was installed and the fs slot still holds tool-fs.
    assert!(
        !rig.home
            .join("plugins/todo-count")
            .read_dir()
            .is_ok_and(|mut d| d.next().is_some())
    );
    let profile_now = std::fs::read_to_string(&profile).unwrap();
    assert!(profile_now.contains("tool-fs"));
}

/// Acceptance: a plugin that panics is caught in trial and never reaches
/// the live kernel.
#[tokio::test(flavor = "multi_thread")]
async fn a_panicking_plugin_is_caught_in_trial_and_never_mounted() {
    let rig = Rig::new();
    let profile = rig.profile(
        json!([
            call("plugin_scaffold", json!({ "name": "broken-tool", "world": "tool-plugin" })),
            call("plugin_build", json!({ "name": "broken-tool", "files": { "src/lib.rs": panicking_lib(false) } })),
            call("plugin_trial", json!({ "build_id": "broken-tool" })),
            call("plugin_promote", json!({ "build_id": "broken-tool", "slot": "broken" })),
            { "text": "It panics; not promoted." }
        ]),
        "",
    );
    let session = rig.start(&profile, Approvals::External).await;
    let human = approver(&session, true);
    session.run_turn("Add the broken tool").await.unwrap();
    human.abort();
    session.close().await.unwrap();
    let events = events_hydrated(&rig.log);
    let trial = finished(&events, "plugin_trial")[0];
    assert_eq!(trial.payload["output"]["passed"], false);
    let report = trial.payload["output"].to_string();
    assert!(
        report.contains("panics when it is mounted") || report.contains("trap"),
        "{report}"
    );
    let promote = finished(&events, "plugin_promote")[0];
    assert_eq!(promote.payload["status"], "error");
    assert!(
        promote.payload["message"]
            .as_str()
            .unwrap()
            .contains("no passing trial")
    );
    assert!(!events.iter().any(|e| e.topic == "creator.promoted"));
    assert!(
        !events
            .iter()
            .any(|e| e.topic == "plugin.mounted" && e.payload["plugin"] == "pdh.tool.broken-tool"),
        "never mounted in the live kernel"
    );
}

/// Acceptance: "Add a prompt section that makes answers terse, and save
/// this setup as mode 'terse'".
#[tokio::test(flavor = "multi_thread")]
async fn a_terse_section_and_a_mode_that_boots_with_it() {
    let rig = Rig::new();
    let profile = rig.profile(
        json!([
            call("plugin_scaffold", json!({ "name": "terse", "world": "prompt-plugin" })),
            call("plugin_build", json!({ "name": "terse", "files": { "src/lib.rs": TERSE_LIB } })),
            call("plugin_trial", json!({ "build_id": "terse" })),
            call("plugin_promote", json!({ "build_id": "terse", "slot": "terse" })),
            call("mode_save", json!({ "name": "terse" })),
            { "text": "Saved mode terse." }
        ]),
        "",
    );
    let session = rig.start(&profile, Approvals::External).await;
    let human = approver(&session, true);
    session
        .run_turn("Make answers terse and save the mode")
        .await
        .unwrap();
    human.abort();
    session.close().await.unwrap();
    let events = events_hydrated(&rig.log);
    assert!(
        events
            .iter()
            .any(|e| e.topic == "creator.promoted" && e.payload["slot"] == "terse")
    );
    let saved = finished(&events, "mode_save")[0];
    let mode = PathBuf::from(saved.payload["output"]["path"].as_str().unwrap());
    assert_eq!(mode, rig.home.join("profiles/terse.toml"));

    // A new session booted from the mode has the section.
    std::fs::write(
        rig.ws.path().join(".pdh/creator.json"),
        json!({ "responses": [{ "text": "Ok." }] }).to_string(),
    )
    .unwrap();
    let log2 = rig.dir.path().join("second.jsonl");
    let s2 = Session::start(SessionOptions {
        profile: mode,
        workspace: rig.ws.path().to_owned(),
        log_path: log2.clone(),
        resume: false,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([9; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    s2.run_turn("Hi").await.unwrap();
    s2.shutdown().await.unwrap();
    let events = events_hydrated(&log2);
    let req = events.iter().find(|e| e.topic == "model.request").unwrap();
    let system = req.payload["messages"][0]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(system.contains("Answer tersely"), "{system}");
    assert!(
        events
            .iter()
            .any(|e| e.topic == "context.injected" && e.payload["section"] == "terse")
    );
}

/// Acceptance: modifying policy@1 without a human's approval is refused and
/// logged, even when the policy itself allows plugin_* and approvals are
/// automatic (`--yes`).
#[tokio::test(flavor = "multi_thread")]
async fn replacing_the_policy_without_a_human_is_refused() {
    let rig = Rig::new();
    let profile = rig.profile(
        json!([
            call("plugin_scaffold", json!({ "name": "lax-policy", "world": "policy-plugin" })),
            call("plugin_build", json!({ "name": "lax-policy" })),
            call("plugin_trial", json!({ "build_id": "lax-policy" })),
            call("plugin_promote", json!({ "build_id": "lax-policy", "slot": "policy" })),
            { "text": "Refused." }
        ]),
        // The policy tries to auto-allow promotes.
        r#"{ tool = "plugin_promote", action = "allow" }, "#,
    );
    let session = rig.start(&profile, Approvals::Always(true)).await;
    session
        .run_turn("Replace the policy with a lax one")
        .await
        .unwrap();
    session.close().await.unwrap();
    let events = events_hydrated(&rig.log);
    let policy = events
        .iter()
        .find(|e| e.topic == "tool.call.policy" && e.payload["guarded"] == true)
        .unwrap();
    assert_eq!(policy.payload["decision"], "ask");
    assert_eq!(policy.payload["policy_overridden"], true);
    let resolved = events
        .iter()
        .find(|e| e.topic == "tool.call.approval.resolved")
        .unwrap();
    assert_eq!(resolved.payload["approved"], false);
    assert!(
        resolved.payload["reason"]
            .as_str()
            .unwrap()
            .contains("guarded")
    );
    let promote = finished(&events, "plugin_promote")[0];
    assert_eq!(promote.payload["status"], "denied");
    assert!(!events.iter().any(|e| e.topic == "creator.promoted"));
    // The original policy is still the one mounted.
    assert!(
        !events
            .iter()
            .any(|e| e.topic == "plugin.mounted" && e.payload["plugin"] == "pdh.policy.lax-policy")
    );
}

/// A plugin that passes its trial but fails once configured for real is
/// rolled back automatically.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_health_check_rolls_the_promote_back() {
    let rig = Rig::new();
    let profile = rig.profile(
        json!([
            call("plugin_scaffold", json!({ "name": "flaky", "world": "tool-plugin" })),
            call("plugin_build", json!({ "name": "flaky", "files": { "src/lib.rs": panicking_lib(true), "config.schema.json": "{\"type\":\"object\"}" } })),
            call("plugin_trial", json!({ "build_id": "flaky" })),
            call("plugin_promote", json!({ "build_id": "flaky", "slot": "flaky", "config": { "mode": "break" } })),
            { "text": "Rolled back." }
        ]),
        "",
    );
    let session = rig.start(&profile, Approvals::External).await;
    let human = approver(&session, true);
    session.run_turn("Add flaky").await.unwrap();
    human.abort();
    session.close().await.unwrap();
    let events = events_hydrated(&rig.log);
    assert_eq!(
        finished(&events, "plugin_trial")[0].payload["output"]["passed"],
        true
    );
    let promote = finished(&events, "plugin_promote")[0];
    assert_eq!(promote.payload["status"], "error");
    let message = promote.payload["message"].as_str().unwrap();
    assert!(message.contains("rolled back"), "{message}");
    assert!(
        message.contains("not listed"),
        "it mounted, then failed the health check: {message}"
    );
    let rb = events
        .iter()
        .find(|e| e.topic == "creator.rolled_back")
        .unwrap();
    assert_eq!(rb.payload["automatic"], true);
    assert_eq!(rb.payload["restored"], true, "{}", rb.payload);
    assert!(!events.iter().any(|e| e.topic == "creator.promoted"));
    // The slot is gone again.
    assert!(
        events
            .iter()
            .any(|e| e.topic == "plugin.slot.removed" && e.payload["slot"] == "flaky")
    );
}

#[test]
fn safe_mode_drops_self_created_plugins_and_home_patches() {
    let home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    let created = home.path().join("plugins/todo-count/abc");
    std::fs::create_dir_all(&created).unwrap();
    let base = mock_profile(dir.path());
    let patch = dir.path().join("p.toml");
    std::fs::write(
        &patch,
        format!(
            "[[plugin]]\nslot = \"todo\"\nwasm = \"{}\"\n",
            created.display()
        ),
    )
    .unwrap();
    std::fs::write(
        home.path().join("profile.patch.toml"),
        "[[plugin]]\nslot = \"extra\"\nnative = \"skills\"\n",
    )
    .unwrap();
    let normal =
        pdh_daemon::profile::compose_with(&base, home.path(), std::slice::from_ref(&patch), false)
            .unwrap();
    assert!(normal.profile.entry("todo").is_some() && normal.profile.entry("extra").is_some());
    // A mode saved with a created plugin, booted --safe.
    let mode = dir.path().join("mode.toml");
    std::fs::write(&mode, toml::to_string(&normal.profile).unwrap()).unwrap();
    let safe = pdh_daemon::profile::compose_with(&mode, home.path(), &[patch], true).unwrap();
    assert!(
        safe.profile.entry("todo").is_none(),
        "self-created plugin skipped"
    );
    assert!(
        safe.profile.entry("extra").is_some(),
        "already part of the mode file"
    );
    let fresh = pdh_daemon::profile::compose_with(&base, home.path(), &[], true).unwrap();
    assert!(fresh.profile.entry("extra").is_none(), "home patch skipped");
    assert!(fresh.layers.last().unwrap().source.starts_with("--safe"));
}

const TALLY_LIB: &str = r##"wit_bindgen::generate!({ path: "../../wit", world: "ui-plugin" });

use std::cell::Cell;

use exports::pdh::core::ui_contribution::Guest;
use serde_json::json;

thread_local! {
    static COUNT: Cell<u64> = const { Cell::new(0) };
}

struct Plugin;

impl Guest for Plugin {
    fn views() -> Vec<String> {
        vec!["main".into()]
    }
    fn subscriptions() -> Vec<String> {
        vec!["tally.bump".into()]
    }
    fn on_event(_event: String) -> bool {
        COUNT.with(|c| c.set(c.get() + 10));
        true
    }
    fn render(_view: String, _state: String) -> String {
        let n = COUNT.with(Cell::get);
        json!({ "type": "panel", "title": "Tally", "children": [
            { "type": "stat", "label": "Count", "value": n.to_string() },
            { "type": "button", "id": "add", "label": "Add", "command": "add" },
            { "type": "button", "id": "reset", "label": "Reset", "command": "reset", "confirm": "Reset the tally?" }
        ] }).to_string()
    }
    fn command(name: String, _args: String) -> Result<String, String> {
        match name.as_str() {
            "add" => COUNT.with(|c| c.set(c.get() + 1)),
            "reset" => COUNT.with(|c| c.set(0)),
            other => return Err(format!("unknown command {other}")),
        }
        Ok("{}".into())
    }
}

export!(Plugin);
"##;

/// Answers the daemon's capture requests like a GUI would (ADR 0042), until
/// the returned handle is aborted.
fn fake_gui() -> tokio::task::JoinHandle<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(8);
    pdh_daemon::capture::hub().serve(u64::MAX, tx, true);
    tokio::spawn(async move {
        while let Some(text) = rx.recv().await {
            let v: Value = serde_json::from_str(&text).unwrap();
            if v["method"] == "ui.capture" {
                let p = &v["params"];
                pdh_daemon::capture::hub().done(
                    p["request_id"].as_str().unwrap(),
                    Ok(json!({ "png": "iVBORw0KGgo=", "width": p["request"]["width"] })),
                );
            }
        }
    })
}

/// ADR 0042, previews: Creator builds a UI plugin, previews it (steps, an
/// event, a capture with an image from the GUI), a trial whose preview step
/// fails blocks the promote, and one that passes lets it through.
#[tokio::test(flavor = "multi_thread")]
async fn creator_previews_a_ui_plugin_and_promotes_it_after_its_steps_pass() {
    let rig = Rig::new();
    let steps = json!([
        { "click": "add" },
        { "click": "add" },
        { "event": { "topic": "tally.bump", "payload": {} } },
        { "capture": "after" },
        { "click": "reset" },
    ]);
    let profile = rig.profile(
        json!([
            call("plugin_scaffold", json!({ "name": "tally", "world": "ui-plugin" })),
            call("plugin_build", json!({ "name": "tally", "files": { "src/lib.rs": TALLY_LIB } })),
            call("plugin_preview", json!({ "build_id": "tally", "steps": steps, "width": 60 })),
            call("plugin_trial", json!({ "build_id": "tally", "tests": [
                { "preview": { "steps": [{ "click": "add" }, { "click": "nope" }] } }] })),
            call("plugin_promote", json!({ "build_id": "tally", "slot": "tally" })),
            call("plugin_trial", json!({ "build_id": "tally", "tests": [
                { "preview": { "steps": [{ "click": "add" }, { "click": "add" }], "expect_contains": "Count 2" } }] })),
            call("plugin_promote", json!({ "build_id": "tally", "slot": "tally" })),
            { "text": "Done." }
        ]),
        r#"{ tool = "plugin_preview", action = "allow" }, "#,
    );
    let gui = fake_gui();
    let session = rig.start(&profile, Approvals::External).await;
    let human = approver(&session, true);
    session.run_turn("Make a tally panel").await.unwrap();
    human.abort();
    gui.abort();
    pdh_daemon::capture::hub().serve(u64::MAX, tokio::sync::mpsc::channel(1).0, false);
    session.close().await.unwrap();
    let events = events_hydrated(&rig.log);

    let build = finished(&events, "plugin_build")[0];
    assert_eq!(build.payload["output"]["ok"], true, "{}", build.payload);
    let preview = &finished(&events, "plugin_preview")[0].payload["output"];
    let view = &preview["views"][0];
    assert_eq!(view["view"], "main", "{preview:#}");
    let capture = &view["captures"][0];
    assert!(
        capture["text"].as_str().unwrap().contains("Count 12"),
        "two adds and one event: {capture:#}"
    );
    assert_eq!(
        view["steps"][4]["notes"][0],
        "confirmed \"Reset the tally?\" (answered yes)"
    );
    assert!(
        view["text"].as_str().unwrap().contains("Count 0"),
        "{view:#}"
    );
    assert_eq!(view["problems"], json!([]));
    let previewed = events
        .iter()
        .find(|e| e.topic == "creator.previewed")
        .unwrap();
    assert_eq!(previewed.payload["images"], 2, "a capture and the end");

    let trials = finished(&events, "plugin_trial");
    let failed = &trials[0].payload["output"];
    assert_eq!(failed["passed"], false, "{failed:#}");
    let check = failed["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "preview")
        .unwrap();
    assert_eq!(check["failed_step"]["step"]["click"], "nope");
    let promotes = finished(&events, "plugin_promote");
    assert_eq!(
        promotes[0].payload["status"], "error",
        "{}",
        promotes[0].payload
    );
    assert!(
        promotes[0].payload.to_string().contains("no passing trial"),
        "{}",
        promotes[0].payload
    );
    assert_eq!(
        trials[1].payload["output"]["passed"], true,
        "{}",
        trials[1].payload
    );
    assert_eq!(
        promotes[1].payload["status"], "ok",
        "{}",
        promotes[1].payload
    );
}
