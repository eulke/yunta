//! How far a run goes by itself, where a person says yes to its plan: how the line and the ways it
//! opens look, and that the keys get to each of them and out.
//!
//! Reached by: `crates/testkit/data/run_window_script.json`, `crates/render/src/run_window/approving.rs`, `crates/domain/src/plan/telling/approval.rs`, `crates/domain/src/outside_plan.rs`

use yunta_domain::outside_plan::Choice;
use yunta_testkit::run_window::RunWindowScript;

use super::usage_pictures::{after, hold_cases};
use super::*;

/// The case whose organization rules out the first way of four.
const UNDER_A_FLOOR: &str = "a_way_nobody_can_pick_says_why";

#[test]
fn the_ways_a_run_can_go_open_in_the_box() {
    let picked = "a_way_picked_for_a_plan_goes_with_its_yes";
    let cases = [
        ("closed", picked, 4),
        ("open", picked, 5),
        ("another one picked", picked, 6),
        ("closed again, for this plan alone", picked, 8),
        ("on one nobody can pick", UNDER_A_FLOOR, 6),
    ];
    hold_cases("run-outside-plan", &cases, None);
}

/// The keys go from the line that opens the ways through each of them, one nobody can pick
/// included, and out the way they came. Going over one picks nothing.
#[test]
fn the_keys_reach_and_leave_every_way() {
    let script = RunWindowScript::load().expect("the script of a run's window parses");
    let mut at = after(&script, (UNDER_A_FLOOR, 1), (110, 40)).at;
    let on = |at: &Terminal| at.screen().expect("the run").on.clone();
    let picked = |at: &Terminal| {
        let ways = at.screen().expect("the run").ways().iter();
        let picked: Vec<Choice> = ways
            .filter(|way| way.picked)
            .map(|way| way.choice)
            .collect();
        picked
    };
    at.press(KeyCode::Char('o'));
    let offered: Vec<Choice> = Choice::ALL.to_vec();
    let before = picked(&at);
    assert_eq!(before.len(), 1);
    assert_eq!(
        on(&at),
        Some(Stop::Way(before[0])),
        "it opens on the one picked"
    );
    for (forth, back) in [
        (KeyCode::Down, KeyCode::Up),
        (KeyCode::Char('j'), KeyCode::Char('k')),
        (KeyCode::Tab, KeyCode::BackTab),
    ] {
        for _ in &offered {
            at.press(KeyCode::Up);
        }
        for choice in &offered {
            assert_eq!(on(&at), Some(Stop::Way(*choice)));
            let seen = at.look();
            assert!(seen.lit.contains(choice.label()), "{}", seen.grid());
            at.press(forth);
        }
        if forth == KeyCode::Tab {
            assert!(
                !matches!(on(&at), Some(Stop::Way(_))),
                "Tab goes on past them"
            );
            at.press(back);
        }
        for choice in offered.iter().rev() {
            assert_eq!(on(&at), Some(Stop::Way(*choice)));
            at.press(back);
        }
    }
    assert_eq!(
        on(&at),
        Some(Stop::Leeway),
        "and back to the words that open them"
    );
    assert_eq!(picked(&at), before);
    at.press(KeyCode::Esc);
    assert!(
        at.screen().expect("the run").ways().is_empty(),
        "Esc closes them first"
    );
    assert_eq!(on(&at), Some(Stop::Leeway));
}
