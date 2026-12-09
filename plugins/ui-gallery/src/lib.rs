//! The view-tree gallery (ADR 0042, decision 8): a `ui-plugin` whose one
//! view draws every node and attribute, from `fixtures/views/gallery.json`
//! (the same tree the clients' gallery tests draw). Its commands record
//! what they were sent, shown at the top, so a click can be seen to work.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "ui-plugin",
});

use std::cell::RefCell;

use exports::pdh::core::ui_contribution::Guest;
use serde_json::{Value, json};

const GALLERY: &str = include_str!("../../../fixtures/views/gallery.json");

thread_local! {
    static LAST: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The gallery tree, with the last command received over it.
pub fn tree(last: Option<&str>) -> Value {
    let mut tree = serde_json::from_str::<Value>(GALLERY)
        .map(|v| v["tree"].clone())
        .unwrap_or(Value::Null);
    if let Some(children) = tree["children"].as_array_mut() {
        children.insert(
            0,
            json!({ "type": "stat", "id": "last", "label": "Last action",
                    "value": last.unwrap_or("none yet") }),
        );
    }
    tree
}

struct Gallery;

impl Guest for Gallery {
    fn views() -> Vec<String> {
        vec!["gallery".into()]
    }

    fn subscriptions() -> Vec<String> {
        Vec::new()
    }

    fn on_event(_event: String) -> bool {
        false
    }

    fn render(_view: String, _state: String) -> String {
        LAST.with(|l| tree(l.borrow().as_deref())).to_string()
    }

    fn command(name: String, args: String) -> Result<String, String> {
        let args = serde_json::from_str::<Value>(&args).unwrap_or(Value::Null);
        LAST.with(|l| *l.borrow_mut() = Some(format!("{name} {args}")));
        Ok("{}".into())
    }
}

export!(Gallery);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gallery_parses_and_shows_the_last_action() {
        let t = tree(Some("echo {}"));
        assert_eq!(t["type"], "panel");
        assert_eq!(t["children"][0]["value"], "echo {}");
        assert!(t["children"].as_array().is_some_and(|c| c.len() > 10));
    }
}
