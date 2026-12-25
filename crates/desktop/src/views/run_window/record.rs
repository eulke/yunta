//! What the run wrote down: its events, its receipt, what it spent, its steps and where it works.
//! The thread is one reading of this. Here is all of it, for whoever checks one against the other.

mod details;
mod events;
mod receipt;
mod steps;
mod usage;

use gpui::SharedString;
use jiff::tz::TimeZone;
use yunta_domain::id::Timestamp;

pub(super) use events::{filters, Lines, Narrowed};

use super::evidence::Desk;
use super::piece::{Telling, Voice};
use crate::run_window::RecordSection;

/// What the page opens with, whatever its section.
const INTRO: &str = "The run’s own record, in order. The thread is drawn from it. Side chat \
                     questions never enter it.";

pub(super) fn record(tell: &mut Telling, desk: &mut Desk, section: RecordSection) {
    tell.say("intro", 0., Voice::Soft, INTRO);
    let Some(run) = tell.screen.window.run() else {
        return;
    };
    match section {
        RecordSection::Events => events::events(tell, desk, run),
        RecordSection::Receipt => receipt::receipt(tell, desk, run),
        RecordSection::Usage => usage::usage(tell, desk, run),
        RecordSection::Steps => steps::steps(tell, run),
        RecordSection::Details => details::details(tell, run),
    }
}

/// The id of the tab of `section`.
pub(super) fn tab(section: RecordSection) -> SharedString {
    format!("run-record-{}", section.label().to_lowercase()).into()
}

/// A moment on the reader's own clock: `Dec 24, 14:03:05`.
pub(super) fn on_the_clock(at: Timestamp) -> String {
    said_in(at, TimeZone::system())
}

fn said_in(at: Timestamp, zone: TimeZone) -> String {
    match jiff::Timestamp::from_millisecond(at.as_millis()) {
        Ok(at) => {
            let at = at.to_zoned_datetime(zone);
            at.strftime("%b %-d, %H:%M:%S").to_string()
        }
        Err(_) => at.as_millis().to_string(),
    }
}

/// `1234567` as `1,234,567`.
fn grouped(count: u64) -> String {
    let digits = count.to_string();
    let mut said = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            said.push(',');
        }
        said.push(digit);
    }
    said
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moment_is_said_on_the_clock_of_the_reader() {
        let at = Timestamp::from_millis(1_766_577_785_000);
        assert_eq!(said_in(at, TimeZone::UTC), "Dec 24, 12:03:05");
        let three_hours_behind = TimeZone::fixed(jiff::tz::offset(-3));
        assert_eq!(said_in(at, three_hours_behind), "Dec 24, 09:03:05");
    }

    #[test]
    fn a_count_is_said_by_thousands() {
        let said = [0, 999, 1_000, 1_234_567].map(grouped);
        assert_eq!(said, ["0", "999", "1,000", "1,234,567"]);
    }
}
