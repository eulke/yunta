//! What New run says of the limit of the run and of what the last ones used, where a case of the
//! shared script leaves it.
//!
//! Reached by: `crates/testkit/data/new_run_script.json`, `crates/render/src/new_run.rs`, `crates/render/src/usage.rs`, `crates/protocol/src/usage.rs`

use super::*;
use crate::views::render_app_to_buffer;
use crate::views::tests::pictures::{hold, Picture};

/// Where the picture is taken: the screen, or its limit open over it.
#[derive(Clone, Copy)]
enum At {
    Screen,
    Limit,
}

#[test]
fn the_limit_of_a_run_says_who_set_it_and_what_the_last_ones_used() {
    let beside = "the_limit_opens_beside_what_the_last_runs_used";
    let set_by = "the_limit_says_what_holds_and_who_set_it";
    let cases = [
        ("no limit", beside, 5, At::Limit),
        ("a limit of a person", beside, 11, At::Limit),
        ("a limit in tokens", beside, 20, At::Limit),
        ("set by others", set_by, 21, At::Limit),
        (
            "more than the organization allows",
            "an_organization_that_allows_less_says_how_much",
            8,
            At::Limit,
        ),
        (
            "an amount nobody can read",
            "an_amount_the_daemon_refuses_stays_with_its_words",
            8,
            At::Limit,
        ),
        (
            "runs with no price",
            "runs_with_no_price_show_their_tokens",
            6,
            At::Limit,
        ),
        (
            "nobody ran it",
            "a_workflow_nobody_ran_has_nothing_to_compare_with",
            6,
            At::Limit,
        ),
        ("a limit, closed", set_by, 11, At::Screen),
        (
            "a plan nearly used",
            "a_plan_of_a_model_that_was_changed_says_nothing_until_it_is_checked",
            6,
            At::Screen,
        ),
    ];
    let script = NewRunScript::load().expect("the New run script parses");
    // The driver reads its own terminal, which has no color. What it leaves is painted in the one
    // of the picture.
    let plain = TuiTheme::plain_unicode();
    let left = cases.iter().map(|(what, name, steps, at)| {
        let mut all = script.cases.iter();
        let case = all.find(|case| case.name == *name).expect("the case");
        let driver = Driver::on_lists(&script, &case.lists, WIDE, &plain);
        let mut driver = driver.expect("the case starts");
        for step in case.steps.iter().take(*steps) {
            let taken = driver.take(step);
            taken.unwrap_or_else(|why| panic!("{name}, {step:?}: {why}"));
        }
        match at {
            At::Screen => driver.close_lists(),
            At::Limit => drop(driver.limit().expect("the limit opens")),
        }
        (*what, TuiApp::clone(&driver.app))
    });
    let screens: Vec<(&str, TuiApp)> = left.collect();
    hold("new-run", |theme, size| {
        let taken = screens.iter().map(|(what, app)| {
            let mut app = app.clone();
            app.on_resize(size.0, size.1);
            Picture::whole(what, render_app_to_buffer(&mut app, size.0, size.1, theme))
        });
        taken.collect()
    });
}
