//! `budget-ledger@1` (world `service-plugin`): spend across sessions by day,
//! so the router can enforce per-day limits (self-improvement runs).
//!
//! One file per ledger and local date in the plugin's folder (`/data`, by
//! default `$PDH_HOME/budgets`): `/data/<ledger>/<YYYY-MM-DD>.jsonl`, one line
//! per model call. Every session appends to the same files. Methods:
//! - `add {ledger, tokens, dollars, agent?}` appends a line, logs
//!   `budget.ledger {ledger, date, tokens, dollars, agent}` and returns
//!   `today`;
//! - `today {ledger}` → `{ledger, date, tokens, dollars}`.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "service-plugin",
});

use std::io::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use exports::pdh::core::service::Guest;
use pdh::core::host;
use serde_json::{Value, json};

const DATA: &str = "/data";

fn ledger_name(args: &Value) -> Result<String, String> {
    let name = args["ledger"].as_str().unwrap_or("self-improvement");
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("bad ledger name {name:?}"));
    }
    Ok(name.to_owned())
}

/// `(year, month, day)` of a day count since 1970-01-01 (proleptic
/// Gregorian; Howard Hinnant's `civil_from_days`).
pub fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// `YYYY-MM-DD` for unix time `secs` shifted by `offset` seconds.
pub fn date(secs: i64, offset: i64) -> String {
    let (y, m, d) = civil((secs + offset).div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

/// RFC 3339 UTC time for unix time `secs`.
pub fn rfc3339(secs: i64) -> String {
    let rem = secs.rem_euclid(86_400);
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        date(secs, 0),
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn info() -> Value {
    serde_json::from_str(&host::session_info()).unwrap_or_default()
}

fn today_local() -> String {
    date(now(), info()["utc_offset_s"].as_i64().unwrap_or(0))
}

fn file(ledger: &str, date: &str) -> String {
    format!("{DATA}/{ledger}/{date}.jsonl")
}

/// Sums the lines of a ledger file.
pub fn total(text: &str) -> (u64, f64) {
    text.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .fold((0, 0.0), |(t, d), v| {
            (
                t + v["tokens"].as_u64().unwrap_or(0),
                d + v["dollars"].as_f64().unwrap_or(0.0),
            )
        })
}

fn today(args: &Value) -> Result<Value, String> {
    let ledger = ledger_name(args)?;
    let date = today_local();
    let (tokens, dollars) = std::fs::read_to_string(file(&ledger, &date))
        .map(|t| total(&t))
        .unwrap_or((0, 0.0));
    Ok(json!({ "ledger": ledger, "date": date, "tokens": tokens, "dollars": dollars }))
}

fn add(args: &Value) -> Result<Value, String> {
    let ledger = ledger_name(args)?;
    let date = today_local();
    let line = json!({
        "ts": rfc3339(now()),
        "tokens": args["tokens"].as_u64().unwrap_or(0),
        "dollars": args["dollars"].as_f64().unwrap_or(0.0),
        "agent": args["agent"],
        "session": info()["session"],
    });
    std::fs::create_dir_all(format!("{DATA}/{ledger}"))
        .map_err(|e| format!("{DATA}/{ledger}: {e} (is data:rw granted?)"))?;
    let path = file(&ledger, &date);
    // One short line per append: concurrent sessions don't interleave.
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("{path}: {e}"))?;
    f.write_all(format!("{line}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    host::emit(
        "budget.ledger",
        &json!({ "ledger": ledger, "date": date, "tokens": line["tokens"], "dollars": line["dollars"], "agent": line["agent"] })
            .to_string(),
    );
    today(args)
}

struct Ledger;

impl Guest for Ledger {
    async fn call(method: String, args: String) -> Result<String, String> {
        let args: Value = serde_json::from_str(&args).unwrap_or_default();
        match method.as_str() {
            "add" => add(&args),
            "today" => today(&args),
            other => Err(format!("unknown method {other}")),
        }
        .map(|v| v.to_string())
    }
}

export!(Ledger);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_follow_the_local_offset() {
        // 2026-11-19T23:30:00Z
        let t = 1_795_131_000;
        assert_eq!(rfc3339(t), "2026-11-19T23:30:00Z");
        assert_eq!(date(t, 0), "2026-11-19");
        assert_eq!(date(t, 3600), "2026-11-20");
        assert_eq!(date(t, -8 * 3600), "2026-11-19");
        assert_eq!(date(0, 0), "1970-01-01");
        assert_eq!(date(951_782_400, 0), "2000-02-29");
    }

    #[test]
    fn totals_skip_bad_lines_and_names_are_checked() {
        let text = "{\"tokens\":10,\"dollars\":0.5}\nnot json\n{\"tokens\":5,\"dollars\":0.25}\n";
        assert_eq!(total(text), (15, 0.75));
        assert!(ledger_name(&json!({ "ledger": "../x" })).is_err());
        assert_eq!(ledger_name(&json!({})).unwrap(), "self-improvement");
    }
}
