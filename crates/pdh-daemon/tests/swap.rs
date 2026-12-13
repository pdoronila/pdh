//! Real model plugins against fake local servers: the mid-session model swap
//! through a profile change, resume across processes, provider details and
//! HTTP capability gating. Nothing here talks to a real API.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::time::Duration;

use common::{FakeServer, events, profile_with_model, sse, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

fn openai_slot(url: &str) -> String {
    format!(
        "[[plugin]]\nslot = \"model\"\nwasm = \"{{dist}}/model-openai-compat\"\nenv = [\"PDH_TEST_API_KEY\"]\nconfig = {{ base_url = \"{url}/v1\", model = \"test-model\", api_key_env = \"PDH_TEST_API_KEY\", headers = {{ \"X-Title\" = \"PDH\" }} }}"
    )
}

fn anthropic_slot(url: &str, auth: &str) -> String {
    format!(
        "[[plugin]]\nslot = \"model\"\nwasm = \"{{dist}}/model-anthropic\"\nenv = [\"PDH_TEST_API_KEY\"]\nconfig = {{ base_url = \"{url}\", model = \"claude-test\", auth = \"{auth}\", api_key_env = \"PDH_TEST_API_KEY\" }}"
    )
}

async fn start(profile: &Path, ws: &Path, log: &Path, resume: bool) -> Session {
    Session::start(SessionOptions {
        profile: profile.to_owned(),
        workspace: ws.to_owned(),
        log_path: log.to_owned(),
        resume,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([1; 32]),
        replay: None,
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await
    .unwrap()
}

/// The roles and part types of a provider request, for comparing histories.
fn shape(messages: &Value) -> Vec<String> {
    messages
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let role = m["role"].as_str().unwrap();
            let parts: Vec<String> = match &m["content"] {
                Value::Array(blocks) => blocks
                    .iter()
                    .map(|b| b["type"].as_str().unwrap().to_owned())
                    .collect(),
                Value::String(_) => vec!["text".into()],
                _ => vec![],
            };
            let calls = m
                .get("tool_calls")
                .map_or(0, |c| c.as_array().unwrap().len());
            format!(
                "{role}:{}{}",
                parts.join("+"),
                if calls > 0 {
                    format!("+tool_calls({calls})")
                } else {
                    String::new()
                }
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn model_swap_via_profile_change_keeps_the_session() {
    let openai = FakeServer::start(vec![
        sse::openai_tool_call("call_1", "fs__read", json!({ "path": "calc.sh" })),
        sse::openai_text(
            "add() subtracts instead of adding.",
            Some("Looking at add."),
        ),
    ])
    .await;
    let anthropic = FakeServer::start(vec![sse::anthropic(&[
        json!({ "type": "thinking", "thinking": "The earlier read showed the bug." }),
        json!({ "type": "text", "text": "Still here: add() uses -." }),
    ])])
    .await;

    let ws = workspace("sample-repo");
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("session.jsonl");
    let profile = profile_with_model(dir.path(), "profile.toml", &openai_slot(&openai.url));
    let session = start(&profile, ws.path(), &log, false).await;
    let mut swaps = session.kernel().subscribe("plugin.reloaded", 8).unwrap();

    let first = session
        .run_turn("What is wrong with calc.sh?")
        .await
        .unwrap();
    assert_eq!(first["steps"], 2);
    assert_eq!(first["text"], "add() subtracts instead of adding.");

    // Swap the model by editing the profile; the watcher does the rest.
    let swapped = profile_with_model(
        dir.path(),
        "next.toml",
        &anthropic_slot(&anthropic.url, "api_key"),
    );
    std::fs::rename(&swapped, &profile).unwrap();
    let reloaded = tokio::time::timeout(Duration::from_secs(30), swaps.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reloaded.payload["slot"], "model");
    assert_eq!(reloaded.payload["previous"], "pdh.model.openai-compat");
    assert_eq!(reloaded.payload["plugin"], "pdh.model.anthropic");

    let second = session.run_turn("Are you still with me?").await.unwrap();
    assert_eq!(second["text"], "Still here: add() uses -.");
    session.shutdown().await.unwrap();

    // The new provider received the whole history from before the swap.
    let sent = &anthropic.requests()[0];
    assert_eq!(sent.path, "/v1/messages");
    assert_eq!(sent.header("x-api-key"), Some("pdh-test-key"));
    assert_eq!(sent.header("anthropic-version"), Some("2023-06-01"));
    // Bodies go out sized, not chunked: gateways cap chunked bodies lower.
    for request in openai.requests().iter().chain([sent]) {
        assert!(
            request.header("content-length").is_some(),
            "{:?}",
            request.headers
        );
        assert_eq!(request.header("transfer-encoding"), None);
    }
    // System blocks, the last with cache_control (e0c9a2a).
    assert!(
        sent.body["system"][0]["text"]
            .as_str()
            .unwrap()
            .contains("PDH")
    );
    assert_eq!(
        shape(&sent.body["messages"]),
        [
            "user:text",
            "assistant:tool_use",
            "user:tool_result",
            "assistant:text",
            "user:text"
        ]
    );
    let messages = sent.body["messages"].as_array().unwrap();
    assert_eq!(messages[1]["content"][0]["name"], "fs__read");
    assert!(
        messages[2]["content"][0]["content"]
            .as_str()
            .unwrap()
            .contains("$(( $1 - $2 ))")
    );

    // The OpenAI side got encoded tool names, auth and extra headers.
    let first_req = &openai.requests()[0];
    assert_eq!(first_req.path, "/v1/chat/completions");
    assert_eq!(
        first_req.header("authorization"),
        Some("Bearer pdh-test-key")
    );
    assert_eq!(first_req.header("x-title"), Some("PDH"));
    let names: Vec<_> = first_req.body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].clone())
        .collect();
    assert!(names.contains(&json!("fs__read")) && names.contains(&json!("shell__exec")));

    // The log shows the swap between the turns, and the chain verifies.
    pdh_log::verify(&log).unwrap();
    let events = events(&log);
    let pos = |pred: &dyn Fn(&pdh_kernel::Event) -> bool| events.iter().position(pred).unwrap();
    let turn1_end = pos(&|e| e.topic == "session.turn.finished");
    let change = pos(&|e| {
        e.topic == "service.provider.changed"
            && e.payload["service"] == "model@1"
            && e.payload["new"]["plugin"] == "pdh.model.anthropic"
    });
    let turn2_user = events
        .iter()
        .rposition(|e| e.topic == "session.user")
        .unwrap();
    assert!(
        turn1_end < change && change < turn2_user,
        "{turn1_end} < {change} < {turn2_user}"
    );
    assert_eq!(
        events[change].payload["old"]["plugin"],
        "pdh.model.openai-compat"
    );
    // Streaming details made it into the log: thinking chunks and usage.
    assert!(
        events
            .iter()
            .any(|e| e.topic == "model.chunk" && e.payload["thinking"] == "Looking at add.")
    );
    let usage = events
        .iter()
        .filter(|e| e.topic == "model.response")
        .map(|e| e.payload["usage"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        usage[1],
        json!({ "input_tokens": 11, "output_tokens": 7, "cached_tokens": 3 })
    );
    // Anthropic leaves cache reads out of input_tokens; PDH counts the
    // whole prompt (42 + 2 read from the cache), as openai-compat does.
    assert_eq!(
        usage[2],
        json!({ "input_tokens": 44, "output_tokens": 9, "cached_tokens": 2 })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resumed_session_sends_prior_history() {
    let server = FakeServer::start(vec![
        sse::openai_text("First answer.", None),
        sse::openai_text("Second answer.", None),
    ])
    .await;
    let ws = workspace("sample-repo");
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("session.jsonl");
    let profile = profile_with_model(dir.path(), "profile.toml", &openai_slot(&server.url));

    let session = start(&profile, ws.path(), &log, false).await;
    session.run_turn("one").await.unwrap();
    session.shutdown().await.unwrap();

    let session = start(&profile, ws.path(), &log, true).await;
    let out = session.run_turn("two").await.unwrap();
    session.shutdown().await.unwrap();
    assert_eq!(out["text"], "Second answer.");

    let resumed = &server.requests()[1].body["messages"];
    let texts: Vec<_> = resumed
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] != "system")
        .map(|m| m["content"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(texts, ["one", "First answer.", "two"]);
    pdh_log::verify(&log).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn anthropic_oauth_mode_sends_bearer_token() {
    let server = FakeServer::start(vec![sse::anthropic(&[
        json!({ "type": "text", "text": "hi" }),
    ])])
    .await;
    let ws = workspace("sample-repo");
    let dir = TempDir::new().unwrap();
    let profile = profile_with_model(
        dir.path(),
        "profile.toml",
        &anthropic_slot(&server.url, "oauth"),
    );
    let session = start(
        &profile,
        ws.path(),
        &dir.path().join("session.jsonl"),
        false,
    )
    .await;
    assert_eq!(session.run_turn("hello").await.unwrap()["text"], "hi");
    session.shutdown().await.unwrap();
    let sent = &server.requests()[0];
    assert_eq!(sent.header("authorization"), Some("Bearer pdh-test-key"));
    assert_eq!(sent.header("anthropic-beta"), Some("oauth-2025-04-20"));
    assert_eq!(sent.header("x-api-key"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn http_outside_the_net_capability_is_denied() {
    let server = FakeServer::start(vec![sse::openai_text("never", None)]).await;
    let ws = workspace("sample-repo");
    let dir = TempDir::new().unwrap();
    // A copy of the plugin whose manifest only allows a different host.
    let plugin = dir.path().join("model-openai-compat");
    std::fs::create_dir_all(&plugin).unwrap();
    for entry in std::fs::read_dir(common::dist().join("model-openai-compat")).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), plugin.join(entry.file_name())).unwrap();
    }
    let manifest = plugin.join("pdh-plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    let start_net = text.find("net = [").unwrap();
    let end_net = start_net + text[start_net..].find('\n').unwrap();
    let text = format!(
        "{}net = [\"api.example.com:443\"]{}",
        &text[..start_net],
        &text[end_net..]
    );
    std::fs::write(&manifest, text).unwrap();
    let slot = openai_slot(&server.url)
        .replace("{dist}/model-openai-compat", &plugin.display().to_string());
    let profile = profile_with_model(dir.path(), "profile.toml", &slot);

    let session = start(
        &profile,
        ws.path(),
        &dir.path().join("session.jsonl"),
        false,
    )
    .await;
    let err = session.run_turn("hello").await.unwrap_err().to_string();
    session.shutdown().await.unwrap();
    assert!(err.to_lowercase().contains("denied"), "{err}");
    assert!(
        server.requests().is_empty(),
        "the request must never reach the server"
    );
}
