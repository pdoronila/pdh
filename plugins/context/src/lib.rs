//! What the next model request carries (ADR 0035): a `ui-plugin` that folds
//! the prompt sections (`context.injected`), the tool specs
//! (`model.request`), the last input size (`model.response`), the
//! compactor's limit (`context.limit`), trims and compactions, and the
//! Claude plan's windows (`model.plan_limits`).
//!
//! Two views: `context` for the side panel (parts, sections, skills,
//! limits, plan windows) and `meter` for the prompt area, one `gauge` that
//! the GUI draws as a ring.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "ui-plugin",
});

pub mod fold;

use std::cell::RefCell;

use exports::pdh::core::ui_contribution::Guest;
use serde_json::Value;

thread_local! {
    static FOLD: RefCell<fold::Fold> = RefCell::new(fold::Fold::default());
}

struct Context;

impl Guest for Context {
    fn views() -> Vec<String> {
        vec!["context".into(), "meter".into()]
    }

    fn subscriptions() -> Vec<String> {
        [
            "context.*",
            "prompt.section.dropped",
            "model.request",
            "model.response",
            "model.plan_limits",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    fn on_event(event: String) -> bool {
        let Ok(e) = serde_json::from_str::<Value>(&event) else {
            return false;
        };
        FOLD.with(|f| f.borrow_mut().apply(&e))
    }

    fn render(view: String, _state: String) -> String {
        FOLD.with(|f| {
            let f = f.borrow();
            match view.as_str() {
                "meter" => fold::meter(&f),
                _ => fold::view(&f),
            }
        })
        .to_string()
    }

    fn command(name: String, _args: String) -> Result<String, String> {
        Err(format!("unknown command {name}"))
    }
}

export!(Context);
