//! Numbers as a person says them: how long, until when, how much, how many.
//!
//! A number is said as finely as it is known and no finer. A length goes to the minute, the half
//! hour or the day; a range opens outwards; room is rounded down, so nobody counts on time that is
//! not there; and a cost nobody paid yet goes to the coin a person would round it to.

use std::fmt::{self, Write as _};

use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;
use jiff::{Span, ToSpan as _};

use super::written::Amount;
use crate::breakdown::counted;
use crate::id::{Timestamp, SECS_PER_DAY, SECS_PER_HOUR, SECS_PER_MINUTE};
use crate::spend::Usd;

/// Work is planned by the half hour when it takes a morning, and by the minute when it takes less.
const HALF_HOUR: u64 = SECS_PER_HOUR / 2;
/// Nobody plans to the minute what takes over an hour and a half.
const MINUTES_UNTIL: u64 = 90 * SECS_PER_MINUTE;
/// Half an hour says something of a working day and nothing of a longer one.
const HALF_HOURS_UNTIL: u64 = 10 * SECS_PER_HOUR;
/// A day and a half: past it, a person counts days.
const HOURS_UNTIL: u64 = 36 * SECS_PER_HOUR;
/// Two weeks: past it, room is counted in weeks.
const DAYS_UNTIL: u64 = 14;
/// A plan this long, or shorter, is told by its weekdays, since none of them comes twice.
pub(super) const DAYS_OF_A_WEEK: u64 = 7;
/// The months of the calendar.
const MONTHS_OF_A_YEAR: i64 = 12;

/// What a plan counts its time in. Its lanes, its steps and its facts share it, so a reader never
/// adds minutes to days.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scale {
    Minutes,
    Hours,
    /// The first day is `day 1`.
    Days,
    /// A few days of the calendar, known by their weekday.
    Week,
    Dates,
}

impl Scale {
    /// The one for a plan of `length` seconds, which `dated` says whether it has dates. All that
    /// happens on one day has the same one, which would tell no step from another.
    #[must_use]
    pub const fn of(length: u64, dated: bool) -> Self {
        let dated = dated && length > SECS_PER_DAY;
        match length {
            _ if dated && length <= DAYS_OF_A_WEEK * SECS_PER_DAY => Self::Week,
            _ if dated => Self::Dates,
            _ if length < MINUTES_UNTIL => Self::Minutes,
            _ if length < HOURS_UNTIL => Self::Hours,
            _ => Self::Days,
        }
    }

    /// The smallest difference it tells.
    pub(super) const fn grain(self) -> u64 {
        match self {
            Self::Minutes => SECS_PER_MINUTE,
            Self::Hours => HALF_HOUR,
            Self::Days | Self::Week | Self::Dates => SECS_PER_DAY,
        }
    }
}

/// How long something takes: `9 min`, `2 h 30 min`, `12 h`, `10 days`. At least the smallest step
/// of its size, since nothing takes no time.
#[must_use]
pub fn length(seconds: u64) -> String {
    let grain = match seconds {
        _ if seconds > 0 && seconds.is_multiple_of(SECS_PER_DAY) => SECS_PER_DAY,
        _ if seconds < MINUTES_UNTIL => SECS_PER_MINUTE,
        _ if seconds < HALF_HOURS_UNTIL => HALF_HOUR,
        _ if seconds < HOURS_UNTIL => SECS_PER_HOUR,
        _ => SECS_PER_DAY,
    };
    said(nearest(seconds, grain).max(grain), grain)
}

/// How long something may take, with its two ends as a person reads them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    from: u64,
    to: u64,
    grain: u64,
}

impl Range {
    /// From `low` to `high`, opened outwards. One length when both are the same.
    #[must_use]
    pub fn between(low: u64, high: u64) -> Self {
        /// Under this, five minutes more or less is most of it.
        const SHORT: u64 = 10 * SECS_PER_MINUTE;
        let high = high.max(low);
        let grain = match high {
            _ if high < SHORT => SECS_PER_MINUTE,
            _ if high < MINUTES_UNTIL => 5 * SECS_PER_MINUTE,
            _ if high < HALF_HOURS_UNTIL => HALF_HOUR,
            _ if high < HOURS_UNTIL => SECS_PER_HOUR,
            _ => SECS_PER_DAY,
        };
        let (from, to) = (low / grain * grain, high.div_ceil(grain) * grain);
        if low == high || from == to {
            let about = nearest(high, grain).max(grain);
            return Self {
                from: about,
                to: about,
                grain,
            };
        }
        Self { from, to, grain }
    }

    /// How much longer than `was` it is, with whether it is longer or shorter: what is left of
    /// taking one away from the other as they are read. `None` when they read the same.
    #[must_use]
    pub fn longer_than(self, was: Self) -> Option<(String, bool)> {
        let ends = [(self.to, was.to), (self.from, was.from)];
        let (now, was) = ends.into_iter().find(|(now, was)| now != was)?;
        Some((length(now.abs_diff(was)), now > was))
    }
}

/// `20 to 30 min`, `up to 30 min`. `about 20 min` when both ends are the same.
impl fmt::Display for Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let to = said(self.to, self.grain);
        if self.from == self.to {
            return write!(f, "about {to}");
        }
        if self.from == 0 {
            return write!(f, "up to {to}");
        }
        let from = said(self.from, self.grain);
        // The unit once, when each has only that one: `2 to 4 h`, and `1 h 30 min to 2 h 30 min`.
        match (from.split_once(' '), to.split_once(' ')) {
            (Some((count, unit)), Some((_, same)))
                if !unit.contains(' ')
                    && unit.trim_end_matches('s') == same.trim_end_matches('s') =>
            {
                write!(f, "{count} to {to}")
            }
            _ => write!(f, "{from} to {to}"),
        }
    }
}

/// How much later something can end: `4 min to spare`, `1 day to spare`, `7 weeks to spare`.
/// `None` for less than what `scale` tells.
#[must_use]
pub fn to_spare(seconds: u64, scale: Scale) -> Option<String> {
    let grain = scale.grain();
    let whole = seconds / grain * grain;
    let days = whole / SECS_PER_DAY;
    match whole {
        0 => None,
        _ if grain == SECS_PER_DAY && days >= DAYS_UNTIL => {
            let weeks = usize::try_from(days / DAYS_OF_A_WEEK).unwrap_or(usize::MAX);
            Some(format!("{} to spare", counted(weeks, "week", "weeks")))
        }
        _ => Some(format!("{} to spare", said(whole, grain))),
    }
}

/// How long after its day something of a plan with dates happens: `1 day late`. `None` for less
/// than a day.
#[must_use]
pub fn late(seconds: u64) -> Option<String> {
    let days = usize::try_from(seconds / SECS_PER_DAY).unwrap_or(usize::MAX);
    (days > 0).then(|| format!("{} late", counted(days, "day", "days")))
}

/// `seconds`, a whole count of `grain`, in the unit a person counts it in.
fn said(seconds: u64, grain: u64) -> String {
    if grain == SECS_PER_DAY {
        let days = usize::try_from(seconds / SECS_PER_DAY).unwrap_or(usize::MAX);
        return counted(days, "day", "days");
    }
    let (hours, minutes) = (
        seconds / SECS_PER_HOUR,
        seconds % SECS_PER_HOUR / SECS_PER_MINUTE,
    );
    match (hours, minutes) {
        _ if grain < HALF_HOUR => format!("{} min", seconds / SECS_PER_MINUTE),
        (0, minutes) => format!("{minutes} min"),
        (hours, 0) => format!("{hours} h"),
        (hours, minutes) => format!("{hours} h {minutes} min"),
    }
}

const fn nearest(seconds: u64, grain: u64) -> u64 {
    seconds.saturating_add(grain / 2) / grain * grain
}

/// The day that starts `days` after `first`.
#[must_use]
pub fn day_after(first: Date, days: u64) -> Date {
    let span: Option<Span> = i64::try_from(days)
        .ok()
        .and_then(|days| Span::new().try_days(days).ok());
    first.saturating_add(span.unwrap_or_else(|| 0.days()))
}

/// How many months begin after `first` and up to `last`.
pub(super) fn months_between(first: Date, last: Date) -> u64 {
    let month = |date: Date| i64::from(date.year()) * MONTHS_OF_A_YEAR + i64::from(date.month());
    u64::try_from(month(last) - month(first)).unwrap_or(0)
}

/// How many days after `first` begins the month that is `months` after its own.
pub(super) fn days_to_month(first: Date, months: u64) -> u64 {
    let span = i64::try_from(months).ok();
    let span = span.and_then(|months| Span::new().try_months(months).ok());
    let begins = first
        .first_of_month()
        .saturating_add(span.unwrap_or_default());
    let days = first.until(begins).map_or(0, |span| span.get_days());
    u64::try_from(days).unwrap_or(0)
}

/// `4 Jan`, with its year when it is not `year`.
#[must_use]
pub fn day(date: Date, year: i16) -> String {
    in_year(date.strftime("%-d %b").to_string(), date, year)
}

/// `4 Jan`, `4 to 9 Jan`, `12 Jan to 26 Feb`.
#[must_use]
pub fn days(from: Date, to: Date, year: i16) -> String {
    let same_month = (from.year(), from.month()) == (to.year(), to.month());
    match from {
        _ if from >= to => day(from, year),
        _ if same_month => format!("{} to {}", from.day(), day(to, year)),
        _ => format!("{} to {}", day(from, year), day(to, year)),
    }
}

/// The date a plan is about: `Sat 13 March`, `14 to 16 April`, `30 April to 2 May`.
#[must_use]
pub fn key_date(on: Date, until: Option<Date>, year: i16) -> String {
    let long = |date: Date| in_year(date.strftime("%-d %B").to_string(), date, year);
    match until.filter(|until| *until > on) {
        None => format!("{} {}", on.strftime("%a"), long(on)),
        Some(until) if (on.year(), on.month()) == (until.year(), until.month()) => {
            format!("{} to {}", on.day(), long(until))
        }
        Some(until) => format!("{} to {}", long(on), long(until)),
    }
}

/// `11 January`.
#[must_use]
pub fn whole_day(date: Date, year: i16) -> String {
    in_year(date.strftime("%-d %B").to_string(), date, year)
}

/// `Monday 11 January`.
#[must_use]
pub fn weekday_and_day(date: Date, year: i16) -> String {
    format!("{} {}", weekday(date), whole_day(date, year))
}

/// `Monday`.
#[must_use]
pub fn weekday(date: Date) -> String {
    date.strftime("%A").to_string()
}

/// What a run held until `at` says to whoever reads it at `now` in `zone`: `Resumes Friday at
/// 9:30`. A day that begins says no hour, and one a week away or more says its date.
#[must_use]
pub fn resumes(at: Timestamp, now: Timestamp, zone: &TimeZone) -> String {
    let there = |moment: Timestamp| {
        let moment = jiff::Timestamp::from_millisecond(moment.as_millis()).ok()?;
        Some(moment.to_zoned_datetime(zone.clone()).datetime())
    };
    let (Some(then), Some(today)) = (there(at).filter(|_| at > now), there(now)) else {
        return "Resumes any moment".to_owned();
    };
    let (then, hour) = (then.date(), then.time());
    let days = today
        .date()
        .until(then)
        .map_or(i32::MAX, |span| span.get_days());
    let day = match days {
        0 => "today".to_owned(),
        1 => "tomorrow".to_owned(),
        2..=6 => weekday(then),
        _ => weekday_and_day(then, today.year()),
    };
    match hour == Time::midnight() {
        true => format!("Resumes {day}"),
        false => format!("Resumes {day} at {}", hour.strftime("%-H:%M")),
    }
}

/// `Mon`.
#[must_use]
pub fn short_weekday(date: Date) -> String {
    date.strftime("%a").to_string()
}

fn in_year(mut says: String, date: Date, year: i16) -> String {
    if date.year() != year {
        // Writing to a `String` does not fail.
        write!(says, " {}", date.year()).unwrap_or_default();
    }
    says
}

/// `$48,300`, `-$12`.
#[must_use]
pub fn money(sign: &str, amount: Amount) -> String {
    let says = amount.to_string();
    match says.strip_prefix('-') {
        Some(size) => format!("-{sign}{size}"),
        None => format!("{sign}{says}"),
    }
}

/// A cost nobody paid yet, as finely as a person would guess it: to 5 cents under a dollar, to 10
/// under ten, and to the dollar over that.
#[must_use]
pub const fn rough(cost: Usd) -> Amount {
    let cents = cost.as_read().micros() / Usd::CENT.micros();
    let grain = match cents {
        0..100 => 5,
        100..1_000 => 10,
        _ => 100,
    };
    let whole = (cents + grain / 2) / grain * grain;
    // What costs something is never said to cost nothing.
    let whole = if whole == 0 && !cost.is_zero() {
        grain
    } else {
        whole
    };
    Amount::from_hundredths(0_i64.saturating_add_unsigned(whole))
}

/// The name of several of them, from the name of one: only its last word changes.
#[must_use]
pub fn plural(one: &str) -> String {
    let (before, last) = one.rsplit_once(' ').map_or(("", one), |(before, last)| {
        // The space goes with what stays as it is.
        (one.get(..=before.len()).unwrap_or(before), last)
    });
    let irregular = match last {
        "person" => Some("people"),
        "child" => Some("children"),
        "man" => Some("men"),
        "woman" => Some("women"),
        _ => None,
    };
    if let Some(many) = irregular {
        return format!("{before}{many}");
    }
    let vowel_before_y = ["ay", "ey", "oy", "uy"]
        .iter()
        .any(|end| last.ends_with(end));
    match last.strip_suffix('y') {
        Some(stem) if !vowel_before_y => format!("{before}{stem}ies"),
        _ if ["s", "x", "ch", "sh"].iter().any(|end| last.ends_with(end)) => {
            format!("{before}{last}es")
        }
        _ => format!("{before}{last}s"),
    }
}

/// Which one of several, in letters while it is a small number: `second`, `12th`.
#[must_use]
pub fn nth(count: usize) -> String {
    const WORDS: [&str; 10] = [
        "first", "second", "third", "fourth", "fifth", "sixth", "seventh", "eighth", "ninth",
        "tenth",
    ];
    let word = count.checked_sub(1).and_then(|at| WORDS.get(at));
    word.map_or_else(
        || {
            let ends = match (count % 100, count % 10) {
                (11..=13, _) => "th",
                (_, 1) => "st",
                (_, 2) => "nd",
                (_, 3) => "rd",
                _ => "th",
            };
            format!("{count}{ends}")
        },
        |word| (*word).to_owned(),
    )
}

/// Whether `text` ends as a sentence does, whatever closes after its stop: `“It stops.”`.
#[must_use]
pub fn is_a_sentence(text: &str) -> bool {
    let bare = text.trim_end_matches(['”', '"', '’', ')', '`', ' ']);
    bare.ends_with(['.', '!', '?', '…', ':'])
}

/// `text` as a sentence of its own, for other words to follow it: with a stop when it has none.
#[must_use]
pub fn sentence(text: &str) -> String {
    let text = text.trim_end();
    let stop = if is_a_sentence(text) { "" } else { "." };
    format!("{text}{stop}")
}

/// A small number in letters, as it reads inside a sentence: `the other two ways`.
#[must_use]
pub fn spelled(count: usize) -> String {
    const WORDS: [&str; 10] = [
        "no", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
    ];
    WORDS
        .get(count)
        .map_or_else(|| count.to_string(), |word| (*word).to_owned())
}
