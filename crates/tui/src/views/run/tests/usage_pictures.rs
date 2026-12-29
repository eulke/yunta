//! What the window of a run says of what it uses: the meter of its header and its card in every
//! state, and the rest where a case of the shared script leaves it.
//!
//! Reached by: `crates/testkit/data/run_window_script.json`, `crates/render/src/run_window.rs`, `crates/render/src/run_window/**`, `crates/render/src/usage.rs`, `crates/domain/src/meter.rs`, `crates/protocol/src/usage.rs`

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use yunta_testkit::run_window::{RunWindowScript, Step};

use super::script::Driver;
use super::*;
use crate::usage_cases::states;
use crate::views::tests::pictures::{hold, hold_at_one_size, popup, Picture};

/// Rows for the whole card.
const WHOLE_CARD: u16 = 40;

/// Rows for the whole record of what a run used.
const WHOLE_RECORD: u16 = 50;

/// The window after the first `steps` of the case `name`. The driver reads a terminal with no
/// color, so [`painted`] gives it the one of the picture.
pub(super) fn after<'a>(
    script: &'a RunWindowScript,
    (name, steps): (&str, usize),
    size: (u16, u16),
) -> Driver<'a> {
    let theme = TuiTheme::plain_unicode();
    let mut cases = script.cases.iter();
    let case = cases.find(|case| case.name == name).expect("the case");
    let mut driver = Driver::new(script, case, size, &theme).expect("the case starts");
    for step in case.steps.iter().take(steps) {
        let taken = driver.take(step);
        taken.unwrap_or_else(|why| panic!("{name}, {step:?}: {why}"));
    }
    driver
}

/// What `window` paints on a terminal of `theme`.
fn painted(window: &Terminal, theme: &TuiTheme) -> Buffer {
    let mut window = window.clone();
    window.theme = theme.clone();
    let grid = window.paint();
    grid.backend().buffer().clone()
}

/// The whole window after the first steps of each case.
#[track_caller]
pub(super) fn hold_cases(name: &str, cases: &[(&str, &str, usize)], rows: Option<u16>) {
    let script = RunWindowScript::load().expect("the script of a run's window parses");
    hold(name, |theme, (columns, own)| {
        let size = (columns, rows.unwrap_or(own));
        let taken = cases.iter().map(|(what, case, steps)| {
            let driver = after(&script, (case, *steps), size);
            Picture::whole(what, painted(&driver.at, theme))
        });
        taken.collect()
    });
}

/// The run of `spending` in its window on a terminal of `size`, when its usage is in each state.
fn in_every_state(script: &RunWindowScript, size: (u16, u16)) -> Vec<(&'static str, Driver<'_>)> {
    let windows = states().into_iter().map(|(state, run)| {
        let case = ("the_header_says_what_the_run_spends", 0);
        let mut driver = after(script, case, size);
        driver.here.run.usage = run.usage;
        driver.here.run.status = run.status;
        driver.take(&Step::Open {}).expect("the window opens");
        (state, driver)
    });
    windows.collect()
}

#[test]
fn the_header_says_what_the_run_used_in_every_state() {
    let script = RunWindowScript::load().expect("the script of a run's window parses");
    hold("run-header", |theme, size| {
        let windows = in_every_state(&script, size).into_iter();
        let taken = windows.map(|(state, driver)| {
            let line = driver.at.clone().look().line;
            let rows = u16::try_from(line).expect("a row") - 1;
            let header = Rect::new(0, 1, driver.at.size.0, rows);
            Picture::of(state, painted(&driver.at, theme), header)
        });
        taken.collect()
    });
}

#[test]
fn the_card_says_what_the_run_used_in_every_state() {
    let script = RunWindowScript::load().expect("the script of a run's window parses");
    hold_at_one_size("run-card", |theme, (columns, _)| {
        let mut windows = in_every_state(&script, (columns, WHOLE_CARD));
        windows.retain(|(_, driver)| driver.here.run.usage.meter.is_some());
        let taken = windows.into_iter().map(|(state, mut driver)| {
            let opened = driver.take(&Step::OpenUsage {});
            opened.unwrap_or_else(|why| panic!("{state}: {why}"));
            let grid = painted(&driver.at, theme);
            let card = popup(&grid, "Usage", theme).expect("the card");
            Picture::of(state, grid, card)
        });
        taken.collect()
    });
}

#[test]
fn a_run_at_work_says_what_each_step_used() {
    let cases = [
        ("near its limit", "a_step_says_what_it_cost", 1),
        (
            "no limit",
            "an_agent_with_no_limit_of_its_own_says_what_it_spent",
            1,
        ),
        (
            "prices hidden",
            "who_may_not_see_prices_reads_how_close_it_is",
            1,
        ),
        (
            "the card, near its limit",
            "the_meter_opens_into_what_it_is_made_of",
            4,
        ),
        ("delivered", "the_result_says_what_the_run_cost", 1),
    ];
    hold_cases("run-steps", &cases, None);
}

#[test]
fn a_limit_that_was_reached_shows_its_amounts() {
    let reached = "a_limit_that_was_reached_offers_amounts_to_tap";
    let hidden = "who_may_not_see_prices_can_grant_what_is_proposed";
    let cases = [
        ("the amount the daemon proposes", reached, 3),
        ("another amount", reached, 6),
        ("what signs it", reached, 11),
        ("prices hidden", hidden, 2),
        ("what signs it, prices hidden", hidden, 6),
        (
            "the limit of the project",
            "a_limit_of_the_project_says_when_it_starts_again",
            2,
        ),
    ];
    hold_cases("run-limit-reached", &cases, None);
}

#[test]
fn raising_a_limit_shows_where_it_leaves_it() {
    let raises = "the_card_raises_the_limit_of_the_run";
    let cases = [
        ("before the daemon answers", raises, 7),
        ("the amount the daemon proposes", raises, 9),
        ("another amount", raises, 13),
        ("no amount", "an_amount_that_raises_nothing_says_why", 9),
        (
            "prices hidden",
            "who_may_not_see_prices_raises_the_limit_as_proposed",
            6,
        ),
    ];
    hold_cases("run-raise-limit", &cases, None);
}

#[test]
fn work_that_may_not_fit_shows_what_it_may_use() {
    let cases = [("before it goes on", "work_that_may_not_fit_says_so", 2)];
    hold_cases("run-may-not-fit", &cases, None);
}

#[test]
fn the_record_says_what_each_model_step_and_session_used() {
    let cases = [("its usage", "the_card_goes_on_in_the_record", 3)];
    hold_cases("run-record", &cases, Some(WHOLE_RECORD));
}

#[test]
fn the_side_chat_says_what_it_used_of_its_day() {
    let case = "the_side_chat_says_how_close_the_day_is_to_its_limit";
    let cases = [
        ("far from the limit of the day", case, 3),
        ("near the limit of the day", case, 5),
    ];
    hold_cases("side-chat", &cases, None);
}
