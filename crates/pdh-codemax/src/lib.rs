//! Codemax's handback ledger (docs/adr/0029, decision 9), summed per
//! implement model: shared by the guard (its `stats` method), the daemon
//! (Settings → Codemax) and `pdh codemax stats`.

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

/// The ledger's file in the guard's data folder.
pub const LEDGER: &str = "handbacks.jsonl";

/// [`sum`]'s answer as a text table, one row per implement model: what
/// `pdh codemax stats` prints.
pub fn table(stats: &Value) -> String {
    let models = stats["models"].as_array().cloned().unwrap_or_default();
    if models.is_empty() {
        return "No codemax turns recorded yet.\n".into();
    }
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let mut rows = vec![[
        "implement".to_owned(),
        "turns".into(),
        "handed back".into(),
        "planner finished".into(),
        "delegated".into(),
        "failed".into(),
        "signals".into(),
        "reviews".into(),
    ]];
    for m in &models {
        let counts = |v: &Value| {
            v.as_object()
                .map(|o| {
                    o.iter()
                        .map(|(k, c)| format!("{k} {}", n(c)))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default()
        };
        rows.push([
            m["implement"].as_str().unwrap_or("?").to_owned(),
            n(&m["turns"]).to_string(),
            format!(
                "{} ({:.0}%)",
                n(&m["with_handback"]),
                m["rate"].as_f64().unwrap_or(0.0) * 100.0
            ),
            n(&m["planner_finished"]).to_string(),
            n(&m["delegated"]).to_string(),
            n(&m["failed"]).to_string(),
            counts(&m["signals"]),
            counts(&m["reviews"]),
        ]);
    }
    let widths: Vec<usize> = (0..8)
        .map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for r in &rows {
        let cells: Vec<String> = r
            .iter()
            .zip(&widths)
            .map(|(c, w)| format!("{c:<w$}"))
            .collect();
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    out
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

    #[test]
    fn the_table_has_a_row_per_model() {
        let ledger = [
            line("local/inkling", "2026-11-24", &["repeat"], "planner"),
            line("local/inkling", "2026-11-24", &[], "implementer"),
        ]
        .join("\n");
        let text = table(&sum(&ledger, None, None));
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("implement"), "{text}");
        assert!(lines[1].starts_with("local/inkling  2"), "{text}");
        assert!(
            lines[1].contains("1 (50%)") && lines[1].contains("repeat 1"),
            "{text}"
        );
        assert_eq!(
            table(&sum("", None, None)),
            "No codemax turns recorded yet.\n"
        );
    }
}
