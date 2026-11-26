//! Phase 9 acceptance: one session plans with a Claude agent, delegates two
//! tasks to OpenRouter-backed workers and one to a Claude Code subagent, and
//! finishes on Bedrock after a forced Anthropic rate limit triggers
//! fallback; the cost panel and the log account for every call. Every
//! provider is its real plugin against a local fake; no real API is called.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use common::{dist, events_hydrated, mock_profile, repo_root, workspace};
use pdh_daemon::profile::Profile;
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

/// Starts a fake (`script` args before the requests file and port file).
fn fake(
    dir: &Path,
    name: &str,
    program: &str,
    mode: Option<&str>,
    script: Value,
) -> (Killed, String, PathBuf) {
    let script_path = dir.join(format!("{name}-script.json"));
    std::fs::write(&script_path, script.to_string()).unwrap();
    let requests = dir.join(format!("{name}-requests.jsonl"));
    let port_file = dir.join(format!("{name}-port"));
    let mut cmd = Command::new("python3");
    cmd.arg(repo_root().join(program));
    if let Some(m) = mode {
        cmd.arg(m);
    }
    // Guarded from the start: a panic below still kills it.
    let child = Killed(
        cmd.args([&script_path, &requests, &port_file])
            .spawn()
            .unwrap(),
    );
    for _ in 0..100 {
        if port_file.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let port = std::fs::read_to_string(&port_file).unwrap();
    (child, format!("http://127.0.0.1:{port}"), requests)
}

fn agent_cli(dir: &Path) -> PathBuf {
    let target = repo_root().join("target/plugin-tests-proc");
    let status = Command::new(env!("CARGO"))
        .current_dir(repo_root())
        .args(["build", "-q", "-p", "agent-cli", "--target-dir"])
        .arg(&target)
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .unwrap();
    assert!(status.success());
    let src = repo_root().join("proc-plugins/agent-cli");
    let out = dir.join("agent-cli");
    std::fs::create_dir_all(&out).unwrap();
    let manifest = std::fs::read_to_string(src.join("pdh-plugin.toml"))
        .unwrap()
        .replace(
            r#"command = ["agent-cli"]"#,
            &format!(
                "command = [{:?}]",
                target.join("debug/agent-cli").display().to_string()
            ),
        );
    std::fs::write(out.join("pdh-plugin.toml"), manifest).unwrap();
    std::fs::copy(
        src.join("config.schema.json"),
        out.join("config.schema.json"),
    )
    .unwrap();
    out
}

fn money(v: f64) -> String {
    if v < 0.01 && v > 0.0 {
        format!("${v:.4}")
    } else {
        format!("${v:.2}")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_on_claude_delegate_and_finish_on_bedrock() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    // The planner's first answer delegates; its second request is rate-limited.
    let (_a, anthropic, anthropic_reqs) = fake(
        dir.path(),
        "anthropic",
        "fixtures/providers/fake_llm.py",
        Some("anthropic"),
        json!([
            { "text": "Splitting the work.", "usage": [1000, 100], "tools": [
                { "name": "agent__run", "input": { "tasks": [
                    { "task": "Write part A", "agent": "worker" },
                    { "task": "Write part B", "agent": "worker" } ] } },
                { "name": "claude_code__task", "input": { "prompt": "Review the README" } } ] },
            { "status": 429 }
        ]),
    );
    let (_o, openrouter, openrouter_reqs) = fake(
        dir.path(),
        "openrouter",
        "fixtures/providers/fake_llm.py",
        Some("openai"),
        json!({ "steps": [], "default": { "text": "worker finished its part", "usage": [500, 50] } }),
    );
    let (_b, bedrock, bedrock_reqs) = fake(
        dir.path(),
        "bedrock",
        "fixtures/bedrock/fake_bedrock.py",
        None,
        json!([{ "text": "Finished on Bedrock: parts A and B written, README reviewed.", "usage": [900, 40] }]),
    );

    let ws = workspace("sample-repo");
    let agents = ws.path().join(".pdh/agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("planner.toml"),
        "[agent]\ndescription = \"plans\"\nmodels = [\"anthropic/claude-opus-5-5\", \"bedrock/us.anthropic.claude-opus-5-5\"]\ninstructions = \"Delegate.\"\nbudget = { dollars = 5.0 }\n",
    )
    .unwrap();
    std::fs::write(
        agents.join("worker.toml"),
        "[agent]\ndescription = \"works\"\nmodels = [\"openrouter/deepseek/deepseek-v4-flash\"]\nbudget = { dollars = 1.0 }\n",
    )
    .unwrap();

    let d = dist().display().to_string();
    let cli = agent_cli(dir.path());
    let base = std::fs::read_to_string(mock_profile(dir.path()))
        .unwrap()
        .replace(r#"default = "deny""#, r#"default = "allow""#);
    let start = base.find("[[plugin]]\nslot = \"model\"").unwrap();
    let end = start + base[start..].find("\n\n").unwrap();
    let providers = format!(
        r#"[[plugin]]
slot = "model"
native = "router"
config = {{ models = [] }}

[[plugin]]
slot = "anthropic"
wasm = "{d}/model-anthropic"
as = "model-provider@1"
env = ["ANTHROPIC_API_KEY"]
config = {{ model = "claude-opus-5-5", base_url = "{anthropic}" }}

[[plugin]]
slot = "bedrock"
wasm = "{d}/model-bedrock"
as = "model-provider@1"
env = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"]
config = {{ model = "us.anthropic.claude-opus-5-5", region = "us-east-1", endpoint = "{bedrock}" }}

[[plugin]]
slot = "openrouter"
wasm = "{d}/model-openai-compat"
as = "model-provider@1"
env = ["OPENROUTER_API_KEY"]
config = {{ base_url = "{openrouter}/api/v1", model = "deepseek/deepseek-v4-flash", api_key_env = "OPENROUTER_API_KEY", headers = {{ "HTTP-Referer" = "https://github.com/pdh", "X-Title" = "PDH" }} }}"#
    );
    let extra = format!(
        r#"
[[plugin]]
slot = "catalog"
native = "catalog"
config = {{ home = "{home}", models = [{{ provider = "openrouter", model = "deepseek/deepseek-v4-flash", input = 0.27, output = 1.1 }}] }}

[[plugin]]
slot = "agents"
native = "subagent"
config = {{ home = "{home}" }}

[[plugin]]
slot = "claude-code"
process = "{cli}"
config = {{ agents = [{{ name = "claude_code", kind = "claude", command = ["python3", "{claude}"] }}] }}

[[plugin]]
slot = "cost"
wasm = "{d}/cost-panel"
"#,
        home = home.display(),
        cli = cli.display(),
        claude = repo_root().join("fixtures/agents/fake_claude.py").display(),
    );
    let text = format!("{}{providers}{}{extra}", &base[..start], &base[end..]);
    // Start as the planner.
    let mut profile: Profile = toml::from_str(&text).unwrap();
    let planner = pdh_daemon::agent::load(&agents.join("planner.toml")).unwrap();
    pdh_daemon::agent::apply(&mut profile, &planner).unwrap();
    let profile_path = dir.path().join("profile.toml");
    std::fs::write(&profile_path, toml::to_string(&profile).unwrap()).unwrap();

    let secret = |parts: &[&str]| parts.join("-");
    let env = [
        (
            "ANTHROPIC_API_KEY".to_owned(),
            secret(&["sk", "ant", "fake", "0001"]),
        ),
        (
            "OPENROUTER_API_KEY".to_owned(),
            secret(&["sk", "or", "fake", "0002"]),
        ),
        ("AWS_ACCESS_KEY_ID".to_owned(), "AKIDPDHFAKE".to_owned()),
        (
            "AWS_SECRET_ACCESS_KEY".to_owned(),
            secret(&["aws", "secret", "fake", "0003"]),
        ),
    ];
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
        env: env.clone().into(),
        layers: None,
    })
    .await
    .unwrap();
    let out = session
        .run_turn("Write parts A and B, and get the README reviewed.")
        .await
        .unwrap();
    session.shutdown().await.unwrap();
    assert!(
        out["text"]
            .as_str()
            .unwrap()
            .starts_with("Finished on Bedrock"),
        "{out}"
    );

    let events = events_hydrated(&log);
    let topic = |t: &str| -> Vec<Value> {
        events
            .iter()
            .filter(|e| e.topic == t)
            .map(|e| e.payload.clone())
            .collect()
    };
    assert_eq!(
        events
            .iter()
            .find(|e| e.topic == "session.started")
            .unwrap()
            .payload["agent"],
        "planner"
    );

    // Routing: Claude plans, is rate-limited, Bedrock finishes.
    let routed: Vec<(String, String)> = topic("model.routed")
        .iter()
        .map(|r| {
            (
                r["provider"].as_str().unwrap().to_owned(),
                r["reason"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        routed,
        [
            ("anthropic".into(), "preferred".into()),
            ("anthropic".into(), "preferred".into()),
            ("bedrock".into(), "fallback:rate_limit".into())
        ]
    );
    assert!(
        topic("model.routed")[2]["failed"][0]["error"]
            .as_str()
            .unwrap()
            .contains("HTTP 429")
    );

    // Delegation: two OpenRouter workers and a Claude Code subagent.
    let finished_subagents = topic("subagent.finished");
    assert_eq!(finished_subagents.len(), 2);
    let mut worker_dollars = 0.0;
    for s in &finished_subagents {
        assert_eq!(
            (s["status"].as_str(), s["agent"].as_str()),
            (Some("ok"), Some("worker")),
            "{s}"
        );
        assert_eq!(s["summary"], "worker finished its part");
        worker_dollars += s["dollars"].as_f64().unwrap();
        let child_log = home
            .join("sessions")
            .join(s["child"].as_str().unwrap())
            .join("session.jsonl");
        let child = events_hydrated(&child_log);
        let child_routed: Vec<&Value> = child
            .iter()
            .filter(|e| e.topic == "model.routed")
            .map(|e| &e.payload)
            .collect();
        assert!(
            child_routed
                .iter()
                .all(|r| r["provider"] == "openrouter" && r["agent"] == "worker")
        );
        let child_costs: Vec<&Value> = child
            .iter()
            .filter(|e| e.topic == "model.cost")
            .map(|e| &e.payload)
            .collect();
        assert_eq!(
            child_costs.len(),
            child.iter().filter(|e| e.topic == "model.request").count(),
            "every worker call priced"
        );
    }
    assert!(
        (worker_dollars - 2.0 * (500.0 * 0.27 + 50.0 * 1.1) / 1e6).abs() < 1e-12,
        "{worker_dollars}"
    );
    let claude = events
        .iter()
        .find(|e| e.topic == "tool.call.finished" && e.payload["name"] == "claude_code.task")
        .unwrap();
    assert_eq!(claude.payload["status"], "ok");
    assert!(
        events
            .iter()
            .any(|e| e.topic == "tool.call.finished" && e.payload["name"] == "claude_code:Read")
    );

    // Accounting: every answered parent request has a cost; the 429 has none.
    let costs = topic("model.cost");
    let by = |p: &str| {
        costs
            .iter()
            .filter(|c| c["provider"] == p)
            .map(|c| c["dollars"].as_f64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(by("anthropic"), [(1000.0 * 4.0 + 100.0 * 20.0) / 1e6]);
    assert_eq!(
        by("bedrock"),
        [(900.0 * 4.0 + 40.0 * 20.0) / 1e6],
        "Bedrock priced from the first-party entry"
    );
    assert_eq!(by("claude_code"), [0.0123]);
    let parent_requests = topic("model.request").len();
    assert_eq!(
        parent_requests, 3,
        "two to Anthropic (one rate-limited), one to Bedrock"
    );
    assert_eq!(
        costs.iter().filter(|c| c["external"] != true).count(),
        parent_requests - 1
    );
    let total: f64 = costs
        .iter()
        .map(|c| c["dollars"].as_f64().unwrap())
        .sum::<f64>()
        + worker_dollars;

    // The cost panel shows the same totals, per provider and agent.
    let panel = events
        .iter()
        .rev()
        .find(|e| e.topic == "ui.view.updated" && e.payload["plugin"] == "pdh.ui.cost-panel")
        .unwrap();
    let tree = &panel.payload["tree"];
    let stat = |label: &str| {
        tree["children"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["label"] == label)
            .map(|c| c["value"].as_str().unwrap().to_owned())
    };
    assert_eq!(stat("Session spend").unwrap(), money(total));
    let text = tree.to_string();
    for want in [
        "\"anthropic\"",
        "\"bedrock\"",
        "\"claude_code\"",
        "\"planner\"",
        "worker (subagent)",
        "Budget planner (agent)",
    ] {
        assert!(text.contains(want), "{want} missing from the panel: {text}");
    }

    // The fakes saw real provider requests, with the keys only on the wire.
    let first = |path: &Path| -> Value {
        serde_json::from_str(
            std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(
        first(&anthropic_reqs)["headers"]["x-api-key"],
        env[0].1.as_str()
    );
    let or = first(&openrouter_reqs);
    assert_eq!(or["headers"]["x-title"], "PDH");
    assert!(
        first(&bedrock_reqs)["headers"]["authorization"]
            .as_str()
            .unwrap()
            .starts_with("AWS4-HMAC-SHA256 Credential=AKIDPDHFAKE/")
    );
    let raw = std::fs::read_to_string(&log).unwrap();
    for (_, v) in &env[..] {
        if v.len() > 12 {
            assert!(!raw.contains(v.as_str()), "a key reached the log");
        }
    }
}
