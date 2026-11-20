//! Precise file edits in the workspace:
//!
//! - `edit.replace {path, old, new, replace_all?}`: exact text replacement.
//!   Fails clearly when `old` is missing (pointing at the closest line) or
//!   ambiguous (how many matches, and where).
//! - `edit.patch {diff}`: applies a unified diff (one or more files), all
//!   hunks or none.
//! - `edit.create {path, content}`: writes a *new* file; existing files must
//!   be edited, not overwritten.

pub mod patch;

#[cfg(target_arch = "wasm32")]
mod guest {
    wit_bindgen::generate!({
        path: "../../crates/pdh-wit/wit",
        world: "tool-plugin",
    });

    use exports::pdh::core::tool::{Guest, ToolCall, ToolResult, ToolSpec};
    use pdh::core::host;
    use serde_json::{Value, json};

    struct Edit;

    fn spec(name: &str, description: &str, schema: Value) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: description.into(),
            input_schema: schema.to_string(),
        }
    }

    impl Guest for Edit {
        fn specs() -> Vec<ToolSpec> {
            vec![
                spec(
                    "edit.replace",
                    "Replace exact text in a file. `old` must match exactly once (include surrounding lines to make it unique) unless replace_all is true. Prefer this over rewriting files.",
                    json!({ "type": "object", "properties": {
                        "path": { "type": "string" }, "old": { "type": "string" }, "new": { "type": "string" },
                        "replace_all": { "type": "boolean" } }, "required": ["path", "old", "new"] }),
                ),
                spec(
                    "edit.patch",
                    "Apply a unified diff (`--- a/x` / `+++ b/x` headers, `@@` hunks with context). All hunks apply or none do.",
                    json!({ "type": "object", "properties": { "diff": { "type": "string" } }, "required": ["diff"] }),
                ),
                spec(
                    "edit.create",
                    "Create a new file with the given content. Fails if the file exists; edit existing files with edit.replace or edit.patch.",
                    json!({ "type": "object", "properties": { "path": { "type": "string" }, "content": { "type": "string" } }, "required": ["path", "content"] }),
                ),
            ]
        }

        async fn invoke(
            call: ToolCall,
        ) -> (
            wit_bindgen::StreamReader<String>,
            wit_bindgen::FutureReader<ToolResult>,
        ) {
            let (out, out_rx) = wit_stream::new::<String>();
            let (result, result_rx) =
                wit_future::new::<ToolResult>(|| ToolResult::Error("cancelled".into()));
            wit_bindgen::spawn_local(async move {
                drop(out);
                let mut input: Value = serde_json::from_str(&call.input).unwrap_or_default();
                let localized = pdh_guest::paths::localize(
                    &mut input,
                    pdh_guest::paths::workspace(&host::session_info()).as_deref(),
                );
                let fs = crate::patch::RealFs {
                    root: "/workspace".into(),
                };
                let outcome = match localized.and(Ok(call.name.as_str())) {
                    Err(e) => Err(e),
                    Ok("edit.replace") => crate::patch::replace(&fs, &input),
                    Ok("edit.patch") => {
                        crate::patch::apply(&fs, input["diff"].as_str().unwrap_or_default())
                    }
                    Ok("edit.create") => crate::patch::create(&fs, &input),
                    Ok(other) => Err(format!("unknown tool {other}")),
                };
                let _ = result
                    .write(match outcome {
                        Ok(v) => ToolResult::Ok(v.to_string()),
                        Err(e) => ToolResult::Error(e),
                    })
                    .await;
            });
            (out_rx, result_rx)
        }
    }

    export!(Edit);
}
