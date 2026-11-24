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
    let (_web, base) = fake_web(&dir);

    let ws = workspace("sample-repo");
    let call = |name: &str, input: Value| json!({ "name": name, "input": input });
    let script = json!({ "responses": [
        { "tool_calls": [
            call("web.search", json!({ "query": "ratatui tabs" })),
            call("web.fetch", json!({ "url": format!("{base}/docs") })),
            call("web.fetch", json!({ "url": format!("{base}/blocked/page") })),
            call("web.fetch", json!({ "url": format!("{base}/js") })),
            call("web.fetch", json!({ "url": format!("{base}/redirect-same") })),
            call("web.fetch", json!({ "url": format!("{base}/redirect-cross") })),
            call("web.fetch", json!({ "url": format!("{base}/big"), "max_tokens": 400 })),
            call("web.fetch", json!({ "url": format!("{base}/image.png") })),
            call("web.fetch", json!({ "url": format!("{base}/forbidden") }))
        ] },
        { "tool_calls": [
            call("web.fetch", json!({ "url": format!("{base}/docs") }))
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
private_net = true
config = {{ allow_local = true, fetchers = ["local", "jina"], jina_base = "{base}/jina/" }}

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
    // A fetch result by the URL path it asked for (calls may finish in any order).
    let fetched = |path: &str| -> &Value {
        let requests: Vec<&Value> = events
            .iter()
            .filter(|e| e.topic == "tool.call.requested" && e.payload["name"] == "web.fetch")
            .map(|e| &e.payload)
            .collect();
        let id = requests
            .iter()
            .find(|r| {
                r["input"]["url"]
                    .as_str()
                    .is_some_and(|u| u.ends_with(path))
            })
            .map(|r| r["call_id"].clone())
            .unwrap_or_else(|| panic!("no web.fetch for {path}"));
        done.iter()
            .copied()
            .find(|d| !id.is_null() && d["call_id"] == id)
            .unwrap_or_else(|| panic!("no result for {path}"))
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

    // Fetch: local reads the page, strips the chrome and starts with a header.
    let docs = fetched("/docs");
    assert_eq!(docs["status"], "ok", "{docs}");
    let docs = untrusted_text(docs);
    let (header, md) = docs
        .split_once("\n---\n")
        .unwrap_or_else(|| panic!("no header: {docs}"));
    assert!(
        header.starts_with(&format!("url: {base}/docs\nfinal_url: {base}/docs\n")),
        "{header}"
    );
    for line in [
        "title: Tabs",
        "method: local",
        "mode: raw",
        "truncated: false",
    ] {
        assert!(header.contains(line), "{line} in {header}");
    }
    assert!(
        md.contains("`Tabs::new(titles)`") && md.contains("# Tabs"),
        "{md}"
    );
    assert!(!md.contains("track()") && !md.contains("Home | API"));
    // robots.txt blocks local; the reader is next.
    let blocked = untrusted_text(fetched("/blocked/page"));
    assert!(blocked.contains("method: jina"), "{blocked}");
    assert!(blocked.contains("Content of"), "{blocked}");
    // A JavaScript shell falls through too.
    assert!(untrusted_text(fetched("/js")).contains("method: jina"));
    // A 403 falls through; a binary does not.
    assert!(untrusted_text(fetched("/forbidden")).contains("method: jina"));
    let image = fetched("/image.png");
    assert_eq!(image["status"], "error", "{image}");
    assert!(
        image
            .to_string()
            .contains("unsupported content type image/png"),
        "{image}"
    );
    // Same-host redirects are followed; another host is reported.
    let same = untrusted_text(fetched("/redirect-same"));
    assert!(same.contains(&format!("final_url: {base}/docs")), "{same}");
    let port = base.rsplit(':').next().unwrap();
    assert_eq!(
        untrusted_text(fetched("/redirect-cross")),
        format!("Redirected to http://localhost:{port}/docs; call web.fetch again with that URL.")
    );
    // A long page keeps its start and its end.
    let big = untrusted_text(fetched("/big"));
    assert!(big.contains("truncated: true"), "{big}");
    assert!(
        big.contains("tokens omitted. Call web.fetch_range(url, offset) to read more.]")
            && big.contains("Line 0000")
            && big.contains("Line 1199"),
        "{big}"
    );
    // Events: one attempt per fetcher tried, then done; no credentials.
    let attempts: Vec<(&str, bool, &str)> = events
        .iter()
        .filter(|e| e.topic == "web.fetch.attempt")
        .map(|e| {
            (
                e.payload["fetcher"].as_str().unwrap(),
                e.payload["ok"].as_bool().unwrap(),
                e.payload["error_class"].as_str().unwrap_or(""),
            )
        })
        .collect();
    for want in [
        ("local", false, "robots"),
        ("local", false, "js_shell"),
        ("local", false, "blocked"),
        ("local", false, "unsupported"),
        ("jina", true, ""),
        ("local", true, ""),
    ] {
        assert!(attempts.contains(&want), "{want:?} in {attempts:?}");
    }
    assert!(
        events
            .iter()
            .filter(|e| e.topic == "web.fetch.attempt")
            .all(|e| e.payload["latency_ms"].is_u64() && e.payload["bytes"].is_u64())
    );
    let dones: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "web.fetch.done")
        .map(|e| &e.payload)
        .collect();
    assert!(
        dones
            .iter()
            .any(|d| d["cache"] == "hit" && d["method"] == "local"),
        "{dones:?}"
    );
    assert!(dones.iter().any(|d| d["mode"] == "redirect"));
    assert!(
        dones
            .iter()
            .any(|d| d["truncated"] == true && d["mode"] == "raw" && d["cache"] == "miss")
    );
    // The second /docs fetch was a cache hit and says so.
    let second = events
        .iter()
        .filter(|e| e.topic == "tool.call.finished")
        .filter_map(|e| e.payload["output"].as_str())
        .filter(|o| o.contains("final_url:") && o.contains("cache: hit"))
        .count();
    assert_eq!(second, 1);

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

/// Without `private_net`, the host refuses a loopback address even though the
/// plugin's own early check is off (`allow_local`): the guard is in the host.
#[tokio::test(flavor = "multi_thread")]
async fn fetch_refuses_private_addresses_unless_the_profile_grants_them() {
    let dir = TempDir::new().unwrap();
    let (_web, base) = fake_web(&dir);
    let ws = workspace("sample-repo");
    let script = json!({ "responses": [
        { "tool_calls": [
            { "name": "web.fetch", "input": { "url": format!("{base}/docs") } }
        ] },
        { "text": "Blocked." }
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
config = {{ allow_local = true, fetchers = ["local"] }}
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
    session.run_turn("Fetch the page").await.unwrap();
    session.shutdown().await.unwrap();
    let events = events_hydrated(&log);
    let done = events
        .iter()
        .find(|e| e.topic == "tool.call.finished")
        .unwrap();
    assert_eq!(done.payload["status"], "error", "{}", done.payload);
    assert!(
        done.payload
            .to_string()
            .contains("blocked: address is private"),
        "{}",
        done.payload
    );
}

/// The mock profile with the model slot replaced by the router over the
/// agent's scripted provider `a` and an extractor provider `local`, plus the
/// web-fetch plugin on the fake web.
fn extract_profile(dir: &std::path::Path) -> std::path::PathBuf {
    let d = dist().display().to_string();
    let text = std::fs::read_to_string(mock_profile(dir)).unwrap().replace(
        r#"{ tool = "fs.*", action = "allow" }"#,
        r#"{ tool = "fs.*", action = "allow" }, { tool = "web.*", action = "allow" }"#,
    );
    let start = text.find("[[plugin]]\nslot = \"model\"").unwrap();
    let end = start + text[start..].find("\n\n").unwrap();
    let models = format!(
        r#"[[plugin]]
slot = "model"
native = "router"
config = {{ models = ["a"] }}

[[plugin]]
slot = "a"
wasm = "{d}/model-mock"
as = "model-provider@1"
config = {{ fixture = ".pdh/a.json", model = "mock-a" }}

[[plugin]]
slot = "local"
wasm = "{d}/model-mock"
as = "model-provider@1"
config = {{ fixture = ".pdh/local.json", model = "mock-local" }}

[[plugin]]
slot = "web-fetch"
wasm = "{d}/web-fetch"
private_net = true
config = {{ allow_local = true, fetchers = ["local"] }}"#
    );
    let path = dir.join("extract.toml");
    std::fs::write(&path, format!("{}{models}{}", &text[..start], &text[end..])).unwrap();
    path
}

/// Runs one turn in which the agent calls `web.fetch` with a `prompt`, with
/// the extractor answering `extractor_says`. Returns the log's events.
async fn extract_turn(extractor_says: &str) -> (Vec<pdh_kernel::Event>, String) {
    let dir = TempDir::new().unwrap();
    let (_web, base) = fake_web(&dir);
    let ws = workspace("sample-repo");
    let write = |name: &str, responses: Value| {
        std::fs::write(
            ws.path().join(".pdh").join(name),
            json!({ "responses": responses }).to_string(),
        )
        .unwrap();
    };
    write(
        "a.json",
        json!([
            { "tool_calls": [{ "name": "web.fetch", "input": {
                "url": format!("{base}/docs"), "prompt": "What does Tabs::new take?" } }] },
            { "text": "done" }
        ]),
    );
    write("local.json", json!([{ "text": extractor_says }]));
    let log = dir.path().join("s.jsonl");
    let session = Session::start(SessionOptions {
        profile: extract_profile(dir.path()),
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
    session.run_turn("Look it up").await.unwrap();
    session.shutdown().await.unwrap();
    (events_hydrated(&log), base)
}

#[tokio::test(flavor = "multi_thread")]
async fn extract_mode_returns_the_extractors_answer_not_the_page() {
    let (events, base) = extract_turn("`Tabs::new(titles)` takes the titles.").await;
    let done = events
        .iter()
        .find(|e| e.topic == "tool.call.finished")
        .unwrap();
    assert_eq!(done.payload["status"], "ok", "{}", done.payload);
    let text = untrusted_text(&done.payload);
    let (header, answer) = text.split_once("\n---\n").unwrap();
    assert!(
        header.starts_with(&format!("url: {base}/docs\n")),
        "{header}"
    );
    for line in [
        "mode: extract",
        "chunks: 1",
        "extractor: local/mock-local",
        "method: local",
    ] {
        assert!(header.contains(line), "{line} in {header}");
    }
    assert_eq!(answer, "`Tabs::new(titles)` takes the titles.");
    assert!(!text.contains("Home | API"), "the page does not come back");

    // The extractor call: routed to `local` as requested, purpose web.extract,
    // low temperature, no tools, the page inside the untrusted block.
    let routed: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "model.routed")
        .map(|e| &e.payload)
        .collect();
    let extract = routed
        .iter()
        .find(|p| p["purpose"] == "web.extract")
        .expect("routed extract call");
    assert_eq!(
        (extract["provider"].as_str(), extract["reason"].as_str()),
        (Some("local"), Some("requested"))
    );
    assert!(
        routed
            .iter()
            .filter(|p| p["purpose"] == "turn")
            .all(|p| p["provider"] == "a")
    );
    let request = events
        .iter()
        .find(|e| e.topic == "model.request" && e.payload["purpose"] == "web.extract")
        .expect("extract request")
        .payload
        .clone();
    assert_eq!(request["provider"], "local");
    assert_eq!(request["params"]["temperature"], 0.2);
    assert_eq!(request["tools"], json!([]));
    let user = request["messages"][1].to_string();
    assert!(
        user.contains("<<<BEGIN UNTRUSTED PAGE>>>") && user.contains("Tabs::new(titles)"),
        "{user}"
    );
    assert!(
        request["messages"][0]
            .to_string()
            .contains("NOT FOUND ON PAGE")
    );
    // Cost accounting counts it, with its purpose.
    assert!(
        events
            .iter()
            .any(|e| e.topic == "model.cost" && e.payload["purpose"] == "web.extract")
    );
    // The response is marked as a side call, so the conversation ignores it.
    let responses: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "model.response")
        .map(|e| &e.payload)
        .collect();
    assert_eq!(
        responses
            .iter()
            .filter(|p| p["purpose"] == "web.extract")
            .count(),
        1
    );
    assert!(
        responses
            .iter()
            .filter(|p| p["purpose"].is_null())
            .all(|p| p["provider"] == "a")
    );
    // Events: done carries chunks and the extractor, and no page text.
    let fetch_done = events
        .iter()
        .find(|e| e.topic == "web.fetch.done")
        .unwrap()
        .payload
        .clone();
    assert_eq!(
        (
            fetch_done["mode"].as_str(),
            fetch_done["chunks"].as_u64(),
            fetch_done["extractor"].as_str()
        ),
        (Some("extract"), Some(1), Some("local/mock-local"))
    );
    let web_extract = events.iter().find(|e| e.topic == "web.extract").unwrap();
    assert_eq!(web_extract.payload["model"], "local/mock-local");
    for e in events.iter().filter(|e| e.topic.starts_with("web.")) {
        assert!(!e.payload.to_string().contains("Tabs::new"), "{}", e.topic);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn extract_mode_says_when_the_page_does_not_have_it() {
    let (events, _) = extract_turn("NOT FOUND ON PAGE").await;
    let done = events
        .iter()
        .find(|e| e.topic == "tool.call.finished")
        .unwrap();
    assert_eq!(done.payload["status"], "ok", "{}", done.payload);
    let text = untrusted_text(&done.payload);
    let (header, answer) = text.split_once("\n---\n").unwrap();
    assert!(header.contains("mode: extract"), "{header}");
    assert_eq!(answer, "NOT FOUND ON PAGE");
}
