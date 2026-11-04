//! {{name}}: a PDH tool plugin (world `tool-plugin`).
//!
//! Build with `just plugins` (in the repo) or `plugin_build` (Creator); output streams on the first tuple element and
//! the final result resolves the future.

wit_bindgen::generate!({
    path: "{{wit}}",
    world: "tool-plugin",
});

use exports::pdh::core::tool::{Guest, ToolCall, ToolResult, ToolSpec};
use pdh::core::host;

struct Plugin;

impl Guest for Plugin {
    fn specs() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "{{name}}".into(),
            description: "Describe what {{name}} does.".into(),
            input_schema: r#"{"type":"object"}"#.into(),
        }]
    }

    async fn invoke(call: ToolCall) -> (wit_bindgen::StreamReader<String>, wit_bindgen::FutureReader<ToolResult>) {
        let (mut output, output_rx) = wit_stream::new::<String>();
        let (result, result_rx) = wit_future::new::<ToolResult>(|| ToolResult::Error("cancelled".into()));
        wit_bindgen::spawn_local(async move {
            host::log("info", &format!("{{name}} called ({})", call.call_id));
            output.write_all(vec![format!("received {}", call.input)]).await;
            drop(output);
            let _ = result.write(ToolResult::Ok(call.input)).await;
        });
        (output_rx, result_rx)
    }
}

export!(Plugin);
