//! `code.run` (ADR 0030): runs a short JavaScript script in QuickJS whose
//! tool calls go through `tool-registry@1.dispatch`, so policy, approvals,
//! hooks and the `tool.call.*` lifecycle apply to each one. Only the
//! script's value (plus its logs and a list of the calls it made) goes back
//! to the model.
//!
//! The pure parts (config, names, the result shape) build and test on the
//! host; the engine and the plugin build only for wasm32.

pub mod config;
pub mod names;
pub mod outcome;

#[cfg(target_arch = "wasm32")]
mod engine;

/// The file name scripts compile under; error lines point into it.
pub const SCRIPT_FILE: &str = "script";

/// `code.run`'s description. The registry appends the TypeScript
/// declarations of the tools a script may call (`x-pdh.catalog`).
pub const DESCRIPTION: &str = "Run a short JavaScript script that calls tools, and get back only its \
result. Use it to batch independent calls (Promise.all), chain calls whose results feed each other, and \
filter or summarize big outputs before they reach you. The script is the body of an async function \
(QuickJS): `await` tool calls and `return` a JSON value. Call a tool with \
`await tools.<dotted.name>(input)`, e.g. `await tools.fs.read({path: \"a.txt\"})`, or with brackets for \
other names: `await tools[\"web-search\"]({query})`. Each call resolves with the tool's output (JSON) \
and rejects with `{status, message}` when the tool fails or is denied; catch it to carry on. Each call is \
checked and approved like a direct one; if the user denies a call and stops, the script ends with \
error kind stopped. `console.log` is captured. There is no Date, Math.random, \
timers, fetch, require, filesystem or import. Result: `{ok, value | error: {kind, message, line}, \
logs, truncated, calls: [{call_id, name, status}]}`; error kinds are syntax, runtime, timeout, \
max_calls and stopped.";

/// `code.run`'s input schema, with the flags the WASM host lifts out of
/// `x-pdh`.
pub fn input_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "script": {
                "type": "string",
                "description": "JavaScript: the body of an async function; `return` the result",
            },
            "timeout_s": {
                "type": "number",
                "description": "Shorter deadline in seconds (at most the configured timeout_s)",
            },
        },
        "required": ["script"],
        "x-pdh": { "catalog": true },
    })
}

#[cfg(target_arch = "wasm32")]
mod plugin {
    wit_bindgen::generate!({
        path: "../../crates/pdh-wit/wit",
        world: "tool-plugin",
    });

    use exports::pdh::core::tool::{Guest, ToolCall, ToolResult, ToolSpec};
    use pdh::core::host;
    use serde_json::{Value, json};

    use crate::config::Config;
    use crate::engine::{self, Dispatch};
    use crate::outcome::{Kind, Outcome, ScriptError};

    struct CodeMode;

    fn dispatch() -> Dispatch {
        std::rc::Rc::new(|args: Value| {
            Box::pin(async move {
                host::call_service(
                    "tool-registry@1".into(),
                    "dispatch".into(),
                    args.to_string(),
                )
                .await
            })
        })
    }

    async fn run(call: ToolCall) -> ToolResult {
        let config =
            Config::from_json(&serde_json::from_str(&host::config()).unwrap_or(Value::Null));
        let input: Value = serde_json::from_str(&call.input).unwrap_or(Value::Null);
        let outcome = match input["script"].as_str() {
            Some(script) => {
                let timeout = config.timeout(input["timeout_s"].as_f64());
                engine::run(script, &call.call_id, &config, timeout, dispatch()).await
            }
            None => Outcome {
                result: Err(ScriptError::new(
                    Kind::Syntax,
                    "code.run needs a string `script`",
                )),
                logs: vec![],
                calls: vec![],
            },
        };
        let out = outcome.render(config.max_output_bytes).to_string();
        if outcome.ok() {
            ToolResult::Ok(out)
        } else {
            ToolResult::Error(out)
        }
    }

    impl Guest for CodeMode {
        fn specs() -> Vec<ToolSpec> {
            vec![ToolSpec {
                name: "code.run".into(),
                description: crate::DESCRIPTION.into(),
                input_schema: crate::input_schema().to_string(),
            }]
        }

        async fn invoke(
            call: ToolCall,
        ) -> (
            wit_bindgen::StreamReader<String>,
            wit_bindgen::FutureReader<ToolResult>,
        ) {
            let (out, out_rx) = wit_stream::new::<String>();
            let (result, result_rx) = wit_future::new::<ToolResult>(|| {
                ToolResult::Error(json!({ "ok": false, "error": { "kind": "runtime", "message": "cancelled", "line": null }, "logs": [], "truncated": false, "calls": [] }).to_string())
            });
            wit_bindgen::spawn_local(async move {
                drop(out);
                let r = if call.name == "code.run" {
                    run(call).await
                } else {
                    ToolResult::Error(format!("unknown tool {}", call.name))
                };
                let _ = result.write(r).await;
            });
            (out_rx, result_rx)
        }
    }

    export!(CodeMode);
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_spec_asks_for_the_catalog_and_needs_a_script() {
        let schema = super::input_schema();
        assert_eq!(schema["x-pdh"]["catalog"], true);
        assert_eq!(schema["required"], serde_json::json!(["script"]));
        for word in [
            "tools.",
            "Promise.all",
            "{status, message}",
            "max_calls",
            "stopped",
            "no Date",
        ] {
            assert!(super::DESCRIPTION.contains(word), "{word}");
        }
    }
}
