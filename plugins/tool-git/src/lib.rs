//! Git through `exec@1`:
//! `git.status`, `git.diff {staged?, path?, stat?}`, `git.log {n?, path?}`,
//! `git.branch {name?, create?}`, `git.commit {message, paths? | all?}` and
//! `git.push {remote?, branch?}`.
//!
//! `git.push` is guarded (`requires_approval`: a human always answers).
//! Force pushes, `reset --hard` and other history rewrites aren't offered,
//! and arguments that look like options are refused.

pub mod git;
pub mod glue;

#[cfg(target_arch = "wasm32")]
wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "tool-plugin",
});

#[cfg(target_arch = "wasm32")]
mod plugin {
    use serde_json::{Value, json};

    use crate::pdh::core::host;

    use crate::git;
    use crate::glue::guest::{Guest, ToolCall, ToolResult, ToolSpec, exec, respond, spec};

    struct Git;

    impl Guest for Git {
        fn specs() -> Vec<ToolSpec> {
            let s = |props: Value, required: &[&str]| json!({ "type": "object", "properties": props, "required": required });
            vec![
                spec(
                    "git.status",
                    "Current branch and changed files (porcelain).",
                    s(json!({}), &[]),
                ),
                spec(
                    "git.diff",
                    "Show the diff of the working tree (or the index with staged=true, or a summary with stat=true).",
                    s(
                        json!({ "staged": { "type": "boolean" }, "path": { "type": "string" }, "stat": { "type": "boolean" } }),
                        &[],
                    ),
                ),
                spec(
                    "git.log",
                    "Recent commits: hash, author, date, subject.",
                    s(
                        json!({ "n": { "type": "integer", "description": "default 10" }, "path": { "type": "string" } }),
                        &[],
                    ),
                ),
                spec(
                    "git.branch",
                    "Without name: list branches. With name: switch to it (create=true makes it from HEAD).",
                    s(
                        json!({ "name": { "type": "string" }, "create": { "type": "boolean" } }),
                        &[],
                    ),
                ),
                spec(
                    "git.commit",
                    "Stage paths (or every change with all=true) and commit with the message.",
                    s(
                        json!({ "message": { "type": "string" }, "paths": { "type": "array", "items": { "type": "string" } }, "all": { "type": "boolean" } }),
                        &["message"],
                    ),
                ),
                spec(
                    "git.push",
                    "Push a branch to a remote (no force). A human always approves pushes.",
                    {
                        let mut v = s(
                            json!({ "remote": { "type": "string", "description": "default origin" }, "branch": { "type": "string", "description": "default the current branch" } }),
                            &[],
                        );
                        v["x-pdh"] = json!({ "requires_approval": true });
                        v
                    },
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
                let cmd = git::command(&call.name, &input)?;
                let out = exec(&call.call_id, &cmd, 120, 1024 * 1024).await?;
                git::parse(&call.name, &out)
            })
        }
    }

    crate::export!(Git with_types_in crate);
}
