//! Test fixture standing in for `claude -p`: speaks stream-json on stdio and
//! acts as an MCP client of the server named in `--mcp-config`. It never
//! runs a tool itself; it asks MCP and reports what comes back.
//!
//! Turn 1: proposes `fs.read {path: "calc.sh"}` over MCP, then answers with
//! what the file defines. Turn 2 (same process): answers "Still here.".
//!
//! With `--fake-late-tool-use`, turn 1 sends its MCP `tools/call` before it
//! prints the matching `tool_use` block.
//!
//! With `--fake-rate-limit`, every turn is refused the way a plan limit
//! refuses it: a `rate_limit_event` with status `rejected`, then an error
//! result.
//!
//! With `--fake-limits` (and `--fake-plain`), each turn first prints a
//! `rate_limit_event` shaped like the real CLI's (ADR 0035 phase 0): the
//! five-hour window at 10% × turn, the weekly one at 90% (a warning).
//!
//! With `--fake-plain`, every turn answers "ok <model> <n>" without tools,
//! and with `FAKE_CLAUDE_LOG=<file>` each process appends `start <model>`
//! and `user <model> <text>` lines (ADR 0031: which process got what).

use std::io::{BufRead, Read, Write};
use std::net::TcpStream;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn post(url: &str, body: &Value) -> Result<Value> {
    let rest = url.strip_prefix("http://").context("http url")?;
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let mut stream = TcpStream::connect(authority)?;
    let body = body.to_string();
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nhost: {authority}\r\ncontent-type: application/json\r\naccept: application/json, text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let (_, body) = response.split_once("\r\n\r\n").context("http response")?;
    Ok(serde_json::from_str(body).unwrap_or(Value::Null))
}

fn print(event: Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{event}");
    let _ = out.flush();
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if arg_after(&args, "--tools") != Some("") {
        bail!("fake-claude: built-in tools must be disabled with --tools \"\"");
    }
    if !arg_after(&args, "--system-prompt").is_some_and(|s| s.contains("PDH")) {
        bail!("fake-claude: the system prompt must identify the agent as PDH");
    }
    let config: Value =
        serde_json::from_str(arg_after(&args, "--mcp-config").context("--mcp-config")?)?;
    let url = config["mcpServers"]["pdh"]["url"]
        .as_str()
        .context("pdh MCP url")?
        .to_owned();

    print(json!({ "type": "system", "subtype": "init", "tools": [] }));
    let model = arg_after(&args, "--model").unwrap_or("default").to_owned();
    let journal = |line: &str| {
        if let Ok(path) = std::env::var("FAKE_CLAUDE_LOG")
            && let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        {
            let _ = writeln!(f, "{line}");
        }
    };
    journal(&format!("start {model}"));
    let mut turn = 0;
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let message: Value = serde_json::from_str(&line)?;
        if message["type"] != "user" {
            continue;
        }
        turn += 1;
        if args.iter().any(|a| a == "--fake-plain") {
            let text: String = message["message"]["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join(" ");
            journal(&format!("user {model} {}", text.replace('\n', " ")));
            if args.iter().any(|a| a == "--fake-limits") {
                print(json!({ "type": "rate_limit_event", "rate_limit_info": {
                    "status": "allowed_warning", "resetsAt": 1_796_248_800u64, "rateLimitType": "seven_day",
                    "utilization": 0.9, "overageStatus": "rejected", "isUsingOverage": false,
                    "surpassedThreshold": 0.75,
                    "unifiedWindows": {
                        "five_hour": { "utilization": 0.1 * f64::from(turn), "resetsAt": 1_795_953_600u64, "status": "allowed" },
                        "seven_day": { "utilization": 0.9, "resetsAt": 1_796_248_800u64, "status": "allowed_warning", "surpassedThreshold": 0.75 }
                    }, "overageEnabled": false } }));
            }
            print(
                json!({ "type": "assistant", "message": { "id": format!("msg_{turn}"), "content": [
                { "type": "text", "text": format!("ok {model} {turn}") }
            ], "usage": { "input_tokens": 3, "output_tokens": 1, "cache_read_input_tokens": 100 } } }),
            );
            print(
                json!({ "type": "result", "subtype": "success", "is_error": false, "result": "",
                          "usage": { "input_tokens": 3, "output_tokens": 7, "cache_read_input_tokens": 100 } }),
            );
            continue;
        }
        if args.iter().any(|a| a == "--fake-rate-limit") {
            let resets = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs()
                + 3600;
            print(json!({ "type": "rate_limit_event", "rate_limit_info": {
                "status": "rejected", "resetsAt": resets, "rateLimitType": "five_hour"
            } }));
            print(
                json!({ "type": "result", "subtype": "success", "is_error": true,
                "result": "You've hit your limit · resets 3pm",
                "usage": { "input_tokens": 0, "output_tokens": 0, "cache_read_input_tokens": 0 } }),
            );
            continue;
        }
        if turn == 1 {
            post(
                &url,
                &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } }),
            )?;
            post(
                &url,
                &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            )?;
            let tools = post(
                &url,
                &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            )?;
            let names: Vec<&str> = tools["result"]["tools"]
                .as_array()
                .context("tools")?
                .iter()
                .filter_map(|t| t["name"].as_str())
                .collect();
            if !names.contains(&"fs__read") {
                bail!("fake-claude: fs__read not offered: {names:?}");
            }
            let proposal = json!({ "type": "assistant", "message": { "content": [
                { "type": "text", "text": "Reading calc.sh. " },
                { "type": "tool_use", "id": "toolu_1", "name": "mcp__pdh__fs__read", "input": { "path": "calc.sh" } }
            ] } });
            let call = json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "fs__read", "arguments": { "path": "calc.sh" } } });
            // Blocks until PDH has run the tool through its own registry.
            let result = if args.iter().any(|a| a == "--fake-late-tool-use") {
                // The MCP request reaches the plugin before the `tool_use`
                // block does: what a busy machine does to the real CLI when
                // the plugin's stdout reader runs late.
                let url = url.clone();
                let request = std::thread::spawn(move || post(&url, &call));
                std::thread::sleep(std::time::Duration::from_millis(300));
                print(proposal);
                request
                    .join()
                    .map_err(|_| anyhow::anyhow!("tools/call thread panicked"))??
            } else {
                print(proposal);
                post(&url, &call)?
            };
            let text = result["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            print(
                json!({ "type": "user", "message": { "content": [{ "type": "tool_result", "tool_use_id": "toolu_1", "content": text }] } }),
            );
            let answer = if text.contains("add()") && text.contains("mul()") {
                "calc.sh defines add() and mul()."
            } else {
                "I could not read calc.sh."
            };
            print(
                json!({ "type": "assistant", "message": { "content": [{ "type": "text", "text": answer }] } }),
            );
        } else {
            print(
                json!({ "type": "assistant", "message": { "content": [{ "type": "text", "text": "Still here." }] } }),
            );
        }
        print(
            json!({ "type": "result", "subtype": "success", "is_error": false, "result": "", "usage": { "input_tokens": 10 * turn, "output_tokens": 5, "cache_read_input_tokens": 0 } }),
        );
    }
    Ok(())
}
