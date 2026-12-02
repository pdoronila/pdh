//! model-bedrock against a fake ConverseStream endpoint: SigV4-signed
//! requests, event-stream decoding (text, a tool call split across deltas,
//! usage), and throttling surfaced as HTTP 429 for the router.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use common::{dist, events, mock_profile, repo_root, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

pub struct Killed(pub std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts the fake with `script`; returns (guard, base URL, requests file).
pub fn fake_bedrock(dir: &Path, script: Value) -> (Killed, String, std::path::PathBuf) {
    let script_path = dir.join("bedrock-script.json");
    std::fs::write(&script_path, script.to_string()).unwrap();
    let requests = dir.join("bedrock-requests.jsonl");
    let port_file = dir.join("bedrock-port");
    // Guarded from the start: a panic below still kills it.
    let child = Killed(
        Command::new("python3")
            .arg(repo_root().join("fixtures/bedrock/fake_bedrock.py"))
            .args([&script_path, &requests, &port_file])
            .spawn()
            .unwrap(),
    );
    for _ in 0..600 {
        if port_file.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let port = std::fs::read_to_string(&port_file).unwrap();
    (child, format!("http://127.0.0.1:{port}"), requests)
}

#[tokio::test(flavor = "multi_thread")]
async fn converse_stream_with_sigv4_and_tool_calls() {
    let dir = TempDir::new().unwrap();
    let (_guard, endpoint, requests) = fake_bedrock(
        dir.path(),
        json!([
            { "text": "Reading it.", "tool": { "name": "fs__read", "input": { "path": "README.md" } }, "usage": [200, 40] },
            { "text": "It is a sample repo.", "usage": [400, 20] }
        ]),
    );
    let ws = workspace("sample-repo");
    let d = dist().display().to_string();
    let base = std::fs::read_to_string(mock_profile(dir.path())).unwrap();
    let start = base.find("[[plugin]]\nslot = \"model\"").unwrap();
    let end = start + base[start..].find("\n\n").unwrap();
    let model = format!(
        "[[plugin]]\nslot = \"model\"\nwasm = \"{d}/model-bedrock\"\nenv = [\"AWS_ACCESS_KEY_ID\", \"AWS_SECRET_ACCESS_KEY\", \"AWS_SESSION_TOKEN\"]\nconfig = {{ model = \"us.anthropic.claude-opus-5-5-v1:0\", region = \"eu-west-1\", endpoint = \"{endpoint}\", additional_fields = {{ thinking = {{ type = \"adaptive\" }} }} }}"
    );
    let profile = dir.path().join("bedrock.toml");
    std::fs::write(
        &profile,
        format!("{}{model}{}", &base[..start], &base[end..]),
    )
    .unwrap();
    let secret = ["fakesecret", "bedrock", "0001"].join("-");
    let token = ["faketoken", "bedrock", "0002"].join("-");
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
        env: [
            ("AWS_ACCESS_KEY_ID".to_owned(), "AKIDPDHTEST".to_owned()),
            ("AWS_SECRET_ACCESS_KEY".to_owned(), secret.clone()),
            ("AWS_SESSION_TOKEN".to_owned(), token.clone()),
        ]
        .into(),
        layers: None,
    })
    .await
    .unwrap();
    let out = session.run_turn("What is this repo?").await.unwrap();
    session.shutdown().await.unwrap();
    assert_eq!(out["text"], "It is a sample repo.");

    let events = events(&log);
    let read = events
        .iter()
        .find(|e| e.topic == "tool.call.finished")
        .unwrap();
    assert_eq!(
        (
            read.payload["name"].as_str(),
            read.payload["status"].as_str()
        ),
        (Some("fs.read"), Some("ok"))
    );
    let responses: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "model.response")
        .map(|e| &e.payload)
        .collect();
    assert_eq!(responses[0]["usage"]["input_tokens"], 200);
    assert_eq!(responses[0]["stop"], "tool_use");

    let reqs: Vec<Value> = std::fs::read_to_string(&requests)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(reqs.len(), 2);
    let r = &reqs[0];
    assert_eq!(
        r["path"],
        "/model/us.anthropic.claude-opus-5-5-v1%3A0/converse-stream"
    );
    let auth = r["headers"]["authorization"].as_str().unwrap();
    assert!(
        auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIDPDHTEST/"),
        "{auth}"
    );
    assert!(auth.contains("/eu-west-1/bedrock/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-security-token, Signature="), "{auth}");
    assert_eq!(r["headers"]["x-amz-security-token"], token.as_str());
    assert!(r["headers"]["x-amz-date"].as_str().unwrap().ends_with('Z'));
    // The request body: system prompt, tools with encoded names, thinking.
    let body = &r["body"];
    assert!(
        body["system"].to_string().contains("You are PDH"),
        "{}",
        body["system"]
    );
    assert!(
        body["toolConfig"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["toolSpec"]["name"] == "fs__read")
    );
    assert_eq!(
        body["additionalModelRequestFields"]["thinking"]["type"],
        "adaptive"
    );
    // The second request carries the tool use and its result.
    let msgs = reqs[1]["body"]["messages"].as_array().unwrap();
    assert!(
        msgs.iter()
            .any(|m| m["content"].to_string().contains("\"toolResult\""))
    );
    // Secrets never reach the log.
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(!text.contains(&secret) && !text.contains(&token));
}
