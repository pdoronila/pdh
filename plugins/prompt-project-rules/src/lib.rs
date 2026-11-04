//! The project's own rules (`AGENTS.md`, `CLAUDE.md`) as one optional,
//! low-priority prompt section, so an over-budget prompt drops it first.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "prompt-plugin",
});

use exports::pdh::core::prompt_section::Guest;
use pdh::core::host;
use serde_json::{Value, json};

struct Rules;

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
        let max = config["max_chars"].as_u64().unwrap_or(16_000) as usize;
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
        if text.chars().count() > max {
            text = text.chars().take(max).collect::<String>() + "\n[truncated]";
        }
        json!([{
            "id": "project-rules",
            "order": 900,
            "priority": 10,
            "optional": true,
            "text": format!("Project rules from {} (follow them):\n\n{text}", found.join(", ")),
        }])
        .to_string()
    }
}

export!(Rules);
