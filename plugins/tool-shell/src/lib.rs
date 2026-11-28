//! `shell.exec`: runs a command in the workspace through `exec@1`.
//!
//! WASI cannot spawn processes, so the plugin asks the host's `exec@1`
//! service (which needs the `exec` capability). Output streams to the log as
//! `tool.call.output` from the exec service; the result carries the exit
//! code and the output, capped at `max_output_bytes` (config, default
//! 16 KB): a longer output keeps its start and its end with a marker saying
//! how much of the middle was dropped (ADR 0031). There is no sandbox yet:
//! keep `shell.*` behind `ask` in the policy.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "tool-plugin",
});

use exports::pdh::core::tool::{Guest, ToolCall, ToolResult, ToolSpec};
use pdh::core::host;
use serde_json::{Value, json};

struct Shell;

/// Default cap on the output the model sees.
const MAX_OUTPUT: usize = 16 * 1024;

fn max_output() -> usize {
    serde_json::from_str::<Value>(&host::config()).unwrap_or_default()["max_output_bytes"]
        .as_u64()
        .map_or(MAX_OUTPUT, |n| (n as usize).max(1024))
}

/// The largest char boundary at or below `at`.
fn floor(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The smallest char boundary at or above `at`.
fn ceil(text: &str, mut at: usize) -> usize {
    while at < text.len() && !text.is_char_boundary(at) {
        at += 1;
    }
    at.min(text.len())
}

/// `text` if it fits in `cap`, else its first and last `cap / 2` bytes
/// around a marker; the second value is the bytes dropped.
fn head_tail(text: &str, cap: usize) -> (String, usize) {
    if text.len() <= cap {
        return (text.to_owned(), 0);
    }
    let head = &text[..floor(text, cap / 2)];
    let tail = &text[ceil(text, text.len() - cap / 2)..];
    let dropped = text.len() - head.len() - tail.len();
    (
        format!("{head}\n[... {dropped} bytes of output dropped ...]\n{tail}"),
        dropped,
    )
}

/// What the model sees of an `exec@1` result: one `output`, capped.
/// `exec@1` returns the interleaved tail (`output`) and the head of each
/// stream (`stdout`, `stderr`, cut when `truncated`), which overlap; this
/// keeps the whole output when it was all kept, else the head of the
/// streams and the tail.
fn shape(out: &Value, cap: usize) -> Value {
    let s = |k: &str| out[k].as_str().unwrap_or_default();
    let (tail, stdout, stderr) = (s("output"), s("stdout"), s("stderr"));
    let cut = out["truncated"].as_bool().unwrap_or(false);
    let streams = if stderr.is_empty() {
        stdout.to_owned()
    } else if stdout.is_empty() {
        stderr.to_owned()
    } else {
        format!("{stdout}\n[stderr]\n{stderr}")
    };
    let (output, dropped) = if !cut && tail.len() >= stdout.len() + stderr.len() {
        // The tail holds everything, in the order it was printed.
        head_tail(tail, cap)
    } else if !cut {
        head_tail(&streams, cap)
    } else {
        let head = &streams[..floor(&streams, cap / 2)];
        let tail = &tail[ceil(tail, tail.len().saturating_sub(cap / 2))..];
        (
            format!("{head}\n[... the middle of the output was dropped ...]\n{tail}"),
            1,
        )
    };
    let mut v = json!({
        "exit_code": out["exit_code"],
        "timed_out": out["timed_out"],
        "output": output,
    });
    if dropped > 0 {
        v["truncated"] = true.into();
    }
    for k in ["notices", "error"] {
        if !out[k].is_null() {
            v[k] = out[k].clone();
        }
    }
    v
}

impl Guest for Shell {
    fn specs() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "shell.exec".into(),
            description:
                "Run a shell command (sh -c) in the workspace root. Returns exit_code and output \
                 (at most 16 KB: a longer output keeps its start and end). Filter long output \
                 in the command (grep, tail) rather than reading all of it."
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
                    let cap = max_output();
                    let args = json!({ "cmd": cmd, "call_id": call.call_id,
                                       "timeout_s": input["timeout_s"], "max_bytes": cap / 2 });
                    match host::call_service("exec@1".into(), "run".into(), args.to_string()).await
                    {
                        Ok(out) => {
                            let out: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
                            output
                                .write_all(vec![format!("exit {}\n", out["exit_code"])])
                                .await;
                            ToolResult::Ok(shape(&out, cap).to_string())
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn short_output_comes_back_once() {
        let out = json!({ "exit_code": 0, "timed_out": false, "output": "ok\n",
                          "stdout": "ok\n", "stderr": "", "truncated": false });
        let v = shape(&out, MAX_OUTPUT);
        assert_eq!(
            v,
            json!({ "exit_code": 0, "timed_out": false, "output": "ok\n" })
        );
    }

    #[test]
    fn long_output_keeps_head_and_tail_and_says_what_was_dropped() {
        let text: String = (0..10_000).map(|i| format!("line {i}\n")).collect();
        let out = json!({ "exit_code": 1, "output": text, "stdout": text, "stderr": "",
                          "truncated": false });
        let v = shape(&out, 4_096);
        let o = v["output"].as_str().unwrap();
        assert!(o.starts_with("line 0\n"));
        assert!(o.ends_with("line 9999\n"));
        let dropped = text.len() - 4_096;
        assert!(
            o.contains(&format!("[... {dropped} bytes of output dropped ...]")),
            "{o}"
        );
        assert!(o.len() < 4_096 + 100);
        assert_eq!(v["truncated"], true);
    }

    #[test]
    fn cut_streams_use_the_head_and_the_interleaved_tail() {
        let out = json!({ "exit_code": 0, "output": "...end\n", "stdout": "start...",
                          "stderr": "warn", "truncated": true });
        let v = shape(&out, 1_024);
        assert_eq!(
            v["output"],
            "start...\n[stderr]\nwarn\n[... the middle of the output was dropped ...]\n...end\n"
        );
        assert_eq!(v["truncated"], true);
    }

    #[test]
    fn cuts_land_on_char_boundaries() {
        let text = "é".repeat(3_000);
        let (o, dropped) = head_tail(&text, 1_001);
        assert!(dropped > 0);
        assert!(o.starts_with('é') && o.ends_with('é'));
    }
}
