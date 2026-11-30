//! Spend across every session (ADR 0034 decision 4): `model.cost` events in
//! `$PDH_HOME/sessions/*/session.jsonl`, summed per local day by an index
//! that reads only what the logs gained since the last call.
//!
//! Every call is priced at API rates: an event logged without dollars
//! (`null`, an unknown price at the time) or from the Claude plan at $0 (before
//! plan usage was priced) is priced again from the catalog (shipped, plus the
//! cached live and reference lists). One still without a price counts as
//! `unpriced` and adds $0. The index lives in memory, so a new daemon
//! re-reads every log with the current prices.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Datelike, Days, Local, Months, NaiveDate, Utc};
use pdh_protocol::{SpendBucket, SpendModel, SpendSummary};
use serde::Deserialize;
use serde_json::Value;

use crate::catalog::{Catalog, cache_path, read_cache};

/// The averages look back at most this many days.
const AVG_WINDOW_DAYS: i64 = 90;
/// What a line must contain to be parsed.
const NEEDLE: &str = "\"topic\":\"model.cost\"";

/// One local day's spend.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Day {
    pub dollars: f64,
    pub tokens: u64,
    pub calls: u64,
    /// Calls with token usage but no price, even after re-pricing.
    pub unpriced: u64,
    /// The day's spend per model name (the provider when the name is empty).
    pub models: BTreeMap<String, ModelDay>,
}

/// One model's spend in a [`Day`].
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ModelDay {
    pub provider: String,
    pub dollars: f64,
    pub tokens: u64,
    pub calls: u64,
}

impl ModelDay {
    fn add(&mut self, other: &ModelDay) {
        if self.provider.is_empty() {
            self.provider.clone_from(&other.provider);
        }
        self.dollars += other.dollars;
        self.tokens += other.tokens;
        self.calls += other.calls;
    }
}

impl Day {
    fn add(&mut self, other: &Day) {
        self.dollars += other.dollars;
        self.tokens += other.tokens;
        self.calls += other.calls;
        self.unpriced += other.unpriced;
        for (name, m) in &other.models {
            self.models.entry(name.clone()).or_default().add(m);
        }
    }
}

/// One log as far as it has been read.
#[derive(Debug, Default)]
struct LogState {
    offset: u64,
    days: BTreeMap<NaiveDate, Day>,
}

/// Per-log offsets and per-day totals.
#[derive(Debug, Default)]
pub struct SpendIndex {
    logs: HashMap<PathBuf, LogState>,
    /// Prices for events logged without them, loaded on the first refresh.
    catalog: Option<Catalog>,
}

#[derive(Deserialize)]
struct CostLine {
    ts: DateTime<Utc>,
    #[serde(default)]
    payload: CostPayload,
}

#[derive(Deserialize, Default)]
struct CostPayload {
    #[serde(default)]
    provider: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    dollars: Option<f64>,
    #[serde(default)]
    usage: Value,
}

impl CostPayload {
    /// Input plus output tokens.
    fn tokens(&self) -> u64 {
        let n = |k: &str| self.usage[k].as_u64().unwrap_or(0);
        n("input_tokens") + n("output_tokens")
    }

    /// The call's dollars, priced from `catalog` when the log has none (or
    /// the Claude plan's old $0); `None` when no layer knows the price.
    fn dollars(&self, catalog: &Catalog) -> Option<f64> {
        let stale = match self.dollars {
            None => true,
            Some(d) => self.provider == "claude-plan" && d == 0.0,
        };
        if !stale || self.tokens() == 0 {
            return Some(self.dollars.unwrap_or(0.0));
        }
        catalog
            .lookup(&self.provider, &self.model)
            .model
            .and_then(|m| m.price(&self.usage))
    }
}

impl SpendIndex {
    /// Reads what every log under `<home>/sessions` gained since the last
    /// call. Logs that are gone are dropped.
    pub fn refresh(&mut self, home: &Path) {
        let logs: Vec<PathBuf> = std::fs::read_dir(home.join("sessions"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|d| d.path().join("session.jsonl"))
            .filter(|p| p.is_file())
            .collect();
        self.logs.retain(|p, _| logs.contains(p));
        let catalog = &*self.catalog.get_or_insert_with(|| {
            let mut c = Catalog::shipped();
            c.add_cached(read_cache(&cache_path(home)));
            c
        });
        for log in logs {
            let state = self.logs.entry(log.clone()).or_default();
            if let Err(e) = read_more(&log, state, catalog) {
                tracing::debug!(log = %log.display(), "spend: {e}");
            }
        }
    }

    /// Totals per local day over every log.
    pub fn days(&self) -> BTreeMap<NaiveDate, Day> {
        let mut out: BTreeMap<NaiveDate, Day> = BTreeMap::new();
        for state in self.logs.values() {
            for (d, v) in &state.days {
                out.entry(*d).or_default().add(v);
            }
        }
        out
    }
}

/// Reads `log` from `state.offset` to its last complete line. A log shorter
/// than the offset was replaced: it is read again from the start.
fn read_more(log: &Path, state: &mut LogState, catalog: &Catalog) -> std::io::Result<()> {
    let mut file = File::open(log)?;
    let len = file.metadata()?.len();
    if len < state.offset {
        *state = LogState::default();
    }
    if len == state.offset {
        return Ok(());
    }
    file.seek(SeekFrom::Start(state.offset))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 || line.last() != Some(&b'\n') {
            // The end, or a line still being written: next time.
            break;
        }
        state.offset += n as u64;
        let Ok(text) = std::str::from_utf8(&line) else {
            continue;
        };
        if !text.contains(NEEDLE) {
            continue;
        }
        if let Ok(c) = serde_json::from_str::<CostLine>(text) {
            let day = c.ts.with_timezone(&Local).date_naive();
            let dollars = c.payload.dollars(catalog);
            let tokens = c.payload.tokens();
            let name = if c.payload.model.is_empty() {
                c.payload.provider.clone()
            } else {
                c.payload.model.clone()
            };
            let model = ModelDay {
                provider: c.payload.provider.clone(),
                dollars: dollars.unwrap_or(0.0),
                tokens,
                calls: 1,
            };
            state.days.entry(day).or_default().add(&Day {
                dollars: dollars.unwrap_or(0.0),
                tokens,
                calls: 1,
                unpriced: u64::from(dollars.is_none()),
                models: BTreeMap::from([(name, model)]),
            });
        }
    }
    Ok(())
}

fn bucket(
    start: NaiveDate,
    label: String,
    days: &BTreeMap<NaiveDate, Day>,
    end: NaiveDate,
) -> SpendBucket {
    let mut total = Day::default();
    for (_, d) in days.range(start..end) {
        total.add(d);
    }
    let mut models: Vec<SpendModel> = total
        .models
        .into_iter()
        .map(|(model, m)| SpendModel {
            model,
            provider: m.provider,
            dollars: m.dollars,
            tokens: m.tokens,
            calls: m.calls,
        })
        .collect();
    models.sort_by(|a, b| {
        b.dollars
            .total_cmp(&a.dollars)
            .then(b.tokens.cmp(&a.tokens))
            .then_with(|| a.model.cmp(&b.model))
    });
    SpendBucket {
        start: start.format("%Y-%m-%d").to_string(),
        label,
        dollars: total.dollars,
        tokens: total.tokens,
        calls: total.calls,
        unpriced: total.unpriced,
        models,
    }
}

/// Today, the last 5 days, 4 weeks (from Monday) and 4 months, and the
/// averages, for `today` (a local date).
pub fn summary(days: &BTreeMap<NaiveDate, Day>, today: NaiveDate) -> SpendSummary {
    let next = |d: NaiveDate, n: u64| d.checked_add_days(Days::new(n)).unwrap_or(d);
    let back = |d: NaiveDate, n: u64| d.checked_sub_days(Days::new(n)).unwrap_or(d);
    let day_list: Vec<SpendBucket> = (0..5u64)
        .rev()
        .map(|i| {
            let d = back(today, i);
            bucket(d, d.format("%a %-d").to_string(), days, next(d, 1))
        })
        .collect();
    let monday = back(today, u64::from(today.weekday().num_days_from_monday()));
    let weeks: Vec<SpendBucket> = (0..4u64)
        .rev()
        .map(|i| {
            let d = back(monday, 7 * i);
            bucket(d, d.format("%b %-d").to_string(), days, next(d, 7))
        })
        .collect();
    let first = today.with_day(1).unwrap_or(today);
    let months: Vec<SpendBucket> = (0..4u32)
        .rev()
        .map(|i| {
            let d = first.checked_sub_months(Months::new(i)).unwrap_or(first);
            let end = d.checked_add_months(Months::new(1)).unwrap_or(d);
            bucket(d, d.format("%b").to_string(), days, end)
        })
        .collect();
    let window = back(today, (AVG_WINDOW_DAYS - 1) as u64);
    let since = days
        .iter()
        .find(|(d, v)| **d >= window && **d <= today && (v.dollars > 0.0 || v.calls > 0))
        .map(|(d, _)| *d);
    let (avg_day, avg_week, avg_month) = match since {
        Some(s) => {
            let span = (today - s).num_days() + 1;
            let total: f64 = days.range(s..=today).map(|(_, v)| v.dollars).sum();
            let per_day = total / span as f64;
            (per_day, per_day * 7.0, per_day * 365.25 / 12.0)
        }
        None => (0.0, 0.0, 0.0),
    };
    SpendSummary {
        today: day_list.last().cloned().unwrap_or_default(),
        days: day_list,
        weeks,
        months,
        avg_day,
        avg_week,
        avg_month,
        since: since.map(|d| d.format("%Y-%m-%d").to_string()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::io::Write as _;

    use chrono::TimeZone as _;

    use super::*;

    fn date(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    /// A `model.cost` line at local noon of `day`.
    fn cost(day: &str, dollars: f64, tokens: u64) -> String {
        let noon = date(day).and_hms_opt(12, 0, 0).unwrap();
        let ts = Local
            .from_local_datetime(&noon)
            .unwrap()
            .with_timezone(&Utc);
        format!(
            "{}\n",
            serde_json::json!({
                "seq": 1, "ts": ts, "topic": "model.cost",
                "payload": { "dollars": dollars, "usage": { "input_tokens": tokens, "output_tokens": 0 } }
            })
        )
    }

    fn home() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pdh-spend-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sessions/a")).unwrap();
        std::fs::create_dir_all(dir.join("sessions/b")).unwrap();
        dir
    }

    fn append(path: &Path, text: &str) {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    #[test]
    fn reads_only_new_complete_lines_across_sessions() {
        let home = home();
        let a = home.join("sessions/a/session.jsonl");
        let b = home.join("sessions/b/session.jsonl");
        append(&a, &cost("2026-11-27", 1.5, 100));
        append(
            &a,
            "{\"seq\":2,\"topic\":\"model.response\",\"payload\":{\"dollars\":9}}\n",
        );
        append(&b, &cost("2026-11-26", 0.25, 10));
        let mut index = SpendIndex::default();
        index.refresh(&home);
        let days = index.days();
        assert_eq!(days[&date("2026-11-27")].dollars, 1.5);
        assert_eq!(days[&date("2026-11-27")].tokens, 100);
        assert_eq!(days[&date("2026-11-26")].calls, 1);
        // A half-written line waits; once complete it counts, once.
        let line = cost("2026-11-27", 2.0, 5);
        let (head, tail) = line.split_at(20);
        append(&a, head);
        index.refresh(&home);
        assert_eq!(index.days()[&date("2026-11-27")].calls, 1);
        append(&a, tail);
        index.refresh(&home);
        index.refresh(&home);
        assert_eq!(index.days()[&date("2026-11-27")].dollars, 3.5);
        assert_eq!(index.days()[&date("2026-11-27")].calls, 2);
        // A replaced (shorter) log is read again from the start.
        std::fs::write(&a, cost("2026-11-25", 0.5, 1)).unwrap();
        index.refresh(&home);
        let days = index.days();
        assert!(!days.contains_key(&date("2026-11-27")));
        assert_eq!(days[&date("2026-11-25")].dollars, 0.5);
        // A deleted session drops out.
        std::fs::remove_dir_all(home.join("sessions/b")).unwrap();
        index.refresh(&home);
        assert!(!index.days().contains_key(&date("2026-11-26")));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn summary_buckets_days_monday_weeks_and_months() {
        let mut days = BTreeMap::new();
        let mut put = |d: &str, dollars: f64| {
            days.insert(
                date(d),
                Day {
                    dollars,
                    tokens: 10,
                    calls: 1,
                    unpriced: 0,
                    models: BTreeMap::new(),
                },
            );
        };
        // Friday 2026-11-27 is today.
        put("2026-11-27", 1.0);
        put("2026-11-24", 2.0); // Tuesday this week
        put("2026-11-23", 4.0); // Monday this week
        put("2026-11-22", 8.0); // Sunday last week
        put("2026-10-31", 16.0);
        put("2026-08-01", 32.0);
        put("2026-07-31", 64.0); // five months back: not listed
        let s = summary(&days, date("2026-11-27"));
        assert_eq!(s.today.dollars, 1.0);
        assert_eq!(s.today.start, "2026-11-27");
        assert_eq!(s.days.len(), 5);
        assert_eq!(s.days[0].start, "2026-11-23");
        assert_eq!(s.days[0].label, "Mon 23");
        assert_eq!(
            s.days.iter().map(|b| b.dollars).collect::<Vec<_>>(),
            [4.0, 2.0, 0.0, 0.0, 1.0]
        );
        assert_eq!(
            s.weeks.iter().map(|b| b.start.as_str()).collect::<Vec<_>>(),
            ["2026-11-02", "2026-11-09", "2026-11-16", "2026-11-23"]
        );
        assert_eq!(s.weeks[3].dollars, 7.0);
        assert_eq!(s.weeks[2].dollars, 8.0);
        assert_eq!(
            s.months
                .iter()
                .map(|b| b.label.as_str())
                .collect::<Vec<_>>(),
            ["Aug", "Sep", "Oct", "Nov"]
        );
        assert_eq!(
            s.months.iter().map(|b| b.dollars).collect::<Vec<_>>(),
            [32.0, 0.0, 16.0, 15.0]
        );
        // Averages from the first spend in the last 90 days (2026-08-30 on):
        // 2026-10-31 to today is 28 days, $31.
        assert_eq!(s.since.as_deref(), Some("2026-10-31"));
        let per_day = 31.0 / 28.0;
        assert!((s.avg_day - per_day).abs() < 1e-9);
        assert!((s.avg_week - per_day * 7.0).abs() < 1e-9);
        assert!((s.avg_month - per_day * 365.25 / 12.0).abs() < 1e-9);
    }

    /// A `model.cost` line today from `provider/model`.
    fn call(provider: &str, model: &str, dollars: Value, usage: Value) -> String {
        format!(
            "{}\n",
            serde_json::json!({
                "seq": 1, "ts": Utc::now(), "topic": "model.cost",
                "payload": { "provider": provider, "model": model, "dollars": dollars, "usage": usage }
            })
        )
    }

    #[test]
    fn spend_reprices_calls_logged_without_dollars() {
        let home = home();
        let a = home.join("sessions/a/session.jsonl");
        let million = serde_json::json!({ "input_tokens": 1_000_000, "output_tokens": 1_000_000 });
        // Command Code at $0.15 / $0.60, logged before its price was known.
        append(
            &a,
            &call(
                "commandcode",
                "deepseek/deepseek-v4-flash",
                Value::Null,
                million.clone(),
            ),
        );
        // The Claude plan's old $0: priced at Anthropic's rates ($4 / $20).
        append(
            &a,
            &call(
                "claude-plan",
                "claude-opus-5-5",
                serde_json::json!(0.0),
                million.clone(),
            ),
        );
        // No layer knows this one.
        append(
            &a,
            &call("local", "mystery-model-xyz", Value::Null, million.clone()),
        );
        // Priced calls keep their dollars; a call without usage is $0, not unpriced.
        append(
            &a,
            &call(
                "anthropic",
                "claude-opus-5-5",
                serde_json::json!(1.25),
                million,
            ),
        );
        append(
            &a,
            &call(
                "local",
                "mystery-model-xyz",
                Value::Null,
                serde_json::json!({}),
            ),
        );
        let mut index = SpendIndex::default();
        index.refresh(&home);
        let today = Local::now().date_naive();
        let days = index.days();
        let day = &days[&today];
        assert!(
            (day.dollars - (0.15 + 0.60 + 4.0 + 20.0 + 1.25)).abs() < 1e-9,
            "{}",
            day.dollars
        );
        assert_eq!((day.calls, day.unpriced), (5, 1));
        assert_eq!(summary(&index.days(), today).today.unpriced, 1);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A `model.cost` line at local noon of `day` from `provider/model`.
    fn model_cost(day: &str, provider: &str, model: &str, dollars: Value, tokens: u64) -> String {
        let noon = date(day).and_hms_opt(12, 0, 0).unwrap();
        let ts = Local
            .from_local_datetime(&noon)
            .unwrap()
            .with_timezone(&Utc);
        format!(
            "{}\n",
            serde_json::json!({
                "seq": 1, "ts": ts, "topic": "model.cost",
                "payload": { "provider": provider, "model": model, "dollars": dollars,
                             "usage": { "input_tokens": tokens, "output_tokens": 0 } }
            })
        )
    }

    #[test]
    fn models_are_summed_per_period_and_sorted_by_dollars() {
        let home = home();
        let a = home.join("sessions/a/session.jsonl");
        let b = home.join("sessions/b/session.jsonl");
        let opus = |day: &str, d: f64, t: u64| {
            model_cost(day, "anthropic", "claude-opus-5-5", serde_json::json!(d), t)
        };
        let local =
            |day: &str, d: Value, t: u64| model_cost(day, "local", "mystery-model-xyz", d, t);
        // Friday 2026-11-27 is today.
        append(&a, &opus("2026-11-27", 1.0, 100));
        append(&b, &local("2026-11-27", serde_json::json!(3.0), 10));
        append(&a, &opus("2026-11-26", 2.0, 50));
        // No layer prices this one: $0, but the call and its tokens count.
        append(&b, &local("2026-11-26", Value::Null, 500));
        append(&b, &local("2026-11-24", serde_json::json!(0.5), 5));
        append(&a, &opus("2026-11-20", 10.0, 1)); // last week
        let mut index = SpendIndex::default();
        index.refresh(&home);
        let s = summary(&index.days(), date("2026-11-27"));
        let row = |m: &SpendModel| {
            (
                m.model.clone(),
                m.provider.clone(),
                m.dollars,
                m.tokens,
                m.calls,
            )
        };
        let rows = |b: &SpendBucket| b.models.iter().map(row).collect::<Vec<_>>();
        let opus_row = |d: f64, t: u64, c: u64| {
            (
                "claude-opus-5-5".to_string(),
                "anthropic".to_string(),
                d,
                t,
                c,
            )
        };
        let local_row = |d: f64, t: u64, c: u64| {
            (
                "mystery-model-xyz".to_string(),
                "local".to_string(),
                d,
                t,
                c,
            )
        };
        assert_eq!(
            rows(&s.today),
            [local_row(3.0, 10, 1), opus_row(1.0, 100, 1)]
        );
        assert_eq!(s.days[3].start, "2026-11-26");
        assert_eq!(
            rows(&s.days[3]),
            [opus_row(2.0, 50, 1), local_row(0.0, 500, 1)]
        );
        assert_eq!(s.days[3].unpriced, 1);
        assert!(s.days[2].models.is_empty());
        assert_eq!(
            rows(&s.weeks[3]),
            [local_row(3.5, 515, 3), opus_row(3.0, 150, 2)]
        );
        assert_eq!(rows(&s.weeks[2]), [opus_row(10.0, 1, 1)]);
        assert_eq!(
            rows(&s.months[3]),
            [opus_row(13.0, 151, 3), local_row(3.5, 515, 3)]
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn spend_bucket_without_unpriced_deserializes() {
        let b: SpendBucket = serde_json::from_value(serde_json::json!({
            "start": "2026-11-27", "label": "Fri 27", "dollars": 1.0, "tokens": 5, "calls": 1
        }))
        .unwrap();
        assert_eq!(b.unpriced, 0);
    }

    #[test]
    fn no_spend_is_zero() {
        let s = summary(&BTreeMap::new(), date("2026-01-01"));
        assert_eq!(s.today.dollars, 0.0);
        assert_eq!(s.avg_day, 0.0);
        assert_eq!(s.since, None);
        assert_eq!(s.months[0].label, "Oct");
    }
}
