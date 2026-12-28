//! When something comes, by the clock of the person who reads it.

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::ZonedDateTime;
use yunta_domain::id::Timestamp;

/// In how many days a day of the week still says which one it is.
const DAYS_OF_A_NAME: i32 = 6;

/// When `at` is, beside now: `at 18:00`, `on Friday at 18:00`, `on January 12 at 18:00`.
pub(crate) fn when(at: Timestamp, now: Timestamp) -> String {
    said_in(at, now, &TimeZone::system())
}

/// When `at` was, beside now: `today at 09:12`, `on Friday at 09:12`.
pub(crate) fn day_and_time(at: Timestamp, now: Timestamp) -> String {
    let said = when(at, now);
    if said.starts_with("at ") {
        format!("today {said}")
    } else {
        said
    }
}

fn said_in(at: Timestamp, now: Timestamp, zone: &TimeZone) -> String {
    let (Some(at), Some(now)) = (in_zone(at, zone), in_zone(now, zone)) else {
        return format!("at {}", at.as_millis());
    };
    let time = at.strftime("%H:%M");
    match day(at.date(), now.date()) {
        Some(day) => format!("on {day} at {time}"),
        None => format!("at {time}"),
    }
}

/// `at` on the clocks of `zone`. `None` for a moment no calendar reaches.
pub(crate) fn in_zone(at: Timestamp, zone: &TimeZone) -> Option<ZonedDateTime> {
    let at = jiff::Timestamp::from_millisecond(at.as_millis()).ok()?;
    Some(at.to_zoned_datetime(zone.clone()))
}

/// `Friday`, `January 12`, or `None` for `today`.
fn day(of: Date, today: Date) -> Option<String> {
    if of == today {
        return None;
    }
    let days = (of - today).get_days().abs();
    let name = if days <= DAYS_OF_A_NAME {
        "%A"
    } else {
        "%B %-d"
    };
    Some(of.strftime(name).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_is_named_by_how_far_it_is() {
        // Wednesday, December 24 of 2025, at 12:03 in the zone of the test.
        let now = Timestamp::from_millis(1_766_577_785_000);
        let hours = |hours: i64| Timestamp::from_millis(now.as_millis() + hours * 3_600_000);
        let says = |at| said_in(at, now, &TimeZone::UTC);
        assert_eq!(says(hours(6)), "at 18:03");
        assert_eq!(says(hours(12)), "on Thursday at 00:03");
        assert_eq!(says(hours(6 * 24)), "on Tuesday at 12:03");
        assert_eq!(says(hours(7 * 24)), "on December 31 at 12:03");
    }

    #[test]
    fn it_is_said_on_the_clock_of_the_reader() {
        let now = Timestamp::from_millis(1_766_577_785_000);
        let eleven_hours_ahead = TimeZone::fixed(jiff::tz::offset(11));
        let in_an_hour = Timestamp::from_millis(now.as_millis() + 3_600_000);
        assert_eq!(said_in(in_an_hour, now, &TimeZone::UTC), "at 13:03");
        assert_eq!(
            said_in(in_an_hour, now, &eleven_hours_ahead),
            "on Thursday at 00:03"
        );
    }
}
