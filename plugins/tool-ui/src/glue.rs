/// Single-quotes a word for `sh -c`.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(target_arch = "wasm32")]
pub mod guest {
    pub use crate::exports::pdh::core::tool::{Guest, ToolCall, ToolResult, ToolSpec};
    use crate::{wit_future, wit_stream};
    use serde_json::{Value, json};

    /// Runs `cmd` through `exec@1` without streaming it to the transcript;
    /// returns `{exit_code, stdout, stderr, truncated, timed_out}`.
    pub async fn exec(
        call_id: &str,
        cmd: &str,
        timeout_s: u64,
        max_bytes: u64,
    ) -> Result<Value, String> {
        let args = json!({ "cmd": cmd, "call_id": call_id, "timeout_s": timeout_s, "quiet": true, "max_bytes": max_bytes });
        let out =
            crate::pdh::core::host::call_service("exec@1".into(), "run".into(), args.to_string())
                .await?;
        let v: Value = serde_json::from_str(&out).map_err(|e| e.to_string())?;
        if v["timed_out"] == true {
            return Err(format!("timed out after {timeout_s}s: {cmd}"));
        }
        Ok(v)
    }

    pub fn spec(name: &str, description: &str, schema: Value) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: description.into(),
            input_schema: schema.to_string(),
        }
    }

    /// The tool-plugin boilerplate: run `f` and deliver its result.
    pub fn respond<F>(
        f: F,
    ) -> (
        wit_bindgen::StreamReader<String>,
        wit_bindgen::FutureReader<ToolResult>,
    )
    where
        F: std::future::Future<Output = Result<Value, String>> + 'static,
    {
        let (out, out_rx) = wit_stream::new::<String>();
        let (result, result_rx) =
            wit_future::new::<ToolResult>(|| ToolResult::Error("cancelled".into()));
        wit_bindgen::spawn_local(async move {
            drop(out);
            let r = match f.await {
                Ok(v) => ToolResult::Ok(v.to_string()),
                Err(e) => ToolResult::Error(e),
            };
            let _ = result.write(r).await;
        });
        (out_rx, result_rx)
    }
}
