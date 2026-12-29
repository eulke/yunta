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
use yunta_render::run_window::record::{Fact, FactValue, PLAN_STEPS, RECORD};

pub(super) use events::{filters, Lines, Narrowed};

use super::evidence::Desk;
use super::piece::{NamedValue, Telling, Voice};
use crate::run_window::RecordSection;
use crate::views::signs::{self, Things};
use crate::views::when::in_zone;

pub(super) fn record(tell: &mut Telling, desk: &mut Desk, section: RecordSection) {
    tell.say("intro", 0., Voice::Soft, RECORD);
    let Some(run) = tell.screen.window.run() else {
        return;
    };
    match section {
        RecordSection::Events => events::events(tell, desk, run),
        RecordSection::Receipt => receipt::receipt(tell, desk, run),
        RecordSection::Usage => usage::usage(tell, run),
        RecordSection::Steps => steps::steps(tell, run),
        RecordSection::Details => details::details(tell, run),
    }
}

pub(super) fn tab(section: RecordSection) -> SharedString {
    format!("run-record-{}", section.label().to_lowercase()).into()
}

/// A moment on the reader's own clock: `Dec 24, 14:03:05`.
pub(super) fn on_the_clock(at: Timestamp) -> String {
    said_in(at, TimeZone::system())
}

fn said_in(at: Timestamp, zone: TimeZone) -> String {
    match in_zone(at, &zone) {
        Some(at) => at.strftime("%b %-d, %H:%M:%S").to_string(),
        None => at.as_millis().to_string(),
    }
}

/// What the total of a fact counts.
fn counted_in(name: &str) -> Things {
    if name == PLAN_STEPS {
        signs::STEPS
    } else {
        signs::REVIEW_REPORTS
    }
}

fn named(facts: Vec<Fact>) -> Vec<NamedValue> {
    let named = facts.into_iter().map(|fact| match fact.value {
        FactValue::Words(words) => NamedValue::new(fact.name, words),
        FactValue::Code(code) => NamedValue::new(fact.name, code).mono(),
        FactValue::Filled(of) => NamedValue::filled(fact.name, of, counted_in(fact.name)),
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
