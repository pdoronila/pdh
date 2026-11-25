//! A reviewer's verdict (ADR 0026, and codemax's review, ADR 0029): the
//! last fenced JSON block of an answer that says `approve`, `changes` or
//! `block`, with its findings. Shared by the daemon and the codemax guard
//! (a WASM plugin), so both read a review the same way.

use serde_json::{Value, json};

/// A review's verdict: the last fenced JSON block in the reviewer's answer
/// with a `verdict` of `approve`, `changes` or `block`.
pub fn verdict(text: &str) -> Option<Value> {
    let mut found = None;
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let body_start = after.find('\n').map_or(0, |n| n + 1);
        let Some(end) = after[body_start..].find("```") else {
            break;
        };
        let body = &after[body_start..body_start + end];
        if let Ok(v) = serde_json::from_str::<Value>(body.trim())
            && matches!(v["verdict"].as_str(), Some("approve" | "changes" | "block"))
        {
            found = Some(v);
        }
        rest = &after[body_start + end + 3..];
    }
    found.map(|mut v| {
        if !v["findings"].is_array() {
            v["findings"] = json!([]);
        }
        v
    })
}

/// A short line for a blocked review: its first findings.
pub fn findings_line(review: &Value, max: usize) -> String {
    let list: Vec<String> = review["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .take(max)
        .map(|f| {
            let at = match (f["file"].as_str(), f["line"].as_u64()) {
                (Some(file), Some(line)) => format!("{file}:{line}: "),
                (Some(file), None) => format!("{file}: "),
                _ => String::new(),
            };
            format!("{at}{}", f["text"].as_str().unwrap_or_default())
        })
        .collect();
    list.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdicts_come_from_the_last_json_block() {
        let text = "Looks fine.\n```json\n{\"verdict\":\"changes\"}\n```\nOn second look:\n```json\n{\"verdict\":\"block\",\"findings\":[{\"file\":\"a.rs\",\"line\":3,\"text\":\"unwrap in lib\"}]}\n```\n";
        let v = verdict(text).unwrap();
        assert_eq!(v["verdict"], "block");
        assert_eq!(findings_line(&v, 3), "a.rs:3: unwrap in lib");
        assert_eq!(
            verdict("```\n{\"verdict\":\"approve\"}\n```").unwrap()["findings"],
            json!([])
        );
        assert!(verdict("no block here").is_none());
        assert!(verdict("```json\n{\"verdict\":\"maybe\"}\n```").is_none());
    }
}
