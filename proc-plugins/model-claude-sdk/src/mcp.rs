//! A minimal MCP server (streamable HTTP, JSON responses) on 127.0.0.1 that
//! lists PDH's tools and hands every `tools/call` to the plugin instead of
//! running it.

use anyhow::Result;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

/// A tool call from Claude, waiting for PDH's result.
pub struct McpCall {
    pub name: String,
    pub arguments: Value,
    /// `(output text, is_error)`.
    pub reply: oneshot::Sender<crate::pairing::Answer>,
}

/// Serves `tools` until the receiver is dropped; returns the port.
pub async fn serve(tools: Vec<Value>) -> Result<(u16, mpsc::UnboundedReceiver<McpCall>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            if tx.is_closed() {
                break;
            }
            tokio::spawn(connection(socket, tools.clone(), tx.clone()));
        }
    });
    Ok((port, rx))
}

/// HTTP/1.1 with keep-alive: one request at a time per connection.
async fn connection(
    mut socket: TcpStream,
    tools: Vec<Value>,
    calls: mpsc::UnboundedSender<McpCall>,
) {
    let mut buf = Vec::new();
    loop {
        let Some((method, body, close)) = read_request(&mut socket, &mut buf).await else {
            return;
        };
        let (status, response) = match method.as_str() {
            "POST" => match serde_json::from_slice::<Value>(&body) {
                Ok(request) => handle(&request, &tools, &calls).await,
                Err(_) => (
                    400,
                    Some(
                        json!({ "jsonrpc": "2.0", "error": { "code": -32700, "message": "parse error" } }),
                    ),
                ),
            },
            "DELETE" => (200, None),
            _ => (405, None),
        };
        let body = response.map(|r| r.to_string()).unwrap_or_default();
        let reason = match status {
            200 => "OK",
            202 => "Accepted",
            400 => "Bad Request",
            _ => "Method Not Allowed",
        };
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        if socket.write_all(head.as_bytes()).await.is_err()
            || socket.write_all(body.as_bytes()).await.is_err()
        {
            return;
        }
        if close {
            let _ = socket.shutdown().await;
            return;
        }
    }
}

/// `(method, body, client asked to close)`.
async fn read_request(
    socket: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> Option<(String, Vec<u8>, bool)> {
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let method = head.split(' ').next()?.to_owned();
    let header = |name: &str| {
        head.lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().to_owned())
    };
    let body = if header("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        let mut body = Vec::new();
        let mut rest = buf[head_end..].to_vec();
        loop {
            while !rest.windows(2).any(|w| w == b"\r\n") {
                let n = socket.read(&mut chunk).await.ok()?;
                if n == 0 {
                    return None;
                }
                rest.extend_from_slice(&chunk[..n]);
            }
            let i = rest.windows(2).position(|w| w == b"\r\n")?;
            let size =
                usize::from_str_radix(String::from_utf8_lossy(&rest[..i]).trim(), 16).ok()?;
            while rest.len() < i + 2 + size + 2 {
                let n = socket.read(&mut chunk).await.ok()?;
                if n == 0 {
                    return None;
                }
                rest.extend_from_slice(&chunk[..n]);
            }
            body.extend_from_slice(&rest[i + 2..i + 2 + size]);
            rest.drain(..i + 2 + size + 2);
            if size == 0 {
                break;
            }
        }
        *buf = rest;
        body
    } else {
        let len: usize = header("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        while buf.len() < head_end + len {
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let body = buf[head_end..head_end + len].to_vec();
        buf.drain(..head_end + len);
        body
    };
    let close = header("connection").is_some_and(|v| v.eq_ignore_ascii_case("close"));
    Some((method, body, close))
}

async fn handle(
    request: &Value,
    tools: &[Value],
    calls: &mpsc::UnboundedSender<McpCall>,
) -> (u16, Option<Value>) {
    let Some(id) = request.get("id").cloned() else {
        // Notifications (e.g. notifications/initialized).
        return (202, None);
    };
    let ok = |result: Value| {
        (
            200,
            Some(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
        )
    };
    match request["method"].as_str().unwrap_or_default() {
        "initialize" => ok(json!({
            "protocolVersion": request["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "pdh", "version": env!("CARGO_PKG_VERSION") },
        })),
        "ping" => ok(json!({})),
        "tools/list" => ok(json!({ "tools": tools })),
        "tools/call" => {
            let (reply, answer) = oneshot::channel();
            let call = McpCall {
                name: request["params"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                arguments: request["params"]
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
                reply,
            };
            if calls.send(call).is_err() {
                return ok(
                    json!({ "content": [{ "type": "text", "text": "PDH session ended" }], "isError": true }),
                );
            }
            let (text, is_error, images) = answer
                .await
                .unwrap_or_else(|_| ("PDH dropped this call".into(), true, Vec::new()));
            let mut content = vec![json!({ "type": "text", "text": text })];
            content.extend(images);
            ok(json!({ "content": content, "isError": is_error }))
        }
        other => (
            200,
            Some(
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("unknown method {other}") } }),
            ),
        ),
    }
}
