//! Building rg command lines and parsing their output.

use serde_json::{Value, json};

use crate::glue::quote;

fn path_arg(input: &Value) -> Result<String, String> {
    match input["path"].as_str().filter(|p| !p.is_empty()) {
        None => Ok(".".into()),
        Some(p) if p.starts_with('/') || p.split('/').any(|c| c == "..") => Err(format!(
            "{p}: use a path relative to the workspace, without `..`"
        )),
        Some(p) => Ok(quote(p)),
    }
}

fn cap(input: &Value, default: u64, most: u64) -> usize {
    input["max"].as_u64().unwrap_or(default).clamp(1, most) as usize
}

pub fn grep_cmd(input: &Value) -> Result<(String, usize), String> {
    let pattern = input["pattern"]
        .as_str()
        .filter(|p| !p.is_empty())
        .ok_or("search.grep needs `pattern`")?;
    let max = cap(input, 100, 500);
    let mut cmd = String::from("rg --json --max-columns 400 --max-columns-preview --max-count 50");
    if input["ignore_case"] == true {
        cmd.push_str(" -i");
    }
    if input["fixed"] == true {
        cmd.push_str(" -F");
    }
    if let Some(n) = input["context"].as_u64() {
        cmd.push_str(&format!(" -C {}", n.min(10)));
    }
    if let Some(g) = input["glob"].as_str().filter(|g| !g.is_empty()) {
        cmd.push_str(&format!(" -g {}", quote(g)));
    }
    cmd.push_str(&format!(" -e {} -- {}", quote(pattern), path_arg(input)?));
    Ok((cmd, max))
}

pub fn files_cmd(input: &Value) -> Result<(String, usize), String> {
    let max = cap(input, 200, 2000);
    let mut cmd = String::from("rg --files --sort path");
    if let Some(g) = input["glob"].as_str().filter(|g| !g.is_empty()) {
        cmd.push_str(&format!(" -g {}", quote(g)));
    }
    cmd.push_str(&format!(" -- {}", path_arg(input)?));
    Ok((cmd, max))
}

fn clean(p: &str) -> &str {
    p.strip_prefix("./").unwrap_or(p)
}

pub fn parse_grep(stdout: &str, max: usize, output_truncated: bool) -> Value {
    let mut matches = Vec::new();
    let mut total = 0usize;
    for line in stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = v["type"].as_str().unwrap_or_default();
        if kind != "match" && kind != "context" {
            continue;
        }
        let d = &v["data"];
        if kind == "match" {
            total += 1;
        }
        if matches.len() >= max {
            continue;
        }
        let mut m = json!({
            "path": clean(d["path"]["text"].as_str().unwrap_or_default()),
            "line": d["line_number"],
            "text": d["lines"]["text"].as_str().unwrap_or_default().trim_end_matches(['\n', '\r']),
        });
        if kind == "context" {
            m["context"] = Value::Bool(true);
        }
        matches.push(m);
    }
    let truncated =
        total > matches.iter().filter(|m| m["context"] != true).count() || output_truncated;
    json!({ "matches": matches, "total": total, "truncated": truncated })
}

pub fn parse_files(stdout: &str, max: usize, output_truncated: bool) -> Value {
    let all: Vec<&str> = stdout
        .lines()
        .filter(|l| !l.is_empty())
        .map(clean)
        .collect();
    let truncated = all.len() > max || output_truncated;
    json!({ "files": all.iter().take(max).collect::<Vec<_>>(), "total": all.len(), "truncated": truncated })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn commands_are_quoted_and_confined() {
        let (cmd, max) =
            grep_cmd(&json!({"pattern": "it's $(rm)", "glob": "*.rs", "ignore_case": true}))
                .unwrap();
        assert_eq!(max, 100);
        assert!(
            cmd.ends_with(r"-i -g '*.rs' -e 'it'\''s $(rm)' -- ."),
            "{cmd}"
        );
        assert!(grep_cmd(&json!({"pattern": "x", "path": "../etc"})).is_err());
        assert!(grep_cmd(&json!({})).is_err());
        let (cmd, max) = files_cmd(&json!({"glob": "**/*.toml", "max": 99999})).unwrap();
        assert_eq!(max, 2000);
        assert!(cmd.contains("-g '**/*.toml' -- ."));
    }

    #[test]
    fn grep_json_is_parsed_and_capped() {
        let out = [
            r#"{"type":"begin","data":{"path":{"text":"./a.rs"}}}"#,
            r#"{"type":"match","data":{"path":{"text":"./a.rs"},"lines":{"text":"fn a() {}\n"},"line_number":3}}"#,
            r#"{"type":"context","data":{"path":{"text":"./a.rs"},"lines":{"text":"}\n"},"line_number":4}}"#,
            r#"{"type":"match","data":{"path":{"text":"b.rs"},"lines":{"text":"fn b\n"},"line_number":9}}"#,
            r#"{"type":"summary","data":{}}"#,
        ]
        .join("\n");
        let v = parse_grep(&out, 100, false);
        assert_eq!(
            v["matches"][0],
            json!({"path": "a.rs", "line": 3, "text": "fn a() {}"})
        );
        assert_eq!(v["matches"][1]["context"], true);
        assert_eq!(v["truncated"], false);
        let v = parse_grep(&out, 1, false);
        assert_eq!(v["matches"].as_array().unwrap().len(), 1);
        assert_eq!(
            (v["total"].as_u64(), v["truncated"].as_bool()),
            (Some(2), Some(true))
        );
        let f = parse_files("./x\ny\nz\n", 2, false);
        assert_eq!(
            f,
            json!({"files": ["x", "y"], "total": 3, "truncated": true})
        );
    }
}
