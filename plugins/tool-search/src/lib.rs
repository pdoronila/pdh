//! Ripgrep-backed search through `exec@1`:
//!
//! - `search.grep {pattern, path?, glob?, ignore_case?, fixed?, context?, max?}`
//!   returns `{matches: [{path, line, text}], truncated}`;
//! - `search.files {glob?, path?, max?}` returns `{files, truncated}`.
//!
//! Results are capped (`max`, at most 500 matches / 2,000 files) and say so.

pub mod glue;
pub mod rg;

#[cfg(target_arch = "wasm32")]
wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "tool-plugin",
});

#[cfg(target_arch = "wasm32")]
mod plugin {
    use serde_json::{Value, json};

    use crate::pdh::core::host;

    use crate::glue::guest::{Guest, ToolCall, ToolResult, ToolSpec, exec, respond, spec};
    use crate::rg;

    struct Search;

    impl Guest for Search {
        fn specs() -> Vec<ToolSpec> {
            vec![
                spec(
                    "search.grep",
                    "Search file contents with ripgrep (regex unless fixed=true; respects .gitignore). Returns path, line and text per match.",
                    json!({ "type": "object", "properties": {
                        "pattern": { "type": "string" },
                        "path": { "type": "string", "description": "file or directory, default the workspace" },
                        "glob": { "type": "string", "description": "e.g. *.rs or !target/**" },
                        "ignore_case": { "type": "boolean" }, "fixed": { "type": "boolean" },
                        "context": { "type": "integer", "description": "lines of context around each match" },
                        "max": { "type": "integer", "description": "max matches, default 100" } },
                        "required": ["pattern"] }),
                ),
                spec(
                    "search.files",
                    "List files by glob (ripgrep --files; respects .gitignore).",
                    json!({ "type": "object", "properties": {
                        "glob": { "type": "string" }, "path": { "type": "string" },
                        "max": { "type": "integer", "description": "default 200" } } }),
                ),
            ]
        }

        async fn invoke(
            call: ToolCall,
        ) -> (
            wit_bindgen::StreamReader<String>,
            wit_bindgen::FutureReader<ToolResult>,
        ) {
            respond(async move {
                let mut input: Value = serde_json::from_str(&call.input).unwrap_or_default();
                pdh_guest::paths::localize(
                    &mut input,
                    pdh_guest::paths::workspace(&host::session_info()).as_deref(),
                )?;
                let (cmd, max) = match call.name.as_str() {
                    "search.grep" => rg::grep_cmd(&input)?,
                    "search.files" => rg::files_cmd(&input)?,
                    other => return Err(format!("unknown tool {other}")),
                };
                let out = exec(&call.call_id, &cmd, 60, 4 * 1024 * 1024).await?;
                let code = out["exit_code"].as_i64().unwrap_or(-1);
                // rg: 0 found, 1 nothing found, 2 error (possibly with partial results).
                if code == 2 && out["stdout"].as_str().unwrap_or_default().is_empty() {
                    return Err(format!(
                        "rg: {}",
                        out["stderr"].as_str().unwrap_or_default().trim()
                    ));
                }
                let stdout = out["stdout"].as_str().unwrap_or_default();
                let truncated_output = out["truncated"] == true;
                Ok(match call.name.as_str() {
                    "search.grep" => rg::parse_grep(stdout, max, truncated_output),
                    _ => rg::parse_files(stdout, max, truncated_output),
                })
            })
        }
    }

    crate::export!(Search with_types_in crate);
}
