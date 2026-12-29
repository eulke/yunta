use crate::config::AskPolicy;
use crate::fold::RunState;
use crate::id::NodeId;
use crate::outside_plan::{Leeway, OutsidePlan, OutsidePlanLayers};
use crate::plan::approval::{HowFar, PlanApproval};
use crate::plan::telling::{Asks, Telling};
use crate::plan::PlanDocument;
use crate::workflow::parse_workflow;

fn recorded(name: &str) -> PlanDocument {
    let plans = concat!(env!("CARGO_MANIFEST_DIR"), "/../testkit/data/plans");
    let json = std::fs::read_to_string(format!("{plans}/{name}.json")).unwrap();
    serde_json::from_str(&json).unwrap()
}

fn choice(written: &str) -> OutsidePlan {
    written.parse().unwrap()
}

/// What the step that builds the plan may do, where the organization, the project and the step say
/// this. Nobody says what is empty.
fn leeway(organization: &str, project: &str, step: &str) -> Leeway {
    let said = |written: &str| (!written.is_empty()).then(|| choice(written));
    let mut state = RunState::default();
    state.config.permissions.outside_plan = OutsidePlanLayers {
        organization: said(organization),
        project: said(project),
        ..OutsidePlanLayers::default()
    };
    of_step(&state, step)
}

fn of_step(state: &RunState, step: &str) -> Leeway {
    let own = match step {
        "" => String::new(),
        said => format!(", outside_plan: {said}"),
    };
    let workflow =
        format!("version: 1\nnodes:\n  work: {{ kind: tasks, plan: plan.tasks{own} }}\n");
    let workflow = parse_workflow(&workflow).unwrap();
    Leeway::of(state, &workflow, &NodeId::parse("work").unwrap(), None, &[])
}

fn gate(who: &str, why: &str, ships: bool) -> Asks {
    Asks {
        who: who.to_owned(),
        why: why.to_owned(),
        ships,
    }
}

fn ship() -> Asks {
    gate("You", "before opening a PR to main", true)
}

fn approval(plan: &str, leeway: &Leeway, asks: Option<&Asks>) -> PlanApproval {
    let plan = recorded(plan);
    Telling::alone(&plan).approval(leeway, asks, Vec::new())
}

#[test]
fn the_first_line_says_what_the_yes_starts_and_what_stays_true_meanwhile() {
    let says = |name| approval(name, &Leeway::default(), None).starts;
    for (plan, line) in [
        ("word", "Changes 1 file on a branch."),
        ("fix", "Changes 3 files on a branch."),
        ("fix-round-2", "Changes 3 files on a branch."),
        ("page", "Changes 4 files on a branch."),
        ("move", "Starts steps 1 to 4."),
        ("study", "Starts step 1."),
        ("shop", "Starts step 1."),
        ("trip", "Starts steps 1 to 3."),
    ] {
        let meanwhile = recorded(plan).meanwhile.unwrap();
        assert_eq!(says(plan), format!("{line} {meanwhile}"));
    }
}

#[test]
fn a_first_line_names_the_steps_it_starts_however_they_fall() {
    let mut plan = recorded("fix");
    plan.meanwhile = None;
    let asks = recorded("study").steps[1].ask_first.clone();
    let mut starts = |asked: &[usize], apart: bool| {
        for (nth, step) in plan.steps.iter_mut().enumerate() {
            step.ask_first = asks.clone().filter(|_| asked.contains(&(nth + 1)));
            if apart {
                step.depends_on.clear();
            }
        }
        let told = Telling::alone(&plan).approval(&Leeway::default(), None, Vec::new());
        told.starts
    };
    assert_eq!(starts(&[3], true), "Starts steps 1 and 2.");
    assert_eq!(starts(&[2], true), "Starts steps 1 and 3.");
    assert_eq!(starts(&[1, 2, 3], true), "Starts no step yet.");

    // Nothing of it is a file, so there is nothing to count on a branch.
    for step in &mut plan.steps {
        step.changes.clear();
        step.scope.clear();
        step.ask_first = None;
    }
    let told = Telling::alone(&plan).approval(&Leeway::default(), None, Vec::new());
    assert_eq!(told.starts, "Starts steps 1 to 3.");
}

/// The line under each value, for a plan that asks nothing in a workflow that asks before it ships.
#[test]
fn the_second_line_says_how_far_it_goes_by_itself() {
    let again = ". It asks you again before it ships, or if it gets stuck.";
    let and_asks = ", before it ships, and if it gets stuck.";
    for (value, before, opens, after) in [
        ("go_on", "It works ", "on its own", again),
        (
            "{ ask_in: [migrations/**, src/billing/**], ask_after_files: 4 }",
            "It works ",
            "on its own, and asks you first in 2 places or past 4 files",
            again,
        ),
        (
            "{ ask_in: [migrations/**] }",
            "It works ",
            "on its own, and asks you first in 1 place",
            again,
        ),
        (
            "{ ask_after_files: 1 }",
            "It works ",
            "on its own, and asks you first past 1 file",
            again,
        ),
        (
            "ask",
            "It ",
            "asks you before it goes outside the plan",
            and_asks,
        ),
        (
            "{ go_on_in: [docs/**] }",
            "It ",
            "asks you before it goes outside the plan (except in 1 place)",
            and_asks,
        ),
        (
            "{ go_on_in: [docs/**, notes/**] }",
            "It ",
            "asks you before it goes outside the plan (except in 2 places)",
            and_asks,
        ),
        ("never", "It works ", "on its own, inside the plan", again),
    ] {
        let told = approval("fix", &leeway("", value, ""), Some(&ship()));
        let line = HowFar {
            before: before.to_owned(),
            opens: opens.to_owned(),
            after: after.to_owned(),
            only_here: None,
        };
        assert_eq!(told.how_far, line, "{value}");
        assert_eq!(told.how_far.to_string(), format!("{before}{opens}{after}"));
        let in_force: Vec<_> = told.options.iter().filter(|it| it.in_force).collect();
        assert_eq!(in_force.len(), 1, "{value}");
        assert_eq!(in_force[0].value, choice(value));
        assert_eq!(in_force[0].how_far, line, "{value}");
    }
}

/// What the run asks after the yes comes from the plan and from the workflow, and nothing is said
/// of a question nobody makes.
#[test]
fn the_second_line_says_when_it_asks_again() {
    let settles = gate("You", "to settle the findings", false);
    let others = gate("An approver", "before opening a PR to main", true);
    for (plan, asks, alone, asking) in [
        (
            "fix",
            None,
            ". It asks you again if it gets stuck.",
            ", and if it gets stuck.",
        ),
        (
            "fix",
            Some(&settles),
            ". It asks you again to settle the findings, or if it gets stuck.",
            ", to settle the findings, and if it gets stuck.",
        ),
        (
            "fix",
            Some(&others),
            ". It asks an approver before it ships, or you if it gets stuck.",
            ". It asks an approver before it ships, or you if it gets stuck.",
        ),
        (
            "move",
            None,
            ". It asks you again before step 5 and before step 7.",
            ", before step 5 and before step 7.",
        ),
        (
            "move",
            Some(&ship()),
            ". It asks you again before step 5, before step 7 and before it ships.",
            ", before step 5, before step 7 and before it ships.",
        ),
        (
            "move",
            Some(&others),
            ". It asks you again before step 5 and before step 7. It asks an approver before it \
             ships.",
            ", before step 5 and before step 7. It asks an approver before it ships.",
        ),
        (
            "study",
            None,
            ". It asks you again before step 2. It also asks you if steps 1 to 4 are done.",
            ", and before step 2. It also asks you if steps 1 to 4 are done.",
        ),
    ] {
        let after = |value| approval(plan, &leeway("", value, ""), asks).how_far.after;
        assert_eq!(after("go_on"), alone, "{plan} {asks:?}");
        assert_eq!(after("{ ask_after_files: 4 }"), alone, "{plan} {asks:?}");
        assert_eq!(after("never"), alone, "{plan} {asks:?}");
        assert_eq!(after("ask"), asking, "{plan} {asks:?}");
    }
}

/// Nobody but a person can say that a step of somebody else is done, so the run comes back for it,
/// whatever the choice is.
#[test]
fn the_second_line_says_that_it_asks_if_the_steps_of_others_are_done() {
    let mut plan = recorded("fix");
    let mut after = |others: &[usize], value| {
        for (nth, step) in plan.steps.iter_mut().enumerate() {
            step.who = others.contains(&(nth + 1)).then(|| "Ana".to_owned());
        }
        let told = Telling::alone(&plan);
        let told = told.approval(&leeway("", value, ""), Some(&ship()), Vec::new());
        told.how_far.after
    };
    let again = ". It asks you again before it ships, or if it gets stuck.";
    assert_eq!(after(&[], "go_on"), again);
    assert_eq!(
        after(&[3], "go_on"),
        format!("{again} It also asks you if step 3 is done.")
    );
    assert_eq!(
        after(&[1, 3], "never"),
        format!("{again} It also asks you if steps 1 and 3 are done.")
    );
    assert_eq!(
        after(&[2], "ask"),
        ", before it ships, and if it gets stuck. It also asks you if step 2 is done."
    );
}

/// Every option of the box, as `name: what it says`, with `*` on the one in force.
fn options(told: &PlanApproval) -> Vec<String> {
    let options = told.options.iter().map(|option| {
        let mark = if option.in_force { "*" } else { "" };
        format!("{mark}{}: {}", option.name, option.says)
    });
    options.collect()
}

#[test]
fn the_options_are_the_ones_of_settings_with_the_cases_somebody_gave() {
    let goes_on =
        "Go on and say so: You see it on the step, and again before it ships. Changes to \
                   existing tests come first.";
    let asks = "Always ask first: The step waits. Steps that don’t depend on it go on.";
    let never = "Stay inside the plan: The step does without it and says so.";

    let told = approval("fix", &Leeway::default(), Some(&ship()));
    assert_eq!(told.title, "Only for this plan");
    let in_force = format!("*{goes_on}");
    assert_eq!(options(&told), [&in_force, asks, never]);
    let lines = told.options.iter().map(|option| option.how_far.to_string());
    let lines: Vec<String> = lines.collect();
    assert_eq!(
        lines,
        [
            "It works on its own. It asks you again before it ships, or if it gets stuck.",
            "It asks you before it goes outside the plan, before it ships, and if it gets stuck. \
             Only for this plan.",
            "It works on its own, inside the plan. It asks you again before it ships, or if it \
             gets stuck. Only for this plan.",
        ]
    );

    // Two people asked in some cases, so the option has the cases of both.
    let step = "{ ask_in: [src/billing/**], ask_after_files: 9 }";
    let project = "{ ask_in: [migrations/**], ask_after_files: 4 }";
    let some = "Ask first in some cases: In migrations/** and src/billing/**. Past 4 files in one \
                step. It goes on in the rest.";
    let told = approval("fix", &leeway("", project, step), Some(&ship()));
    let in_force = format!("*{some}");
    assert_eq!(options(&told), [goes_on, &in_force, asks, never]);

    // They stay when somebody stricter wins.
    let told = approval("fix", &leeway("", project, "never"), Some(&ship()));
    let some = some.replace(" and src/billing/**", "");
    let in_force = format!("*{never}");
    assert_eq!(options(&told), [goes_on, &some, asks, &in_force]);

    // This run asks nobody before it ships, so there is no such moment to see it at.
    let told = approval("fix", &leeway("", "{ go_on_in: [docs/**] }", ""), None);
    let goes_on = goes_on.replace("before it ships", "when it is done");
    let except =
        "*Always ask first: Except in docs/**. The step waits. Steps that don’t depend on \
                  it go on.";
    assert_eq!(options(&told), [&goes_on, except, never]);
}

#[test]
fn an_option_looser_than_what_nobody_here_can_loosen_says_why_it_is_not_there_to_pick() {
    let blocked = |leeway: &Leeway| {
        let told = approval("fix", leeway, Some(&ship()));
        let blocked = told.options.into_iter();
        let blocked = blocked.map(|option| (option.name, option.blocked.unwrap_or_default()));
        blocked.collect::<Vec<_>>()
    };
    let said = |names: &[(&str, &str)]| {
        let names = names.iter().map(|(name, why)| {
            let why = match *why {
                "" => String::new(),
                why => format!("{why}. Here you can only be stricter."),
            };
            ((*name).to_owned(), why)
        });
        names.collect::<Vec<_>>()
    };
    let organization = "Your organization picked “Always ask first”";
    let floor = leeway("ask", "{ ask_in: [migrations/**] }", "");
    assert_eq!(
        blocked(&floor),
        said(&[
            ("Go on and say so", organization),
            ("Ask first in some cases", organization),
            ("Always ask first", ""),
            ("Stay inside the plan", ""),
        ])
    );

    // `ask: always` asks whatever is picked, so an option that promises less would not hold.
    let mut state = RunState::default();
    state.config.default_ask = AskPolicy::Always;
    let always = of_step(&state, "{ go_on_in: [docs/**] }");
    assert_eq!(always.as_one(), choice("ask"));
    assert_eq!(
        blocked(&always),
        said(&[
            ("Go on and say so", "Your settings always ask first"),
            ("Always ask first", ""),
            ("Stay inside the plan", ""),
        ])
    );
}

/// Reached by: `crates/domain/src/outside_plan.rs`
#[test]
fn a_choice_of_ones_own_says_what_the_organization_asks_as_well() {
    let says = |organization: &str, picked: &str| {
        let told = approval("fix", &leeway(organization, "", ""), None);
        let [_, how_far] = told.lines(Some(&choice(picked)));
        how_far
    };
    let docs = "{ ask_in: [docs/**] }";
    assert_eq!(
        says("", docs),
        "Ask first in some cases. In docs/**. It goes on in the rest. Only for this plan."
    );
    assert_eq!(
        says("{ ask_in: [src/retry.rs], ask_after_files: 4 }", docs),
        "Ask first in some cases. In src/retry.rs and docs/**. Past 4 files in one step. It goes \
         on in the rest. Only for this plan."
    );
    // A place to go on in is none where the organization asks.
    assert_eq!(
        says(docs, "{ go_on_in: [docs/**, tests/**] }"),
        "Always ask first. Except in tests/**. The step waits. Steps that don’t depend on it go \
         on. Only for this plan."
    );
}
