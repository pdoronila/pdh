//! `agent-cli`: whole agent CLIs as PDH subagent tools.
//!
//! Each configured agent becomes a tool `<name>.task {prompt}` that hands
//! the task to the agent in the session's workspace and returns its final
//! answer and cost. While it works, every tool call it makes is mapped into
//! PDH's log as `tool.call.requested` / `started` / `finished` with
//! `call_id = "<parent call>/<external id>"`, `external: <agent>` and the
//! parent call as the cause, so it nests under the parent in `pdh log tree`
//! and the TUI. Its messages stream as `tool.call.output`; its spend is a
//! `model.cost {provider: <agent>}` event for the cost panel.
//!
//! Transports:
//! - `kind = "claude"`: `claude -p --output-format stream-json --verbose`
//!   (`permission_mode`, `allowed_tools`, `model`), on your Claude plan.
//! - `kind = "codex"`: `codex exec --json --sandbox <sandbox>`; usage is
//!   priced from the catalog.
//! - `acp_command` (or `kind = "acp"`): the Agent Client Protocol over stdio
//!   (`initialize`, `session/new`, `session/prompt`, `session/update`);
//!   `session/request_permission` is answered by a human through
//!   `tool-registry@1.ask`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, mpsc, oneshot};

/// Our `host.call_service` requests waiting for a reply, by id.
type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

#[derive(Clone)]
struct Host {
    out: mpsc::UnboundedSender<Value>,
    next: Arc<AtomicU64>,
    pending: Pending,
}

impl Host {
    fn emit(&self, topic: &str, payload: Value, cause: Option<u64>) {
        let mut params = json!({ "topic": topic, "payload": payload });
        if let Some(c) = cause {
            params["cause"] = json!(c);
        }
        let _ = self
            .out
            .send(json!({ "jsonrpc": "2.0", "method": "host.emit", "params": params }));
    }

    async fn call_service(
        &self,
        service: &str,
        method: &str,
        args: Value,
    ) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::SeqCst) + 1_000_000;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let _ = self.out.send(json!({ "jsonrpc": "2.0", "id": id, "method": "host.call_service",
                                      "params": { "service": service, "method": method, "args": args } }));
        rx.await.map_err(|_| "host went away".to_owned())?
    }
}

#[derive(Clone, Debug)]
struct AgentConfig {
    name: String,
    kind: String,
    command: Vec<String>,
    acp_command: Vec<String>,
    description: String,
    model: Option<String>,
    permission_mode: String,
    allowed_tools: Vec<String>,
    sandbox: String,
    timeout: Duration,
}

fn parse_agents(config: &Value) -> Vec<AgentConfig> {
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str().map(str::to_owned))
            .collect()
    };
    config["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            let name = a["name"].as_str()?.to_owned();
            let kind = a["kind"].as_str()?.to_owned();
            Some(AgentConfig {
                command: strings(&a["command"]),
                acp_command: strings(&a["acp_command"]),
                description: a["description"].as_str().unwrap_or_default().to_owned(),
                model: a["model"].as_str().map(str::to_owned),
                permission_mode: a["permission_mode"]
                    .as_str()
                    .unwrap_or("acceptEdits")
                    .to_owned(),
                allowed_tools: strings(&a["allowed_tools"]),
                sandbox: a["sandbox"]
                    .as_str()
                    .unwrap_or("workspace-write")
                    .to_owned(),
                timeout: Duration::from_secs(a["timeout_s"].as_u64().unwrap_or(1800)),
                name,
                kind,
            })
        })
        .collect()
}

struct Plugin {
    host: Host,
    agents: Mutex<Vec<AgentConfig>>,
    workspace: Mutex<String>,
}

/// One invocation's mapping state.
struct Run<'a> {
    host: &'a Host,
    agent: &'a str,
    parent: String,
    cause: Option<u64>,
    calls: usize,
    output_seq: u64,
}

impl Run<'_> {
    fn id(&self, ext: &str) -> String {
        format!("{}/{ext}", self.parent)
    }

    fn started(&mut self, ext: &str, name: &str, input: Value) {
        self.calls += 1;
        let call = json!({ "call_id": self.id(ext), "name": format!("{}:{name}", self.agent), "input": input,
                           "external": self.agent, "parent_call": self.parent });
        self.host
            .emit("tool.call.requested", call.clone(), self.cause);
        self.host.emit("tool.call.started", call, self.cause);
    }

    fn finished(&self, ext: &str, name: &str, ok: bool, output: &Value) {
        let text = match output {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let clipped: String = text.chars().take(2000).collect();
        let key = if ok { "output" } else { "message" };
        self.host.emit(
            "tool.call.finished",
            json!({ "call_id": self.id(ext), "name": format!("{}:{name}", self.agent), "status": if ok { "ok" } else { "error" },
                    key: clipped, "external": self.agent, "parent_call": self.parent }),
            self.cause,
        );
    }

    fn say(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        self.host.emit(
            "tool.call.output",
            json!({ "call_id": self.parent, "seq": self.output_seq, "text": text }),
            self.cause,
        );
        self.output_seq += 1;
    }

    fn cost(&self, model: &str, usage: Value, dollars: Option<f64>) {
        self.host.emit(
            "model.cost",
            json!({ "provider": self.agent, "model": model, "agent": self.agent, "usage": usage, "dollars": dollars, "external": true }),
            self.cause,
        );
    }
}

impl Plugin {
    async fn invoke(&self, args: &Value) -> Value {
        let name = args["name"].as_str().unwrap_or_default();
        let agents = self.agents.lock().await.clone();
        let Some(agent) = agents
            .iter()
            .find(|a| format!("{}.task", a.name) == name)
            .cloned()
        else {
            return json!({ "result": { "status": "error", "message": format!("unknown tool {name}") } });
        };
        let Some(prompt) = args["input"]["prompt"]
            .as_str()
            .filter(|p| !p.trim().is_empty())
            .map(str::to_owned)
        else {
            return json!({ "result": { "status": "error", "message": format!("{name} needs a `prompt`") } });
        };
        let workspace = self.workspace.lock().await.clone();
        let mut run = Run {
            host: &self.host,
            agent: &agent.name,
            parent: args["call_id"].as_str().unwrap_or("call").to_owned(),
            cause: args["cause"].as_u64(),
            calls: 0,
            output_seq: 0,
        };
        let work = async {
            if !agent.acp_command.is_empty() || agent.kind == "acp" {
                let cmd = if agent.acp_command.is_empty() {
                    agent.command.clone()
                } else {
                    agent.acp_command.clone()
                };
                acp(&mut run, &cmd, &workspace, &prompt).await
            } else if agent.kind == "codex" {
                codex(&mut run, &agent, &workspace, &prompt).await
            } else {
                claude(&mut run, &agent, &workspace, &prompt).await
            }
        };
        match tokio::time::timeout(agent.timeout, work).await {
            Err(_) => {
                json!({ "result": { "status": "error", "message": format!("{name} timed out after {}s", agent.timeout.as_secs()) } })
            }
            Ok(Err(e)) => {
                json!({ "result": { "status": "error", "message": format!("{name}: {e:#}") } })
            }
            Ok(Ok(mut out)) => {
                out["tool_calls"] = json!(run.calls);
                json!({ "result": { "status": "ok", "output": out } })
            }
        }
    }
}

fn spawn(cmd: &[String], workspace: &str) -> Result<tokio::process::Child> {
    let (program, args) = cmd.split_first().context("empty command")?;
    Command::new(program)
        .args(args)
        .current_dir(workspace)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting {program}"))
}

async fn stderr_tail(child: &mut tokio::process::Child) -> String {
    let mut s = String::new();
    if let Some(mut err) = child.stderr.take() {
        use tokio::io::AsyncReadExt;
        let _ = err.read_to_string(&mut s).await;
    }
    s.lines()
        .rev()
        .take(5)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

/// Claude Code headless: stream-json events.
async fn claude(
    run: &mut Run<'_>,
    agent: &AgentConfig,
    workspace: &str,
    prompt: &str,
) -> Result<Value> {
    let mut cmd = if agent.command.is_empty() {
        vec!["claude".to_owned()]
    } else {
        agent.command.clone()
    };
    cmd.extend([
        "-p".into(),
        prompt.into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
    ]);
    cmd.extend(["--permission-mode".into(), agent.permission_mode.clone()]);
    if !agent.allowed_tools.is_empty() {
        cmd.extend(["--allowedTools".into(), agent.allowed_tools.join(",")]);
    }
    if let Some(m) = &agent.model {
        cmd.extend(["--model".into(), m.clone()]);
    }
    let mut child = spawn(&cmd, workspace)?;
    drop(child.stdin.take());
    let stdout = child.stdout.take().context("no stdout")?;
    let mut lines = BufReader::new(stdout).lines();
    let mut names: HashMap<String, String> = HashMap::new();
    let mut result: Option<Value> = None;
    while let Some(line) = lines.next_line().await? {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match v["type"].as_str() {
            Some("assistant") => {
                for block in v["message"]["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => run.say(block["text"].as_str().unwrap_or_default()),
                        Some("tool_use") => {
                            let id = block["id"].as_str().unwrap_or_default().to_owned();
                            let name = block["name"].as_str().unwrap_or("tool").to_owned();
                            run.started(&id, &name, block["input"].clone());
                            names.insert(id, name);
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for block in v["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_result" {
                        let id = block["tool_use_id"].as_str().unwrap_or_default();
                        let name = names.remove(id).unwrap_or_else(|| "tool".into());
                        run.finished(id, &name, block["is_error"] != true, &block["content"]);
                    }
                }
            }
            Some("result") => result = Some(v),
            _ => {}
        }
    }
    let status = child.wait().await?;
    let Some(r) = result else {
        let tail = stderr_tail(&mut child).await;
        return Err(anyhow!("claude exited ({status}) without a result: {tail}"));
    };
    // Calls the agent left open (interrupted) are closed as errors.
    for (id, name) in names {
        run.finished(&id, &name, false, &json!("no result"));
    }
    // Dollars as `claude -p` reports them: API rates, also when it runs on
    // the plan (for visibility; plan limits are not per-token billing).
    let dollars = r["total_cost_usd"].as_f64();
    let usage = json!({ "input_tokens": r["usage"]["input_tokens"], "output_tokens": r["usage"]["output_tokens"],
                        "cached_tokens": r["usage"]["cache_read_input_tokens"] });
    run.cost(
        agent.model.as_deref().unwrap_or("claude-code"),
        usage,
        dollars,
    );
    if r["is_error"] == true {
        return Err(anyhow!(
            "{}",
            r["result"].as_str().unwrap_or("claude reported an error")
        ));
    }
    Ok(json!({ "text": r["result"], "turns": r["num_turns"], "cost_usd": dollars }))
}

/// Codex headless: `exec --json` events.
async fn codex(
    run: &mut Run<'_>,
    agent: &AgentConfig,
    workspace: &str,
    prompt: &str,
) -> Result<Value> {
    let mut cmd = if agent.command.is_empty() {
        vec!["codex".to_owned()]
    } else {
        agent.command.clone()
    };
    cmd.extend([
        "exec".into(),
        "--json".into(),
        "--skip-git-repo-check".into(),
        "--sandbox".into(),
        agent.sandbox.clone(),
    ]);
    if let Some(m) = &agent.model {
        cmd.extend(["--model".into(), m.clone()]);
    }
    cmd.push(prompt.into());
    let mut child = spawn(&cmd, workspace)?;
    drop(child.stdin.take());
    let stdout = child.stdout.take().context("no stdout")?;
    let mut lines = BufReader::new(stdout).lines();
    let mut text = String::new();
    let mut usage = Value::Null;
    let mut failure: Option<String> = None;
    let describe = |item: &Value| -> (String, Value) {
        match item["type"].as_str().unwrap_or_default() {
            "command_execution" => ("command".into(), json!({ "command": item["command"] })),
            "file_change" => ("file_change".into(), json!({ "changes": item["changes"] })),
            "mcp_tool_call" => (
                format!(
                    "{}.{}",
                    item["server"].as_str().unwrap_or("mcp"),
                    item["tool"].as_str().unwrap_or("tool")
                ),
                item["arguments"].clone(),
            ),
            "web_search" => ("web_search".into(), json!({ "query": item["query"] })),
            other => (other.to_owned(), Value::Null),
        }
    };
    let mut open: HashMap<String, String> = HashMap::new();
    while let Some(line) = lines.next_line().await? {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let item = &v["item"];
        let kind = item["type"].as_str().unwrap_or_default();
        let id = item["id"].as_str().unwrap_or_default().to_owned();
        let tool_like = matches!(
            kind,
            "command_execution" | "file_change" | "mcp_tool_call" | "web_search"
        );
        match v["type"].as_str() {
            Some("item.started") if tool_like => {
                let (name, input) = describe(item);
                run.started(&id, &name, input);
                open.insert(id, name);
            }
            Some("item.completed") if tool_like => {
                let (name, input) = describe(item);
                let name = match open.remove(&id) {
                    Some(n) => n,
                    None => {
                        // Completed without a start event (file changes).
                        run.started(&id, &name, input);
                        name
                    }
                };
                let ok = item["exit_code"]
                    .as_i64()
                    .map_or(item["status"] != "failed", |c| c == 0);
                let output = item
                    .get("aggregated_output")
                    .or(item.get("result"))
                    .cloned()
                    .unwrap_or_else(|| item["changes"].clone());
                run.finished(&id, &name, ok, &output);
            }
            Some("item.completed") if kind == "agent_message" || kind == "assistant_message" => {
                let t = item["text"].as_str().unwrap_or_default();
                run.say(t);
                text = t.to_owned();
            }
            Some("turn.completed") => usage = v["usage"].clone(),
            Some("turn.failed") | Some("error") => {
                failure = Some(
                    v["error"]["message"]
                        .as_str()
                        .or(v["message"].as_str())
                        .unwrap_or("codex failed")
                        .to_owned(),
                );
            }
            _ => {}
        }
    }
    let status = child.wait().await?;
    for (id, name) in open {
        run.finished(&id, &name, false, &json!("no result"));
    }
    // Priced at OpenAI's rates from the catalog (`openai/<model>`, shipped
    // in catalog/models.toml); an agent without `model` stays unpriced.
    let model = agent.model.clone().unwrap_or_else(|| "codex".into());
    let usage = json!({ "input_tokens": usage["input_tokens"], "output_tokens": usage["output_tokens"], "cached_tokens": usage["cached_input_tokens"] });
    let dollars = run
        .host
        .call_service(
            "model-catalog@1",
            "price",
            json!({ "provider": "openai", "model": model, "usage": usage }),
        )
        .await
        .ok()
        .and_then(|v| v["dollars"].as_f64());
    run.cost(&model, usage, dollars);
    if let Some(f) = failure {
        return Err(anyhow!("{f}"));
    }
    if !status.success() && text.is_empty() {
        let tail = stderr_tail(&mut child).await;
        return Err(anyhow!("codex exited ({status}): {tail}"));
    }
    Ok(json!({ "text": text, "cost_usd": dollars }))
}

/// The Agent Client Protocol over the agent's stdio.
async fn acp(run: &mut Run<'_>, cmd: &[String], workspace: &str, prompt: &str) -> Result<Value> {
    let mut child = spawn(cmd, workspace)?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    let stdout = child.stdout.take().context("no stdout")?;
    let mut lines = BufReader::new(stdout).lines();
    let mut next_id = 0u64;
    let send = async |stdin: &mut tokio::process::ChildStdin, msg: Value| -> Result<()> {
        stdin.write_all(format!("{msg}\n").as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    };
    // Sends a request and reads until its response, handling what arrives
    // meanwhile (updates, permission requests).
    let mut text = String::new();
    let mut names: HashMap<String, String> = HashMap::new();
    let mut request = async |method: &str,
                             params: Value,
                             stdin: &mut tokio::process::ChildStdin,
                             lines: &mut tokio::io::Lines<
        BufReader<tokio::process::ChildStdout>,
    >,
                             run: &mut Run<'_>,
                             text: &mut String,
                             names: &mut HashMap<String, String>|
           -> Result<Value> {
        next_id += 1;
        let id = next_id;
        send(
            stdin,
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        )
        .await?;
        while let Some(line) = lines.next_line().await? {
            let Ok(m) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if m["id"] == json!(id) && m.get("method").is_none() {
                if let Some(e) = m.get("error") {
                    return Err(anyhow!(
                        "{method}: {}",
                        e["message"].as_str().unwrap_or("error")
                    ));
                }
                return Ok(m["result"].clone());
            }
            match m["method"].as_str() {
                Some("session/update") => {
                    let u = &m["params"]["update"];
                    match u["sessionUpdate"].as_str() {
                        Some("agent_message_chunk") => {
                            let t = u["content"]["text"].as_str().unwrap_or_default();
                            text.push_str(t);
                            run.say(t);
                        }
                        Some("tool_call") => {
                            let id = u["toolCallId"].as_str().unwrap_or_default().to_owned();
                            let name = u["kind"]
                                .as_str()
                                .or(u["title"].as_str())
                                .unwrap_or("tool")
                                .to_owned();
                            let input = json!({ "title": u["title"], "input": u["rawInput"] });
                            run.started(&id, &name, input);
                            names.insert(id, name);
                        }
                        Some("tool_call_update") => {
                            let id = u["toolCallId"].as_str().unwrap_or_default();
                            if let Some(status @ ("completed" | "failed")) = u["status"].as_str() {
                                let name = names.remove(id).unwrap_or_else(|| "tool".into());
                                let output = u
                                    .get("rawOutput")
                                    .or(u.get("content"))
                                    .cloned()
                                    .unwrap_or(Value::Null);
                                run.finished(id, &name, status == "completed", &output);
                            }
                        }
                        _ => {}
                    }
                }
                Some("session/request_permission") => {
                    let p = &m["params"];
                    let tool = &p["toolCall"];
                    let ext = tool["toolCallId"].as_str().unwrap_or("perm");
                    let ask = json!({
                        "call_id": format!("{}/{ext}/permission", run.parent),
                        "name": format!("{}:{}", run.agent, tool["kind"].as_str().or(tool["title"].as_str()).unwrap_or("tool")),
                        "input": { "title": tool["title"], "input": tool["rawInput"] },
                        "reason": format!("{} asks to run: {}", run.agent, tool["title"].as_str().unwrap_or("a tool")),
                        "cause": run.cause,
                    });
                    let approved = run
                        .host
                        .call_service("tool-registry@1", "ask", ask)
                        .await
                        .ok()
                        .is_some_and(|v| v["approved"] == true);
                    let options = p["options"].as_array().cloned().unwrap_or_default();
                    let pick = |kinds: &[&str]| {
                        options
                            .iter()
                            .find(|o| kinds.contains(&o["kind"].as_str().unwrap_or_default()))
                            .and_then(|o| o["optionId"].as_str())
                            .map(str::to_owned)
                    };
                    let choice = if approved {
                        pick(&["allow_once", "allow_always"])
                    } else {
                        pick(&["reject_once", "reject_always"])
                    };
                    let outcome = match choice {
                        Some(id) => json!({ "outcome": "selected", "optionId": id }),
                        None => json!({ "outcome": "cancelled" }),
                    };
                    send(stdin, json!({ "jsonrpc": "2.0", "id": m["id"], "result": { "outcome": outcome } })).await?;
                }
                Some(other) if m.get("id").is_some() => {
                    // Client methods we don't offer (fs, terminal).
                    send(stdin, json!({ "jsonrpc": "2.0", "id": m["id"], "error": { "code": -32601, "message": format!("{other} is not supported") } })).await?;
                }
                _ => {}
            }
        }
        Err(anyhow!("the agent exited during {method}"))
    };
    request(
        "initialize",
        json!({ "protocolVersion": 1, "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false } }),
        &mut stdin, &mut lines, run, &mut text, &mut names,
    )
    .await?;
    let session = request(
        "session/new",
        json!({ "cwd": workspace, "mcpServers": [] }),
        &mut stdin,
        &mut lines,
        run,
        &mut text,
        &mut names,
    )
    .await?;
    let session_id = session["sessionId"]
        .as_str()
        .context("session/new returned no sessionId")?
        .to_owned();
    let done = request(
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": prompt }] }),
        &mut stdin,
        &mut lines,
        run,
        &mut text,
        &mut names,
    )
    .await?;
    drop(stdin);
    let _ = child.kill().await;
    for (id, name) in names {
        run.finished(&id, &name, false, &json!("no result"));
    }
    Ok(json!({ "text": text, "stop_reason": done["stopReason"] }))
}

impl Plugin {
    async fn handle(self: &Arc<Self>, message: &Value) -> Result<Value> {
        let params = &message["params"];
        match message["method"].as_str() {
            Some("initialize") => {
                *self.agents.lock().await = parse_agents(&params["config"]);
                *self.workspace.lock().await =
                    params["workspace"].as_str().unwrap_or(".").to_owned();
                Ok(json!({}))
            }
            Some("service.call") => match params["method"].as_str() {
                Some("specs") => {
                    let agents = self.agents.lock().await.clone();
                    Ok(Value::Array(
                        agents
                            .iter()
                            .map(|a| {
                                let what = if a.description.is_empty() {
                                    format!("Delegate a self-contained task to {} (a whole agent working in this workspace). Returns its final answer; its tool calls show up under this call.", a.name)
                                } else {
                                    a.description.clone()
                                };
                                json!({ "name": format!("{}.task", a.name), "description": what,
                                        "input_schema": { "type": "object", "properties": { "prompt": { "type": "string", "description": "the task with all the context it needs" } }, "required": ["prompt"] } })
                            })
                            .collect(),
                    ))
                }
                Some("invoke") => Ok(self.invoke(&params["args"]).await),
                other => Err(anyhow!("unknown method {other:?}")),
            },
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
    let host = Host {
        out: out_tx.clone(),
        next: Arc::default(),
        pending: Arc::default(),
    };
    let plugin = Arc::new(Plugin {
        host: host.clone(),
        agents: Mutex::default(),
        workspace: Mutex::new(".".into()),
    });
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // A reply to one of our host.call_service requests.
        if message.get("method").is_none() {
            if let Some(id) = message["id"].as_u64()
                && let Some(tx) = host.pending.lock().await.remove(&id)
            {
                let r = match message.get("error") {
                    Some(e) => Err(e["message"].as_str().unwrap_or("error").to_owned()),
                    None => Ok(message["result"].clone()),
                };
                let _ = tx.send(r);
            }
            continue;
        }
        let plugin = Arc::clone(&plugin);
        let out = out_tx.clone();
        tokio::spawn(async move {
            let Some(id) = message.get("id").cloned() else {
                return;
            };
            let reply = match plugin.handle(&message).await {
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
    fn agents_parse_with_defaults() {
        let a = parse_agents(
            &json!({ "agents": [{ "name": "claude_code", "kind": "claude" }, { "name": "codex", "kind": "codex", "sandbox": "read-only" }, { "kind": "x" }] }),
        );
        assert_eq!(a.len(), 2);
        assert_eq!(
            (a[0].permission_mode.as_str(), a[0].timeout.as_secs()),
            ("acceptEdits", 1800)
        );
        assert_eq!(a[1].sandbox, "read-only");
    }
}
