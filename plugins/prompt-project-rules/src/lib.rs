//! The project's own rules (`AGENTS.md`, `CLAUDE.md`) as one optional prompt
//! section with the highest priority of the optional ones, so it is the last
//! to drop (ADR 0031 decision 9). Above `max_chars` (default 32,000, about
//! 8,000 tokens) it is cut with a marker, not dropped whole.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "prompt-plugin",
});

use exports::pdh::core::prompt_section::Guest;
use pdh::core::host;
use serde_json::{Value, json};

struct Rules;

/// About 8,000 tokens.
const MAX_CHARS: u64 = 32_000;

/// The section for `text` from `found`, cut at `max` characters.
fn section(found: &[String], text: &str, max: usize) -> Value {
    let mut text = text.to_owned();
    let total = text.chars().count();
    if total > max {
        text = text.chars().take(max).collect::<String>()
            + &format!(
                "\n\n[cut: the rules go on for {} more characters; read the file for the rest]",
                total - max
            );
    }
    json!({
        "id": "project-rules",
        "order": 900,
        "priority": 85,
        "optional": true,
        "text": format!("Project rules from {} (follow them):\n\n{text}", found.join(", ")),
    })
}

impl Guest for Rules {
    fn sections(_context: String) -> String {
        let config: Value = serde_json::from_str(&host::config()).unwrap_or_default();
        let files: Vec<String> = config["files"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_else(|| vec!["AGENTS.md".into(), "CLAUDE.md".into()]);
        let max = config["max_chars"].as_u64().unwrap_or(MAX_CHARS) as usize;
        let mut text = String::new();
        let mut found = Vec::new();
        for file in &files {
            let Ok(body) = std::fs::read_to_string(format!("/workspace/{file}")) else {
                continue;
            };
            found.push(file.clone());
            text.push_str(&format!("## {file}\n\n{}\n\n", body.trim()));
        }
        if text.is_empty() {
            return "[]".into();
        }
        json!([section(&found, &text, max)]).to_string()
    }
}

export!(Rules);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_outrank_other_optional_sections_and_cut_with_a_marker() {
        let s = section(&["CLAUDE.md".into()], "rule one\nrule two", 1_000);
        assert_eq!(s["priority"], 85);
        assert!(s["text"].as_str().unwrap_or_default().ends_with("rule two"));
        let long = "x".repeat(50);
        let cut = section(&["CLAUDE.md".into()], &long, 20);
        let text = cut["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("[cut: the rules go on for 30 more characters"),
            "{text}"
        );
    }
}
