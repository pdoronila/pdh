//! `stats` (docs/adr/0029, decision 9): the handback ledger summed per
//! implement model. One JSON line per turn the implement model drove.

use std::collections::BTreeMap;

use serde_json::{Value, json};

#[derive(Default)]
struct Row {
    turns: u64,
    with_handback: u64,
    handbacks: u64,
    planner_finished: u64,
    delegated: u64,
    failed: u64,
    signals: BTreeMap<String, u64>,
    reviews: BTreeMap<String, u64>,
}

/// `{models: [{implement, turns, with_handback, rate, handbacks, signals,
/// planner_finished, delegated, failed, reviews}], turns}`, busiest first.
/// `since` keeps lines dated that day or later (`YYYY-MM-DD`); `implement`
/// keeps one model. Lines that don't parse are skipped.
pub fn sum(ledger: &str, since: Option<&str>, implement: Option<&str>) -> Value {
    let mut rows: BTreeMap<String, Row> = BTreeMap::new();
    for line in ledger.lines() {
        let Ok(r) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let model = r["implement"].as_str().unwrap_or("(any)").to_owned();
        if since.is_some_and(|d| r["date"].as_str().unwrap_or("") < d)
            || implement.is_some_and(|m| m != model)
        {
            continue;
        }
        let row = rows.entry(model).or_default();
        // A review's own line (decision 6): its verdict only.
        if r["kind"] == "review" {
            let v = r["verdict"].as_str().unwrap_or("none").to_owned();
            *row.reviews.entry(v).or_default() += 1;
            continue;
        }
        row.turns += 1;
        let handbacks = r["handbacks"].as_array().cloned().unwrap_or_default();
        if !handbacks.is_empty() {
            row.with_handback += 1;
        }
        row.handbacks += handbacks.len() as u64;
        for h in &handbacks {
            *row.signals
                .entry(h["signal"].as_str().unwrap_or("?").to_owned())
                .or_default() += 1;
        }
        if r["finished_by"] == "planner" {
            row.planner_finished += 1;
        }
        row.delegated += r["delegated"].as_u64().unwrap_or(0);
        if r["status"] == "failed" {
            row.failed += 1;
        }
    }
    let total: u64 = rows.values().map(|r| r.turns).sum();
    let mut models: Vec<(String, Row)> = rows.into_iter().collect();
    models.sort_by(|a, b| b.1.turns.cmp(&a.1.turns).then(a.0.cmp(&b.0)));
    let models: Vec<Value> = models
        .into_iter()
        .map(|(implement, r)| {
            json!({
                "implement": implement,
                "turns": r.turns,
                "with_handback": r.with_handback,
                "rate": if r.turns == 0 { 0.0 } else { r.with_handback as f64 / r.turns as f64 },
                "handbacks": r.handbacks,
                "signals": r.signals,
                "planner_finished": r.planner_finished,
                "delegated": r.delegated,
                "failed": r.failed,
                "reviews": r.reviews,
            })
        })
        .collect();
    json!({ "models": models, "turns": total })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(implement: &str, date: &str, signals: &[&str], by: &str) -> String {
        let handbacks: Vec<Value> = signals
            .iter()
            .map(|s| json!({ "signal": s, "step": 3 }))
            .collect();
        json!({ "turn": 1, "implement": implement, "handbacks": handbacks, "finished_by": by,
                "delegated": u64::from(by == "implementer" && !signals.is_empty()),
                "status": "finished", "date": date, "review": null })
        .to_string()
    }

    #[test]
    fn sums_per_model_and_signal_with_filters() {
        let ledger = [
            line("local/inkling", "2026-11-20", &["repeat"], "planner"),
            line(
                "local/inkling",
                "2026-11-24",
                &["same_failure", "repeat"],
                "implementer",
            ),
            line("local/inkling", "2026-11-24", &[], "implementer"),
            "not json".to_owned(),
            json!({ "kind": "review", "implement": "local/inkling", "verdict": "changes", "date": "2026-11-24" }).to_string(),
            json!({ "kind": "review", "implement": "local/inkling", "verdict": "approve", "date": "2026-11-24" }).to_string(),
            line(
                "claude-plan/claude-sonnet-5-5",
                "2026-11-24",
                &[],
                "implementer",
            ),
        ]
        .join("\n");
        let all = sum(&ledger, None, None);
        assert_eq!(all["turns"], 4);
        let inkling = &all["models"][0];
        assert_eq!(inkling["implement"], "local/inkling");
        assert_eq!(inkling["turns"], 3);
        assert_eq!(inkling["with_handback"], 2);
        assert_eq!(inkling["handbacks"], 3);
        assert_eq!(inkling["signals"]["repeat"], 2);
        assert_eq!(inkling["signals"]["same_failure"], 1);
        assert_eq!(inkling["planner_finished"], 1);
        assert_eq!(inkling["delegated"], 1);
        assert!((inkling["rate"].as_f64().unwrap() - 2.0 / 3.0).abs() < 1e-9);
        assert_eq!(all["models"][1]["with_handback"], 0);
        assert_eq!(inkling["reviews"], json!({ "approve": 1, "changes": 1 }));

        let recent = sum(&ledger, Some("2026-11-21"), Some("local/inkling"));
        assert_eq!(recent["turns"], 2);
        assert_eq!(recent["models"].as_array().unwrap().len(), 1);
        assert_eq!(recent["models"][0]["planner_finished"], 0);
    }
}
