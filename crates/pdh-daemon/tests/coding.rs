//! Phase 8 coding tools, end to end with the scripted model and the real
//! cargo and git: a cross-crate fix (search → edit ×2 → test → commit), and
//! the tools' refusals and diagnostics.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::process::Command;

use common::{dist, events, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

fn git(ws: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=PDH Test",
            "-c",
            "user.email=pdh@example.invalid",
        ])
        .args(args)
        .current_dir(ws)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The rust-ws fixture as a fresh git repo (committer identity set locally).
fn rust_ws() -> TempDir {
    let ws = workspace("rust-ws");
    git(ws.path(), &["init", "-q", "-b", "main"]);
    git(ws.path(), &["config", "user.name", "PDH Test"]);
    git(ws.path(), &["config", "user.email", "pdh@example.invalid"]);
    git(ws.path(), &["add", "-A"]);
    git(ws.path(), &["commit", "-q", "-m", "seed"]);
    ws
}

/// A coding profile over the test plugin build, with the given mock script.
fn profile(dir: &Path, fixture: &str, extra: &str) -> std::path::PathBuf {
    let d = dist().display().to_string();
    let text = format!(
        r#"
[[plugin]]
slot = "model"
wasm = "{d}/model-mock"
config = {{ fixture = "{fixture}" }}

[[plugin]]
slot = "policy"
wasm = "{d}/policy-basic"
config = {{ rules = [{{ tool = "*", action = "allow" }}], default = "allow" }}

[[plugin]]
slot = "fs"
wasm = "{d}/tool-fs"
config = {{ overwrite = false }}

[[plugin]]
slot = "edit"
wasm = "{d}/tool-edit"

[[plugin]]
slot = "search"
wasm = "{d}/tool-search"

[[plugin]]
slot = "diagnostics"
wasm = "{d}/tool-diagnostics"

[[plugin]]
slot = "git"
wasm = "{d}/tool-git"

[[plugin]]
slot = "loop"
wasm = "{d}/loop-react"
config = {{ max_steps = 12 }}

[[plugin]]
slot = "registry"
native = "tool-registry"

[[plugin]]
slot = "session"
native = "session-store"

[[plugin]]
slot = "exec"
native = "host-exec"

[[plugin]]
slot = "prompt"
wasm = "{d}/prompt-assembler"
{extra}
"#
    );
    let path = dir.join("profile.toml");
    std::fs::write(&path, text).unwrap();
    path
}

async fn run(ws: &Path, fixture: &str, prompt: &str) -> (Value, Vec<pdh_kernel::Event>) {
    run_with(ws, fixture, "", &[prompt]).await
}

async fn run_with(
    ws: &Path,
    fixture: &str,
    extra: &str,
    prompts: &[&str],
) -> (Value, Vec<pdh_kernel::Event>) {
    let session_dir = TempDir::new().unwrap();
    let log_path = session_dir.path().join("session.jsonl");
    let session = Session::start(SessionOptions {
        profile: profile(session_dir.path(), fixture, extra),
        workspace: ws.to_owned(),
        log_path: log_path.clone(),
        resume: false,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([1; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    let mut out = Value::Null;
    for prompt in prompts {
        out = session.run_turn(prompt).await.unwrap();
        // End-of-turn hooks run on the bus after the turn returns.
        for _ in 0..200 {
            let log = events(&log_path);
            let turn_end = log
                .iter()
                .rev()
                .find(|e| e.topic == "session.turn.finished")
                .map(|e| e.seq);
            let hooks_pending = extra.contains("end_of_turn")
                && !log.iter().any(|e| {
                    e.topic == "hook.ran"
                        && e.payload["on"] == "end_of_turn"
                        && Some(e.seq) > turn_end
                });
            if !hooks_pending {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
    session.shutdown().await.unwrap();
    pdh_log::verify(&log_path).unwrap();
    (out, events(&log_path))
}

fn finished(events: &[pdh_kernel::Event]) -> Vec<&Value> {
    events
        .iter()
        .filter(|e| e.topic == "tool.call.finished")
        .map(|e| &e.payload)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn fixes_a_bug_across_two_crates_and_commits() {
    let ws = rust_ws();
    let (out, events) = run(ws.path(), ".pdh/mock-fix.json", "Fix the failing test").await;
    assert!(out["text"].as_str().unwrap().contains("committed"), "{out}");

    let done = finished(&events);
    let names: Vec<&str> = done.iter().map(|p| p["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "cargo.test",
            "search.grep",
            "edit.replace",
            "edit.replace",
            "cargo.test",
            "git.commit"
        ]
    );
    assert!(done.iter().all(|p| p["status"] == "ok"), "{done:#?}");

    // The first test run failed with the assertion; the second passed.
    let before = &done[0]["output"];
    assert_eq!(before["ok"], false);
    assert_eq!(before["failed"][0]["name"], "tests::totals_areas");
    assert!(
        before["failed"][0]["message"]
            .as_str()
            .unwrap()
            .contains("left: 28"),
        "{before}"
    );
    let found = done[1]["output"]["matches"].as_array().unwrap();
    let files: Vec<&str> = found.iter().map(|m| m["path"].as_str().unwrap()).collect();
    assert!(
        files.contains(&"shapes/src/lib.rs") && files.contains(&"report/src/lib.rs"),
        "{files:?}"
    );
    let after = &done[4]["output"];
    assert_eq!(
        (after["ok"].as_bool(), after["passed"].as_u64()),
        (Some(true), Some(1)),
        "{after}"
    );

    // The commit is real and touches both crates.
    let commit = done[5]["output"]["commit"].as_str().unwrap();
    assert_eq!(git(ws.path(), &["rev-parse", "HEAD"]).trim(), commit);
    let changed = git(ws.path(), &["show", "--name-only", "--format=%s", "HEAD"]);
    assert!(
        changed.starts_with("fix: Rect::area multiplies"),
        "{changed}"
    );
    assert!(changed.contains("shapes/src/lib.rs") && changed.contains("report/src/lib.rs"));
    // Nothing left uncommitted but cargo's lockfile.
    let status = git(ws.path(), &["status", "--porcelain"]);
    assert!(
        status.lines().all(|l| l.ends_with("Cargo.lock")),
        "{status}"
    );
    let rerun = Command::new("cargo")
        .arg("test")
        .arg("-q")
        .current_dir(ws.path())
        .output()
        .unwrap();
    assert!(rerun.status.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn tools_refuse_clearly_and_report_diagnostics() {
    let ws = rust_ws();
    let script = json!({ "responses": [
        { "tool_calls": [
            { "name": "edit.replace", "input": { "path": "shapes/src/lib.rs", "old": "self.w + self.h", "new": "0" } },
            { "name": "edit.replace", "input": { "path": "shapes/src/lib.rs", "old": "self.width * self.h", "new": "0" } },
            { "name": "fs.write", "input": { "path": "shapes/src/lib.rs", "content": "" } },
            { "name": "edit.create", "input": { "path": "shapes/src/lib.rs", "content": "" } },
            { "name": "edit.patch", "input": { "diff": "--- a/shapes/src/lib.rs\n+++ b/shapes/src/lib.rs\n@@ -1,1 +1,1 @@\n-//! Nope.\n+//! Yes.\n" } },
            { "name": "git.push", "input": { "force": true } },
            { "name": "git.push", "input": {} }
        ] },
        { "tool_calls": [
            { "name": "edit.replace", "input": { "path": "shapes/src/lib.rs", "old": "    pub fn area(&self) -> u32 {\n        self.w + self.h", "new": "    pub fn area(&self) -> u32 {\n        \"oops\"" } },
            { "name": "cargo.check", "input": { "package": "shapes" } },
            { "name": "git.status", "input": {} },
            { "name": "git.diff", "input": { "stat": true } },
            // Absolute paths into the workspace work; others say where the tools reach.
            { "name": "fs.read", "input": { "path": format!("{}/shapes/Cargo.toml", ws.path().display()) } },
            { "name": "search.files", "input": { "path": format!("{}/shapes", ws.path().display()) } },
            { "name": "fs.read", "input": { "path": "/etc/hosts" } }
        ] },
        { "text": "done" }
    ] });
    std::fs::write(ws.path().join(".pdh/errors.json"), script.to_string()).unwrap();
    let (_, events) = run(ws.path(), ".pdh/errors.json", "Try things").await;
    let done = finished(&events);
    let by = |i: usize| {
        (
            done[i]["status"].as_str().unwrap(),
            done[i]["message"].as_str().unwrap_or_default(),
        )
    };

    let (s, m) = by(0);
    assert_eq!(s, "error");
    assert!(m.contains("matches 2 times (lines 11, 15)"), "{m}");
    let (s, m) = by(1);
    assert!(
        s == "error" && m.contains("not found. Closest line 11"),
        "{m}"
    );
    let (s, m) = by(2);
    assert!(
        s == "error" && m.contains("exists; change it with edit.replace"),
        "{m}"
    );
    let (s, m) = by(3);
    assert!(s == "error" && m.contains("exists"), "{m}");
    let (s, m) = by(4);
    assert!(
        s == "error" && m.contains("hunk 1") && m.contains("nothing was changed"),
        "{m}"
    );
    // git.push is guarded: automatic approval refuses it before the tool
    // runs (the tool's own refusal of `force` is unit-tested in tool-git).
    assert_ne!(done[5]["status"], "ok", "{:?}", done[5]);
    assert_ne!(done[6]["status"], "ok", "{:?}", done[6]);
    let guarded = events
        .iter()
        .find(|e| e.topic == "tool.call.approval.resolved" && e.payload["approved"] == false)
        .unwrap();
    assert!(
        guarded.payload["reason"]
            .as_str()
            .unwrap()
            .starts_with("guarded")
    );

    // A type error comes back structured.
    assert_eq!(done[7]["status"], "ok");
    let check = &done[8]["output"];
    assert_eq!(check["ok"], false, "{check}");
    let d = &check["diagnostics"][0];
    assert_eq!(
        (d["level"].as_str(), d["code"].as_str()),
        (Some("error"), Some("E0308")),
        "{d}"
    );
    assert_eq!(
        (d["file"].as_str(), d["line"].as_u64()),
        (Some("shapes/src/lib.rs"), Some(11))
    );
    let status = &done[9]["output"];
    assert_eq!(status["branch"], "main");
    assert_eq!(status["changes"][0]["path"], "shapes/src/lib.rs");
    assert!(
        done[10]["output"]["output"]
            .as_str()
            .unwrap()
            .contains("1 file changed")
    );
    assert_eq!(done[11]["status"], "ok", "{:?}", done[11]);
    assert_eq!(done[11]["output"]["path"], "shapes/Cargo.toml");
    assert_eq!(done[12]["status"], "ok", "{:?}", done[12]);
    let (s, m) = by(13);
    assert!(
        s == "error" && m.contains("outside this session's workspace") && m.contains("agent.run"),
        "{m}"
    );
}

// The old native form on purpose: composing rewrites it to the WASM hooks
// plugin next to the profile's other plugins (ADR 0015).
const HOOKS: &str = r#"
[[plugin]]
slot = "hooks"
native = "hooks"
config = { hooks = [
  { name = "cargo-check", on = "after_edit", paths = ["**/*.rs"], command = "cargo check --quiet --color never --message-format short 2>&1 | grep -E '^[a-z/_.]+:[0-9]+:[0-9]+: error' ; exit 0", mode = "annotate" },
  { name = "no-status", on = "before_tool", tools = ["git.status"], command = "echo 'status is off-limits'; exit 3", mode = "block" },
  { name = "turn-summary", on = "end_of_turn", command = "echo files: $(git status --porcelain | wc -l | tr -d ' ')", mode = "annotate" },
] }
"#;

#[tokio::test(flavor = "multi_thread")]
async fn hooks_annotate_block_and_note() {
    let ws = rust_ws();
    let script = json!({ "responses": [
        { "tool_calls": [
            { "name": "edit.replace", "input": { "path": "shapes/src/lib.rs", "old": "        self.w + self.h\n    }\n\n    pub fn perimeter", "new": "        \"oops\"\n    }\n\n    pub fn perimeter" } },
            { "name": "git.status", "input": {} },
            { "name": "edit.create", "input": { "path": "notes.txt", "content": "hi" } }
        ] },
        { "text": "first turn done" },
        { "text": "second turn done" }
    ] });
    std::fs::write(ws.path().join(".pdh/hooks.json"), script.to_string()).unwrap();
    let (_, events) = run_with(ws.path(), ".pdh/hooks.json", HOOKS, &["Break it", "Again"]).await;
    let done = finished(&events);

    // after_edit: cargo check's error rides along with the edit's result.
    assert_eq!(done[0]["status"], "ok");
    let notes = done[0]["output"]["hook_notes"].as_array().unwrap();
    assert!(
        notes[0]
            .as_str()
            .unwrap()
            .starts_with("[hook cargo-check] shapes/src/lib.rs:11:9: error"),
        "{notes:?}"
    );
    // before_tool block: git.status never ran.
    assert_eq!(done[1]["status"], "blocked");
    assert!(
        done[1]["message"]
            .as_str()
            .unwrap()
            .contains("status is off-limits")
    );
    assert!(
        !events
            .iter()
            .any(|e| e.topic == "tool.call.started" && e.payload["name"] == "git.status")
    );
    // A non-Rust edit doesn't trigger the Rust hook.
    assert!(
        done[2]["output"].get("hook_notes").is_none(),
        "{:?}",
        done[2]
    );
    let ran: Vec<(&str, &str)> = events
        .iter()
        .filter(|e| e.topic == "hook.ran")
        .map(|e| {
            (
                e.payload["hook"].as_str().unwrap(),
                e.payload["on"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        ran,
        [
            ("cargo-check", "after_tool"),
            ("no-status", "before_tool"),
            ("turn-summary", "end_of_turn"),
            ("turn-summary", "end_of_turn")
        ]
    );

    // end_of_turn: the note reaches the model at the start of the next turn.
    let note = events.iter().find(|e| e.topic == "session.note").unwrap();
    assert!(
        note.payload["text"]
            .as_str()
            .unwrap()
            .starts_with("[hook turn-summary] files: 4"),
        "{note:?}"
    );
    let requests: Vec<_> = events
        .iter()
        .filter(|e| e.topic == "model.request")
        .collect();
    let last = requests.last().unwrap().payload.to_string();
    assert!(
        last.contains("[note from hooks]") && last.contains("files: 4"),
        "{last}"
    );
}

/// A child agent profile: the scripted model reading `fixture` from the
/// child's own workspace, with edit and shell tools.
fn child_profile(ws: &Path, name: &str, fixture: &str) {
    let d = dist().display().to_string();
    let text = format!(
        r#"
[[plugin]]
slot = "model"
wasm = "{d}/model-mock"
config = {{ fixture = "{fixture}" }}

[[plugin]]
slot = "policy"
wasm = "{d}/policy-basic"
config = {{ rules = [{{ tool = "*", action = "allow" }}], default = "allow" }}

[[plugin]]
slot = "edit"
wasm = "{d}/tool-edit"

[[plugin]]
slot = "shell"
wasm = "{d}/tool-shell"

[[plugin]]
slot = "loop"
wasm = "{d}/loop-react"

[[plugin]]
slot = "registry"
native = "tool-registry"

[[plugin]]
slot = "session"
native = "session-store"

[[plugin]]
slot = "exec"
native = "host-exec"
"#
    );
    std::fs::write(ws.join(".pdh").join(name), text).unwrap();
}

/// Whether a file in `from` can be cloned copy-on-write into `to` (APFS on
/// one volume on macOS, a reflink on Linux), the way worktree seeds are.
fn clones_between(from: &Path, to: &Path) -> bool {
    let (src, dst) = (from.join(".clone-probe"), to.join(".clone-probe"));
    std::fs::write(&src, "probe").unwrap();
    let ok = if cfg!(target_os = "macos") {
        // `cp -c` copies for real across volumes; only one APFS volume clones.
        use std::os::unix::fs::MetadataExt;
        let same = from.metadata().unwrap().dev() == to.metadata().unwrap().dev();
        let apfs = Command::new("df")
            .args(["-T", "apfs"])
            .arg(to)
            .output()
            .is_ok_and(|o| o.status.success() && o.stdout.split(|b| *b == b'\n').count() > 2);
        same && apfs
    } else {
        Command::new("cp")
            .arg("--reflink=always")
            .arg(&src)
            .arg(&dst)
            .status()
            .is_ok_and(|s| s.success())
    };
    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(&dst);
    ok
}

#[tokio::test(flavor = "multi_thread")]
async fn subagents_work_in_parallel_worktrees() {
    let ws = rust_ws();
    let home = TempDir::new().unwrap();
    // A rendezvous proves the children run at the same time, however long
    // each takes to start: each marks its arrival, then waits (up to 30 s)
    // for the other. Run one after the other, the first would give up.
    let barrier = TempDir::new().unwrap();
    for (who, file) in [("a", "a.txt"), ("b", "b.txt")] {
        let other = if who == "a" { "b" } else { "a" };
        let b = barrier.path().display();
        let rendezvous = format!(
            "touch '{b}/{who}'; i=0; while [ $i -lt 300 ]; do [ -f '{b}/{other}' ] && exit 0; sleep 0.1; i=$((i+1)); done; exit 1"
        );
        let script = json!({ "responses": [
            { "tool_calls": [
                { "name": "shell.exec", "input": { "cmd": rendezvous, "timeout_s": 60 } },
                { "name": "edit.create", "input": { "path": file, "content": format!("written by {who}\n") } }
            ] },
            { "text": format!("created {file}") }
        ] });
        std::fs::write(
            ws.path().join(format!(".pdh/child-{who}.json")),
            script.to_string(),
        )
        .unwrap();
        child_profile(
            ws.path(),
            &format!("child-{who}.toml"),
            &format!(".pdh/child-{who}.json"),
        );
    }
    // Worktrees start from HEAD: the children's scripts must be committed.
    git(ws.path(), &["add", "-A"]);
    git(ws.path(), &["commit", "-q", "-m", "child scripts"]);
    // The parent's (ignored) target/debug: a dependency unit and a unit of
    // the workspace crate `shapes`.
    let seeding = std::env::var_os("CARGO_TARGET_DIR").is_none();
    let h = "0123456789abcdef";
    let dep_units = [
        format!(".fingerprint/serde-{h}/lib-serde"),
        format!("deps/libserde-{h}.rlib"),
        format!("build/serde-{h}/output"),
    ];
    let ws_units = [
        format!(".fingerprint/shapes-{h}/lib-shapes"),
        format!("deps/libshapes-{h}.rlib"),
        format!("deps/serde-{h}.serde.x-cgu.0.rcgu.o"),
    ];
    if seeding {
        for unit in dep_units.iter().chain(&ws_units) {
            let path = ws.path().join("target/debug").join(unit);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "unit").unwrap();
        }
    }
    let parent = json!({ "responses": [
        { "tool_calls": [{ "name": "agent.run", "input": { "tasks": [
            { "task": "Create a.txt", "profile": ".pdh/child-a.toml", "worktree": true },
            { "task": "Create b.txt", "profile": ".pdh/child-b.toml", "worktree": true }
        ] } }] },
        { "text": "both done" }
    ] });
    std::fs::write(ws.path().join(".pdh/parent.json"), parent.to_string()).unwrap();
    let extra = format!(
        "[[plugin]]\nslot = \"subagent\"\nnative = \"subagent\"\nconfig = {{ home = \"{}\" }}\n",
        home.path().display()
    );
    let (out, events) = run_with(
        ws.path(),
        ".pdh/parent.json",
        &extra,
        &["Do both in parallel"],
    )
    .await;
    assert_eq!(out["text"], "both done");

    let call = finished(&events)
        .into_iter()
        .find(|p| p["name"] == "agent.run")
        .unwrap();
    assert_eq!(call["status"], "ok", "{call}");
    let results = call["output"]["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    for (r, (mine, theirs)) in results.iter().zip([("a.txt", "b.txt"), ("b.txt", "a.txt")]) {
        assert_eq!(r["status"], "ok", "{r}");
        assert_eq!(r["files"], json!([mine]), "{r}");
        let wt = Path::new(r["workspace"].as_str().unwrap());
        assert!(wt.starts_with(home.path().join("worktrees")));
        assert!(
            wt.join(mine).is_file() && !wt.join(theirs).exists(),
            "worktrees are separate"
        );
        // The child's work is committed on its own branch.
        let branch = r["branch"].as_str().unwrap();
        let shown = git(ws.path(), &["show", "--name-only", "--format=", branch]);
        assert_eq!(shown.trim(), mine);
    }
    assert_ne!(results[0]["branch"], results[1]["branch"]);
    // No PDH Cargo config: each worktree builds into its own target/,
    // seeded with the parent's dependency units (not its workspace ones)
    // where the filesystem clones copy-on-write.
    let clones = seeding && clones_between(ws.path(), home.path());
    for r in results {
        let wt = Path::new(r["workspace"].as_str().unwrap());
        assert!(
            !wt.parent().unwrap().join(".cargo/config.toml").exists(),
            "no build-dir config"
        );
        let debug = wt.join("target/debug");
        if clones {
            for unit in &dep_units {
                assert_eq!(
                    std::fs::read_to_string(debug.join(unit)).ok().as_deref(),
                    Some("unit"),
                    "{unit} seeded"
                );
            }
        }
        for unit in &ws_units {
            assert!(!debug.join(unit).exists(), "{unit} not seeded");
        }
    }
    assert!(
        !home.path().join("worktrees/.cargo/config.toml").exists(),
        "no config shared by every worktree"
    );
    assert!(
        !ws.path().join("a.txt").exists() && !ws.path().join("b.txt").exists(),
        "the parent workspace is untouched"
    );

    // The children are linked to the parent and ran at the same time.
    let parent_session = events[0].session;
    let call_id = call["call_id"].clone();
    for r in results {
        let child_log = home
            .path()
            .join("sessions")
            .join(r["child_session"].as_str().unwrap())
            .join("session.jsonl");
        let child = common::events(&child_log);
        let started = child.iter().find(|e| e.topic == "session.started").unwrap();
        assert_eq!(
            started.payload["parent"]["session"],
            parent_session.0.to_string()
        );
        assert_eq!(started.payload["parent"]["call_id"], call_id);
        // Each saw the other arrive: they ran at the same time.
        let met = child
            .iter()
            .find(|e| e.topic == "tool.call.finished" && e.payload["name"] == "shell.exec")
            .unwrap();
        assert_eq!(
            met.payload["output"]["exit_code"], 0,
            "the children overlap in time: {:?}",
            met.payload
        );
    }
    let linked: Vec<&str> = events
        .iter()
        .filter(|e| e.topic.starts_with("subagent."))
        .map(|e| e.topic.as_str())
        .collect();
    assert_eq!(
        linked.iter().filter(|t| **t == "subagent.started").count(),
        2
    );
    assert_eq!(
        linked.iter().filter(|t| **t == "subagent.finished").count(),
        2
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_over_its_token_budget_is_stopped() {
    let ws = rust_ws();
    let home = TempDir::new().unwrap();
    let steps: Vec<Value> = (0..20)
        .map(|_| json!({ "text": "again", "tool_calls": [{ "name": "shell.exec", "input": { "cmd": "sleep 0.2" } }] }))
        .collect();
    std::fs::write(
        ws.path().join(".pdh/spin.json"),
        json!({ "responses": steps }).to_string(),
    )
    .unwrap();
    child_profile(ws.path(), "spin.toml", ".pdh/spin.json");
    let parent = json!({ "responses": [
        { "tool_calls": [{ "name": "agent.run", "input": { "tasks": [{ "task": "spin", "profile": ".pdh/spin.toml", "max_tokens": 50 }] } }] },
        { "text": "stopped it" }
    ] });
    std::fs::write(ws.path().join(".pdh/parent.json"), parent.to_string()).unwrap();
    let extra = format!(
        "[[plugin]]\nslot = \"subagent\"\nnative = \"subagent\"\nconfig = {{ home = \"{}\" }}\n",
        home.path().display()
    );
    let (out, events) = run_with(ws.path(), ".pdh/parent.json", &extra, &["Spin"]).await;
    assert_eq!(out["text"], "stopped it");
    let r = &finished(&events)[0]["output"]["results"][0];
    assert_eq!(r["status"], "budget_exceeded", "{r}");
    let child = common::events(
        &home
            .path()
            .join("sessions")
            .join(r["child_session"].as_str().unwrap())
            .join("session.jsonl"),
    );
    assert!(
        child
            .iter()
            .any(|e| e.topic == "session.turn.cancelled" && e.payload["reason"] == "budget")
    );
    assert!(
        child.iter().filter(|e| e.topic == "model.request").count() < 5,
        "stopped early"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_coding_profile_boots_with_every_tool() {
    let ws = rust_ws();
    std::fs::write(
        ws.path().join(".pdh/hello.json"),
        json!({ "responses": [{ "text": "hello" }] }).to_string(),
    )
    .unwrap();
    // Project rules the size of PDH's own CLAUDE.md (~16,000 characters).
    let rules = "- Keep the kernel small; every side effect goes through Context.\n".repeat(250);
    std::fs::write(ws.path().join("CLAUDE.md"), &rules).unwrap();
    let root = common::repo_root();
    let text = std::fs::read_to_string(root.join("profiles/coding.toml")).unwrap();
    let model_start = text.find("[[plugin]]\nslot = \"model\"").unwrap();
    let model_end = model_start + text[model_start..].find("\n\n").unwrap();
    let mock = "[[plugin]]\nslot = \"model\"\nwasm = \"../plugins-dist/model-mock\"\nconfig = { fixture = \".pdh/hello.json\" }";
    let text = format!("{}{mock}{}", &text[..model_start], &text[model_end..]);
    // The claude-plan provider is a process plugin this test's dist lacks;
    // the router it served is replaced by the mock above.
    let plan_start = text.find("[[plugin]]\nslot = \"claude-plan\"").unwrap();
    let plan_end = plan_start + text[plan_start..].find("\n\n").unwrap();
    let text = format!("{}{}", &text[..plan_start], &text[plan_end..])
        .replace("../plugins-dist", &dist().display().to_string())
        .replace(
            "\"../skills\"",
            &format!("{:?}", root.join("skills").display().to_string()),
        );
    let dir = TempDir::new().unwrap();
    let profile = dir.path().join("coding.toml");
    std::fs::write(&profile, text).unwrap();
    let log = dir.path().join("s.jsonl");
    let session = Session::start(SessionOptions {
        profile,
        workspace: ws.path().to_owned(),
        log_path: log.clone(),
        resume: false,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([1; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    let out = session.run_turn("hi").await.unwrap();
    session.shutdown().await.unwrap();
    assert_eq!(out["text"], "hello");
    let events = common::events_hydrated(&log);
    let request = events.iter().find(|e| e.topic == "model.request").unwrap();
    let tools: Vec<&str> = request.payload["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for want in [
        "edit.replace",
        "edit.patch",
        "edit.create",
        "search.grep",
        "search.files",
        "cargo.check",
        "cargo.clippy",
        "cargo.test",
        "git.status",
        "git.commit",
        "git.push",
        "fs.read",
        "shell.exec",
        "web.fetch",
        "web.fetch_range",
        "web.search",
        "agent.run",
        "load_skill",
    ] {
        assert!(tools.contains(&want), "{want} missing from {tools:?}");
    }
    // The terminal plugin is mounted, but its tools (and ui.*) are left out
    // of coding's tool list (ADR 0031 decision 7).
    assert!(
        !tools
            .iter()
            .any(|t| t.starts_with("terminal.") || t.starts_with("ui.")),
        "{tools:?}"
    );
    // The session checklist (ADR 0037) is on the list; the task list's
    // task.add is not (todo.write replaces it), but task.done/task.list are.
    assert!(tools.contains(&"todo.write"), "{tools:?}");
    assert!(tools.contains(&"task.done"), "{tools:?}");
    assert!(tools.contains(&"task.list"), "{tools:?}");
    assert!(!tools.contains(&"task.add"), "{tools:?}");
    let spec_bytes = request.payload["tools"].to_string().len();
    eprintln!(
        "coding profile: {} tools, {spec_bytes} bytes of specs",
        tools.len()
    );
    // A CLAUDE.md of about 4,000 tokens is never dropped (decision 9).
    assert!(
        !events.iter().any(|e| e.topic == "prompt.section.dropped"),
        "a section was dropped"
    );
    // Spec flags are lifted out of the schema the model sees.
    let push = request.payload["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "git.push")
        .unwrap();
    assert!(push["input_schema"].get("x-pdh").is_none(), "{push}");
    let system = request.payload["messages"][0].to_string();
    assert!(
        system.contains("untrusted") && system.contains("pdh-plugin-authoring"),
        "skills index and marker note"
    );
    assert!(
        system.contains("Project rules from CLAUDE.md"),
        "rules kept"
    );
}

/// A subagent runs on the model its parent picked (`/model`, the picker)
/// unless its task names a profile or an agent with models of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_inherits_the_model_its_parent_picked() {
    let ws = rust_ws();
    let home = TempDir::new().unwrap();
    // The child replays the same script: its agent.run is refused (children
    // have no subagent tool), then it answers.
    let script = json!({ "responses": [
        { "tool_calls": [{ "name": "agent.run", "input": { "tasks": [{ "task": "look around" }] } }] },
        { "text": "done" }
    ] });
    std::fs::write(ws.path().join(".pdh/inherit.json"), script.to_string()).unwrap();
    let extra = format!(
        "[[plugin]]\nslot = \"subagent\"\nnative = \"subagent\"\nconfig = {{ home = \"{}\" }}\n",
        home.path().display()
    );
    let session_dir = TempDir::new().unwrap();
    let log_path = session_dir.path().join("session.jsonl");
    let session = Session::start(SessionOptions {
        profile: profile(session_dir.path(), ".pdh/inherit.json", &extra),
        workspace: ws.path().to_owned(),
        log_path: log_path.clone(),
        resume: false,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([1; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    session
        .select_model("local", Some("Inkling 2 Mini"))
        .unwrap();
    session.run_turn("Delegate").await.unwrap();
    session.shutdown().await.unwrap();
    let events = events(&log_path);
    let r = &finished(&events)[0]["output"]["results"][0];
    let child = common::events(
        &home
            .path()
            .join("sessions")
            .join(r["child_session"].as_str().unwrap())
            .join("session.jsonl"),
    );
    let picked = child
        .iter()
        .find(|e| e.topic == "model.selected")
        .expect("the child starts on the parent's model");
    assert_eq!(picked.payload["provider"], "local");
    assert_eq!(picked.payload["model"], "Inkling 2 Mini");
}
