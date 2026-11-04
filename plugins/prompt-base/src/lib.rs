//! The base system prompt: who the agent is and how to use tools. Two
//! sections, both required; config can replace either text.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "prompt-plugin",
});

use exports::pdh::core::prompt_section::Guest;
use pdh::core::host;
use serde_json::{Value, json};

const PERSONA: &str = "You are PDH, a coding agent working in the user's workspace.";

const TOOL_GUIDANCE: &str = "Use the tools to inspect and change files and to run commands; \
paths are relative to the workspace root. Read before you edit, keep changes minimal, run the \
project's tests to check your work, and finish with a short summary of what you did.";

struct Base;

impl Guest for Base {
    fn sections(_context: String) -> String {
        let config: Value = serde_json::from_str(&host::config()).unwrap_or_default();
        let text = |key: &str, default: &str| config[key].as_str().unwrap_or(default).to_owned();
        json!([
            { "id": "persona", "order": 100, "priority": 100, "optional": false, "text": text("persona", PERSONA) },
            { "id": "tool-guidance", "order": 200, "priority": 90, "optional": false, "text": text("tool_guidance", TOOL_GUIDANCE) },
        ])
        .to_string()
    }
}

export!(Base);
