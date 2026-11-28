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

/// The most `fs.read` loads from disk before slicing.
const MAX_FILE: usize = 16 << 20;
/// Without `limit`, `fs.read` returns at most this many lines (ADR 0031).
const DEFAULT_LINES: usize = 2_000;
/// ... and at most this many bytes of content.
const MAX_BYTES: usize = 64 * 1024;
/// Longer lines are cut at this many characters.
const MAX_LINE: usize = 2_000;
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
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_FILE)]);
    let offset = input["offset"].as_u64().map_or(1, |n| (n as usize).max(1));
    let limit = input["limit"].as_u64().map(|n| n as usize);
    let mut out = slice(&text, offset, limit);
    out["path"] = relative(&path).into();
    if bytes.len() > MAX_FILE {
        out["file_truncated"] = true.into();
    }
    Ok(out)
}

/// Lines `offset..` (1-based) of `text`: `limit` of them, or without one at
/// most [`DEFAULT_LINES`]; never more than [`MAX_BYTES`] of content (a
/// `limit` the model asked for still stops there), each line cut at
/// [`MAX_LINE`] characters. Says `total_lines`, and when lines are left
/// after the slice, `truncated` and the `next_offset` to read them.
fn slice(text: &str, offset: usize, limit: Option<usize>) -> Value {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let want = limit.unwrap_or(DEFAULT_LINES).max(1);
    let start = offset.saturating_sub(1).min(total);
    let mut content = String::new();
    let mut cut_lines = 0usize;
    let mut end = start;
    for line in lines.iter().skip(start).take(want) {
        let line = match line.char_indices().nth(MAX_LINE) {
            Some((at, _)) => {
                cut_lines += 1;
                format!("{}… [line cut at {MAX_LINE} characters]", &line[..at])
            }
            None => (*line).to_owned(),
        };
        if !content.is_empty() && content.len() + line.len() + 1 > MAX_BYTES {
            break;
        }
        content.push_str(&line);
        content.push('\n');
        end += 1;
    }
    // Range fields only when they say something: a whole small file is
    // just its content and line count.
    let mut out = json!({ "content": content, "total_lines": total });
    let ranged = start > 0 || limit.is_some() || end < total;
    if ranged {
        out["offset"] = (start + 1).into();
        out["lines"] = (end - start).into();
    }
    if end < total {
        out["truncated"] = true.into();
        out["next_offset"] = (end + 1).into();
    }
    if cut_lines > 0 {
        out["long_lines_cut"] = cut_lines.into();
    }
    if offset > total && total > 0 {
        out["note"] = format!("offset {offset} is past the end ({total} lines)").into();
    }
    out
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
                "Read a text file from the workspace: up to 2,000 lines (64 KB) from `offset` \
                 (1-based line, default 1), or `limit` lines. The result has `total_lines`, and \
                 `next_offset` when there is more. Find the place with search.grep first and read \
                 that range rather than whole files.",
                path_schema(json!({
                    "offset": { "type": "integer", "description": "first line, 1-based" },
                    "limit": { "type": "integer", "description": "number of lines" }
                })),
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn numbered(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n")).collect()
    }

    #[test]
    fn a_small_file_comes_back_whole() {
        let v = slice("a\nb\n", 1, None);
        assert_eq!(v["content"], "a\nb\n");
        assert_eq!(v["total_lines"], 2);
        assert!(v.get("truncated").is_none());
        assert!(v.get("next_offset").is_none() && v.get("offset").is_none());
    }

    #[test]
    fn a_huge_file_stops_at_the_line_cap_with_a_next_offset() {
        let v = slice(&numbered(5_000), 1, None);
        assert_eq!(v["lines"], 2_000);
        assert_eq!(v["total_lines"], 5_000);
        assert_eq!(v["truncated"], true);
        assert_eq!(v["next_offset"], 2_001);
        assert!(v["content"].as_str().unwrap().ends_with("line 2000\n"));
        let next = slice(&numbered(5_000), 2_001, Some(3));
        assert_eq!(next["content"], "line 2001\nline 2002\nline 2003\n");
        assert_eq!(next["next_offset"], 2_004);
    }

    #[test]
    fn content_never_passes_the_byte_cap() {
        let wide: String = (0..4_000).map(|i| format!("{i:0>60}\n")).collect();
        let v = slice(&wide, 1, Some(4_000));
        let content = v["content"].as_str().unwrap();
        assert!(content.len() <= MAX_BYTES, "{}", content.len());
        assert_eq!(v["truncated"], true);
        assert_eq!(v["next_offset"], v["lines"].as_u64().unwrap() + 1);
    }

    #[test]
    fn an_offset_past_the_end_reads_nothing_and_says_so() {
        let v = slice(&numbered(10), 50, None);
        assert_eq!(v["content"], "");
        assert_eq!(v["lines"], 0);
        assert!(v.get("truncated").is_none());
        assert_eq!(v["note"], "offset 50 is past the end (10 lines)");
    }

    #[test]
    fn long_lines_are_cut() {
        let text = format!("short\n{}\n", "é".repeat(5_000));
        let v = slice(&text, 1, None);
        assert_eq!(v["long_lines_cut"], 1);
        let second = v["content"].as_str().unwrap().lines().nth(1).unwrap();
        assert!(second.starts_with(&"é".repeat(MAX_LINE)));
        assert!(second.ends_with("[line cut at 2000 characters]"));
    }
}
