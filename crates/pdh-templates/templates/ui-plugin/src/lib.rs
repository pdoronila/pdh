//! {{name}}: a PDH UI panel (world `ui-plugin`). Counts finished tool calls
//! by status. State is rebuilt from the log: the host replays the session's
//! matching events into `on_event` when the plugin mounts.

wit_bindgen::generate!({
    path: "{{wit}}",
    world: "ui-plugin",
});

use std::cell::RefCell;
use std::collections::BTreeMap;

use exports::pdh::core::ui_contribution::Guest;
use serde_json::{Value, json};

thread_local! {
    static COUNTS: RefCell<BTreeMap<String, u64>> = RefCell::new(BTreeMap::new());
}

struct Plugin;

impl Guest for Plugin {
    fn views() -> Vec<String> {
        vec!["main".into()]
    }

    fn subscriptions() -> Vec<String> {
        vec!["tool.call.finished".into()]
    }

    fn on_event(event: String) -> bool {
        let e: Value = serde_json::from_str(&event).unwrap_or_default();
        let status = e["payload"]["status"].as_str().unwrap_or("?").to_owned();
        COUNTS.with(|c| *c.borrow_mut().entry(status).or_default() += 1);
        true
    }

    fn render(_view: String, _state: String) -> String {
        COUNTS.with(|c| {
            let stats: Vec<Value> = c
                .borrow()
                .iter()
                .map(|(k, v)| json!({ "type": "stat", "label": k, "value": v.to_string() }))
                .collect();
            json!({ "type": "panel", "title": "{{name}}", "children": stats }).to_string()
        })
    }

    fn command(name: String, _args: String) -> Result<String, String> {
        match name.as_str() {
            "reset" => {
                COUNTS.with(|c| c.borrow_mut().clear());
                Ok("{}".into())
            }
            other => Err(format!("unknown command {other}")),
        }
    }
}

export!(Plugin);
