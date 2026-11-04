//! `shell.exec`: runs a command in the workspace through `exec@1`.
//!
//! WASI cannot spawn processes, so the plugin asks the host's `exec@1`
//! service (which needs the `exec` capability). Output streams to the log as
//! `tool.call.output` from the exec service; the result carries the exit
//! code and the tail of the output. There is no sandbox yet: keep
//! `shell.*` behind `ask` in the policy.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "tool-plugin",
});

use exports::pdh::core::tool::{Guest, ToolCall, ToolResult, ToolSpec};
use pdh::core::host;
use serde_json::{Value, json};

struct Shell;

impl Guest for Shell {
    fn specs() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "shell.exec".into(),
            description:
                "Run a shell command (sh -c) in the workspace root. Returns exit_code and output."
                    .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "cmd": { "type": "string" },
                    "timeout_s": { "type": "integer" }
                },
                "required": ["cmd"]
            })
            .to_string(),
        }]
    }

    async fn invoke(
        call: ToolCall,
    ) -> (
        wit_bindgen::StreamReader<String>,
        wit_bindgen::FutureReader<ToolResult>,
    ) {
        let (mut output, output_rx) = wit_stream::new::<String>();
        let (tx, rx) = wit_future::new::<ToolResult>(|| ToolResult::Error("cancelled".into()));
        wit_bindgen::spawn_local(async move {
            let input: Value = serde_json::from_str(&call.input).unwrap_or(Value::Null);
            let result = match input["cmd"].as_str() {
                None => ToolResult::Error("shell.exec needs `cmd`".into()),
                Some(cmd) => {
                    let args = json!({ "cmd": cmd, "call_id": call.call_id, "timeout_s": input["timeout_s"] });
                    match host::call_service("exec@1".into(), "run".into(), args.to_string()).await
                    {
                        Ok(out) => {
                            let out: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
                            output
                                .write_all(vec![format!("exit {}\n", out["exit_code"])])
                                .await;
                            ToolResult::Ok(out.to_string())
                        }
                        Err(message) => ToolResult::Error(message),
                    }
                }
            };
            drop(output);
            let _ = tx.write(result).await;
        });
        (output_rx, rx)
    }
}

export!(Shell);
