#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// Builds every guest plugin once per test binary and lays them out like
/// `just plugins` does: `<dist>/<plugin dir>/{manifest, schema, artifact}`.
pub fn dist() -> &'static Path {
    static DIST: OnceLock<PathBuf> = OnceLock::new();
    DIST.get_or_init(|| {
        let root = repo_root();
        let target = root.join("target/plugin-tests-daemon");
        // Test binaries run in parallel processes; hold an exclusive lock so
        // no process copies artifacts while another's build rewrites them.
        std::fs::create_dir_all(&target).unwrap();
        let lock = std::fs::File::create(target.join(".build.lock")).unwrap();
        lock.lock().unwrap();
        // The C toolchain rquickjs-sys builds with (plugins/.cargo/config.toml).
        let sdk = Command::new("sh")
            .arg(root.join("scripts/wasi-sdk.sh"))
            .status()
            .unwrap();
        assert!(sdk.success(), "scripts/wasi-sdk.sh failed");
        let status = Command::new(env!("CARGO"))
            .current_dir(root.join("plugins"))
            .args(["build", "--release", "-q", "--target-dir"])
            .arg(&target)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("ECHO_PREFIX")
            .status()
            .unwrap();
        assert!(status.success(), "building plugins failed");
        // Each test process gets its own copy; drop copies a day old so
        // they don't pile up (one per process, every run).
        let day = std::time::Duration::from_secs(24 * 3600);
        for entry in std::fs::read_dir(&target).unwrap().flatten() {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > day));
            if old && entry.file_name().to_string_lossy().starts_with("dist-") {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        let dist = target.join(format!("dist-{}", std::process::id()));
        for entry in std::fs::read_dir(root.join("plugins")).unwrap() {
            let dir = entry.unwrap().path();
            let manifest = dir.join("pdh-plugin.toml");
            if !manifest.is_file() {
                continue;
            }
            let text = std::fs::read_to_string(&manifest).unwrap();
            let artifact = text
                .lines()
                .find_map(|l| l.strip_prefix("artifact = \""))
                .and_then(|l| l.strip_suffix('"'))
                .unwrap();
            let out = dist.join(dir.file_name().unwrap());
            std::fs::create_dir_all(&out).unwrap();
            // Tests pass a fake key through PDH_TEST_API_KEY; let the
            // Anthropic plugin's (test copy) ceiling allow it.
            let text = text.replace(
                r#"env = ["ANTHROPIC_*", "#,
                r#"env = ["PDH_TEST_*", "ANTHROPIC_*", "#,
            );
            std::fs::write(out.join("pdh-plugin.toml"), text).unwrap();
            if dir.join("config.schema.json").is_file() {
                std::fs::copy(
                    dir.join("config.schema.json"),
                    out.join("config.schema.json"),
                )
                .unwrap();
            }
            std::fs::copy(
                target.join("wasm32-wasip2/release").join(artifact),
                out.join(artifact),
            )
            .unwrap();
        }
        drop(lock);
        dist
    })
}

/// Copies a fixture repo (including dot dirs) into a temp workspace.
pub fn workspace(fixture: &str) -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().unwrap();
    copy_dir(&repo_root().join("fixtures").join(fixture), dir.path());
    dir
}

fn copy_dir(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// The repo's mock profile with plugin paths pointed at the test build.
pub fn mock_profile(dir: &Path) -> PathBuf {
    let text = std::fs::read_to_string(repo_root().join("profiles/test/mock.toml"))
        .unwrap()
        .replace("../../plugins-dist", &dist().display().to_string());
    let path = dir.join("profile.toml");
    std::fs::write(&path, text).unwrap();
    path
}

/// A `Write` the test can read back.
#[derive(Clone, Default)]
pub struct SharedBuf(pub Arc<Mutex<Vec<u8>>>);

impl SharedBuf {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub fn events(path: &Path) -> Vec<pdh_kernel::Event> {
    pdh_log::Reader::open(path)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// What a fake model server saw.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: serde_json::Value,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// A local HTTP/1.1 server that records each request and answers with the
/// next scripted SSE body.
pub struct FakeServer {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Recorded>>>,
}

impl FakeServer {
    pub async fn start(responses: Vec<String>) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests: Arc<Mutex<Vec<Recorded>>> = Arc::default();
        let seen = Arc::clone(&requests);
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(responses)));
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let seen = Arc::clone(&seen);
                let queue = Arc::clone(&queue);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let head_end = loop {
                        let n = socket.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break i + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                    let mut lines = head.lines();
                    let path = lines.next().unwrap().split(' ').nth(1).unwrap().to_owned();
                    let headers: Vec<(String, String)> = lines
                        .filter_map(|l| l.split_once(':'))
                        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
                        .collect();
                    let len: usize = headers
                        .iter()
                        .find(|(k, _)| k == "content-length")
                        .map_or(0, |(_, v)| v.parse().unwrap());
                    let chunked = headers
                        .iter()
                        .any(|(k, v)| k == "transfer-encoding" && v.contains("chunked"));
                    let mut body = buf[head_end..].to_vec();
                    if chunked {
                        while !body.windows(5).any(|w| w == b"0\r\n\r\n") {
                            let n = socket.read(&mut chunk).await.unwrap();
                            if n == 0 {
                                break;
                            }
                            body.extend_from_slice(&chunk[..n]);
                        }
                        body = dechunk(&body);
                    } else {
                        while body.len() < len {
                            let n = socket.read(&mut chunk).await.unwrap();
                            if n == 0 {
                                break;
                            }
                            body.extend_from_slice(&chunk[..n]);
                        }
                    }
                    let body = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                    seen.lock().unwrap().push(Recorded {
                        path,
                        headers,
                        body,
                    });
                    let reply = queue
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| "data: [DONE]\n\n".into());
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{reply}"
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self { url, requests }
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }
}

fn dechunk(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = raw;
    while let Some(i) = rest.windows(2).position(|w| w == b"\r\n") {
        let size =
            usize::from_str_radix(String::from_utf8_lossy(&rest[..i]).trim(), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        out.extend_from_slice(&rest[i + 2..i + 2 + size]);
        rest = &rest[i + 2 + size + 2..];
    }
    out
}

/// SSE bodies in each provider's wire format.
pub mod sse {
    use serde_json::{Value, json};

    fn data(v: Value) -> String {
        format!("data: {v}\n\n")
    }

    pub fn openai_text(text: &str, reasoning: Option<&str>) -> String {
        let mut s = String::new();
        if let Some(r) = reasoning {
            s += &data(json!({ "choices": [{ "delta": { "reasoning_content": r } }] }));
        }
        for word in text.split_inclusive(' ') {
            s += &data(json!({ "choices": [{ "delta": { "content": word } }] }));
        }
        s += &data(json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] }));
        s += &data(
            json!({ "choices": [], "usage": { "prompt_tokens": 11, "completion_tokens": 7, "prompt_tokens_details": { "cached_tokens": 3 } } }),
        );
        s + "data: [DONE]\n\n"
    }

    /// One tool call whose name and arguments arrive split across chunks.
    pub fn openai_tool_call(id: &str, name: &str, args: Value) -> String {
        let args = args.to_string();
        let (a, b) = args.split_at(args.len() / 2);
        let mut s = data(
            json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": id, "type": "function", "function": { "name": name, "arguments": "" } }] } }] }),
        );
        for part in [a, b] {
            s += &data(
                json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "function": { "arguments": part } }] } }] }),
            );
        }
        s += &data(json!({ "choices": [{ "delta": {}, "finish_reason": "tool_calls" }] }));
        s += &data(
            json!({ "choices": [], "usage": { "prompt_tokens": 20, "completion_tokens": 5 } }),
        );
        s + "data: [DONE]\n\n"
    }

    fn event(kind: &str, v: Value) -> String {
        format!("event: {kind}\ndata: {v}\n\n")
    }

    pub fn anthropic(blocks: &[Value]) -> String {
        let mut s = event(
            "message_start",
            json!({ "type": "message_start", "message": { "usage": { "input_tokens": 42, "cache_read_input_tokens": 2 } } }),
        );
        for (i, block) in blocks.iter().enumerate() {
            match block["type"].as_str().unwrap() {
                "text" | "thinking" => {
                    let kind = block["type"].as_str().unwrap();
                    s += &event(
                        "content_block_start",
                        json!({ "type": "content_block_start", "index": i, "content_block": { "type": kind } }),
                    );
                    let (delta, field) = if kind == "text" {
                        ("text_delta", "text")
                    } else {
                        ("thinking_delta", "thinking")
                    };
                    s += &event(
                        "content_block_delta",
                        json!({ "type": "content_block_delta", "index": i, "delta": { "type": delta, field: block[field] } }),
                    );
                }
                "tool_use" => {
                    s += &event(
                        "content_block_start",
                        json!({ "type": "content_block_start", "index": i, "content_block": { "type": "tool_use", "id": block["id"], "name": block["name"] } }),
                    );
                    let input = block["input"].to_string();
                    let (a, b) = input.split_at(input.len() / 2);
                    for part in [a, b] {
                        s += &event(
                            "content_block_delta",
                            json!({ "type": "content_block_delta", "index": i, "delta": { "type": "input_json_delta", "partial_json": part } }),
                        );
                    }
                }
                other => panic!("unknown block {other}"),
            }
            s += &event(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": i }),
            );
        }
        s += &event(
            "message_delta",
            json!({ "type": "message_delta", "usage": { "output_tokens": 9 } }),
        );
        s + &event("message_stop", json!({ "type": "message_stop" }))
    }
}

/// A profile like the mock one, with the model slot replaced by `model`.
pub fn profile_with_model(dir: &Path, name: &str, model: &str) -> PathBuf {
    let text = std::fs::read_to_string(repo_root().join("profiles/test/mock.toml"))
        .unwrap()
        .replace("../../plugins-dist", &dist().display().to_string());
    let start = text.find("[[plugin]]\nslot = \"model\"").unwrap();
    let end = start + text[start..].find("\n\n").unwrap();
    let text = format!(
        "{}{}{}",
        &text[..start],
        model.replace("{dist}", &dist().display().to_string()),
        &text[end..]
    );
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path
}

/// The log's events with blobs inlined.
pub fn events_hydrated(path: &Path) -> Vec<pdh_kernel::Event> {
    pdh_log::Reader::open(path)
        .unwrap()
        .hydrated()
        .map(Result::unwrap)
        .collect()
}

/// `pdh` (the test build) for `home`, owned by this test process: any
/// daemon it is or starts gets `PDH_DAEMON_PARENT_PID` set to this process,
/// so it stops when the test ends, even when nextest kills a timed-out test
/// (its process group; the daemon runs in its own).
pub fn pdh(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pdh"));
    cmd.env("PDH_HOME", home);
    owned_by_this_test(&mut cmd);
    cmd
}

/// Sets `PDH_DAEMON_PARENT_PID` to this test process on `cmd`.
pub fn owned_by_this_test(cmd: &mut Command) -> &mut Command {
    cmd.env(
        pdh_daemon::parent_watch::ENV,
        std::process::id().to_string(),
    )
}

/// Stops the daemon running in `home` (if any) when dropped, so a test that
/// panics cleans up too.
pub struct DaemonGuard(pub PathBuf);

impl DaemonGuard {
    pub fn new(home: &Path) -> Self {
        Self(home.to_owned())
    }

    /// `pdh daemon stop`; true when it stopped one.
    pub fn stop(&self) -> bool {
        pdh_client::pdh_protocol::runtime::read(&self.0).is_some()
            && pdh(&self.0)
                .args(["daemon", "stop"])
                .output()
                .is_ok_and(|o| o.status.success())
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        self.stop();
    }
}
