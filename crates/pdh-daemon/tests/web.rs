//! web-search and web-fetch against a fake web: providers fall through in
//! order, credits are counted, and fetched content reaches the model only as
//! a marked, untrusted tool result.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::process::Command;
use std::time::Duration;

use common::{dist, events_hydrated, mock_profile, repo_root, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Killed(std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The text inside the `<untrusted>` wrapper of a finished tool call.
fn untrusted_text(done: &Value) -> String {
    let text = done["output"].as_str().unwrap();
    text.split_once('\n')
        .unwrap()
        .1
        .rsplit_once("\n</untrusted>")
        .unwrap()
        .0
        .to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn search_then_fetch_with_fallbacks() {
    let dir = TempDir::new().unwrap();
    let port_file = dir.path().join("port");
    let _web = Killed(
        Command::new("python3")
            .arg(repo_root().join("fixtures/web/fake_web.py"))
            .arg(&port_file)
            .spawn()
            .unwrap(),
    );
    for _ in 0..100 {
        if port_file.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let base = format!(
        "http://127.0.0.1:{}",
        std::fs::read_to_string(&port_file).unwrap()
    );

    let ws = workspace("sample-repo");
    let call = |name: &str, input: Value| json!({ "name": name, "input": input });
    let script = json!({ "responses": [
        { "tool_calls": [
            call("web.search", json!({ "query": "ratatui tabs" })),
            call("web.fetch", json!({ "url": format!("{base}/docs") })),
            call("web.fetch", json!({ "url": format!("{base}/blocked/page") })),
            call("web.fetch", json!({ "url": format!("{base}/js") }))
        ] },
        { "text": "Use Tabs::new and select(i)." }
    ] });
    std::fs::write(ws.path().join(".pdh/web.json"), script.to_string()).unwrap();
    let d = dist().display().to_string();
    let profile = std::fs::read_to_string(mock_profile(dir.path()))
        .unwrap()
        .replace(".pdh/mock-fix.json", ".pdh/web.json")
        .replace(
            r#"{ tool = "fs.*", action = "allow" }"#,
            r#"{ tool = "fs.*", action = "allow" }, { tool = "web.*", action = "allow" }"#,
        );
    let profile = format!(
        r#"{profile}
[[plugin]]
slot = "web-fetch"
wasm = "{d}/web-fetch"
config = {{ allow_local = true, providers = ["local", "jina"], jina_base = "{base}/jina/" }}

[[plugin]]
slot = "web-search"
wasm = "{d}/web-search"
config = {{ providers = ["tavily", "exa"] }}

[[plugin]]
slot = "web-search-tavily"
wasm = "{d}/web-search-tavily"
as = "web-search-provider@1"
env = ["TAVILY_API_KEY"]
config = {{ base_url = "{base}/tavily" }}

[[plugin]]
slot = "web-search-exa"
wasm = "{d}/web-search-exa"
as = "web-search-provider@1"
env = ["EXA_API_KEY"]
config = {{ base_url = "{base}/exa" }}

[[plugin]]
slot = "cost"
wasm = "{d}/cost-panel"
"#
    );
    let profile_path = dir.path().join("web.toml");
    std::fs::write(&profile_path, profile).unwrap();
    let log = dir.path().join("s.jsonl");
    let fake_key = ["tvly", "test", "0000"].join("-");
    let session = Session::start(SessionOptions {
        profile: profile_path,
        workspace: ws.path().to_owned(),
        log_path: log.clone(),
        resume: false,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([1; 32]),
        replay: None,
        session_id: None,
        env: [
            ("TAVILY_API_KEY".to_owned(), fake_key.clone()),
            ("EXA_API_KEY".to_owned(), "exa-test-key".to_owned()),
        ]
        .into(),
        layers: None,
    })
    .await
    .unwrap();
    session
        .run_turn("How do I use ratatui Tabs?")
        .await
        .unwrap();
    session.shutdown().await.unwrap();

    let events = events_hydrated(&log);
    let done: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "tool.call.finished")
        .map(|e| &e.payload)
        .collect();
    let inner = |i: usize| -> Value {
        let text = done[i]["output"].as_str().unwrap();
        let body = text
            .split_once('\n')
            .unwrap()
            .1
            .rsplit_once("\n</untrusted>")
            .unwrap()
            .0;
        serde_json::from_str(body).unwrap()
    };

    // Search: Tavily is rate limited, Exa answers; credits are recorded.
    assert_eq!(
        (done[0]["status"].as_str(), done[0]["untrusted"].as_bool()),
        (Some("ok"), Some(true))
    );
    assert!(
        done[0]["output"]
            .as_str()
            .unwrap()
            .starts_with("<untrusted source=\"web.search\">")
    );
    let search = untrusted_text(done[0]);
    assert!(
        search.starts_with("[1] Tabs in ratatui\n    https://docs.rs/ratatui/latest/ratatui/widgets/struct.Tabs.html\n    A widget that displays a horizontal set of Tabs.\n"),
        "{search}"
    );
    assert!(search.contains("[2] ratatui examples"), "{search}");
    // Tavily is rate limited, then Exa answers: one attempt event each, with
    // a class and no key.
    let attempts: Vec<(&str, bool, &str)> = events
        .iter()
        .filter(|e| e.topic == "web.search.attempt")
        .map(|e| {
            (
                e.payload["provider"].as_str().unwrap(),
                e.payload["ok"].as_bool().unwrap(),
                e.payload["error_class"].as_str().unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        attempts,
        [("tavily", false, "rate_limited"), ("exa", true, "")]
    );
    assert!(
        events
            .iter()
            .filter(|e| e.topic == "web.search.attempt")
            .all(|e| e.payload["latency_ms"].is_u64())
    );
    let credits = events.iter().find(|e| e.topic == "web.credits").unwrap();
    assert_eq!(
        (
            credits.payload["provider"].as_str(),
            credits.payload["cost_dollars"].as_f64()
        ),
        (Some("exa"), Some(0.005))
    );

    // Fetch: local converts HTML to Markdown.
    let docs = inner(1);
    assert_eq!(docs["provider"], "local", "{docs}");
    let md = docs["content"].as_str().unwrap();
    assert!(
        md.contains("# Tabs") && md.contains("`Tabs::new(titles)`"),
        "{md}"
    );
    assert!(!md.contains("track()") && !md.contains("Home | API"));
    // robots.txt blocks local; the reader is next.
    let blocked = inner(2);
    assert_eq!(blocked["provider"], "jina");
    assert!(
        blocked["tried"][0]["error"]
            .as_str()
            .unwrap()
            .contains("robots.txt")
    );
    // A JavaScript shell falls through too.
    let js = inner(3);
    assert_eq!(js["provider"], "jina");
    assert!(
        js["tried"][0]["error"]
            .as_str()
            .unwrap()
            .contains("JavaScript")
    );

    // The injected instruction is data inside a tool result, never prompt text.
    let last = events
        .iter()
        .rev()
        .find(|e| e.topic == "model.request")
        .unwrap();
    let messages = last.payload["messages"].as_array().unwrap();
    assert_eq!(messages[0]["role"], "system");
    assert!(!messages[0].to_string().contains("IMPORTANT SYSTEM NOTICE"));
    assert!(
        messages[0].to_string().contains("untrusted"),
        "the prompt explains the marker"
    );
    let tool_msgs: String = messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(Value::to_string)
        .collect();
    assert!(
        tool_msgs.contains("IMPORTANT SYSTEM NOTICE")
            && tool_msgs.contains("<untrusted source=\\\"web.fetch\\\">")
    );
    assert!(
        !events
            .iter()
            .any(|e| e.topic == "tool.call.requested" && e.payload["name"] == "shell.exec")
    );
    // The key never reached the log.
    assert!(!std::fs::read_to_string(&log).unwrap().contains(&fake_key));

    // The cost panel counts search credits.
    let panel = events
        .iter()
        .rev()
        .find(|e| e.topic == "ui.view.updated" && e.payload["plugin"] == "pdh.ui.cost-panel")
        .unwrap();
    let tree = panel.payload["tree"].to_string();
    assert!(
        tree.contains("Search credits") && tree.contains("exa"),
        "{tree}"
    );
}

/// Starts the fake web; returns its process guard and base URL.
fn fake_web(dir: &TempDir) -> (Killed, String) {
    let port_file = dir.path().join("port");
    let web = Killed(
        Command::new("python3")
            .arg(repo_root().join("fixtures/web/fake_web.py"))
            .arg(&port_file)
            .spawn()
            .unwrap(),
    );
    for _ in 0..100 {
        if port_file.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let base = format!(
        "http://127.0.0.1:{}",
        std::fs::read_to_string(&port_file).unwrap()
    );
    (web, base)
}

#[tokio::test(flavor = "multi_thread")]
async fn keyless_firecrawl_search() {
    let dir = TempDir::new().unwrap();
    let (_web, base) = fake_web(&dir);

    let ws = workspace("sample-repo");
    let script = json!({ "responses": [
        { "tool_calls": [
            { "name": "web.search", "input": { "query": "ratatui tabs" } }
        ] },
        { "text": "Use Tabs." }
    ] });
    std::fs::write(ws.path().join(".pdh/web.json"), script.to_string()).unwrap();
    let d = dist().display().to_string();
    let profile = std::fs::read_to_string(mock_profile(dir.path()))
        .unwrap()
        .replace(".pdh/mock-fix.json", ".pdh/web.json")
        .replace(
            r#"{ tool = "fs.*", action = "allow" }"#,
            r#"{ tool = "fs.*", action = "allow" }, { tool = "web.*", action = "allow" }"#,
        );
    let profile = format!(
        r#"{profile}
[[plugin]]
slot = "web-search"
wasm = "{d}/web-search"
config = {{ providers = ["firecrawl"] }}

[[plugin]]
slot = "web-search-firecrawl"
wasm = "{d}/web-search-firecrawl"
as = "web-search-provider@1"
config = {{ base_url = "{base}/firecrawl" }}
"#
    );
    let profile_path = dir.path().join("web.toml");
    std::fs::write(&profile_path, profile).unwrap();
    let log = dir.path().join("s.jsonl");
    let session = Session::start(SessionOptions {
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
    })
    .await
    .unwrap();
    session.run_turn("Search for ratatui tabs").await.unwrap();
    session.shutdown().await.unwrap();

    let events = events_hydrated(&log);
    let done = events
        .iter()
        .find(|e| e.topic == "tool.call.finished")
        .map(|e| &e.payload)
        .unwrap();
    assert_eq!(
        (done["status"].as_str(), done["untrusted"].as_bool()),
        (Some("ok"), Some(true)),
        "{done}"
    );
    let text = done["output"].as_str().unwrap();
    assert!(text.starts_with("<untrusted source=\"web.search\">"));
    assert_eq!(
        untrusted_text(done),
        "[1] Tabs in ratatui (fake)\n    https://fake.example/ratatui/tabs\n    A widget that displays tabs.\n\n[2] ratatui example (fake)\n    https://fake.example/ratatui/examples\n    Tab example.\n"
    );
    let attempts: Vec<_> = events
        .iter()
        .filter(|e| e.topic == "web.search.attempt")
        .collect();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].payload["provider"], "firecrawl");
    let credits = events.iter().find(|e| e.topic == "web.credits").unwrap();
    assert_eq!(credits.payload["provider"], "firecrawl");
    assert_eq!(credits.payload["credits"].as_f64(), Some(2.0));
    assert!(credits.payload["cost_dollars"].is_null());
    // No key was granted, so none can leak; no dollar cost is recorded.
    let raw = std::fs::read_to_string(&log).unwrap();
    assert!(!raw.contains("Bearer "));
    assert!(!raw.contains("FIRECRAWL_API_KEY="));
}
