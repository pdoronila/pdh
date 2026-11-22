//! `tool@1`: the agent's view of the session's terminals. Every input it
//! types is logged with source `agent`.

use std::sync::Arc;
use std::time::Duration;

use pdh_kernel::{BoxFuture, ServiceError, ServiceObj};
use serde_json::{Value, json};

use crate::text::{KEYS, key};
use crate::{Shared, Wait, failed, u16_arg};

const DEFAULT_IDLE_MS: u64 = 800;
const DEFAULT_TIMEOUT_S: u64 = 60;
const DEFAULT_READ_LINES: u64 = 200;

pub(crate) struct Tools(pub Arc<Shared>);

/// `idle_ms` / `timeout_s` from a call, with the defaults.
pub(crate) fn wait(args: &Value) -> Wait {
    Wait {
        idle: Duration::from_millis(
            args["idle_ms"]
                .as_u64()
                .unwrap_or(DEFAULT_IDLE_MS)
                .clamp(50, 60_000),
        ),
        timeout: Duration::from_secs(
            args["timeout_s"]
                .as_u64()
                .unwrap_or(DEFAULT_TIMEOUT_S)
                .clamp(1, 3600),
        ),
    }
}

const SEE_USER: &str = "The user may have run commands in a terminal tab too: use terminal.list and terminal.read to see them.";

fn specs() -> Value {
    let tab = json!({ "type": "string", "description": "tab id, e.g. t1 (terminal.list)" });
    json!([
        {
            "name": "terminal.open",
            "description": format!("Open a new terminal tab: a login shell in the workspace, shared with the user (they see it in their client). Returns {{tab}}. {SEE_USER}"),
            "input_schema": { "type": "object", "properties": {
                "title": { "type": "string" },
            } },
        },
        {
            "name": "terminal.list",
            "description": format!("List the session's terminal tabs: [{{tab, title, cols, rows, alive}}]. {SEE_USER}"),
            "input_schema": { "type": "object", "properties": {} },
        },
        {
            "name": "terminal.read",
            "description": format!("Read a terminal tab's screen plus up to `lines` lines of scrollback (default {DEFAULT_READ_LINES}) as plain text (at most 16 KB, the end kept), and the cursor. Use it to see what the user ran, and for output that arrived after terminal.run returned. {SEE_USER}"),
            "input_schema": { "type": "object", "properties": {
                "tab": tab,
                "lines": { "type": "integer", "minimum": 0 },
            }, "required": ["tab"] },
        },
        {
            "name": "terminal.send",
            "description": format!("Type into a terminal tab: `text` as is (no Enter added), then each of `keys` in order ({}). E.g. keys [\"ctrl-c\"] interrupts the running program; answer a prompt with text plus keys [\"enter\"]. Then use terminal.read to see the effect.", KEYS.join(", ")),
            "input_schema": { "type": "object", "properties": {
                "tab": tab,
                "text": { "type": "string" },
                "keys": { "type": "array", "items": { "type": "string", "enum": KEYS } },
            }, "required": ["tab"] },
        },
        {
            "name": "terminal.run",
            "description": format!("Type a command and Enter into a terminal tab (default: the newest live tab, or a new one) and return the output that arrived after it, as plain text (ANSI escapes stripped), with {{tab, timed_out}}. Use it for long-running or interactive processes (dev servers, watchers, REPLs, ssh); use shell.exec for one-shot commands. It returns when output goes quiet for idle_ms (default {DEFAULT_IDLE_MS}), or after timeout_s (default {DEFAULT_TIMEOUT_S}): the process may still be running, so check terminal.read for later output, and terminal.send keys [\"ctrl-c\"] to stop it."),
            "input_schema": { "type": "object", "properties": {
                "cmd": { "type": "string" },
                "tab": tab,
                "idle_ms": { "type": "integer", "minimum": 50 },
                "timeout_s": { "type": "integer", "minimum": 1 },
            }, "required": ["cmd"] },
        },
        {
            "name": "terminal.close",
            "description": "Close a terminal tab, killing its shell and everything running in it.",
            "input_schema": { "type": "object", "properties": { "tab": tab }, "required": ["tab"] },
        },
    ])
}

impl Tools {
    async fn invoke(&self, name: &str, input: &Value, cause: Option<u64>) -> Result<Value, String> {
        let s = &self.0;
        let tab_arg = || {
            input["tab"]
                .as_str()
                .ok_or_else(|| format!("{name} needs a string `tab`"))
        };
        let err = |e: ServiceError| e.to_string();
        match name {
            "terminal.open" => {
                let title = input["title"].as_str().map(str::to_owned);
                let tab = s
                    .open(
                        title,
                        (u16_arg(input, "rows"), u16_arg(input, "cols")),
                        cause,
                    )
                    .map_err(err)?;
                let (rows, cols) = tab.size();
                Ok(json!({ "tab": tab.id, "title": tab.title, "cols": cols, "rows": rows }))
            }
            "terminal.list" => Ok(s.list()),
            "terminal.read" => {
                let lines = input["lines"].as_u64().unwrap_or(DEFAULT_READ_LINES) as usize;
                s.read(tab_arg()?, lines).await.map_err(err)
            }
            "terminal.send" => {
                let tab = s.find_alive(tab_arg()?).map_err(err)?;
                let mut bytes = input["text"]
                    .as_str()
                    .unwrap_or_default()
                    .as_bytes()
                    .to_vec();
                for k in input["keys"].as_array().into_iter().flatten() {
                    let k = k.as_str().unwrap_or_default();
                    let seq = key(k).ok_or_else(|| {
                        format!("unknown key {k:?}; use one of {}", KEYS.join(", "))
                    })?;
                    bytes.extend_from_slice(seq);
                }
                if bytes.is_empty() {
                    return Err("terminal.send needs `text` or `keys`".into());
                }
                let n = bytes.len();
                s.input(&tab, bytes, "agent", cause).await.map_err(err)?;
                Ok(json!({ "tab": tab.id, "bytes": n }))
            }
            "terminal.run" => {
                let cmd = input["cmd"]
                    .as_str()
                    .ok_or("terminal.run needs a string `cmd`")?;
                s.run(
                    input["tab"].as_str(),
                    cmd,
                    "agent",
                    Some(wait(input)),
                    cause,
                )
                .await
                .map_err(err)
            }
            "terminal.close" => s.close(tab_arg()?).map_err(err),
            other => Err(format!("unknown tool {other}")),
        }
    }
}

impl ServiceObj for Tools {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "specs" => Ok(specs()),
                "invoke" => {
                    let name = args["name"].as_str().unwrap_or_default();
                    let outcome = self
                        .invoke(name, &args["input"], args["cause"].as_u64())
                        .await;
                    if let Err(message) = &outcome
                        && message == "aborted_by_reload"
                    {
                        return Err(failed(message.clone()));
                    }
                    Ok(json!({ "result": match outcome {
                        Ok(output) => json!({ "status": "ok", "output": output }),
                        Err(message) => json!({ "status": "error", "message": message }),
                    } }))
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}
