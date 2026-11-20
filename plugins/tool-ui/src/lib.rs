//! `ui.screenshot {worktree?, session?, size?, wait_s?}`: builds `pdh-gui`
//! in the worktree (default the workspace), opens it with `--preview` on the running daemon (it writes no
//! gui.json and sends no notifications), captures its window and returns it
//! as an image the model sees (`{..., images: [{media_type, data}]}`).
//! By default it shows the calling session. macOS only.

pub mod glue;

use serde_json::{Value, json};

/// The shell command for an input, and the session it shows.
pub fn command(
    input: &Value,
    own_session: Option<&str>,
) -> Result<(String, Option<String>), String> {
    let size = input["size"].as_str().unwrap_or("1280x820");
    let ok = size
        .split_once('x')
        .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
        .is_some_and(|(w, h)| (400..=3000).contains(&w) && (300..=2000).contains(&h));
    if !ok {
        return Err(format!(
            "size {size:?}: expected WIDTHxHEIGHT between 400x300 and 3000x2000"
        ));
    }
    let wait = input["wait_s"].as_u64().unwrap_or(4).clamp(1, 30);
    let session = input["session"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or(own_session)
        .map(str::to_owned);
    if let Some(s) = &session
        && !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("session {s:?} is not a session id"));
    }
    let checkout = match input["worktree"]
        .as_str()
        .map(str::trim)
        .filter(|w| !w.is_empty())
    {
        None => ".".to_owned(),
        Some(w) if w.starts_with('/') && !w.split('/').any(|c| c == "..") => w.to_owned(),
        Some(w) => {
            return Err(format!(
                "worktree {w:?}: give the absolute path agent.run returned"
            ));
        }
    };
    let mut cmd = format!(
        "sh -c {} ui.screenshot {} {} {wait}",
        glue::quote(include_str!("shot.sh")),
        glue::quote(&checkout),
        glue::quote(size)
    );
    if let Some(s) = &session {
        cmd.push(' ');
        cmd.push_str(&glue::quote(s));
    }
    Ok((cmd, session))
}

/// The tool output for the script's stdout (base64 JPEG).
pub fn output(stdout: &str, size: &str, session: Option<&str>) -> Result<Value, String> {
    let data: String = stdout.split_whitespace().collect();
    if data.is_empty() {
        return Err("the capture produced no image".into());
    }
    Ok(json!({
        "window": "pdh-gui --preview",
        "size": size,
        "session": session,
        "images": [{ "media_type": "image/jpeg", "data": data }],
    }))
}

#[cfg(target_arch = "wasm32")]
wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "tool-plugin",
});

#[cfg(target_arch = "wasm32")]
mod plugin {
    use serde_json::{Value, json};

    use crate::glue::guest::{Guest, ToolCall, ToolResult, ToolSpec, exec, respond, spec};
    use crate::pdh::core::host;

    struct Ui;

    impl Guest for Ui {
        fn specs() -> Vec<ToolSpec> {
            vec![spec(
                "ui.screenshot",
                "Build pdh-gui in a PDH checkout (a worktree, default this workspace) and return a screenshot of it showing a session (default: this one). Use it to check how a GUI change looks; it does not change any session.",
                json!({ "type": "object", "properties": {
                    "worktree": { "type": "string", "description": "absolute path of the checkout to build, e.g. the workspace agent.run returned; default this workspace" },
                    "session": { "type": "string", "description": "session id to show; default the current session" },
                    "size": { "type": "string", "description": "window WIDTHxHEIGHT in points, default 1280x820" },
                    "wait_s": { "type": "integer", "description": "seconds to let the window load before the capture, default 4" } } }),
            )]
        }

        async fn invoke(
            call: ToolCall,
        ) -> (
            wit_bindgen::StreamReader<String>,
            wit_bindgen::FutureReader<ToolResult>,
        ) {
            respond(async move {
                let input: Value = serde_json::from_str(&call.input).unwrap_or_default();
                let info: Value = serde_json::from_str(&host::session_info()).unwrap_or_default();
                let (cmd, session) = crate::command(&input, info["session"].as_str())?;
                let out = exec(&call.call_id, &cmd, 900, 16 * 1024 * 1024).await?;
                if out["exit_code"].as_i64() != Some(0) {
                    let stderr = out["stderr"].as_str().unwrap_or_default();
                    let tail: Vec<&str> = stderr.lines().rev().take(40).collect();
                    return Err(tail.into_iter().rev().collect::<Vec<_>>().join("\n"));
                }
                crate::output(
                    out["stdout"].as_str().unwrap_or_default(),
                    input["size"].as_str().unwrap_or("1280x820"),
                    session.as_deref(),
                )
            })
        }
    }

    crate::export!(Ui with_types_in crate);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn commands_quote_their_arguments_and_default_to_this_session() {
        let (cmd, s) = command(&json!({}), Some("01abc")).unwrap();
        assert!(cmd.ends_with("'.' '1280x820' 4 '01abc'"), "{cmd}");
        assert_eq!(s.as_deref(), Some("01abc"));
        let (cmd, _) = command(&json!({ "size": "800x600", "wait_s": 99 }), None).unwrap();
        assert!(cmd.ends_with("'800x600' 30"), "{cmd}");
        assert!(command(&json!({ "size": "huge" }), None).is_err());
        assert!(command(&json!({ "session": "x; rm -rf ~" }), None).is_err());
        let (cmd, _) = command(&json!({ "worktree": "/h/.pdh/worktrees/ab12" }), None).unwrap();
        assert!(
            cmd.contains("ui.screenshot '/h/.pdh/worktrees/ab12' '1280x820'"),
            "{cmd}"
        );
        assert!(command(&json!({ "worktree": "rel/path" }), None).is_err());
        assert!(command(&json!({ "worktree": "/a/../b" }), None).is_err());
    }

    #[test]
    fn output_carries_the_image_for_the_model() {
        let v = output("/9j/4AAQ\nSkZJRg==\n", "800x600", Some("s")).unwrap();
        assert_eq!(v["images"][0]["data"], "/9j/4AAQSkZJRg==");
        assert_eq!(v["images"][0]["media_type"], "image/jpeg");
        assert!(output("  \n", "800x600", None).is_err());
    }
}
