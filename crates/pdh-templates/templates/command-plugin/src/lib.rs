//! {{name}}: composer commands (world `command-plugin`). Typing `/` in a
//! client lists `available()`; choosing one calls `run`, whose result the
//! client carries out: `{submit}` sends a message, `{insert}` fills the
//! composer, `{note}` shows markdown, `{action: {kind, ...}}` asks the client
//! to do something a person could (new, fork, rename, agent, model, ...).

wit_bindgen::generate!({
    path: "{{wit}}",
    world: "command-plugin",
});

use exports::pdh::core::commands::Guest;
use pdh::core::host;
use serde_json::{Value, json};

struct Plugin;

impl Guest for Plugin {
    async fn available() -> String {
        json!([{
            "name": "{{name}}",
            "aliases": [],
            "summary": "Say hello in the composer",
            "args": "[name]",
            "category": "examples"
        }])
        .to_string()
    }

    async fn run(name: String, args: String, _context: String) -> Result<String, String> {
        if name != "{{name}}" {
            return Err(format!("unknown command /{name}"));
        }
        let config: Value = serde_json::from_str(&host::config()).unwrap_or_default();
        let greeting = config["greeting"].as_str().unwrap_or("Hello");
        let who = if args.trim().is_empty() { "there" } else { args.trim() };
        Ok(json!({ "insert": format!("{greeting}, {who}!") }).to_string())
    }

    fn complete(_prefix: String, _query: String) -> String {
        "[]".to_owned()
    }
}

export!(Plugin);
