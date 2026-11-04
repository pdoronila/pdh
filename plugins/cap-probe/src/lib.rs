//! Test fixture: tries filesystem operations under /workspace so the host's
//! capability grants can be checked from the outside.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "tool-plugin",
});

use exports::pdh::core::tool::{Guest, ToolCall, ToolResult, ToolSpec};

struct Probe;

impl Guest for Probe {
    fn specs() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "probe".into(),
            description: "op=list|write under /workspace".into(),
            input_schema: "{}".into(),
        }]
    }

    async fn invoke(
        call: ToolCall,
    ) -> (
        wit_bindgen::StreamReader<String>,
        wit_bindgen::FutureReader<ToolResult>,
    ) {
        let input: serde_json::Value = serde_json::from_str(&call.input).unwrap_or_default();
        let result = match input["op"].as_str() {
            Some("list") => std::fs::read_dir("/workspace")
                .map(|entries| {
                    let mut names: Vec<String> = entries
                        .filter_map(|e| {
                            e.ok().map(|e| e.file_name().to_string_lossy().into_owned())
                        })
                        .collect();
                    names.sort();
                    ToolResult::Ok(serde_json::json!(names).to_string())
                })
                .unwrap_or_else(|e| ToolResult::Error(e.to_string())),
            Some("write") => std::fs::write("/workspace/probe.txt", b"written")
                .map(|()| ToolResult::Ok("\"written\"".into()))
                .unwrap_or_else(|e| ToolResult::Error(e.to_string())),
            _ => ToolResult::Error("op must be list or write".into()),
        };
        let (chunks, chunks_rx) = wit_stream::new::<String>();
        drop(chunks);
        let (tx, rx) = wit_future::new::<ToolResult>(|| ToolResult::Error("cancelled".into()));
        wit_bindgen::spawn_local(async move {
            let _ = tx.write(result).await;
        });
        (chunks_rx, rx)
    }
}

export!(Probe);
