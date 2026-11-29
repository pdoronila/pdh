//! Settings → Skills (ADR 0035): the skills index lists the profile's own
//! skills and the allowed ones; a skill from a standard folder (here the
//! workspace's `.claude/skills`) that isn't allowed is left out of the
//! prompt but still loads by name.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{dist, events_hydrated, mock_profile, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::json;
use tempfile::TempDir;

fn skill(dir: &Path, name: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: about {name}\n---\nBody of {name}.\n"),
    )
    .unwrap();
}

async fn run(profile: &Path, ws: &Path, log: &Path) {
    let session = Session::start(SessionOptions {
        profile: profile.to_owned(),
        workspace: ws.to_owned(),
        log_path: log.to_owned(),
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
    session.run_turn("go").await.unwrap();
    session.shutdown().await.unwrap();
}

/// The system prompt of the first request in `log`.
fn system(log: &Path) -> String {
    events_hydrated(log)
        .iter()
        .find(|e| e.topic == "model.request")
        .unwrap()
        .payload["messages"][0]
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn skills_outside_the_profile_are_listed_only_when_allowed() {
    let dir = TempDir::new().unwrap();
    let builtin = dir.path().join("builtin-skills");
    skill(&builtin.join("pdh-own"), "pdh-own");
    let ws = workspace("sample-repo");
    skill(&ws.path().join(".claude/skills/mine"), "mine");
    std::fs::write(
        ws.path().join(".pdh/mock-fix.json"),
        json!({ "responses": [
            { "text": "loading", "tool_calls": [{ "name": "load_skill", "input": { "name": "mine" } }] },
            { "text": "done" },
        ] })
        .to_string(),
    )
    .unwrap();
    let base = std::fs::read_to_string(mock_profile(dir.path()))
        .unwrap()
        .replace(
            r#"{ tool = "fs.*", action = "allow" }"#,
            r#"{ tool = "load_skill", action = "allow" }, { tool = "fs.*", action = "allow" }"#,
        );
    let profile = |allow: &str| {
        let text = format!(
            "{base}\n[[plugin]]\nslot = \"skills\"\nwasm = \"{}\"\ndirs = [{:?}]\nconfig = {{ allow = [{allow}] }}\n",
            dist().join("skills").display(),
            builtin.display().to_string(),
        );
        let path = dir.path().join(format!("skills-{}.toml", allow.len()));
        std::fs::write(&path, text).unwrap();
        path
    };

    // Not allowed: only the profile's own skill is listed...
    let log = dir.path().join("a.jsonl");
    run(&profile(""), ws.path(), &log).await;
    let s = system(&log);
    assert!(s.contains("pdh-own: about pdh-own"), "{s}");
    assert!(!s.contains("mine: about mine"), "{s}");
    // ...and the unlisted one still loads by name.
    let loaded = events_hydrated(&log)
        .into_iter()
        .find(|e| e.topic == "tool.call.finished" && e.payload["name"] == "load_skill")
        .unwrap();
    assert_eq!(loaded.payload["status"], "ok", "{}", loaded.payload);

    // Allowed: listed.
    std::fs::write(
        ws.path().join(".pdh/mock-fix.json"),
        json!({ "responses": [{ "text": "done" }] }).to_string(),
    )
    .unwrap();
    let log = dir.path().join("b.jsonl");
    run(&profile("\"mine\""), ws.path(), &log).await;
    let s = system(&log);
    assert!(
        s.contains("mine: about mine") && s.contains("pdh-own"),
        "{s}"
    );
}
