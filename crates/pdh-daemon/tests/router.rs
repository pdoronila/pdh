//! The router: several model providers in one session, fallback on rate
//! limits, cooldowns, `/model` overrides, priced calls and budgets that
//! survive a resume.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::{dist, events, mock_profile, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

/// The mock profile with the model slot replaced by the router over two
/// scripted providers, `a` and `b`.
fn profile(dir: &Path, router: &str) -> std::path::PathBuf {
    let d = dist().display().to_string();
    let base = std::fs::read_to_string(mock_profile(dir)).unwrap();
    let start = base.find("[[plugin]]\nslot = \"model\"").unwrap();
    let end = start + base[start..].find("\n\n").unwrap();
    let models = format!(
        r#"[[plugin]]
slot = "model"
native = "router"
config = {router}

[[plugin]]
slot = "a"
wasm = "{d}/model-mock"
as = "model-provider@1"
config = {{ fixture = ".pdh/a.json", model = "mock-a" }}

[[plugin]]
slot = "b"
wasm = "{d}/model-mock"
as = "model-provider@1"
config = {{ fixture = ".pdh/b.json", model = "mock-b" }}"#
    );
    let text = format!("{}{models}{}", &base[..start], &base[end..]);
    let path = dir.join("router.toml");
    std::fs::write(&path, text).unwrap();
    path
}

fn options(profile: std::path::PathBuf, ws: &Path, log: &Path, resume: bool) -> SessionOptions {
    SessionOptions {
        profile,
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
    }
}

fn script(ws: &Path, name: &str, responses: Value) {
    std::fs::write(
        ws.join(".pdh").join(name),
        json!({ "responses": responses }).to_string(),
    )
    .unwrap();
}

fn topic<'a>(events: &'a [pdh_kernel::Event], t: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|e| e.topic == t)
        .map(|e| &e.payload)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn rate_limits_fall_back_and_cool_down() {
    let ws = workspace("sample-repo");
    script(
        ws.path(),
        "a.json",
        json!([{ "error": "HTTP 429 from mock-a: rate limited" }]),
    );
    script(
        ws.path(),
        "b.json",
        json!([{ "text": "reading", "tool_calls": [{ "name": "fs.read", "input": { "path": "README.md" } }] }, { "text": "done on b" }]),
    );
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("s.jsonl");
    let profile = profile(
        dir.path(),
        r#"{ models = ["a/mock-a", "b"], agent = "planner", cooldown_s = 600 }"#,
    );
    let session = Session::start(options(profile, ws.path(), &log, false))
        .await
        .unwrap();
    let out = session.run_turn("go").await.unwrap();
    session.shutdown().await.unwrap();
    assert_eq!(out["text"], "done on b");

    let events = events(&log);
    let routed = topic(&events, "model.routed");
    let summary: Vec<(String, String)> = routed
        .iter()
        .map(|r| {
            (
                r["provider"].as_str().unwrap().to_owned(),
                r["reason"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    // a fails (429), b answers; the second request skips a while it cools.
    assert_eq!(
        summary,
        [
            ("a".into(), "preferred".into()),
            ("b".into(), "fallback:rate_limit".into()),
            ("b".into(), "preferred".into())
        ]
    );
    assert_eq!(routed[1]["failed"][0]["class"], "rate_limit");
    assert_eq!(
        routed[1]["model"], "mock-b",
        "a bare provider uses its configured model"
    );
    // Each answered request is priced (no catalog yet: dollars null) and
    // attributed to the agent; requests are labelled with the slot.
    let costs = topic(&events, "model.cost");
    assert_eq!(costs.len(), 2);
    assert!(costs.iter().all(|c| c["provider"] == "b"
        && c["agent"] == "planner"
        && c["usage"]["input_tokens"].as_u64() > Some(0)));
    let requests = topic(&events, "model.request");
    assert_eq!(
        requests
            .iter()
            .map(|r| r["provider"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["a", "b", "b"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_requests_do_not_fall_back_and_overrides_win() {
    let ws = workspace("sample-repo");
    script(
        ws.path(),
        "a.json",
        json!([{ "error": "HTTP 400 from mock-a: invalid model" }, { "text": "a answers" }]),
    );
    script(ws.path(), "b.json", json!([{ "text": "b answers" }]));
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("s.jsonl");
    let profile = profile(dir.path(), r#"{ models = ["a", "b"] }"#);
    let session = Session::start(options(profile, ws.path(), &log, false))
        .await
        .unwrap();
    let err = session.run_turn("go").await.unwrap_err().to_string();
    assert!(err.contains("HTTP 400"), "{err}");
    // `/model b` (a model.selected event) puts b first.
    session
        .kernel()
        .emit("model.selected", json!({ "provider": "b" }))
        .unwrap();
    let out = session.run_turn("again").await.unwrap();
    session.shutdown().await.unwrap();
    assert_eq!(out["text"], "b answers");
    let events = events(&log);
    let last = topic(&events, "model.routed").pop().unwrap().clone();
    assert_eq!(
        (last["provider"].as_str(), last["reason"].as_str()),
        (Some("b"), Some("override"))
    );
    assert_eq!(
        topic(&events, "model.routed")
            .iter()
            .filter(|r| r["provider"] == "b")
            .count(),
        1,
        "no fallback on a 400"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn budgets_refuse_and_survive_a_resume() {
    let ws = workspace("sample-repo");
    script(
        ws.path(),
        "a.json",
        json!([{ "text": "one" }, { "text": "two" }]),
    );
    script(ws.path(), "b.json", json!([]));
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("s.jsonl");
    let profile = profile(
        dir.path(),
        r#"{ models = ["a"], agent = "worker", budget = { tokens = 10 } }"#,
    );
    let session = Session::start(options(profile.clone(), ws.path(), &log, false))
        .await
        .unwrap();
    assert_eq!(session.run_turn("first").await.unwrap()["text"], "one");
    let err = session.run_turn("second").await.unwrap_err().to_string();
    assert!(err.contains("budget exceeded (agent worker)"), "{err}");
    session.shutdown().await.unwrap();
    // Spend is folded from the log: a resumed session is still over budget.
    let session = Session::start(options(profile, ws.path(), &log, true))
        .await
        .unwrap();
    let err = session.run_turn("third").await.unwrap_err().to_string();
    session.shutdown().await.unwrap();
    assert!(err.contains("budget exceeded"), "{err}");
    let events = events(&log);
    let exceeded = topic(&events, "budget.exceeded");
    assert_eq!(exceeded.len(), 2);
    assert_eq!(
        (exceeded[0]["scope"].as_str(), exceeded[0]["agent"].as_str()),
        (Some("agent"), Some("worker"))
    );
}

/// Answers every pending approval like a person at a client would.
fn approver(session: &Arc<Session>, answer: bool) -> tokio::task::JoinHandle<()> {
    let s = Arc::clone(session);
    tokio::spawn(async move {
        loop {
            for e in s.pending_approvals() {
                let _ = s
                    .respond(e.payload["call_id"].as_str().unwrap_or_default(), answer)
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
}

/// A spent budget asks a human; each yes allows one more budget's worth and
/// the turn goes on, a no refuses it. (`--yes` never answers the ask: the
/// test above.)
#[tokio::test(flavor = "multi_thread")]
async fn a_spent_budget_asks_and_a_yes_extends_it() {
    for answer in [true, false] {
        let ws = workspace("sample-repo");
        script(
            ws.path(),
            "a.json",
            json!([{ "text": "one" }, { "text": "two" }]),
        );
        script(ws.path(), "b.json", json!([]));
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("s.jsonl");
        let profile = profile(
            dir.path(),
            r#"{ models = ["a"], agent = "worker", session_budget = { tokens = 10 } }"#,
        );
        let mut opts = options(profile, ws.path(), &log, false);
        opts.approvals = Approvals::External;
        let session = Arc::new(Session::start(opts).await.unwrap());
        let person = approver(&session, answer);
        assert_eq!(session.run_turn("first").await.unwrap()["text"], "one");
        let second = session.run_turn("second").await;
        person.abort();
        let _ = person.await;
        let session = Arc::try_unwrap(session).ok().unwrap();
        session.shutdown().await.unwrap();
        let events = events(&log);
        let asks: Vec<_> = topic(&events, "tool.call.approval.requested");
        assert!(!asks.is_empty());
        assert_eq!(asks[0]["name"], "budget.extend");
        assert_eq!(asks[0]["guarded"], true);
        assert!(
            asks[0]["reason"]
                .as_str()
                .unwrap()
                .contains("allow another 10"),
            "{}",
            asks[0]["reason"]
        );
        let extended = topic(&events, "budget.extended");
        if answer {
            assert_eq!(second.unwrap()["text"], "two");
            assert!(!extended.is_empty());
            assert!(
                extended
                    .iter()
                    .all(|e| e["tokens"] == 10 && e["scope"] == "session")
            );
            assert!(topic(&events, "budget.exceeded").is_empty());
            // The status after the second call shows the raised limit.
            let status = topic(&events, "budget.status");
            let last = status.last().unwrap();
            assert_eq!(
                last["limit"]["tokens"].as_u64().unwrap(),
                10 + 10 * extended.len() as u64
            );
        } else {
            let err = second.unwrap_err().to_string();
            assert!(err.contains("budget exceeded (session worker)"), "{err}");
            assert!(extended.is_empty());
            assert_eq!(asks.len(), 1);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_are_priced_from_the_catalog_and_shown_per_provider_and_agent() {
    let ws = workspace("sample-repo");
    script(
        ws.path(),
        "a.json",
        json!([{ "error": "HTTP 503 from mock-a: down" }]),
    );
    script(ws.path(), "b.json", json!([{ "text": "priced" }]));
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("s.jsonl");
    let path = profile(
        dir.path(),
        r#"{ models = ["a", "b"], agent = "planner", budget = { dollars = 1.0 } }"#,
    );
    let d = dist().display().to_string();
    let home = dir.path().join("home");
    let extra = format!(
        r#"
[[plugin]]
slot = "catalog"
native = "catalog"
config = {{ home = "{}", models = [{{ provider = "b", model = "mock-b", input = 3.0, output = 15.0, context_window = 64000 }}] }}

[[plugin]]
slot = "cost"
wasm = "{d}/cost-panel"
"#,
        home.display()
    );
    let text = std::fs::read_to_string(&path).unwrap() + &extra;
    std::fs::write(&path, text).unwrap();
    let session = Session::start(options(path, ws.path(), &log, false))
        .await
        .unwrap();
    session.run_turn("go").await.unwrap();
    session.shutdown().await.unwrap();

    let events = common::events_hydrated(&log);
    let cost = topic(&events, "model.cost")[0].clone();
    let usage = &cost["usage"];
    let want = (usage["input_tokens"].as_f64().unwrap() * 3.0
        + usage["output_tokens"].as_f64().unwrap() * 15.0)
        / 1e6;
    assert!(
        (cost["dollars"].as_f64().unwrap() - want).abs() < 1e-12,
        "{cost}"
    );
    assert_eq!(
        topic(&events, "model.routed")[1]["reason"],
        "fallback:outage"
    );
    let status = topic(&events, "budget.status")[0].clone();
    assert_eq!(status["limit"]["dollars"], 1.0);

    let panel = events
        .iter()
        .rev()
        .find(|e| e.topic == "ui.view.updated" && e.payload["plugin"] == "pdh.ui.cost-panel")
        .unwrap();
    let tree = panel.payload["tree"].to_string();
    for want in [
        "Session spend",
        "\"provider\"",
        "\"b\"",
        "planner",
        "Budget planner (agent)",
    ] {
        assert!(tree.contains(want), "{want} missing: {tree}");
    }
}

/// Serves `body` (JSON) to every request on 127.0.0.1; returns the port and
/// the request lines seen.
async fn json_server(body: Value) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let body = body.to_string();
            let log = log.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                log.lock().unwrap().push(req);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (port, seen)
}

#[tokio::test(flavor = "multi_thread")]
async fn live_lists_carry_context_capabilities_and_prices() {
    let body = json!({ "data": [
        { "id": "deepseek/deepseek-v4-flash", "context_length": 128000,
          "pricing": { "prompt": "0.00000027", "completion": "0.0000011" },
          "supported_parameters": ["tools", "reasoning", "temperature"],
          "top_provider": { "max_completion_tokens": 32768 } },
        { "id": "some/text-only", "context_length": 8192, "pricing": { "prompt": "0", "completion": "0" },
          "supported_parameters": ["temperature"] }
    ] });
    let (port, seen) = json_server(body).await;
    let info = json!({ "provider": "openrouter", "plugin": "pdh.model.openai-compat/openrouter",
                       "base_url": format!("http://127.0.0.1:{port}/api/v1") });
    let models =
        pdh_daemon::catalog::fetch(&reqwest::Client::new(), &info, Some("sk-or-test".into()))
            .await
            .unwrap();
    assert_eq!(models.len(), 2);
    let m = &models[0];
    assert_eq!(
        (m.provider.as_str(), m.model.as_str()),
        ("openrouter", "deepseek/deepseek-v4-flash")
    );
    assert_eq!(
        (m.context_window, m.max_output, m.tools, m.thinking),
        (Some(128000), Some(32768), Some(true), Some(true))
    );
    assert!((m.input.unwrap() - 0.27).abs() < 1e-9 && (m.output.unwrap() - 1.1).abs() < 1e-9);
    assert_eq!(models[1].tools, Some(false));
    let req = seen.lock().unwrap()[0].to_ascii_lowercase();
    assert!(
        req.starts_with("get /api/v1/models ") && req.contains("authorization: bearer sk-or-test"),
        "{req}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_switch_models_tools_and_prompt_between_turns() {
    let ws = workspace("sample-repo");
    let agents = ws.path().join(".pdh/agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("planner.toml"),
        "[agent]\ndescription = \"plans\"\nmodels = [\"a\"]\ntools = [\"fs.read\"]\ninstructions = \"Plan carefully; delegate the work.\"\n",
    )
    .unwrap();
    std::fs::write(
        agents.join("worker.toml"),
        "[agent]\ndescription = \"does\"\nmodels = [\"b\"]\n",
    )
    .unwrap();
    script(
        ws.path(),
        "a.json",
        json!([{ "tool_calls": [{ "name": "shell.exec", "input": { "cmd": "true" } }] }, { "text": "planner done" }]),
    );
    script(
        ws.path(),
        "b.json",
        json!([{}, {}, { "text": "worker done" }]),
    );
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("s.jsonl");
    let path = profile(dir.path(), r#"{ models = ["a", "b"] }"#);
    let session = Session::start(options(path, ws.path(), &log, false))
        .await
        .unwrap();
    let load = |name: &str| pdh_daemon::agent::load(&agents.join(format!("{name}.toml"))).unwrap();

    session.switch_agent(&load("planner")).await.unwrap();
    assert_eq!(
        session.run_turn("plan it").await.unwrap()["text"],
        "planner done"
    );
    session.switch_agent(&load("worker")).await.unwrap();
    assert_eq!(
        session.run_turn("do it").await.unwrap()["text"],
        "worker done"
    );
    session.shutdown().await.unwrap();

    let events = common::events_hydrated(&log);
    // Planner: only fs.read offered; shell.exec refused; instructions in the prompt.
    let requests: Vec<&Value> = topic(&events, "model.request");
    let tools = |r: &Value| -> Vec<String> {
        r["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(tools(requests[0]), ["fs.read"]);
    assert!(
        requests[0]["messages"][0]
            .to_string()
            .contains("Plan carefully")
    );
    let refused = topic(&events, "tool.call.finished")[0].clone();
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("not available to this agent"),
        "{refused}"
    );
    // Worker: every tool, routed to b, the planner's instructions gone, history kept.
    let last = requests.last().unwrap();
    assert!(tools(last).contains(&"shell.exec".to_owned()));
    assert!(!last["messages"][0].to_string().contains("Plan carefully"));
    assert!(
        last["messages"].to_string().contains("plan it"),
        "history survives the switch"
    );
    let switched: Vec<(Value, Value)> = topic(&events, "agent.switched")
        .iter()
        .map(|p| (p["from"].clone(), p["to"].clone()))
        .collect();
    assert_eq!(
        switched,
        [
            (Value::Null, json!("planner")),
            (json!("planner"), json!("worker"))
        ]
    );
    let routed = topic(&events, "model.routed");
    assert_eq!(
        (routed[0]["provider"].as_str(), routed[0]["agent"].as_str()),
        (Some("a"), Some("planner"))
    );
    assert_eq!(
        (
            routed.last().unwrap()["provider"].as_str(),
            routed.last().unwrap()["agent"].as_str()
        ),
        (Some("b"), Some("worker"))
    );
}

/// Phase 10: a self-improvement run without hard limits is refused, and the
/// per-day ledger counts spend across sessions until the day's budget stops
/// the next one.
#[tokio::test(flavor = "multi_thread")]
async fn self_improvement_needs_hard_limits_and_a_daily_ledger() {
    let ws = workspace("sample-repo");
    script(ws.path(), "a.json", json!([{ "text": "unused" }]));
    script(ws.path(), "b.json", json!([{ "text": "done" }]));
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let ledger = format!(
        "\n[[plugin]]\nslot = \"budgets\"\nnative = \"budget-ledger\"\nconfig = {{ home = \"{}\" }}\n",
        home.display()
    );
    let with = |name: &str, router: &str| {
        let sub = dir.path().join(name);
        std::fs::create_dir_all(&sub).unwrap();
        let path = profile(&sub, router);
        let text = std::fs::read_to_string(&path).unwrap() + &ledger;
        std::fs::write(&path, text).unwrap();
        path
    };

    // No daily budget: refused before any provider is called.
    let log = dir.path().join("missing.jsonl");
    let path = with(
        "missing",
        r#"{ models = ["b"], agent = "selfhost", self_improvement = true, session_budget = { tokens = 1000000 } }"#,
    );
    let session = Session::start(options(path, ws.path(), &log, false))
        .await
        .unwrap();
    let refused = session.run_turn("go").await;
    session.shutdown().await.unwrap();
    assert!(
        refused.is_err_and(|e| e.to_string().contains("budget missing")),
        "self-improvement without a daily budget must be refused"
    );
    let missing = events(&log);
    assert_eq!(topic(&missing, "budget.exceeded")[0]["scope"], "missing");
    assert!(topic(&missing, "model.request").is_empty());

    // With limits: the first session spends, the ledger records it…
    let router = r#"{ models = ["b"], agent = "selfhost", self_improvement = true, session_budget = { tokens = 1000000 }, daily_budget = { tokens = 1 } }"#;
    let log1 = dir.path().join("one.jsonl");
    let session = Session::start(options(with("one", router), ws.path(), &log1, false))
        .await
        .unwrap();
    session.run_turn("go").await.unwrap();
    session.shutdown().await.unwrap();
    let events1 = events(&log1);
    let day = topic(&events1, "budget.status")
        .into_iter()
        .find(|s| s["scope"] == "day")
        .cloned()
        .expect("a day budget.status");
    assert!(day["spent"]["tokens"].as_u64().unwrap() >= 1, "{day}");
    assert_eq!(
        topic(&events1, "budget.ledger")[0]["ledger"],
        "self-improvement"
    );
    let files: Vec<_> = std::fs::read_dir(home.join("budgets/self-improvement"))
        .unwrap()
        .collect();
    assert_eq!(files.len(), 1);

    // …and a second session the same day is stopped by the daily budget.
    let log2 = dir.path().join("two.jsonl");
    let session = Session::start(options(with("two", router), ws.path(), &log2, false))
        .await
        .unwrap();
    let stopped = session.run_turn("go").await;
    session.shutdown().await.unwrap();
    assert!(stopped.is_err_and(|e| e.to_string().contains("budget exceeded (day")));
    assert_eq!(topic(&events(&log2), "budget.exceeded")[0]["scope"], "day");
}
