//! `mcp-bridge`: connects to the MCP servers in its config and offers their
//! tools as `tool@1` specs named `<server>.<tool>`.
//!
//! - **Transports:** stdio (`command`, `env`, `cwd`) and streamable HTTP
//!   (`url`, `headers`), through the official `rmcp` client.
//! - **Calls** go through PDH's registry like any tool: policy, approvals,
//!   the log. Specs are marked `untrusted` (unless the server is `trusted`),
//!   so results reach the model wrapped as data.
//! - **Reconnects:** a server that drops is reconnected with backoff (0.5 s
//!   to 10 s); its tools leave `specs` while it is down. `mcp.server.up` /
//!   `mcp.server.down` are logged.
//! - **Secrets:** `"${NAME}"` in `env` and `headers` takes the value of an
//!   env var granted to this plugin by the profile entry's `env`.
//! - **Hot-adding a server** is a config change, which reloads the plugin.
//!
//! Protocol with PDH: JSON-RPC 2.0 lines on stdio (`initialize`,
//! `service.call`; `host.emit` notifications).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, Tool};
use rmcp::service::{Peer, RoleClient};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, RwLock, mpsc};

#[derive(Clone)]
struct Host {
    out: mpsc::UnboundedSender<Value>,
}

impl Host {
    fn emit(&self, topic: &str, payload: Value) {
        let _ = self.out.send(json!({ "jsonrpc": "2.0", "method": "host.emit", "params": { "topic": topic, "payload": payload } }));
    }
}

#[derive(Clone, Debug)]
struct ServerConfig {
    name: String,
    command: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    url: Option<String>,
    headers: BTreeMap<String, String>,
    timeout: Duration,
    trusted: bool,
}

/// `${NAME}` → the value of a granted env var (empty if not granted).
fn substitute(value: &str) -> String {
    let mut out = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        match rest[start + 2..].find('}') {
            Some(end) => {
                let name = &rest[start + 2..start + 2 + end];
                out.push_str(&std::env::var(name).unwrap_or_default());
                rest = &rest[start + 3 + end..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

fn parse_servers(config: &Value) -> Vec<ServerConfig> {
    let strings = |v: &Value| -> BTreeMap<String, String> {
        v.as_object()
            .map(|o| {
                o.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect()
            })
            .unwrap_or_default()
    };
    config["servers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            Some(ServerConfig {
                name: s["name"].as_str()?.to_owned(),
                command: s["command"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c.as_str().map(str::to_owned))
                    .collect(),
                env: strings(&s["env"]),
                cwd: s["cwd"].as_str().map(str::to_owned),
                url: s["url"].as_str().map(str::to_owned),
                headers: strings(&s["headers"]),
                timeout: Duration::from_secs(s["timeout_s"].as_u64().unwrap_or(120)),
                trusted: s["trusted"] == true,
            })
        })
        .collect()
}

/// A connected server: its tools and a handle to call them.
struct Live {
    peer: Peer<RoleClient>,
    tools: Vec<Tool>,
}

struct Bridge {
    host: Host,
    servers: RwLock<Vec<ServerConfig>>,
    live: RwLock<HashMap<String, Live>>,
    workspace: Mutex<Option<String>>,
    /// Set once `initialize` has given every server its first chance to
    /// connect. The host doesn't wait for `initialize`'s reply, so calls
    /// wait on this instead.
    ready: tokio::sync::watch::Sender<bool>,
}

impl Bridge {
    async fn connect(
        &self,
        s: &ServerConfig,
    ) -> Result<rmcp::service::RunningService<RoleClient, ()>> {
        if let Some(url) = &s.url {
            let mut config = StreamableHttpClientTransportConfig::with_uri(url.clone());
            for (k, v) in &s.headers {
                let v = substitute(v);
                if k.eq_ignore_ascii_case("authorization") {
                    config.auth_header = Some(v.strip_prefix("Bearer ").unwrap_or(&v).to_owned());
                } else {
                    config.custom_headers.insert(k.parse()?, v.parse()?);
                }
            }
            let transport = StreamableHttpClientTransport::from_config(config);
            return Ok(().serve(transport).await?);
        }
        let (program, args) = s
            .command
            .split_first()
            .ok_or_else(|| anyhow!("server {} needs `command` or `url`", s.name))?;
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args).stderr(std::process::Stdio::null());
        for (k, v) in &s.env {
            cmd.env(k, substitute(v));
        }
        let cwd = match &s.cwd {
            Some(c) => Some(c.clone()),
            None => self.workspace.lock().await.clone(),
        };
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        Ok(().serve(TokioChildProcess::new(cmd)?).await?)
    }

    /// Keeps one server connected for as long as the plugin runs.
    async fn supervise(self: Arc<Self>, s: ServerConfig) {
        let mut backoff = Duration::from_millis(500);
        loop {
            match self.connect(&s).await {
                Ok(service) => {
                    let peer = service.peer().clone();
                    match peer.list_all_tools().await {
                        Ok(tools) => {
                            self.host.emit("mcp.server.up", json!({ "server": s.name, "tools": tools.iter().map(|t| t.name.to_string()).collect::<Vec<_>>() }));
                            self.live
                                .write()
                                .await
                                .insert(s.name.clone(), Live { peer, tools });
                            backoff = Duration::from_millis(500);
                            let reason = service.waiting().await;
                            self.live.write().await.remove(&s.name);
                            self.host.emit(
                                "mcp.server.down",
                                json!({ "server": s.name, "reason": format!("{reason:?}") }),
                            );
                        }
                        Err(e) => self.host.emit(
                            "mcp.server.down",
                            json!({ "server": s.name, "reason": format!("listing tools: {e}") }),
                        ),
                    }
                }
                Err(e) => self.host.emit(
                    "mcp.server.down",
                    json!({ "server": s.name, "reason": format!("connecting: {e:#}") }),
                ),
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(10));
        }
    }

    async fn specs(&self) -> Value {
        let servers = self.servers.read().await;
        let live = self.live.read().await;
        let mut out = Vec::new();
        for s in servers.iter() {
            let Some(l) = live.get(&s.name) else { continue };
            for t in &l.tools {
                let mut spec = json!({
                    "name": format!("{}.{}", s.name, t.name),
                    "description": t.description.as_deref().unwrap_or_default(),
                    "input_schema": Value::Object((*t.input_schema).clone()),
                });
                if !s.trusted {
                    spec["untrusted"] = json!(true);
                }
                out.push(spec);
            }
        }
        Value::Array(out)
    }

    async fn invoke(&self, args: &Value) -> Value {
        let name = args["name"].as_str().unwrap_or_default();
        let Some((server, tool)) = name.split_once('.') else {
            return json!({ "result": { "status": "error", "message": format!("not an MCP tool: {name}") } });
        };
        let timeout = self
            .servers
            .read()
            .await
            .iter()
            .find(|s| s.name == server)
            .map(|s| s.timeout);
        let peer = self.live.read().await.get(server).map(|l| l.peer.clone());
        let (Some(peer), Some(timeout)) = (peer, timeout) else {
            return json!({ "result": { "status": "error", "message": format!("MCP server {server} is not connected (reconnecting)") } });
        };
        let mut params = CallToolRequestParams::new(tool.to_owned());
        if let Some(obj) = args["input"].as_object() {
            params = params.with_arguments(obj.clone());
        }
        let result = match tokio::time::timeout(timeout, peer.call_tool(params)).await {
            Err(_) => {
                return json!({ "result": { "status": "error", "message": format!("{name} timed out after {}s", timeout.as_secs()) } });
            }
            Ok(Err(e)) => {
                return json!({ "result": { "status": "error", "message": format!("{name}: {e}") } });
            }
            Ok(Ok(r)) => r,
        };
        let mut parts = Vec::new();
        for block in &result.content {
            match block.as_text() {
                Some(t) => parts.push(t.text.clone()),
                None => parts.push(serde_json::to_string(block).unwrap_or_default()),
            }
        }
        let text = parts.join("\n");
        if result.is_error == Some(true) {
            json!({ "result": { "status": "error", "message": text } })
        } else if let Some(structured) = &result.structured_content {
            json!({ "result": { "status": "ok", "output": { "text": text, "structured": structured } } })
        } else {
            json!({ "result": { "status": "ok", "output": text } })
        }
    }

    async fn handle(self: &Arc<Self>, message: &Value) -> Result<Value> {
        let params = &message["params"];
        match message["method"].as_str() {
            Some("initialize") => {
                *self.workspace.lock().await = params["workspace"].as_str().map(str::to_owned);
                let servers = parse_servers(&params["config"]);
                *self.servers.write().await = servers.clone();
                for s in servers {
                    tokio::spawn(Arc::clone(self).supervise(s.clone()));
                }
                // Give servers a moment so the first `specs` sees their tools.
                let n = self.servers.read().await.len();
                for _ in 0..50 {
                    if self.live.read().await.len() >= n {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                self.ready.send_replace(true);
                Ok(json!({}))
            }
            Some("service.call") => {
                let mut ready = self.ready.subscribe();
                let _ = tokio::time::timeout(Duration::from_secs(10), ready.wait_for(|r| *r)).await;
                match (params["service"].as_str(), params["method"].as_str()) {
                    (Some("tool@1"), Some("specs")) => Ok(self.specs().await),
                    (Some("tool@1"), Some("invoke")) => Ok(self.invoke(&params["args"]).await),
                    (service, method) => {
                        Err(anyhow!("unknown service method {service:?}.{method:?}"))
                    }
                }
            }
            other => Err(anyhow!("unknown method {other:?}")),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(message) = out_rx.recv().await {
            let line = format!("{message}\n");
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });
    let bridge = Arc::new(Bridge {
        host: Host {
            out: out_tx.clone(),
        },
        servers: RwLock::default(),
        live: RwLock::default(),
        workspace: Mutex::default(),
        ready: tokio::sync::watch::Sender::new(false),
    });
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let bridge = Arc::clone(&bridge);
        let out = out_tx.clone();
        tokio::spawn(async move {
            let id = message.get("id").cloned();
            if id.is_none() || message.get("method").is_none() {
                return;
            }
            let reply = match bridge.handle(&message).await {
                Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }),
                Err(error) => {
                    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": format!("{error:#}") } })
                }
            };
            let _ = out.send(reply);
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn config_parsing_and_substitution() {
        let servers = parse_servers(&json!({ "servers": [
            { "name": "gh", "command": ["docker", "run", "x"], "env": { "TOKEN": "${PATH}" } },
            { "name": "web", "url": "http://127.0.0.1:1/mcp", "headers": { "Authorization": "Bearer ${NOPE_NOT_SET}" }, "trusted": true },
            { "command": ["no-name"] }
        ] }));
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].command, ["docker", "run", "x"]);
        assert!(!servers[0].trusted && servers[1].trusted);
        assert_eq!(substitute("a ${NOPE_NOT_SET} b"), "a  b");
        assert_eq!(substitute("x ${unclosed"), "x ${unclosed");
        assert!(!substitute("${PATH}").is_empty());
    }
}
