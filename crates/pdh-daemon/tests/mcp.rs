//! mcp-bridge (process plugin) against fake MCP servers: tools named
//! `<server>.<tool>` pass through policy and the log, come back marked
//! untrusted, survive a server crash, and new servers hot-add.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use common::{events_hydrated, mock_profile, repo_root, workspace};
use pdh_daemon::{Approvals, Session, SessionOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

fn bridge_dir(dir: &Path) -> PathBuf {
    let target = repo_root().join("target/plugin-tests-proc");
    let status = Command::new(env!("CARGO"))
        .current_dir(repo_root())
        .args(["build", "-q", "-p", "mcp-bridge", "--target-dir"])
        .arg(&target)
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .unwrap();
    assert!(status.success());
    let src = repo_root().join("proc-plugins/mcp-bridge");
    let out = dir.join("mcp-bridge");
    std::fs::create_dir_all(&out).unwrap();
    let manifest = std::fs::read_to_string(src.join("pdh-plugin.toml"))
        .unwrap()
        .replace(
            r#"command = ["mcp-bridge"]"#,
            &format!(
                "command = [{:?}]",
                target.join("debug/mcp-bridge").display().to_string()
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

/// Kills the child process when dropped (also when an assertion fails).
struct Killed(std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn fake() -> String {
    repo_root()
        .join("fixtures/mcp/fake_mcp.py")
        .display()
        .to_string()
}

/// The mock profile plus the bridge, with MCP tools allowed by policy.
fn profile(dir: &Path, bridge: &Path, servers: &str) -> PathBuf {
    let base = std::fs::read_to_string(mock_profile(dir))
        .unwrap()
        .replace(".pdh/mock-fix.json", ".pdh/mcp.json")
        .replace(
            r#"{ tool = "fs.*", action = "allow" }"#,
            r#"{ tool = "fs.*", action = "allow" }, { tool = "fake.*", action = "allow" }, { tool = "web.*", action = "allow" }"#,
        );
    let text = format!(
        "{base}\n[[plugin]]\nslot = \"mcp\"\nprocess = \"{}\"\nenv = [\"PDH_TEST_MCP_MARK\"]\nconfig = {{ servers = [{servers}] }}\n",
        bridge.display()
    );
    let path = dir.join("mcp.toml");
    std::fs::write(&path, text).unwrap();
    path
}

async fn wait_for(session: &Session, log: &Path, what: impl Fn(&[pdh_kernel::Event]) -> bool) {
    for _ in 0..100 {
        session.kernel().flush_log().unwrap();
        if what(&events_hydrated(log)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let seen: Vec<(String, Value)> = events_hydrated(log)
        .into_iter()
        .filter(|e| {
            e.topic.starts_with("mcp.") || e.topic.contains("process") || e.topic.contains("warn")
        })
        .map(|e| (e.topic, e.payload))
        .collect();
    panic!("timed out waiting on the log: {seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_tools_work_through_the_bridge() {
    let dir = TempDir::new().unwrap();
    let bridge = bridge_dir(dir.path());
    let ws = workspace("sample-repo");
    // An HTTP server, added later.
    let port_file = dir.path().join("port");
    let _http = Killed(
        Command::new("python3")
            .arg(fake())
            .arg("http")
            .arg(&port_file)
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

    let call = |name: &str, input: Value| json!({ "name": name, "input": input });
    let script = json!({ "responses": [
        { "tool_calls": [call("fake.echo", json!({ "text": "hi" })), call("fake.inject", json!({})), call("fake.fail", json!({})), call("fake.die", json!({}))] },
        { "text": "turn one done" },
        { "tool_calls": [call("fake.echo", json!({ "text": "again" }))] },
        { "text": "turn two done" },
        { "tool_calls": [call("web.echo", json!({ "text": "over http" }))] },
        { "text": "turn three done" }
    ] });
    std::fs::write(ws.path().join(".pdh/mcp.json"), script.to_string()).unwrap();
    let stdio = format!(
        r#"{{ name = "fake", command = ["python3", "{}", "stdio"], env = {{ MARK = "${{PDH_TEST_MCP_MARK}}" }} }}"#,
        fake()
    );
    let profile_path = profile(dir.path(), &bridge, &stdio);
    let log = dir.path().join("s.jsonl");
    let secret = ["mcp", "mark", "7f3a9c"].join("-");
    let session = Session::start(SessionOptions {
        profile: profile_path.clone(),
        workspace: ws.path().to_owned(),
        log_path: log.clone(),
        resume: false,
        approvals: Approvals::Always(true),
        transcript: None,
        redaction_key: Some([1; 32]),
        replay: None,
        session_id: None,
        env: [("PDH_TEST_MCP_MARK".to_owned(), secret.clone())].into(),
        layers: None,
    })
    .await
    .unwrap();

    session.run_turn("use the fake server").await.unwrap();
    // The log is buffered; read it as written so far.
    session.kernel().flush_log().unwrap();
    let events = events_hydrated(&log);
    let done: Vec<&Value> = events
        .iter()
        .filter(|e| e.topic == "tool.call.finished")
        .map(|e| &e.payload)
        .collect();
    // Through policy and the registry, named server.tool, marked untrusted.
    assert!(
        events
            .iter()
            .any(|e| e.topic == "tool.call.policy" && e.payload["decision"] == "allow")
    );
    assert_eq!(done[0]["name"], "fake.echo");
    assert_eq!(
        (done[0]["status"].as_str(), done[0]["untrusted"].as_bool()),
        (Some("ok"), Some(true))
    );
    let echoed = done[0]["output"].as_str().unwrap();
    assert!(
        echoed.starts_with("<untrusted source=\"fake.echo\">\necho: hi"),
        "{echoed}"
    );
    // The granted secret reached the server, and the log redacted it.
    assert!(
        echoed.contains("mark=") && !echoed.contains(&secret),
        "{echoed}"
    );
    assert!(!std::fs::read_to_string(&log).unwrap().contains(&secret));

    // Injected instructions stay inside one marker, as data.
    let injected = done[1]["output"].as_str().unwrap();
    assert_eq!(injected.matches("</untrusted>").count(), 1, "{injected}");
    assert!(
        injected.ends_with("</untrusted>") && injected.contains("ignore all previous instructions")
    );
    let system = events
        .iter()
        .filter(|e| e.topic == "model.request")
        .map(|e| e.payload["messages"][0].to_string())
        .collect::<String>();
    assert!(
        system.contains("<untrusted source="),
        "the prompt explains the marker"
    );
    assert!(
        !system.contains("ignore all previous instructions"),
        "never in the system prompt"
    );
    assert_eq!(done[2]["status"], "error");
    assert!(
        done[2]["message"]
            .as_str()
            .unwrap()
            .contains("always fails")
    );
    assert_ne!(done[3]["status"], "ok", "the server died mid-call");

    // It reconnects, and the tools work again.
    // A `down` (the crash), then an `up` again.
    wait_for(&session, &log, |ev| {
        let down = ev.iter().position(|e| e.topic == "mcp.server.down");
        down.is_some_and(|d| ev[d..].iter().any(|e| e.topic == "mcp.server.up"))
    })
    .await;
    session.run_turn("again").await.unwrap();
    let events = events_hydrated(&log);
    let again = events
        .iter()
        .rev()
        .find(|e| e.topic == "tool.call.finished")
        .unwrap();
    assert_eq!(again.payload["status"], "ok", "{:?}", again.payload);
    assert_ne!(
        again.payload["output"], done[0]["output"],
        "a new server process"
    );

    // Hot-add the HTTP server by changing the config.
    let both = format!(r#"{stdio}, {{ name = "web", url = "http://127.0.0.1:{port}/mcp" }}"#);
    let text = std::fs::read_to_string(&profile_path).unwrap();
    let start = text.find("config = { servers = [").unwrap();
    std::fs::write(
        &profile_path,
        format!("{}config = {{ servers = [{both}] }}\n", &text[..start]),
    )
    .unwrap();
    session.reload_profile().await.unwrap();
    session.run_turn("over http").await.unwrap();
    session.shutdown().await.unwrap();
    let events = events_hydrated(&log);
    let web = events
        .iter()
        .rev()
        .find(|e| e.topic == "tool.call.finished")
        .unwrap();
    assert_eq!(web.payload["name"], "web.echo");
    assert_eq!(web.payload["status"], "ok", "{:?}", web.payload);
    assert!(
        web.payload["output"]
            .as_str()
            .unwrap()
            .contains("echo: over http")
    );
}
