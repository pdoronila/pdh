//! The session's trajectory (docs/adr/0017): a `ui-plugin` in the `main`
//! region that folds the session's events into a timeline (input, model and
//! tool lanes) above one row per step: SYSTEM, USER, CONTEXT, ASSISTANT,
//! TOOL, SUBAGENT and ERROR, with turn markers. Toolbar chips filter the
//! rows (`filter {show}`) and hide context rows (`collapse_context`).
//! The fold lives in `fold`, plain Rust tested on the host.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "ui-plugin",
});

mod fold;

use std::cell::RefCell;

use exports::pdh::core::ui_contribution::Guest;
use serde_json::Value;

thread_local! {
    static STATE: RefCell<fold::Fold> = RefCell::new(fold::Fold::default());
}

struct Trajectory;

impl Guest for Trajectory {
    fn views() -> Vec<String> {
        vec!["trajectory".into()]
    }

    fn subscriptions() -> Vec<String> {
        fold::TOPICS.iter().map(|t| (*t).to_owned()).collect()
    }

    fn on_event(event: String) -> bool {
        let Ok(e) = serde_json::from_str::<Value>(&event) else {
            return false;
        };
        STATE.with(|s| s.borrow_mut().apply(&e))
    }

    fn render(_view: String, _state: String) -> String {
        STATE.with(|s| s.borrow().render().to_string())
    }

    fn command(name: String, args: String) -> Result<String, String> {
        let args = serde_json::from_str::<Value>(&args).unwrap_or(Value::Null);
        STATE.with(|s| s.borrow_mut().command(&name, &args))?;
        Ok("{}".into())
    }
}

export!(Trajectory);
