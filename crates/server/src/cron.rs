//! Five-field UTC cron expression parser and schedule slot matcher backed by
//! `croner` and `jiff`.
//!
//! Supports standard five-field Vixie syntax (`minute hour dom month dow`) with
//! wildcards (`*`), steps (`*/n`, `a-b/n`, `a/n`), ranges (`a-b`), lists
//! (`a,b,c`), named months (`JAN`–`DEC`), named weekdays (`SUN`–`SAT`, with
//! both `0` and `7` accepted for Sunday), and shorthand macros (`@hourly`,
//! `@daily`, `@midnight`, `@weekly`, `@monthly`, `@yearly`, `@annually`).

use croner::parser::{CronParser, Seconds};
use croner::Cron;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::Timestamp;

/// Milliseconds in one UTC minute (`60_000`).
pub const MILLIS_PER_MINUTE: i64 = 60_000;

/// Parsed five-field UTC cron schedule.
#[derive(Debug, Clone)]
pub struct CronSchedule {
    inner: Cron,
}

impl CronSchedule {
    /// Parses a five-field cron expression or `@hourly`/`@daily`/`@weekly`/`@monthly`/`@yearly` macro.
    pub fn parse(expr: &str) -> Result<Self, String> {
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            return Err("cron expression cannot be empty".to_string());
        }
        let expanded = match trimmed.to_ascii_lowercase().as_str() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            _ => trimmed,
        };
        let parser = CronParser::builder()
            .seconds(Seconds::Disallowed)
            .dom_and_dow(false)
            .build();
        let inner = parser
            .parse(expanded)
            .map_err(|err| format!("invalid cron expression `{trimmed}`: {err}"))?;
        Ok(Self { inner })
    }

    /// Returns `true` if `epoch_ms` falls in a UTC minute matching this schedule.
    #[must_use]
    pub fn matches_utc(&self, epoch_ms: i64) -> bool {
        let minute_aligned = epoch_ms.div_euclid(MILLIS_PER_MINUTE) * MILLIS_PER_MINUTE;
        let Some(dt) = epoch_ms_to_utc_datetime(minute_aligned) else {
            return false;
        };
        self.inner.is_time_matching(&dt).unwrap_or(false)
    }

    /// Lists UTC minute-aligned firing slot timestamps (`epoch_ms`) strictly greater
    /// than `from_exclusive_ms` and less than or equal to `to_inclusive_ms`, returning
    /// at most `max_slots` matches in ascending chronological order.
    #[must_use]
    pub fn slots_between(
        &self,
        from_exclusive_ms: i64,
        to_inclusive_ms: i64,
        max_slots: usize,
    ) -> Vec<i64> {
        if to_inclusive_ms <= from_exclusive_ms || max_slots == 0 {
            return Vec::new();
        }
        let from_minute = from_exclusive_ms.div_euclid(MILLIS_PER_MINUTE) * MILLIS_PER_MINUTE;
        let to_minute = to_inclusive_ms.div_euclid(MILLIS_PER_MINUTE) * MILLIS_PER_MINUTE;
        if to_minute <= from_minute {
            return Vec::new();
        }
        let Some(start_dt) = epoch_ms_to_utc_datetime(from_minute) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        for occurrence in self.inner.iter_after(start_dt) {
            let Some(slot_ms) = utc_datetime_to_epoch_ms(occurrence) else {
                break;
            };
            if slot_ms > to_minute {
                break;
            }
            if slot_ms > from_exclusive_ms {
                out.push(slot_ms);
                if out.len() >= max_slots {
                    break;
                }
            }
        }
        out
    }

    /// Returns the most recent UTC minute-aligned slot `<= to_inclusive_ms` strictly
    /// after `from_exclusive_ms`, if any exists.
    #[must_use]
    pub fn latest_slot_between(&self, from_exclusive_ms: i64, to_inclusive_ms: i64) -> Option<i64> {
        if to_inclusive_ms <= from_exclusive_ms {
            return None;
        }
        let to_minute = to_inclusive_ms.div_euclid(MILLIS_PER_MINUTE) * MILLIS_PER_MINUTE;
        let end_dt = epoch_ms_to_utc_datetime(to_minute)?;
        let prev = self.inner.find_previous_occurrence(&end_dt, true).ok()?;
        let slot_ms = utc_datetime_to_epoch_ms(prev)?;
        (slot_ms > from_exclusive_ms && slot_ms <= to_inclusive_ms).then_some(slot_ms)
    }
}

fn epoch_ms_to_utc_datetime(epoch_ms: i64) -> Option<DateTime> {
    let ts = Timestamp::from_millisecond(epoch_ms).ok()?;
    Some(ts.to_zoned_datetime(TimeZone::UTC).datetime())
}

fn utc_datetime_to_epoch_ms(dt: DateTime) -> Option<i64> {
    let zoned = dt.to_zoned_datetime(TimeZone::UTC).ok()?;
    Some(zoned.timestamp().as_millisecond())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(year: i16, month: i8, day: i8, hour: i8, min: i8) -> i64 {
        DateTime::new(year, month, day, hour, min, 0, 0)
            .expect("valid test date")
            .to_zoned_datetime(TimeZone::UTC)
            .expect("UTC zoned")
            .timestamp()
            .as_millisecond()
    }

    #[test]
    fn parses_standard_ranges_steps_names_and_macros() {
        let every_five = CronSchedule::parse("*/5 * * * *").unwrap();
        assert!(every_five.matches_utc(ms(2026, 4, 15, 10, 0)));
        assert!(every_five.matches_utc(ms(2026, 4, 15, 10, 15)));
        assert!(!every_five.matches_utc(ms(2026, 4, 15, 10, 16)));

        let weekday_morning = CronSchedule::parse("30 9 * JAN-DEC MON-FRI").unwrap();
        // 2026-04-15 is a Wednesday.
        assert!(weekday_morning.matches_utc(ms(2026, 4, 15, 9, 30)));
        // 2026-04-19 is a Sunday.
        assert!(!weekday_morning.matches_utc(ms(2026, 4, 19, 9, 30)));

        let sunday_7 = CronSchedule::parse("0 12 * * 7").unwrap();
        assert!(sunday_7.matches_utc(ms(2026, 4, 19, 12, 0)));

        let daily = CronSchedule::parse("@daily").unwrap();
        assert!(daily.matches_utc(ms(2026, 1, 1, 0, 0)));
        assert!(!daily.matches_utc(ms(2026, 1, 1, 0, 1)));
    }

    #[test]
    fn vixie_dom_and_dow_union_semantics() {
        // 15th of the month OR Sunday at 00:00.
        let sched = CronSchedule::parse("0 0 15 * SUN").unwrap();
        // 2026-04-15 is Wednesday -> matches DOM.
        assert!(sched.matches_utc(ms(2026, 4, 15, 0, 0)));
        // 2026-04-19 is Sunday -> matches DOW.
        assert!(sched.matches_utc(ms(2026, 4, 19, 0, 0)));
        // 2026-04-16 is Thursday -> matches neither.
        assert!(!sched.matches_utc(ms(2026, 4, 16, 0, 0)));
    }

    #[test]
    fn rejects_invalid_cron_expressions() {
        assert!(CronSchedule::parse("").is_err());
        assert!(CronSchedule::parse("* * *").is_err());
        assert!(CronSchedule::parse("60 * * * *").is_err());
        assert!(CronSchedule::parse("*/0 * * * *").is_err());
        assert!(CronSchedule::parse("10-5 * * * *").is_err());
        assert!(CronSchedule::parse("* * * FOO *").is_err());
    }

    #[test]
    fn enumerates_slots_between_and_latest_slot() {
        let sched = CronSchedule::parse("*/15 * * * *").unwrap();
        let from = ms(2026, 4, 15, 10, 0);
        let to = ms(2026, 4, 15, 11, 0);
        let slots = sched.slots_between(from, to, 16);
        assert_eq!(
            slots,
            vec![
                ms(2026, 4, 15, 10, 15),
                ms(2026, 4, 15, 10, 30),
                ms(2026, 4, 15, 10, 45),
                ms(2026, 4, 15, 11, 0),
            ]
        );
        assert_eq!(
            sched.latest_slot_between(from, to),
            Some(ms(2026, 4, 15, 11, 0))
        );
    }
}
