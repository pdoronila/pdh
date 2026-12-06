//! A 5-field cron expression (ADR 0041): minute, hour, day of month,
//! month, day of week; `*`, `n`, `a-b`, `*/s`, `a-b/s` and comma lists, and
//! the aliases `@hourly`, `@daily`, `@weekly`, `@monthly`.

use chrono::{DateTime, Datelike, Duration, NaiveDateTime, TimeZone, Timelike};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minutes: u64,
    hours: u32,
    /// Bits 1-31.
    dom: u32,
    /// Bits 1-12.
    months: u16,
    /// Bits 0-6 (Sunday = 0).
    dow: u8,
    dom_any: bool,
    dow_any: bool,
}

/// One field's set of values as a bit mask, and whether it was `*`.
fn field(text: &str, name: &str, lo: u32, hi: u32) -> Result<(u64, bool), String> {
    let mut bits = 0u64;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => {
                let step: u32 = s
                    .parse()
                    .map_err(|_| format!("{name} step `{s}` is not a number"))?;
                if step == 0 {
                    return Err(format!("{name} step is 0"));
                }
                (r, step)
            }
            None => (part, 1),
        };
        let num = |s: &str| -> Result<u32, String> {
            let n: u32 = s
                .parse()
                .map_err(|_| format!("{name} `{s}` is not a number"))?;
            if n < lo || n > hi {
                return Err(format!("{name} {n} is out of {lo}-{hi}"));
            }
            Ok(n)
        };
        let (a, b) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            let (a, b) = (num(a)?, num(b)?);
            if a > b {
                return Err(format!("{name} range {a}-{b} runs backwards"));
            }
            (a, b)
        } else {
            let n = num(range)?;
            // `n/s` means from n to the end.
            (n, if step > 1 { hi } else { n })
        };
        let mut v = a;
        while v <= b {
            bits |= 1 << v;
            v += step;
        }
    }
    // Vixie cron: a field starting with `*` (also `*/n`) is unrestricted.
    Ok((bits, text.starts_with('*')))
}

/// Parses a cron expression.
pub fn parse(text: &str) -> Result<Cron, String> {
    let text = text.trim();
    let expanded = match text {
        "@hourly" => "0 * * * *",
        "@daily" | "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        "@monthly" => "0 0 1 * *",
        other => other,
    };
    let fields: Vec<&str> = expanded.split_whitespace().collect();
    let [mi, h, dom, mo, dow] = fields.as_slice() else {
        return Err(format!(
            "a cron expression has 5 fields (minute hour day month weekday), not {}",
            fields.len()
        ));
    };
    let (minutes, _) = field(mi, "minute", 0, 59)?;
    let (hours, _) = field(h, "hour", 0, 23)?;
    let (dom, dom_any) = field(dom, "day of month", 1, 31)?;
    let (months, _) = field(mo, "month", 1, 12)?;
    let (mut dow, dow_any) = field(dow, "day of week", 0, 7)?;
    if dow & (1 << 7) != 0 {
        dow = (dow | 1) & 0x7f;
    }
    Ok(Cron {
        minutes,
        hours: hours as u32,
        dom: dom as u32,
        months: months as u16,
        dow: dow as u8,
        dom_any,
        dow_any,
    })
}

impl Cron {
    fn day_matches(&self, t: &NaiveDateTime) -> bool {
        if self.months & (1 << t.month()) == 0 {
            return false;
        }
        let dom = self.dom & (1 << t.day()) != 0;
        let dow = self.dow & (1 << t.weekday().num_days_from_sunday()) != 0;
        if !self.dom_any && !self.dow_any {
            dom || dow
        } else {
            dom && dow
        }
    }

    fn time_matches(&self, t: &NaiveDateTime) -> bool {
        self.minutes & (1 << t.minute()) != 0 && self.hours & (1 << t.hour()) != 0
    }

    /// The first matching minute strictly after `t` (seconds zeroed), in
    /// `t`'s time zone; `None` when nothing matches within 4 years.
    pub fn next_after<Tz: TimeZone>(&self, t: &DateTime<Tz>) -> Option<DateTime<Tz>> {
        let start = t.naive_local();
        let mut n = start.with_second(0)?.with_nanosecond(0)? + Duration::minutes(1);
        let end = start + Duration::days(4 * 366);
        while n < end {
            if !self.day_matches(&n) {
                n = n.date().succ_opt()?.and_hms_opt(0, 0, 0)?;
                continue;
            }
            if self.time_matches(&n)
                && let Some(local) = t.timezone().from_local_datetime(&n).earliest()
            {
                return Some(local);
            }
            n += Duration::minutes(1);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use chrono::Utc;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn cron_parses_fields_lists_ranges_and_steps() {
        let c = parse("*/15 1,3-5 * * 1-5/2").unwrap();
        assert_eq!(c.minutes, 1 | 1 << 15 | 1 << 30 | 1 << 45);
        assert_eq!(c.hours, 1 << 1 | 1 << 3 | 1 << 4 | 1 << 5);
        assert_eq!(c.dow, 1 << 1 | 1 << 3 | 1 << 5);
        assert!(c.dom_any && !c.dow_any);
        assert_eq!(parse("0 0 * * 7").unwrap().dow, 1, "7 is Sunday");
        assert_eq!(parse("@weekly").unwrap(), parse("0 0 * * 0").unwrap());
        assert_eq!(parse("@monthly").unwrap(), parse("0 0 1 * *").unwrap());
    }

    #[test]
    fn cron_rejects_bad_expressions() {
        assert_eq!(parse("61 * * * *").unwrap_err(), "minute 61 is out of 0-59");
        assert!(parse("* * *").unwrap_err().contains("5 fields"));
        assert!(parse("* * * 13 *").unwrap_err().contains("month 13"));
        assert!(parse("x * * * *").is_err());
    }

    #[test]
    fn cron_next_after_finds_the_next_minute() {
        let next = |c: &str, t: &str| parse(c).unwrap().next_after(&at(t)).unwrap();
        assert_eq!(
            next("*/15 * * * *", "2026-12-04T10:07:30Z"),
            at("2026-12-04T10:15:00Z")
        );
        // 2026-12-04 is a Friday.
        assert_eq!(
            next("0 3 * * 1-5", "2026-12-04T04:00:00Z"),
            at("2026-12-07T03:00:00Z")
        );
        assert_eq!(
            next("@daily", "2026-12-04T23:59:00Z"),
            at("2026-12-05T00:00:00Z")
        );
        assert_eq!(
            next("0 * * * *", "2026-12-04T10:00:00Z"),
            at("2026-12-04T11:00:00Z")
        );
    }

    #[test]
    fn cron_dom_or_dow_when_both_restricted() {
        // The 15th or a Monday: from Friday the 4th, Monday the 7th comes first.
        let c = parse("0 0 15 * 1").unwrap();
        assert_eq!(
            c.next_after(&at("2026-12-04T12:00:00Z")).unwrap(),
            at("2026-12-07T00:00:00Z")
        );
        // Only the day of month restricted: the 15th, whatever the weekday.
        let c = parse("0 0 15 * *").unwrap();
        assert_eq!(
            c.next_after(&at("2026-12-04T12:00:00Z")).unwrap(),
            at("2026-12-15T00:00:00Z")
        );
    }
}
