//! Workspace file tools: `fs.read`, `fs.write`, `fs.list`, `fs.search`.
//! Paths are relative to the workspace, which the host preopens at
//! `/workspace`; nothing outside it is reachable.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "tool-plugin",
});

use exports::pdh::core::tool::{Guest, ToolCall, ToolResult, ToolSpec};
use pdh::core::host;
use serde_json::{Value, json};

const MAX_READ: usize = 256 * 1024;
const MAX_HITS: usize = 100;
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules"];

struct Fs;

fn spec(name: &str, description: &str, schema: Value) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        input_schema: schema.to_string(),
    }
}

fn path_schema(extra: Value) -> Value {
    let mut props =
        json!({ "path": { "type": "string", "description": "Relative to the workspace root" } });
    if let (Some(p), Some(e)) = (props.as_object_mut(), extra.as_object()) {
        p.extend(e.clone());
    }
    json!({ "type": "object", "properties": props })
}

/// Maps a workspace-relative path to the guest path, refusing escapes.
fn resolve(path: &str) -> Result<String, String> {
    let path = path.trim_start_matches("./").trim_start_matches('/');
    if path.split('/').any(|seg| seg == "..") {
        return Err(format!("{path}: paths may not contain `..`"));
    }
    Ok(if path.is_empty() || path == "." {
        "/workspace".into()
    } else {
        format!("/workspace/{path}")
    })
}

fn relative(full: &str) -> &str {
    full.strip_prefix("/workspace/").unwrap_or(full)
}

fn read(input: &Value) -> Result<Value, String> {
    let path = resolve(input["path"].as_str().ok_or("fs.read needs `path`")?)?;
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", relative(&path)))?;
    let truncated = bytes.len() > MAX_READ;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_READ)]).into_owned();
    Ok(json!({ "path": relative(&path), "content": text, "truncated": truncated }))
}

fn write(input: &Value) -> Result<Value, String> {
    let path = resolve(input["path"].as_str().ok_or("fs.write needs `path`")?)?;
    let content = input["content"]
        .as_str()
        .ok_or("fs.write needs `content`")?;
    let overwrite =
        serde_json::from_str::<Value>(&host::config()).unwrap_or_default()["overwrite"] != false;
    if !overwrite && std::path::Path::new(&path).exists() {
        return Err(format!(
            "{} exists; change it with edit.replace or edit.patch (fs.write only creates new files here)",
            relative(&path)
        ));
    }
    if let Some(parent) = std::path::Path::new(&path).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, content).map_err(|e| format!("{}: {e}", relative(&path)))?;
    Ok(json!({ "path": relative(&path), "bytes": content.len() }))
}

fn list(input: &Value) -> Result<Value, String> {
    let path = resolve(input["path"].as_str().unwrap_or("."))?;
    let mut entries: Vec<Value> = std::fs::read_dir(&path)
        .map_err(|e| format!("{}: {e}", relative(&path)))?
        .filter_map(Result::ok)
        .map(|e| {
            let dir = e.file_type().is_ok_and(|t| t.is_dir());
            json!({ "name": e.file_name().to_string_lossy(), "dir": dir })
        })
        .collect();
    entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(json!({ "path": relative(&path), "entries": entries }))
}

fn search(input: &Value) -> Result<Value, String> {
    let query = input["query"].as_str().ok_or("fs.search needs `query`")?;
    let root = resolve(input["path"].as_str().unwrap_or("."))?;
    let max = input["max"]
        .as_u64()
        .map_or(MAX_HITS, |m| (m as usize).min(MAX_HITS));
    let mut hits = Vec::new();
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries.into_iter().rev() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let full = format!("{dir}/{name}");
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                if !SKIP_DIRS.contains(&name.as_str()) {
                    stack.push(full);
                }
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&full) else {
                continue;
            };
            for (n, line) in text.lines().enumerate() {
                if line.contains(query) {
                    hits.push(json!({ "path": relative(&full), "line": n + 1, "text": line }));
                    if hits.len() >= max {
                        return Ok(json!({ "hits": hits, "truncated": true }));
                    }
                }
            }
        }
    }
    Ok(json!({ "hits": hits, "truncated": false }))
}

impl Guest for Fs {
    fn specs() -> Vec<ToolSpec> {
        vec![
            spec(
                "fs.read",
                "Read a text file from the workspace.",
                path_schema(json!({})),
            ),
            spec(
                "fs.write",
                "Create or overwrite a file in the workspace with `content`.",
                path_schema(json!({ "content": { "type": "string" } })),
            ),
            spec(
                "fs.list",
                "List a workspace directory.",
                path_schema(json!({})),
            ),
            spec(
                "fs.search",
                "Find lines containing `query` under `path` (default: the whole workspace).",
                path_schema(json!({ "query": { "type": "string" }, "max": { "type": "integer" } })),
            ),
        ]
    }

    async fn invoke(
        call: ToolCall,
    ) -> (
        wit_bindgen::StreamReader<String>,
        wit_bindgen::FutureReader<ToolResult>,
    ) {
        let mut input: Value = serde_json::from_str(&call.input).unwrap_or(Value::Null);
        let outcome = match pdh_guest::paths::localize(
            &mut input,
            pdh_guest::paths::workspace(&host::session_info()).as_deref(),
        )
        .and(Ok(call.name.as_str()))
        {
            Err(e) => Err(e),
            Ok(name) => match name {
                "fs.read" => read(&input),
                "fs.write" => write(&input),
                "fs.list" => list(&input),
                "fs.search" => search(&input),
                other => Err(format!("unknown tool {other}")),
            },
        };
        let result = match outcome {
            Ok(value) => ToolResult::Ok(value.to_string()),
            Err(message) => ToolResult::Error(message),
        };
        let (output, output_rx) = wit_stream::new::<String>();
        drop(output);
        let (tx, rx) = wit_future::new::<ToolResult>(|| ToolResult::Error("cancelled".into()));
        wit_bindgen::spawn_local(async move {
            let _ = tx.write(result).await;
        });
        (output_rx, rx)
    }
}

export!(Fs);
