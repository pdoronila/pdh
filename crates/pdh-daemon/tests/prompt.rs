//! The system prompt from prompt-section plugins, the token budget, and
//! skills loaded on demand.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{events_hydrated, mock_profile, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use tempfile::TempDir;

fn compose(dir: &Path, patch: &str) -> std::path::PathBuf {
    let base = mock_profile(dir);
    let p = dir.join("p.patch.toml");
    std::fs::write(&p, patch).unwrap();
    let c = pdh_daemon::profile::compose(&base, dir, &[p]).unwrap();
    let out = dir.join("effective.toml");
    std::fs::write(&out, toml::to_string(&c.profile).unwrap()).unwrap();
    out
}

async fn run(profile: &Path, ws: &Path, log: &Path, prompt: &str) {
    let session = Session::start(SessionOptions {
        profile: profile.to_owned(),
        workspace: ws.to_owned(),
        log_path: log.to_owned(),
        resume: false,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([6; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap();
    session.run_turn(prompt).await.unwrap();
    session.shutdown().await.unwrap();
}

fn system_text(events: &[pdh_kernel::Event]) -> String {
    let req = events.iter().find(|e| e.topic == "model.request").unwrap();
    let first = &req.payload["messages"][0];
    assert_eq!(first["role"], "system", "{first}");
    first["content"][0]["text"].as_str().unwrap().to_owned()
}

fn injected(events: &[pdh_kernel::Event], kind: &str) -> Vec<String> {
    events
        .iter()
        .filter(|e| e.topic == "context.injected" && e.payload["kind"] == kind)
        .map(|e| {
            e.payload["section"]
                .as_str()
                .or_else(|| e.payload["name"].as_str())
                .unwrap_or("")
                .to_owned()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_system_prompt_comes_from_section_plugins() {
    let ws = workspace("sample-repo");
    std::fs::write(
        ws.path().join("CLAUDE.md"),
        "Always write tests in POSIX sh.\n",
    )
    .unwrap();
    let dir = TempDir::new().unwrap();
    let profile = compose(dir.path(), "");
    let log = dir.path().join("s.jsonl");
    run(&profile, ws.path(), &log, "Fix the failing test").await;
    let events = events_hydrated(&log);

    let system = system_text(&events);
    assert!(system.starts_with("You are PDH"), "{system}");
    assert!(system.contains("Read before you edit"), "{system}");
    assert!(
        system.contains("Always write tests in POSIX sh."),
        "project rules: {system}"
    );
    // One context.injected per section, attributed to its plugin, once
    // (the prompt didn't change between steps).
    let sections = injected(&events, "prompt_section");
    assert_eq!(
        sections,
        [
            "persona",
            "tool-guidance",
            "untrusted-content",
            "project-rules"
        ],
        "{sections:?}"
    );
    let persona = events
        .iter()
        .find(|e| e.topic == "context.injected" && e.payload["section"] == "persona")
        .unwrap();
    assert_eq!(persona.payload["plugin"], "pdh.prompt.base");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_over_budget_prompt_drops_optional_sections_first() {
    let ws = workspace("sample-repo");
    std::fs::write(ws.path().join("CLAUDE.md"), "rule ".repeat(400)).unwrap();
    let dir = TempDir::new().unwrap();
    let profile = compose(
        dir.path(),
        "[[plugin]]\nslot = \"prompt\"\nconfig = { budget_tokens = 120 }\n",
    );
    let log = dir.path().join("s.jsonl");
    run(&profile, ws.path(), &log, "Fix the failing test").await;
    let events = events_hydrated(&log);
    let system = system_text(&events);
    assert!(system.starts_with("You are PDH"));
    assert!(!system.contains("rule rule"), "rules were dropped");
    let dropped = events
        .iter()
        .find(|e| e.topic == "prompt.section.dropped")
        .unwrap();
    assert_eq!(dropped.payload["section"], "project-rules");
    assert_eq!(
        injected(&events, "prompt_section"),
        ["persona", "tool-guidance", "untrusted-content"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn skills_are_indexed_in_the_prompt_and_loaded_on_demand() {
    let ws = workspace("sample-repo");
    let dir = TempDir::new().unwrap();
    let skills = dir.path().join("skills/greeting");
    std::fs::create_dir_all(&skills).unwrap();
    std::fs::write(
        skills.join("SKILL.md"),
        "---\nname: greeting\ndescription: How to greet the user properly.\n---\nSay hello in Esperanto: Saluton!\n",
    )
    .unwrap();
    std::fs::write(
        ws.path().join(".pdh/skill.json"),
        r#"{"responses":[{"tool_calls":[{"name":"load_skill","input":{"name":"greeting"}}]},{"text":"Saluton!"}]}"#,
    )
    .unwrap();
    // The old native form on purpose: composing rewrites it to the WASM
    // skills plugin with `dirs` (ADR 0015), so this covers that migration.
    let profile = compose(
        dir.path(),
        "[[plugin]]\nslot = \"model\"\nconfig = { fixture = \".pdh/skill.json\" }\n\n[[plugin]]\nslot = \"skills\"\nnative = \"skills\"\nconfig = { dirs = [\"./skills\"] }\n\n[[plugin]]\nslot = \"policy\"\nconfig = { rules = [{ tool = \"load_skill\", action = \"allow\" }] }\n",
    );
    let log = dir.path().join("s.jsonl");
    run(&profile, ws.path(), &log, "Greet me").await;
    let events = events_hydrated(&log);
    let system = system_text(&events);
    assert!(
        system.contains("- greeting: How to greet the user properly."),
        "{system}"
    );
    assert!(
        !system.contains("Esperanto"),
        "the body is not in the prompt"
    );
    assert_eq!(injected(&events, "skill"), ["greeting"]);
    let done = events
        .iter()
        .find(|e| e.topic == "tool.call.finished" && e.payload["name"] == "load_skill")
        .unwrap();
    assert!(done.payload["output"].as_str().unwrap().contains("Saluton"));
}

/// The Agent Skills standard folders in the workspace are read after the
/// profile's: `.agents/skills` overrides `.claude/skills` by name, and
/// `load_skill` lists a skill's files, says where it lives and reads one.
#[tokio::test(flavor = "multi_thread")]
async fn workspace_agent_skills_folders_are_read_too() {
    let ws = workspace("sample-repo");
    let dir = TempDir::new().unwrap();
    let write = |rel: &str, text: &str| {
        let path = ws.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        ".claude/skills/deploy/SKILL.md",
        "---\nname: deploy\ndescription: old way\n---\nOld.\n",
    );
    write(
        ".agents/skills/deploy/SKILL.md",
        "---\nname: deploy\ndescription: How we deploy.\n---\nRun the script.\n",
    );
    write(".agents/skills/deploy/scripts/go.sh", "echo go\n");
    write(
        ".agents/skills/deploy/references/env.md",
        "Staging is blue.\n",
    );
    std::fs::write(
        ws.path().join(".pdh/skill.json"),
        r#"{"responses":[{"tool_calls":[{"name":"load_skill","input":{"name":"deploy"}}]},{"tool_calls":[{"name":"load_skill","input":{"name":"deploy","file":"references/env.md"}}]},{"tool_calls":[{"name":"load_skill","input":{"name":"deploy","file":"../../../x"}}]},{"text":"ok"}]}"#,
    )
    .unwrap();
    let profile = compose(
        dir.path(),
        "[[plugin]]\nslot = \"model\"\nconfig = { fixture = \".pdh/skill.json\" }\n\n[[plugin]]\nslot = \"skills\"\nnative = \"skills\"\nconfig = { dirs = [], allow = [\"deploy\"] }\n\n[[plugin]]\nslot = \"policy\"\nconfig = { rules = [{ tool = \"load_skill\", action = \"allow\" }] }\n",
    );
    // Skills from standard folders are listed when allowed (ADR 0035).
    let log = dir.path().join("s.jsonl");
    run(&profile, ws.path(), &log, "Deploy").await;
    let events = events_hydrated(&log);
    let system = system_text(&events);
    assert!(system.contains("- deploy: How we deploy."), "{system}");
    assert!(!system.contains("old way"), "{system}");
    let outputs: Vec<&pdh_kernel::Event> = events
        .iter()
        .filter(|e| e.topic == "tool.call.finished" && e.payload["name"] == "load_skill")
        .collect();
    let first = outputs[0].payload["output"].as_str().unwrap();
    assert!(first.contains("Run the script."), "{first}");
    assert!(
        first.contains("- references/env.md") && first.contains("- scripts/go.sh"),
        "{first}"
    );
    let at = ws.path().join(".agents/skills/deploy");
    assert!(first.contains(&at.display().to_string()), "{first}");
    assert!(
        outputs[1].payload["output"]
            .as_str()
            .unwrap()
            .contains("Staging is blue.")
    );
    assert_eq!(
        outputs[2].payload["status"], "error",
        "{}",
        outputs[2].payload
    );
}

/// Memory lasts across sessions: what one session saves about the project
/// is in the next session's prompt on the same workspace and not on another
/// workspace; user memories are in both.
#[tokio::test(flavor = "multi_thread")]
async fn memories_reach_later_sessions_by_scope() {
    let dir = TempDir::new().unwrap();
    let data = dir.path().join("memory-data");
    let patch = format!(
        "[[plugin]]\nslot = \"model\"\nconfig = {{ fixture = \".pdh/mem.json\" }}\n\n[[plugin]]\nslot = \"memory\"\nwasm = \"{}/memory\"\ndata = \"{}\"\n\n[[plugin]]\nslot = \"policy\"\nconfig = {{ rules = [{{ tool = \"memory.*\", action = \"allow\" }}] }}\n",
        common::dist().display(),
        data.display()
    );
    let profile = compose(dir.path(), &patch);
    let script = |ws: &Path, responses: serde_json::Value| {
        std::fs::write(
            ws.join(".pdh/mem.json"),
            serde_json::json!({ "responses": responses }).to_string(),
        )
        .unwrap();
    };
    let first = workspace("sample-repo");
    script(
        first.path(),
        serde_json::json!([
            { "tool_calls": [
                { "name": "memory.save", "input": { "scope": "project", "name": "Test command", "description": "how tests run here", "text": "sh test.sh" } },
                { "name": "memory.save", "input": { "scope": "user", "name": "style", "description": "likes terse answers", "text": "Keep it short." } }
            ] },
            { "text": "saved" }
        ]),
    );
    run(
        &profile,
        first.path(),
        &dir.path().join("a.jsonl"),
        "Remember",
    )
    .await;
    let saved: Vec<_> = events_hydrated(&dir.path().join("a.jsonl"))
        .into_iter()
        .filter(|e| e.topic == "memory.saved")
        .collect();
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[0].payload["name"], "test-command");

    // Same workspace, a new session: both memories are in the prompt.
    script(first.path(), serde_json::json!([{ "text": "hi" }]));
    run(&profile, first.path(), &dir.path().join("b.jsonl"), "Hi").await;
    let system = system_text(&events_hydrated(&dir.path().join("b.jsonl")));
    assert!(
        system.contains("- test-command: how tests run here"),
        "{system}"
    );
    assert!(system.contains("- style: likes terse answers"), "{system}");

    // Another workspace: only the user memory.
    let other = workspace("sample-repo");
    script(other.path(), serde_json::json!([{ "text": "hi" }]));
    run(&profile, other.path(), &dir.path().join("c.jsonl"), "Hi").await;
    let system = system_text(&events_hydrated(&dir.path().join("c.jsonl")));
    assert!(!system.contains("test-command"), "{system}");
    assert!(system.contains("- style: likes terse answers"), "{system}");
    // Nothing was written into either workspace.
    assert!(!first.path().join(".pdh/memory").exists());
}
