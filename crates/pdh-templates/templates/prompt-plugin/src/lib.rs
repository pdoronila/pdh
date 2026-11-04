//! {{name}}: a PDH prompt section (world `prompt-plugin`). The
//! prompt-assembler orders sections by `order`, and when over its token
//! budget drops `optional` ones with the lowest `priority` first.

wit_bindgen::generate!({
    path: "{{wit}}",
    world: "prompt-plugin",
});

use exports::pdh::core::prompt_section::Guest;
use pdh::core::host;
use serde_json::{Value, json};

struct Plugin;

impl Guest for Plugin {
    fn sections(_context: String) -> String {
        let config: Value = serde_json::from_str(&host::config()).unwrap_or_default();
        let text = config["text"]
            .as_str()
            .unwrap_or("Describe what this section tells the model.")
            .to_owned();
        json!([{ "id": "{{name}}", "order": 500, "priority": 50, "optional": true, "text": text }]).to_string()
    }
}

export!(Plugin);
