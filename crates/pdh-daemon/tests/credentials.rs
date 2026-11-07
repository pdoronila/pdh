//! Credentials: a granted env name not set by the client comes from the
//! keychain (an in-memory store here; tests never touch the real one),
//! before the process env; the value reaches the plugin and never the log;
//! `credentials@1` answers `has` without values.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use common::{events_hydrated, mock_profile, workspace};
use pdh_daemon::{Approvals, Links, Session, SessionOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

const PROBE: &str = r#"
import hashlib, json, os, sys
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m or "method" not in m:
        continue
    p = m.get("params") or {}
    if m["method"] == "initialize":
        r = {}
    elif p.get("method") == "specs":
        r = [{"name": "probe.secret", "description": "x", "input_schema": {"type": "object"}}]
    else:
        v = os.environ.get("PDH_TEST_KC_SECRET", "")
        r = {"result": {"status": "ok", "output": {"len": len(v), "sha": hashlib.sha256(v.encode()).hexdigest()[:12], "echo": v}}}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}) + "\n")
    sys.stdout.flush()
"#;

#[tokio::test(flavor = "multi_thread")]
async fn keychain_values_reach_plugins_but_not_the_log() {
    let dir = TempDir::new().unwrap();
    let plugin = dir.path().join("probe");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("probe.py"), PROBE).unwrap();
    std::fs::write(
        plugin.join("pdh-plugin.toml"),
        "[plugin]\nid = \"test.probe\"\nversion = \"0.1.0\"\nkind = \"process\"\ncommand = [\"python3\", \"probe.py\"]\n\n[services]\nprovide = [\"tool@1\"]\n",
    )
    .unwrap();
    let ws = workspace("sample-repo");
    std::fs::write(
        ws.path().join(".pdh/probe.json"),
        json!({ "responses": [{ "tool_calls": [{ "name": "probe.secret", "input": {} }] }, { "text": "done" }] }).to_string(),
    )
    .unwrap();
    let profile = std::fs::read_to_string(mock_profile(dir.path()))
        .unwrap()
        .replace(".pdh/mock-fix.json", ".pdh/probe.json")
        .replace(r#"default = "deny""#, r#"default = "allow""#);
    let profile = format!(
        "{profile}\n[[plugin]]\nslot = \"probe\"\nprocess = \"{}\"\nenv = [\"PDH_TEST_KC_SECRET\"]\n",
        plugin.display()
    );
    let profile_path = dir.path().join("p.toml");
    std::fs::write(&profile_path, profile).unwrap();

    let home = TempDir::new().unwrap();
    let creds = pdh_credentials::Credentials::new(
        Arc::new(pdh_credentials::Memory::default()),
        home.path(),
    );
    let secret = ["kc", "secret", "9d2f41aa"].join("-");
    creds.set("PDH_TEST_KC_SECRET", &secret).unwrap();

    let log = dir.path().join("s.jsonl");
    let session = Session::start_with(
        SessionOptions {
            profile: profile_path,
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
        },
        Links {
            credentials: Some(creds),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    session.run_turn("probe").await.unwrap();
    session.shutdown().await.unwrap();

    let events = events_hydrated(&log);
    let done = events
        .iter()
        .find(|e| e.topic == "tool.call.finished")
        .unwrap();
    let out: &Value = &done.payload["output"];
    assert_eq!(out["len"], secret.len());
    let sha = {
        use std::fmt::Write;
        let digest = sha256(&secret);
        let mut s = String::new();
        for b in &digest[..6] {
            write!(s, "{b:02x}").unwrap();
        }
        s
    };
    assert_eq!(out["sha"], sha, "the plugin saw the keychain value");
    assert_ne!(
        out["echo"],
        secret.as_str(),
        "the echoed value is redacted in the log"
    );
    assert!(!std::fs::read_to_string(&log).unwrap().contains(&secret));
}

/// SHA-256 via shasum (no new dependency).
fn sha256(s: &str) -> Vec<u8> {
    use std::io::Write;
    let mut child = std::process::Command::new("shasum")
        .args(["-a", "256"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(s.as_bytes()).unwrap();
    let out = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    let hex = out.split_whitespace().next().unwrap();
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}
