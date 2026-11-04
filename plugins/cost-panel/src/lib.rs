//! Tokens and spend for the session, per model, plus web search credits per
//! provider: a `ui-plugin` that folds `model.response` and `web.credits`
//! events and renders a panel. Prices come from config
//! (`prices = { "<model>" = { input_per_mtok, output_per_mtok,
//! cached_per_mtok } }`) until a model catalog exists; models without a
//! price show tokens and "price unknown".

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "ui-plugin",
});

use std::cell::RefCell;
use std::collections::BTreeMap;

use exports::pdh::core::ui_contribution::Guest;
use pdh::core::host;
use serde_json::{Value, json};

#[derive(Default, Clone)]
struct Totals {
    calls: u64,
    input: u64,
    output: u64,
    cached: u64,
}

/// Web search usage per provider (`web.credits`).
#[derive(Default, Clone)]
struct Search {
    searches: u64,
    credits: f64,
    dollars: f64,
}

#[derive(Default)]
struct State {
    models: BTreeMap<String, Totals>,
    search: BTreeMap<String, Search>,
    turns: u64,
    /// Totals before the last `reset` (shown as "since reset").
    hidden: BTreeMap<String, Totals>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

struct Panel;

fn config() -> Value {
    serde_json::from_str(&host::config()).unwrap_or(Value::Null)
}

/// Spend in dollars, if the model has a price.
fn cost(prices: &Value, model: &str, t: &Totals) -> Option<f64> {
    let p = prices.get(model)?;
    let rate = |k: &str| p.get(k).and_then(Value::as_f64).unwrap_or(0.0) / 1_000_000.0;
    // Cached input is billed at the cached rate (or not at all if unset).
    let uncached = t.input.saturating_sub(t.cached) as f64;
    Some(
        uncached * rate("input_per_mtok")
            + t.cached as f64 * rate("cached_per_mtok")
            + t.output as f64 * rate("output_per_mtok"),
    )
}

fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1_000.0),
        _ => format!("{:.2}M", n as f64 / 1_000_000.0),
    }
}

fn money(currency: &str, v: f64) -> String {
    if v < 0.01 && v > 0.0 {
        format!("{currency}{v:.4}")
    } else {
        format!("{currency}{v:.2}")
    }
}

impl Guest for Panel {
    fn views() -> Vec<String> {
        vec!["cost".into()]
    }

    fn subscriptions() -> Vec<String> {
        vec![
            "model.response".into(),
            "session.turn.finished".into(),
            "web.credits".into(),
        ]
    }

    fn on_event(event: String) -> bool {
        let Ok(e) = serde_json::from_str::<Value>(&event) else {
            return false;
        };
        let p = &e["payload"];
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            match e["topic"].as_str() {
                Some("model.response") => {
                    let model = p["model"]
                        .as_str()
                        .filter(|m| !m.is_empty())
                        .unwrap_or("unknown")
                        .to_owned();
                    let u = &p["usage"];
                    let t = s.models.entry(model).or_default();
                    t.calls += 1;
                    t.input += u["input_tokens"].as_u64().unwrap_or(0);
                    t.output += u["output_tokens"].as_u64().unwrap_or(0);
                    t.cached += u["cached_tokens"].as_u64().unwrap_or(0);
                    true
                }
                Some("session.turn.finished") => {
                    s.turns += 1;
                    true
                }
                Some("web.credits") => {
                    let provider = p["provider"].as_str().unwrap_or("unknown").to_owned();
                    let w = s.search.entry(provider).or_default();
                    w.searches += 1;
                    w.credits += p["credits"].as_f64().unwrap_or(0.0);
                    w.dollars += p["cost_dollars"].as_f64().unwrap_or(0.0);
                    true
                }
                _ => false,
            }
        })
    }

    fn render(_view: String, _state: String) -> String {
        let cfg = config();
        let prices = cfg.get("prices").cloned().unwrap_or(json!({}));
        let currency = cfg["currency"].as_str().unwrap_or("$").to_owned();
        STATE.with(|s| {
            let s = s.borrow();
            let mut total = Totals::default();
            let mut spend = 0.0;
            let mut unpriced = false;
            let mut rows = Vec::new();
            for (model, t) in &s.models {
                total.calls += t.calls;
                total.input += t.input;
                total.output += t.output;
                total.cached += t.cached;
                let c = cost(&prices, model, t);
                match c {
                    Some(c) => spend += c,
                    None => unpriced = true,
                }
                rows.push(json!([
                    model,
                    t.calls.to_string(),
                    tokens(t.input),
                    tokens(t.cached),
                    tokens(t.output),
                    c.map(|c| money(&currency, c)).unwrap_or_else(|| "price unknown".into()),
                ]));
            }
            let spend_text = if s.models.is_empty() {
                money(&currency, 0.0)
            } else if unpriced {
                format!("{}+", money(&currency, spend))
            } else {
                money(&currency, spend)
            };
            let mut children = vec![
                json!({ "type": "stat", "label": "Spend", "value": spend_text }),
                json!({ "type": "stat", "label": "Tokens in", "value": tokens(total.input) }),
                json!({ "type": "stat", "label": "Tokens out", "value": tokens(total.output) }),
                json!({ "type": "stat", "label": "Model calls", "value": total.calls.to_string() }),
                json!({ "type": "stat", "label": "Turns", "value": s.turns.to_string() }),
            ];
            if rows.is_empty() {
                children.push(json!({ "type": "text", "text": "No model calls yet." }));
            } else {
                children.push(json!({
                    "type": "table",
                    "columns": ["model", "calls", "in", "cached", "out", "spend"],
                    "rows": rows,
                }));
            }
            if !s.search.is_empty() {
                let credits: f64 = s.search.values().map(|w| w.credits).sum();
                children.push(json!({ "type": "stat", "label": "Search credits", "value": format!("{credits}") }));
                children.push(json!({
                    "type": "table",
                    "columns": ["search provider", "searches", "credits", "spend"],
                    "rows": s.search.iter().map(|(p, w)| json!([
                        p,
                        w.searches.to_string(),
                        format!("{}", w.credits),
                        if w.dollars > 0.0 { money(&currency, w.dollars) } else { "-".into() },
                    ])).collect::<Vec<_>>(),
                }));
            }
            if unpriced {
                children.push(json!({
                    "type": "markdown",
                    "text": "Some models have no price; add them under `prices` in the cost-panel config.",
                }));
            }
            if !s.hidden.is_empty() {
                children.push(json!({ "type": "text", "text": "Counting since the last reset." }));
            }
            children.push(json!({ "type": "button", "label": "Reset view", "command": "reset" }));
            json!({ "type": "panel", "title": "Cost", "children": children }).to_string()
        })
    }

    fn command(name: String, _args: String) -> Result<String, String> {
        match name.as_str() {
            "reset" => STATE.with(|s| {
                let mut s = s.borrow_mut();
                let models = std::mem::take(&mut s.models);
                for (m, t) in models {
                    let h = s.hidden.entry(m).or_default();
                    h.calls += t.calls;
                    h.input += t.input;
                    h.output += t.output;
                    h.cached += t.cached;
                }
                s.turns = 0;
                s.search.clear();
                Ok("{}".into())
            }),
            other => Err(format!("unknown command {other}")),
        }
    }
}

export!(Panel);
