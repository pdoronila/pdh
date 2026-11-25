//! Settings → Models → Codemax (ADR 0025, extended by ADR 0029 decision 7):
//! the plan, implement and review models, the four stages, the limits, the
//! friction rules (a sensitivity preset; per-signal thresholds under
//! Advanced), and the handback stats per implement model (decision 9).
//! Every click sends `settings.general {codemax: {...}}`; the daemon
//! answers with the whole page.

use gpui::{Context, div, prelude::*, px};
use serde_json::{Value, json};

use super::{card, dim, line, toggle};
use crate::bridge::Cmd;
use crate::theme;
use crate::window::{Root, button};

/// The stage switches: (key, label, what it does).
const STAGES: [(&str, &str, &str); 4] = [
    (
        "plan_first",
        "Plan first",
        "A codemax session starts in plan mode; the work waits for an approved plan.",
    ),
    (
        "switch_on_approval",
        "Switch on approval",
        "Approving the plan moves to the implement model. Off: the plan model implements too.",
    ),
    (
        "handback",
        "Hand back when stuck",
        "When the implementer loops, churns or keeps failing, the plan model takes the turn.",
    ),
    (
        "review",
        "Review the work",
        "After an implemented turn that changed files, the review model checks it against the plan.",
    ),
];

/// Per-signal thresholds: (key, label).
const COUNTS: [(&str, &str); 4] = [
    ("repeat", "Same call, same result"),
    ("churn_edits", "Edits to one file without a passing check"),
    ("same_failure", "A check failing the same way"),
    ("error_streak", "Tool errors in a row"),
];

/// The sensitivity presets as the guard has them: repeat, churn_edits,
/// same_failure, error_streak, budget.
pub(crate) fn preset(sensitivity: &str) -> (u64, u64, u64, u64, f64) {
    match sensitivity {
        "low" => (4, 8, 4, 7, 0.85),
        "high" => (2, 4, 2, 3, 0.5),
        _ => (3, 6, 3, 5, 0.7),
    }
}

/// A threshold's value: set by hand, else the preset's.
pub(crate) fn count(friction: &Value, key: &str) -> (u64, bool) {
    let sensitivity = friction["sensitivity"].as_str().unwrap_or("medium");
    let p = preset(sensitivity);
    let from_preset = match key {
        "repeat" => p.0,
        "churn_edits" => p.1,
        "same_failure" => p.2,
        _ => p.3,
    };
    match friction[key].as_u64() {
        Some(n) => (n, true),
        None => (from_preset, false),
    }
}

/// Sends a change to Settings → Codemax.
fn send(this: &mut Root, codemax: Value, cx: &mut Context<Root>) {
    this.send(Cmd::SettingsGeneral(json!({ "codemax": codemax })));
    cx.notify();
}

impl Root {
    pub(super) fn codemax_card(
        &mut self,
        page: &Value,
        choices: &[String],
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let cm = page["codemax"].clone();
        let on = cm["on_by_default"] == true;
        let mut c = card("Codemax").child(dim(
            "Plan on a bigger model, implement on a cheaper one. When the implementer gets stuck the plan model takes over, and the review model checks the finished work. Switch codemax per session in the New session dialog or the header's Codemax chip; changes here reach open codemax sessions after their turn.",
        ));
        c = c.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(toggle("codemax-default", on, true).on_click(cx.listener(
                    move |this, _, _, cx| send(this, json!({ "on_by_default": !on }), cx),
                )))
                .child(line(
                    "Codemax on for new sessions (and the dialog's default)",
                )),
        );

        // Models.
        let review_set = cm["review_model"].as_str().unwrap_or_default().to_owned();
        for (role, title) in [
            ("plan", "Plan model: plans, and takes over a stuck turn"),
            ("implement", "Implement model: does the work"),
            ("review_model", "Review model: checks implemented turns"),
        ] {
            let current = cm[role].as_str().unwrap_or_default().to_owned();
            let mut row = div().flex().flex_wrap().gap_2();
            let mut options: Vec<(String, String)> = Vec::new();
            if role == "review_model" {
                options.push((String::new(), "Same as plan".into()));
            }
            options.extend(choices.iter().map(|id| (id.clone(), id.clone())));
            for (id, label) in options {
                let chosen = id == current;
                let key = format!(
                    "codemax-{}-{}",
                    role.trim_end_matches("_model"),
                    if id.is_empty() { "same" } else { &id }
                );
                let (r, pick) = (role.to_owned(), id.clone());
                row = row.child(
                    button(
                        &key,
                        &label,
                        if chosen {
                            theme::accent()
                        } else {
                            theme::dim()
                        },
                    )
                    .debug_selector({
                        let key = key.clone();
                        move || key.clone()
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        send(this, json!({ r.clone(): pick.clone() }), cx)
                    })),
                );
            }
            let now = if role == "review_model" && review_set.is_empty() {
                format!("same as plan ({})", cm["plan"].as_str().unwrap_or_default())
            } else {
                current.clone()
            };
            c = c.child(dim(&format!("{title} · now {now}"))).child(row);
        }

        // Stages.
        c = c.child(div().pt_2().child(line("Stages")));
        for (key, label, about) in STAGES {
            let on = cm[key] != false;
            c = c.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(toggle(&format!("codemax-{key}"), on, true).on_click(
                        cx.listener(move |this, _, _, cx| send(this, json!({ key: !on }), cx)),
                    ))
                    .child(div().w(px(170.)).flex_none().child(line(label)))
                    .child(div().flex_1().min_w_0().child(dim(about))),
            );
        }

        // Limits.
        c = c.child(div().pt_2().child(line("Limits")));
        for (key, label) in [
            ("max_handbacks", "Handbacks per turn"),
            ("review_rounds", "Review rounds per request"),
        ] {
            let n = cm[key].as_u64().unwrap_or(2);
            c = c.child(stepper(
                key,
                label,
                n.to_string(),
                n > 0,
                n < 20,
                cx,
                move |up| json!({ key: if up { n + 1 } else { n.saturating_sub(1) } }),
            ));
        }

        // Friction rules.
        let friction = cm["friction"].clone();
        let sensitivity = friction["sensitivity"]
            .as_str()
            .unwrap_or("medium")
            .to_owned();
        let mut presets = div().flex().items_center().gap_2().child(
            div()
                .w(px(170.))
                .flex_none()
                .child(line("When to hand back")),
        );
        for (s, label) in [("low", "Patient"), ("medium", "Medium"), ("high", "Eager")] {
            let key = format!("codemax-sensitivity-{s}");
            presets = presets.child(
                button(
                    &key,
                    label,
                    if s == sensitivity {
                        theme::accent()
                    } else {
                        theme::dim()
                    },
                )
                .debug_selector(move || key.clone())
                .on_click(cx.listener(move |this, _, _, cx| {
                    send(this, json!({ "friction": { "sensitivity": s } }), cx)
                })),
            );
        }
        let advanced = self.prefs.codemax_advanced;
        presets = presets.child(
            button(
                "codemax-advanced",
                if advanced {
                    "Hide advanced"
                } else {
                    "Advanced"
                },
                theme::dim(),
            )
            .debug_selector(|| "codemax-advanced".into())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.prefs.codemax_advanced = !advanced;
                cx.notify();
            })),
        );
        c = c
            .child(div().pt_2().child(line("Friction rules")))
            .child(presets);
        if advanced {
            c = c.child(dim(
                "Each threshold follows the preset until you change it; 0 turns a signal off.",
            ));
            for (key, label) in COUNTS {
                let (n, by_hand) = count(&friction, key);
                let shown = match (n, by_hand) {
                    (0, _) => "off".to_owned(),
                    (n, true) => format!("{n} (yours)"),
                    (n, false) => n.to_string(),
                };
                c = c.child(
                    stepper(key, label, shown, n > 0, n < 20, cx, move |up| {
                        json!({ "friction": { key: if up { n + 1 } else { n.saturating_sub(1) } } })
                    })
                    .when(by_hand, |d| d.child(reset(key, cx))),
                );
            }
            let budget = friction["budget"]
                .as_f64()
                .unwrap_or(preset(&sensitivity).4);
            let budget_hand = friction["budget"].is_number();
            let shown = if budget == 0.0 {
                "off".to_owned()
            } else {
                format!(
                    "{:.0}% of the turn's steps{}",
                    budget * 100.0,
                    if budget_hand { " (yours)" } else { "" }
                )
            };
            c = c.child(
                stepper(
                    "budget",
                    "Implementer step budget",
                    shown,
                    budget > 0.0,
                    budget < 1.0,
                    cx,
                    move |up| {
                        let next = if up { budget + 0.05 } else { budget - 0.05 };
                        json!({ "friction": { "budget": (next.clamp(0.0, 1.0) * 100.0).round() / 100.0 } })
                    },
                )
                .when(budget_hand, |d| d.child(reset("budget", cx))),
            );
            for (key, label) in [
                ("churn_revert", "An edit that undoes an earlier one"),
                (
                    "asked",
                    "The implementer may ask for help (codemax.escalate)",
                ),
            ] {
                let on = friction[key] != false;
                c =
                    c.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(toggle(&format!("codemax-{key}"), on, true).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    send(this, json!({ "friction": { key: !on } }), cx)
                                }),
                            ))
                            .child(line(label)),
                    );
            }
        }

        c.child(stats_table(&page["codemax_stats"]))
    }
}

/// `label  [−] value [+]`, sending `change(up)` on a click.
fn stepper(
    key: &'static str,
    label: &str,
    value: String,
    can_down: bool,
    can_up: bool,
    cx: &mut Context<Root>,
    change: impl Fn(bool) -> Value + 'static,
) -> gpui::Div {
    let change = std::rc::Rc::new(change);
    let mut row = div()
        .flex()
        .items_center()
        .gap_2()
        .child(div().w(px(300.)).flex_none().child(line(label)));
    for (up, glyph, enabled) in [(false, "−", can_down), (true, "+", can_up)] {
        let id = format!("codemax-{key}-{}", if up { "up" } else { "down" });
        let change = change.clone();
        let b = button(&id, glyph, if enabled { theme::fg() } else { theme::dim() })
            .debug_selector(move || id.clone());
        let b = if enabled {
            b.on_click(cx.listener(move |this, _, _, cx| send(this, change(up), cx)))
        } else {
            b.opacity(0.4)
        };
        if up {
            row = row
                .child(div().w(px(150.)).text_center().child(line(&value)))
                .child(b);
        } else {
            row = row.child(b);
        }
    }
    row
}

/// "Preset": a hand-set threshold goes back to following the preset.
fn reset(key: &'static str, cx: &mut Context<Root>) -> gpui::Stateful<gpui::Div> {
    let id = format!("codemax-{key}-preset");
    button(&id, "Preset", theme::dim())
        .debug_selector(move || id.clone())
        .on_click(
            cx.listener(move |this, _, _, cx| send(this, json!({ "friction": { key: null } }), cx)),
        )
}

/// Handbacks per implement model, from every session's ledger.
fn stats_table(stats: &Value) -> gpui::Div {
    let models = stats["models"].as_array().cloned().unwrap_or_default();
    let mut t = div()
        .flex()
        .flex_col()
        .gap_1()
        .pt_2()
        .debug_selector(|| "codemax-stats".into())
        .child(line("Handbacks per implement model"));
    if models.is_empty() {
        return t.child(dim(
            "Nothing recorded yet. Each turn an implement model drives adds a line; `pdh codemax stats` prints the same table.",
        ));
    }
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let cell = |text: String, w: f32| div().w(px(w)).flex_none().truncate().child(text);
    let head = div()
        .flex()
        .gap_2()
        .text_xs()
        .text_color(theme::dim())
        .child(cell("Implement model".into(), 220.))
        .child(cell("Turns".into(), 50.))
        .child(cell("Handed back".into(), 90.))
        .child(cell("Planner finished".into(), 110.))
        .child(cell("Signals".into(), 200.))
        .child(cell("Reviews".into(), 180.));
    t = t.child(head);
    let counts = |v: &Value| {
        v.as_object()
            .map(|o| {
                o.iter()
                    .map(|(k, c)| format!("{k} {}", c.as_u64().unwrap_or(0)))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    };
    for m in &models {
        t = t.child(
            div()
                .flex()
                .gap_2()
                .text_sm()
                .child(cell(
                    m["implement"].as_str().unwrap_or("?").to_owned(),
                    220.,
                ))
                .child(cell(n(&m["turns"]).to_string(), 50.))
                .child(cell(
                    format!(
                        "{} ({:.0}%)",
                        n(&m["with_handback"]),
                        m["rate"].as_f64().unwrap_or(0.0) * 100.0
                    ),
                    90.,
                ))
                .child(cell(n(&m["planner_finished"]).to_string(), 110.))
                .child(cell(counts(&m["signals"]), 200.))
                .child(cell(counts(&m["reviews"]), 180.)),
        );
    }
    t.child(dim(
        "From every session's ledger; `pdh codemax stats --since <date>` filters by day.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_threshold_follows_the_preset_until_set_by_hand() {
        assert_eq!(count(&json!({}), "repeat"), (3, false));
        assert_eq!(
            count(&json!({ "sensitivity": "high" }), "churn_edits"),
            (4, false)
        );
        assert_eq!(
            count(&json!({ "sensitivity": "low", "repeat": 0 }), "repeat"),
            (0, true)
        );
    }
}
