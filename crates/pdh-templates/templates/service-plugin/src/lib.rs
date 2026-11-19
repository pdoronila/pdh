//! {{name}}: a PDH service (world `service-plugin`). Every method is
//! `call(method, args)` with JSON in and out; other plugins reach it with
//! `call-service("{{name}}@1", method, args)`. Keep state in the log (emit
//! events, read them back through a service such as `session-store@1`), not
//! in the instance: a reload or a cancelled call starts a fresh one.

wit_bindgen::generate!({
    path: "{{wit}}",
    world: "service-plugin",
});

use exports::pdh::core::service::Guest;
use pdh::core::host;
use serde_json::{Value, json};

struct Plugin;

impl Guest for Plugin {
    async fn call(method: String, args: String) -> Result<String, String> {
        let args: Value = serde_json::from_str(&args).unwrap_or_default();
        let config: Value = serde_json::from_str(&host::config()).unwrap_or_default();
        match method.as_str() {
            "greet" => {
                let greeting = config["greeting"].as_str().unwrap_or("hello");
                let name = args["name"].as_str().unwrap_or("world");
                Ok(json!({ "text": format!("{greeting}, {name}") }).to_string())
            }
            other => Err(format!("unknown method {other}")),
        }
    }
}

export!(Plugin);
