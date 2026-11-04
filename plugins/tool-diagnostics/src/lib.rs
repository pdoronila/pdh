//! Cargo diagnostics through `exec@1`, as structured data:
//!
//! - `cargo.check` / `cargo.clippy {package?, all_targets?}` run with
//!   `--message-format=json` and return
//!   `{ok, errors, warnings, diagnostics: [{level, code, file, line, col, message, suggestion}]}`;
//! - `cargo.test {package?, filter?}` returns
//!   `{ok, passed, ignored, failed: [{name, message}]}`, or the compile
//!   diagnostics when the tests don't build.

pub mod cargo;
pub mod glue;

#[cfg(target_arch = "wasm32")]
wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "tool-plugin",
});

#[cfg(target_arch = "wasm32")]
mod plugin {
    use serde_json::{Value, json};

    use crate::cargo;
    use crate::glue::guest::{Guest, ToolCall, ToolResult, ToolSpec, exec, respond, spec};

    struct Diagnostics;

    fn schema(test: bool) -> Value {
        let mut props = json!({
            "package": { "type": "string", "description": "-p <package>; default the whole workspace" },
        });
        if test {
            props["filter"] =
                json!({ "type": "string", "description": "only tests whose name contains this" });
        } else {
            props["all_targets"] = json!({ "type": "boolean", "description": "include tests, benches and examples (default true)" });
        }
        json!({ "type": "object", "properties": props })
    }

    impl Guest for Diagnostics {
        fn specs() -> Vec<ToolSpec> {
            vec![
                spec(
                    "cargo.check",
                    "Run cargo check; returns structured errors and warnings (file, line, message, suggested fix).",
                    schema(false),
                ),
                spec(
                    "cargo.clippy",
                    "Run cargo clippy; returns structured lints (file, line, message, suggested fix).",
                    schema(false),
                ),
                spec(
                    "cargo.test",
                    "Run cargo test; returns pass/fail counts and each failure's message, or compile errors.",
                    schema(true),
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
                let input: Value = serde_json::from_str(&call.input).unwrap_or_default();
                let cmd = cargo::command(&call.name, &input)?;
                let out = exec(&call.call_id, &cmd, 900, 4 * 1024 * 1024).await?;
                let code = out["exit_code"].as_i64().unwrap_or(-1);
                let stdout = out["stdout"].as_str().unwrap_or_default();
                let stderr = out["stderr"].as_str().unwrap_or_default();
                Ok(if call.name == "cargo.test" {
                    cargo::parse_test(stdout, stderr, code)
                } else {
                    cargo::parse_messages(stdout, stderr, code)
                })
            })
        }
    }

    crate::export!(Diagnostics with_types_in crate);
}
