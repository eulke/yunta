//! The run whose step `check` failed three times and then went well, as a daemon answered it: how
//! many times the run came back is one count, whose card and list say the rest.

use yunta_protocol::methods::Role;
use yunta_testkit::run_window::RunWindowScript;

use gpui::Modifiers;

use crate::daemon::ScriptDaemon;
use crate::desk::{primary, Desk, Outcome, TALL};

/// What the count says to whoever does not see it.
const SAYS: &str = "Visited 4 times: failed 3 times, then done";

/// The row of the last visit, which holds the ones before it, and the list of those.
const CHECK: &str = "step:check:4";
const LIST: &str = "step:check:4/visits";

/// Longer than a pointer rests before a card opens, and than a card waits for one that left.
const A_WHILE: i64 = 600;

/// More controls than the window has before the thread.
const MOST_TABS: usize = 60;

/// The app with its examples, with the run in the state called `state` in front of the person.
fn at(state: &str) -> Outcome<Desk> {
    let script = RunWindowScript::load().map_err(|error| error.to_string())?;
    let daemon = ScriptDaemon::new(script, "planning", Role::Approver)?;
    let mut desk = Desk::preview(daemon, TALL)?;
    let words = state.replace('_', " ");
    desk.press(&primary("k"))?;
    desk.cx.simulate_input(&format!("State: {words}"));
    desk.settle()?;
    desk.press("enter")?;
    Ok(desk)
}

fn rests_on(desk: &mut Desk, selector: &str) -> Outcome {
    let place = desk.bounds(selector);
    let place = place.ok_or_else(|| format!("`{selector}` is not painted"))?;
    desk.cx
        .simulate_mouse_move(place.center(), None, Modifiers::none());
    desk.passes(A_WHILE)
}

/// Reached by: `crates/domain/src/visits.rs`, `crates/testkit/data/run_thread.json`
#[test]
fn the_count_is_on_the_route_and_on_the_row() -> Outcome {
    let mut desk = at("repaired")?;
    for named in ["run-stop-1", CHECK] {
        assert_eq!(desk.label(named), format!("check, done. {SAYS}"));
    }
    for count in ["run-stop-1/visits", "step:check:4/visited"] {
        assert!(desk.bounds(count).is_some(), "`{count}` shows");
    }
    // The run went to `fix` three times too, and nothing went wrong there.
    assert_eq!(desk.label("run-stop-2"), "fix, done");
    for count in [
        "run-stop-0/visits",
        "run-stop-2/visits",
        "run-stop-3/visits",
    ] {
        assert_eq!(desk.bounds(count), None, "`{count}`");
    }
    Ok(())
}

/// A pointer that rests on the count opens its card and one that leaves closes it. The keyboard
/// opens it from the row that has the count, and Escape closes the card alone.
#[test]
fn the_card_of_the_count_opens_for_the_pointer_and_for_the_keyboard() -> Outcome {
    let mut desk = at("repaired")?;
    let card = "step:check:4/visited/card";
    rests_on(&mut desk, "step:check:4/visited")?;
    assert!(desk.bounds(card).is_some(), "the pointer opens it");
    rests_on(&mut desk, "run-title")?;
    assert_eq!(desk.bounds(card), None, "it closes when the pointer leaves");

    rests_on(&mut desk, "run-stop-1")?;
    let hangs = desk.bounds("run-stop-1/visits/card");
    let (stop, hangs) = (desk.bounds("run-stop-1"), hangs.ok_or("the card is shut")?);
    let stop = stop.ok_or("no stop")?;
    assert_eq!(hangs.left(), stop.left(), "it hangs from its stop");
    assert!(hangs.size.width < stop.size.width * 2., "{hangs:?}");
    rests_on(&mut desk, "run-title")?;

    for _ in 0..MOST_TABS {
        if desk.focused().is_ok_and(|at| at.id == CHECK) {
            break;
        }
        desk.press("tab")?;
    }
    assert_eq!(desk.focused()?.id, CHECK);
    assert!(desk.bounds(card).is_some(), "the keyboard opens it");
    desk.press("escape")?;
    assert_eq!(desk.bounds(card), None);
    assert_eq!(desk.focused()?.id, CHECK, "the person is where they were");
    Ok(())
}

/// The rows before the last visit are inside it: closed, then a line each, and each opens too.
///
/// Reached by: `crates/render/src/run_window/earlier.rs`, `crates/engine/src/thread/**`
#[test]
fn the_list_of_the_visits_opens_and_closes() -> Outcome {
    let mut desk = at("repaired")?;
    let first = "step:check:1";
    assert!(!desk.shows(LIST), "the row is closed");
    desk.click(CHECK)?;
    let list = desk.at(LIST)?;
    assert_eq!((list.label.as_str(), list.open), (SAYS, false));
    assert!(!desk.shows(first));

    desk.click(LIST)?;
    assert!(desk.at(LIST)?.open);
    let painted = desk.painted().into_iter();
    let is_held = |id: &str| {
        let of_the_loop = ["step:check:", "step:fix:"]
            .iter()
            .any(|it| id.starts_with(it));
        of_the_loop && !id.starts_with(CHECK) && !id.contains(['/', '#'])
    };
    let held = painted.filter(|at| is_held(&at.id));
    let lines: Vec<String> = held.map(|at| at.label).collect();
    let says = [
        "1st failed",
        "fix",
        "2nd failed",
        "fix",
        "3rd failed",
        "fix",
    ];
    assert_eq!(lines, says);
    assert!(desk
        .at(first)?
        .description
        .contains("1 of 4 waits are in the table"));

    desk.click(first)?;
    assert!(desk.at(first)?.open);
    desk.click(LIST)?;
    assert!(!desk.at(LIST)?.open);
    assert!(!desk.shows(first));
    Ok(())
}

/// Every row of `fix` is inside `check`, so the way to it opens what holds it.
///
/// Reached by: `crates/render/src/run_window/**`, `crates/protocol/src/thread.rs`
#[test]
fn the_route_goes_to_a_row_inside_another() -> Outcome {
    let mut desk = at("repaired")?;
    assert!(!desk.shows("step:fix:3"));
    desk.click("run-stop-2")?;
    assert!(desk.at(CHECK)?.open);
    assert!(desk.at(LIST)?.open);
    assert!(desk.at("step:fix:3")?.open, "it is opened, as any step is");
    Ok(())
}

/// The count is of the step, so the row of its last visit has it and the ones that are over do not.
#[test]
fn what_is_over_has_no_count() -> Outcome {
    let mut desk = at("plan_gate_round_2")?;
    assert_eq!(desk.label("step:plan:1"), "plan, sent back");
    assert_eq!(desk.bounds("step:plan:1/visited"), None);
    let says = "Visited 2 times: sent back once, then done";
    assert_eq!(desk.label("step:plan:2"), format!("plan, done. {says}"));
    assert!(desk.bounds("step:plan:2/visited").is_some());
    Ok(())
}

/// The lists have the run from the start, so the count is a click away for whoever looks at the
/// examples.
#[test]
fn the_examples_have_a_run_that_came_back_to_a_step() -> Outcome {
    let script = RunWindowScript::load().map_err(|error| error.to_string())?;
    let daemon = ScriptDaemon::new(script, "planning", Role::Approver)?;
    let mut desk = Desk::preview(daemon, TALL)?;
    let came_back = desk.store.read_with(&desk.cx, |s, _| {
        let mut runs = s.runs.iter();
        let run = runs.find(|run| run.repeat_visits.after_failure > 0);
        run.map(|run| run.id.clone())
    });
    desk.goes_to_the_run(&came_back.ok_or("no run of the lists came back")?)?;
    assert_eq!(desk.label(CHECK), format!("check, done. {SAYS}"));
    Ok(())
}

/// A total that fills up says its things with their own word, in its name and in its card.
#[test]
fn the_checks_of_a_commit_pass_and_fail() -> Outcome {
    let mut desk = at("checks_failed")?;
    let of_checks = |at: &&crate::desk::Painted| {
        at.id.starts_with("checks:") && at.id.ends_with("/title/filled")
    };
    let painted = desk.painted();
    let count = painted.iter().find(of_checks).ok_or("no count")?;
    assert_eq!(count.label, "7/8 checks passed, 1 failed");
    rests_on(&mut desk, &count.id)?;
    assert!(desk.bounds(&format!("{}/card", count.id)).is_some());
    Ok(())
}
