//! Cargo command lines and output parsing.

use serde_json::{Value, json};

use crate::glue::quote;

const MAX_DIAGNOSTICS: usize = 50;

fn package(input: &Value) -> Result<String, String> {
    match input["package"].as_str().filter(|p| !p.is_empty()) {
        None => Ok(" --workspace".into()),
        Some(p) if p.starts_with('-') || p.contains(char::is_whitespace) => {
            Err(format!("bad package name {p:?}"))
        }
        Some(p) => Ok(format!(" -p {}", quote(p))),
    }
}

pub fn command(tool: &str, input: &Value) -> Result<String, String> {
    let pkg = package(input)?;
    let targets = if input["all_targets"] == false {
        ""
    } else {
        " --all-targets"
    };
    Ok(match tool {
        "cargo.check" => format!("cargo check --message-format=json{pkg}{targets}"),
        "cargo.clippy" => format!("cargo clippy --message-format=json{pkg}{targets}"),
        "cargo.test" => {
            // Build first with JSON diagnostics so a compile failure is
            // structured; then run the tests with libtest's plain output.
            let filter = input["filter"]
                .as_str()
                .filter(|f| !f.is_empty())
                .map(|f| format!(" -- {}", quote(f)))
                .unwrap_or_default();
            format!(
                "cargo test --no-run --message-format=json{pkg} && echo '@@pdh-tests@@' && cargo test{pkg} --no-fail-fast{filter}"
            )
        }
        other => return Err(format!("unknown tool {other}")),
    })
}

/// rustc's suggested fix, when it carries a replacement.
fn suggestion(msg: &Value) -> Option<String> {
    for child in msg["children"].as_array().into_iter().flatten() {
        for span in child["spans"].as_array().into_iter().flatten() {
            if let Some(rep) = span["suggested_replacement"].as_str() {
                let what = child["message"].as_str().unwrap_or("replace");
                return Some(format!(
                    "{what}: {}:{}:{} `{}` -> `{rep}`{}",
                    span["file_name"].as_str().unwrap_or_default(),
                    span["line_start"],
                    span["column_start"],
                    span["text"][0]["text"].as_str().map_or("", |t| {
                        let (s, e) = (
                            span["text"][0]["highlight_start"].as_u64().unwrap_or(1),
                            span["text"][0]["highlight_end"].as_u64().unwrap_or(1),
                        );
                        t.get(s.saturating_sub(1) as usize..e.saturating_sub(1) as usize)
                            .unwrap_or("")
                    }),
                    if span["suggestion_applicability"] == "MachineApplicable" {
                        " (machine-applicable)"
                    } else {
                        ""
                    },
                ));
            }
        }
        if child["level"] == "help"
            && child["spans"].as_array().is_none_or(Vec::is_empty)
            && let Some(m) = child["message"].as_str()
        {
            return Some(m.to_owned());
        }
    }
    None
}

/// Parses `--message-format=json` lines.
pub fn diagnostics(stdout: &str) -> (Vec<Value>, usize, usize) {
    let (mut list, mut errors, mut warnings) = (Vec::new(), 0, 0);
    let mut seen = std::collections::HashSet::new();
    for line in stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["reason"] != "compiler-message" {
            continue;
        }
        let m = &v["message"];
        let level = m["level"].as_str().unwrap_or_default();
        if level != "error" && level != "warning" {
            continue;
        }
        let Some(span) = m["spans"]
            .as_array()
            .and_then(|s| s.iter().find(|s| s["is_primary"] == true))
        else {
            continue; // "aborting due to …" summaries
        };
        let d = json!({
            "level": level,
            "code": m["code"]["code"],
            "file": span["file_name"],
            "line": span["line_start"],
            "col": span["column_start"],
            "message": m["message"],
            "label": span["label"],
            "suggestion": suggestion(m),
        });
        // Workspace-wide checks report a shared file once per target.
        if !seen.insert(d.to_string()) {
            continue;
        }
        if level == "error" {
            errors += 1
        } else {
            warnings += 1
        }
        if list.len() < MAX_DIAGNOSTICS {
            list.push(d);
        }
    }
    (list, errors, warnings)
}

fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

pub fn parse_messages(stdout: &str, stderr: &str, code: i64) -> Value {
    let (list, errors, warnings) = diagnostics(stdout);
    let mut out =
        json!({ "ok": code == 0, "errors": errors, "warnings": warnings, "diagnostics": list });
    if code != 0 && errors == 0 {
        // Failed without rustc errors (bad manifest, missing toolchain …).
        out["stderr"] = Value::String(tail(stderr, 30));
    }
    out
}

pub fn parse_test(stdout: &str, stderr: &str, code: i64) -> Value {
    let Some((build, run)) = stdout.split_once("@@pdh-tests@@") else {
        // The build failed.
        let mut v = parse_messages(stdout, stderr, code);
        v["ok"] = Value::Bool(false);
        v["stage"] = json!("build");
        return v;
    };
    let _ = build;
    let (mut passed, mut ignored) = (0u64, 0u64);
    let mut failed: Vec<(String, String)> = Vec::new();
    let mut lines = run.lines().peekable();
    while let Some(line) = lines.next() {
        if let Some(rest) = line.strip_prefix("test ") {
            if let Some((name, status)) = rest.rsplit_once(" ... ") {
                match status.trim() {
                    "ok" => passed += 1,
                    "ignored" => ignored += 1,
                    s if s.starts_with("FAILED") => {
                        failed.push((name.trim().to_owned(), String::new()))
                    }
                    _ => {}
                }
            }
        } else if let Some(name) = line
            .strip_prefix("---- ")
            .and_then(|l| l.strip_suffix(" stdout ----"))
        {
            let mut body = Vec::new();
            while let Some(next) = lines.peek() {
                if next.starts_with("---- ") || next.trim() == "failures:" {
                    break;
                }
                body.push(*next);
                lines.next();
            }
            let text = body.join("\n").trim().to_owned();
            if let Some(f) = failed.iter_mut().find(|f| f.0 == name) {
                f.1 = text;
            } else {
                failed.push((name.to_owned(), text));
            }
        }
    }
    let mut out = json!({
        "ok": code == 0 && failed.is_empty(),
        "passed": passed,
        "ignored": ignored,
        "failed": failed.iter().map(|(n, m)| json!({ "name": n, "message": m.chars().take(2000).collect::<String>() })).collect::<Vec<_>>(),
    });
    if code != 0 && failed.is_empty() {
        out["stderr"] = Value::String(tail(stderr, 30));
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn commands() {
        assert_eq!(
            command("cargo.check", &json!({})).unwrap(),
            "cargo check --message-format=json --workspace --all-targets"
        );
        assert_eq!(
            command(
                "cargo.clippy",
                &json!({"package": "a", "all_targets": false})
            )
            .unwrap(),
            "cargo clippy --message-format=json -p 'a'"
        );
        assert!(
            command("cargo.test", &json!({"filter": "x y"}))
                .unwrap()
                .ends_with("--no-fail-fast -- 'x y'")
        );
        assert!(command("cargo.check", &json!({"package": "--config=x"})).is_err());
    }

    #[test]
    fn rustc_json_becomes_diagnostics() {
        let msg = json!({"reason": "compiler-message", "message": {
            "level": "error", "message": "mismatched types", "code": {"code": "E0308"},
            "spans": [{"is_primary": true, "file_name": "src/lib.rs", "line_start": 3, "column_start": 5, "label": "expected `i32`, found `&str`"}],
            "children": [{"level": "help", "message": "try using a conversion method", "spans": [{
                "file_name": "src/lib.rs", "line_start": 3, "column_start": 5, "suggested_replacement": "x.parse().unwrap()",
                "suggestion_applicability": "MaybeIncorrect",
                "text": [{"text": "    x", "highlight_start": 5, "highlight_end": 6}]}]}]}});
        let summary = json!({"reason": "compiler-message", "message": {"level": "error", "message": "aborting", "spans": [], "children": []}});
        let out = format!(
            "{msg}\n{msg}\n{summary}\n{{\"reason\":\"build-finished\",\"success\":false}}\n"
        );
        let v = parse_messages(&out, "", 101);
        assert_eq!(v["errors"], 1, "deduplicated, summary skipped");
        let d = &v["diagnostics"][0];
        assert_eq!(
            (d["file"].as_str(), d["line"].as_u64(), d["code"].as_str()),
            (Some("src/lib.rs"), Some(3), Some("E0308"))
        );
        assert_eq!(
            d["suggestion"],
            "try using a conversion method: src/lib.rs:3:5 `x` -> `x.parse().unwrap()`"
        );
        assert!(v.get("stderr").is_none());
        let v = parse_messages("", "error: could not find `Cargo.toml`", 101);
        assert_eq!(v["stderr"], "error: could not find `Cargo.toml`");
    }

    #[test]
    fn libtest_output_becomes_results() {
        let run = "noise\n@@pdh-tests@@\nrunning 3 tests\ntest a::works ... ok\ntest a::slow ... ignored\ntest b::adds ... FAILED\n\nfailures:\n\n---- b::adds stdout ----\n\nthread 'b::adds' panicked at src/lib.rs:9:5:\nassertion `left == right` failed\n  left: 1\n right: 2\n\nfailures:\n    b::adds\n\ntest result: FAILED. 1 passed; 1 failed\n";
        let v = parse_test(run, "", 101);
        assert_eq!(
            (
                v["passed"].as_u64(),
                v["ignored"].as_u64(),
                v["ok"].as_bool()
            ),
            (Some(1), Some(1), Some(false))
        );
        assert_eq!(v["failed"][0]["name"], "b::adds");
        assert!(
            v["failed"][0]["message"]
                .as_str()
                .unwrap()
                .contains("left: 1")
        );
        let v = parse_test("{}", "error: linking failed", 101);
        assert_eq!(v["stage"], "build");
    }
}
