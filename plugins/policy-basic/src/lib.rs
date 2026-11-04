//! Allow / deny / ask by tool name, from ordered glob rules in config:
//! `{"rules": [{"tool": "fs.*", "action": "allow"}], "default": "ask"}`.
//! The first matching rule wins; `*` matches any run of characters.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "policy-plugin",
});

use exports::pdh::core::policy::{Decision, Guest};
use pdh::core::host;
use pdh::core::types::ToolCall;
use serde_json::Value;

struct Policy;

fn glob_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let Some(mut rest) = text.strip_prefix(parts[0]) else {
        return false;
    };
    let Some((last, middle)) = parts[1..].split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(i) => rest = &rest[i + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

fn decision(action: &str, reason: String) -> Decision {
    match action {
        "allow" => Decision::Allow,
        "ask" => Decision::Ask(reason),
        _ => Decision::Deny(reason),
    }
}

impl Guest for Policy {
    async fn decide(call: ToolCall) -> Decision {
        let config: Value = serde_json::from_str(&host::config()).unwrap_or_default();
        for rule in config["rules"].as_array().into_iter().flatten() {
            let pattern = rule["tool"].as_str().unwrap_or_default();
            if glob_match(pattern, &call.name) {
                let action = rule["action"].as_str().unwrap_or("deny");
                let reason = rule["reason"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("rule {pattern} → {action}"));
                return decision(action, reason);
            }
        }
        let action = config["default"].as_str().unwrap_or("ask");
        decision(action, format!("default → {action}"))
    }
}

export!(Policy);
