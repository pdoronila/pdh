//! Example tool plugin: echoes its input back as a stream of chunks.
//!
//! The prefix is fixed at build time (`ECHO_PREFIX`) so tests can rebuild it
//! with a different response and watch the host hot-reload it.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "tool-plugin",
});

use exports::pdh::core::tool::{Guest, ToolCall, ToolResult, ToolSpec};
use pdh::core::host;

const PREFIX: &str = match option_env!("ECHO_PREFIX") {
    Some(prefix) => prefix,
    None => "echo: ",
};

struct Echo;

impl Guest for Echo {
    fn specs() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "echo".into(),
            description: "Echoes `text` back, one word per chunk.".into(),
            input_schema:
                r#"{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}"#
                    .into(),
        }]
    }

    async fn invoke(
        call: ToolCall,
    ) -> (
        wit_bindgen::StreamReader<String>,
        wit_bindgen::FutureReader<ToolResult>,
    ) {
        let (mut chunks, chunks_rx) = wit_stream::new::<String>();
        let (result, result_rx) =
            wit_future::new::<ToolResult>(|| ToolResult::Error("cancelled".into()));
        wit_bindgen::spawn_local(async move {
            let text = serde_json::from_str::<serde_json::Value>(&call.input)
                .ok()
                .and_then(|v| v["text"].as_str().map(str::to_owned));
            let Some(text) = text else {
                drop(chunks);
                let _ = result
                    .write(ToolResult::Error("input.text must be a string".into()))
                    .await;
                return;
            };
            host::log(
                "info",
                &format!("echo {} ({} bytes)", call.call_id, text.len()),
            );
            let mut full = PREFIX.to_owned();
            chunks.write_all(vec![PREFIX.to_owned()]).await;
            for (i, word) in text.split_whitespace().enumerate() {
                let chunk = if i == 0 {
                    word.to_owned()
                } else {
                    format!(" {word}")
                };
                full.push_str(&chunk);
                chunks.write_all(vec![chunk]).await;
            }
            drop(chunks);
            let output = serde_json::json!({ "text": full }).to_string();
            let _ = result.write(ToolResult::Ok(output)).await;
        });
        (chunks_rx, result_rx)
    }
}

export!(Echo);
