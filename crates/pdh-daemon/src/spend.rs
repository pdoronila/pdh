//! Spend across every session (ADR 0034 decision 4): `model.cost` events in
//! `$PDH_HOME/sessions/*/session.jsonl`, summed per local day by an index
//! that reads only what the logs gained since the last call.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Datelike, Days, Local, Months, NaiveDate, Utc};
use pdh_protocol::{SpendBucket, SpendSummary};
use serde::Deserialize;

/// The averages look back at most this many days.
const AVG_WINDOW_DAYS: i64 = 90;
/// What a line must contain to be parsed.
const NEEDLE: &str = "\"topic\":\"model.cost\"";

/// One local day's spend.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Day {
    pub dollars: f64,
    pub tokens: u64,
    pub calls: u64,
}

impl Day {
    fn add(&mut self, other: &Day) {
        self.dollars += other.dollars;
        self.tokens += other.tokens;
        self.calls += other.calls;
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
    dollars: Option<f64>,
    #[serde(default)]
    usage: Usage,
}

#[derive(Deserialize, Default)]
struct Usage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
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
        for log in logs {
            let state = self.logs.entry(log.clone()).or_default();
            if let Err(e) = read_more(&log, state) {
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
fn read_more(log: &Path, state: &mut LogState) -> std::io::Result<()> {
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
            state.days.entry(day).or_default().add(&Day {
                dollars: c.payload.dollars.unwrap_or(0.0),
                tokens: c.payload.usage.input_tokens + c.payload.usage.output_tokens,
                calls: 1,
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
    SpendBucket {
        start: start.format("%Y-%m-%d").to_string(),
        label,
        dollars: total.dollars,
        tokens: total.tokens,
        calls: total.calls,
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

    #[test]
    fn no_spend_is_zero() {
        let s = summary(&BTreeMap::new(), date("2026-01-01"));
        assert_eq!(s.today.dollars, 0.0);
        assert_eq!(s.avg_day, 0.0);
        assert_eq!(s.since, None);
        assert_eq!(s.months[0].label, "Oct");
    }
}
