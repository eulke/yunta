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
use yunta_render::run_window::record::{Fact, RECORD};

pub(super) use events::{filters, Lines, Narrowed};
pub(super) use usage::shows_prices;

use super::evidence::Desk;
use super::piece::{NamedValue, Telling, Voice};
use crate::run_window::RecordSection;

pub(super) fn record(tell: &mut Telling, desk: &mut Desk, section: RecordSection) {
    tell.say("intro", 0., Voice::Soft, RECORD);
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

/// Facts as rows of names and values.
fn named(facts: Vec<Fact>) -> Vec<NamedValue> {
    let named = facts.into_iter().map(|fact| {
        let value = NamedValue::new(fact.name, fact.value);
        if fact.code {
            value.mono()
        } else {
            value
        }
    });
    named.collect()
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
}
