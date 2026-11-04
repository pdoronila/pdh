//! {{name}}: a PDH policy (world `policy-plugin`). Allows tools whose name
//! starts with an allowed prefix, asks for everything else.

wit_bindgen::generate!({
    path: "{{wit}}",
    world: "policy-plugin",
});

use exports::pdh::core::policy::{Decision, Guest};
use pdh::core::types::ToolCall;

struct Plugin;

impl Guest for Plugin {
    async fn decide(call: ToolCall) -> Decision {
        if call.name.starts_with("fs.") {
            Decision::Allow
        } else {
            Decision::Ask(format!("{} is not on the allow list", call.name))
        }
    }
}

export!(Plugin);
