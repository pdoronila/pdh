//! The spend chart as a view (ADR 0042 phase C, ADR 0034): `pdh.spend`, a
//! native plugin of the global host (ADR 0038) whose view, in region
//! `settings`, is the Settings page's Spend section and what the GUI's
//! header chip pops up. It keeps its own [`SpendIndex`] over every
//! session log and redraws each minute, or on `refresh`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use pdh_protocol::{SpendBucket, SpendSummary};
use serde_json::{Value, json};

use crate::spend::SpendIndex;

pub const ID: &str = "pdh.spend";
pub const VIEW: &str = "spend";

/// Models drawn as their own series; the rest are "other".
const TOP_MODELS: usize = 5;

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

pub struct SpendPlugin {
    manifest: Manifest,
    home: PathBuf,
}

impl SpendPlugin {
    pub fn new(home: PathBuf) -> Self {
        Self {
            manifest: Manifest::new(ID, env!("CARGO_PKG_VERSION")).provides(svc("ui@1")),
            home,
        }
    }
}

struct Shared {
    ctx: Context,
    home: PathBuf,
    index: Arc<Mutex<SpendIndex>>,
    last: Mutex<String>,
}

impl Plugin for SpendPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let shared = Arc::new(Shared {
            ctx: ctx.clone(),
            home: self.home.clone(),
            index: Default::default(),
            last: Mutex::new(String::new()),
        });
        ctx.provide(svc("ui@1"), Arc::new(Ui(Arc::clone(&shared))))?;
        let cancel = ctx.cancel_token();
        ctx.spawn(async move {
            loop {
                shared.publish().await;
                tokio::select! {
                    () = cancel.cancelled() => break,
                    () = tokio::time::sleep(Duration::from_secs(60)) => {}
                }
            }
        })?;
        Ok(())
    }
}

impl Shared {
    async fn summary(&self) -> Option<SpendSummary> {
        let index = Arc::clone(&self.index);
        let home = self.home.clone();
        tokio::task::spawn_blocking(move || {
            let mut index = index.lock().unwrap_or_else(PoisonError::into_inner);
            index.refresh(&home);
            crate::spend::summary(&index.days(), chrono::Local::now().date_naive())
        })
        .await
        .ok()
    }

    async fn render(&self) -> Value {
        match self.summary().await {
            Some(s) => tree(&s),
            None => json!({ "type": "text", "text": "Spend could not be read." }),
        }
    }

    /// Reads the logs again and emits the view if it changed.
    async fn publish(&self) {
        let tree = self.render().await;
        let key = tree.to_string();
        {
            let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
            if *last == key {
                return;
            }
            *last = key;
        }
        if let Err(error) = self.ctx.emit(
            "ui.view.updated",
            json!({ "plugin": ID, "view": VIEW, "tree": tree, "region": "settings", "title": "Spend" }),
        ) {
            tracing::warn!(%error, "spend view: could not log");
        }
    }
}

/// "$1.25", "$12.3k".
pub fn money(d: f64) -> String {
    if d >= 10_000. {
        format!("${:.1}k", d / 1000.)
    } else {
        format!("${d:.2}")
    }
}

/// "950", "12.3k", "4.1M".
pub fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// A stacked bar chart of `buckets` by model: the top models by dollars
/// in the range as their own series, the rest as "other".
fn chart(buckets: &[SpendBucket]) -> Value {
    let mut totals: Vec<(String, f64)> = Vec::new();
    for b in buckets {
        for m in &b.models {
            match totals.iter_mut().find(|(n, _)| *n == m.model) {
                Some((_, d)) => *d += m.dollars,
                None => totals.push((m.model.clone(), m.dollars)),
            }
        }
    }
    totals.sort_by(|a, b| b.1.total_cmp(&a.1));
    let top: Vec<String> = totals
        .iter()
        .take(TOP_MODELS)
        .map(|(n, _)| n.clone())
        .collect();
    let mut series: Vec<Value> = top
        .iter()
        .map(|name| {
            let points: Vec<Value> = buckets
                .iter()
                .map(|b| {
                    let d: f64 = b
                        .models
                        .iter()
                        .filter(|m| m.model == *name)
                        .map(|m| m.dollars)
                        .sum();
                    json!([b.label, round(d)])
                })
                .collect();
            json!({ "label": name, "points": points })
        })
        .collect();
    // The rest, and buckets with spend but no model breakdown.
    let other: Vec<Value> = buckets
        .iter()
        .map(|b| {
            let named: f64 = b
                .models
                .iter()
                .filter(|m| top.contains(&m.model))
                .map(|m| m.dollars)
                .sum();
            json!([b.label, round((b.dollars - named).max(0.0))])
        })
        .collect();
    if series.is_empty() || other.iter().any(|p| p[1].as_f64().unwrap_or(0.0) > 0.0) {
        series.push(json!({ "label": if top.is_empty() { "spend" } else { "other" }, "tone": "quiet", "points": other }));
    }
    json!({ "type": "chart", "kind": "bar", "stacked": true, "y_label": "USD", "series": series })
}

fn round(d: f64) -> f64 {
    (d * 100.0).round() / 100.0
}

/// One period's spend by model, most dollars first.
fn models(b: &SpendBucket, label: &str) -> Value {
    if b.models.is_empty() {
        return json!({ "type": "text", "text": format!("No model calls {label}.") });
    }
    let total: f64 = b.models.iter().map(|m| m.dollars).sum();
    let rows: Vec<Value> = b
        .models
        .iter()
        .map(|m| {
            let share = if total > 0.0 {
                format!("{:.0}%", m.dollars / total * 100.0)
            } else {
                "—".into()
            };
            json!({ "key": m.model, "cells": [m.model, share, money(m.dollars), tokens(m.tokens), m.calls.to_string()] })
        })
        .collect();
    json!({ "type": "details", "id": format!("models-{label}"), "open": true,
        "summary": format!("Models · {label}"),
        "children": [{ "type": "table", "id": format!("table-{label}"), "sortable": true,
            "columns": ["Model", "Share", "Cost", "Tokens", "Calls"], "rows": rows }] })
}

/// The Spend view: averages, today's unpriced calls, and a tab per range
/// with its chart and the current period's models.
pub fn tree(s: &SpendSummary) -> Value {
    let mut children = vec![
        json!({ "type": "text", "tone": "quiet", "text": "at API rates · all sessions · local time" }),
        json!({ "type": "row", "id": "averages", "children": [
            { "type": "stat", "id": "avg-day", "label": "Avg / day", "value": money(s.avg_day) },
            { "type": "stat", "id": "avg-week", "label": "Avg / week", "value": money(s.avg_week) },
            { "type": "stat", "id": "avg-month", "label": "Avg / month", "value": money(s.avg_month) },
        ] }),
        json!({ "type": "text", "text": match &s.since {
            Some(d) => format!("Averaged since {d}. Today: {} · {} tokens · {} calls.",
                money(s.today.dollars), tokens(s.today.tokens), s.today.calls),
            None => "No priced model calls in the last 90 days.".into(),
        } }),
    ];
    if s.today.unpriced > 0 {
        children.push(json!({ "type": "text", "id": "unpriced-today", "tone": "warn", "icon": "warn",
            "text": format!("{} unpriced today: no price in the catalog (counted as $0).", s.today.unpriced) }));
    }
    let tab = |label: &str, buckets: &[SpendBucket], current: &str| {
        let mut kids = vec![chart(buckets)];
        if let Some(b) = buckets.last() {
            kids.push(models(b, current));
        }
        json!({ "label": label, "children": kids })
    };
    children.push(json!({ "type": "tabs", "id": "range", "tabs": [
        tab("Daily", &s.days, "today"),
        tab("Weekly", &s.weeks, "this week"),
        tab("Monthly", &s.months, "this month"),
    ] }));
    json!({ "type": "panel", "title": "Spend", "icon": "chart", "children": children })
}

struct Ui(Arc<Shared>);

impl ServiceObj for Ui {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "views" => Ok(json!([VIEW])),
                "render" => Ok(self.0.render().await),
                "state" => Ok(Value::Null),
                "command" => {
                    if args["plugin"] != ID {
                        return Ok(Value::Null);
                    }
                    match args["name"].as_str() {
                        Some("refresh") => {
                            self.0.publish().await;
                            Ok(json!({ "result": null }))
                        }
                        other => Ok(
                            json!({ "result": { "note": format!("unknown command {other:?}") } }),
                        ),
                    }
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use pdh_protocol::SpendModel;

    fn bucket(label: &str, models: &[(&str, f64)]) -> SpendBucket {
        SpendBucket {
            start: "2026-11-27".into(),
            label: label.into(),
            dollars: models.iter().map(|m| m.1).sum(),
            tokens: 1200,
            calls: 3,
            unpriced: 0,
            models: models
                .iter()
                .map(|(m, d)| SpendModel {
                    model: (*m).into(),
                    provider: "anthropic".into(),
                    dollars: *d,
                    tokens: 100,
                    calls: 1,
                })
                .collect(),
        }
    }

    #[test]
    fn the_view_charts_each_range_by_model_and_lists_the_current_period() {
        let today = bucket("Fri 27", &[("opus", 1.0), ("sonnet", 0.25)]);
        let mut today_unpriced = today.clone();
        today_unpriced.unpriced = 2;
        let s = SpendSummary {
            today: today_unpriced,
            days: vec![bucket("Thu 26", &[("glm", 4.0)]), today.clone()],
            weeks: vec![today.clone()],
            months: vec![today],
            avg_day: 1.5,
            avg_week: 10.5,
            avg_month: 45.6,
            since: Some("2026-11-01".into()),
        };
        let t = tree(&s);
        let node: pdh_protocol::view::Node = serde_json::from_value(t.clone()).unwrap();
        assert!(
            pdh_client::preview::lint(&node).is_empty(),
            "{:?}",
            pdh_client::preview::lint(&node)
        );
        let text = pdh_client::preview::text(
            &node,
            "pdh.spend/spend",
            100,
            &Default::default(),
            &Default::default(),
        );
        for want in [
            "Avg / day $1.50",
            "Averaged since 2026-11-01",
            "2 unpriced today",
            "Daily",
            "Models · today",
            "opus",
        ] {
            assert!(text.contains(want), "{want}: {text}");
        }
        let daily = &t["children"][4]["tabs"][0]["children"][0];
        let labels: Vec<&str> = daily["series"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["label"].as_str().unwrap())
            .collect();
        assert_eq!(
            labels,
            ["glm", "opus", "sonnet"],
            "by dollars, no empty other"
        );
        assert_eq!(daily["series"][1]["points"][1], json!(["Fri 27", 1.0]));
    }

    #[test]
    fn money_and_tokens_read_short() {
        assert_eq!(money(12.345), "$12.35");
        assert_eq!(money(12_345.), "$12.3k");
        assert_eq!(tokens(12_300), "12.3k");
    }
}
