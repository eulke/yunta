//! Every step and every action is said beside its command in one register: an order for one
//! that changes something, what it shows for one that shows something. The samples hold a
//! step of every kind, in each form and for each store a pack command acts on, and the test
//! numbers every effect, so a kind, a form or an effect added later is held here too.

use std::collections::BTreeSet;

use yunta_core::step::samples::every_step;
use yunta_core::step::NextStep;
use yunta_render::command::{self, does};
use yunta_replay::frame::Effect;

/// `step` as a person types it.
fn line(step: &NextStep) -> String {
    command::line(step)
}

/// Each step no palette offers, by the line a person types for it, beside what it does in the
/// register the palette's are in: an order for one that changes something, what it shows for
/// one that shows something.
const SAID_AS_THE_PALETTE_SAYS: [(&str, &str); 31] = [
    ("yunta status AAAAAA", "where the run stands"),
    ("yunta status AAAAAA --full", "the run's whole story"),
    (
        "yunta status AAAAAA --dig",
        "its story, with every trace it keeps",
    ),
    (
        "yunta status AAAAAA --node build",
        "one node of the run, whole",
    ),
    (
        "yunta review AAAAAA",
        "read the plan it waits on, and answer it there",
    ),
    (
        "yunta resolve-gate AAAAAA <option>",
        "answer the decision it waits on",
    ),
    (
        "yunta resolve-gate AAAAAA retry",
        "answer the decision it waits on",
    ),
    (
        "yunta stats --workflow lint-fix",
        "what the workflow's past runs cost",
    ),
    (
        "yunta check <workflow>",
        "check the workflow, each broken rule named",
    ),
    ("yunta graph <workflow>", "draw the workflow's graph"),
    (
        "yunta schema workflow --json",
        "the JSON Schema an editor validates against",
    ),
    ("yunta schema tasks", "a document's shape"),
    (
        "yunta doctor --session",
        "open a session on each agent binding",
    ),
    (
        "yunta doctor --full",
        "check this machine, every check unfolded",
    ),
    ("yunta test", "run the project's workflow test cases"),
    ("yunta init", "prepare the repository for yunta"),
    ("yunta new review", "write a new workflow from a skeleton"),
    ("yunta pack add <source>", "install a pack"),
    (
        "yunta pack update acme/lint <ref>",
        "update a pack to another reference",
    ),
    ("yunta pack remove acme/lint", "remove a pack"),
    (
        "yunta pack new acme/lint",
        "write the skeleton a new pack starts from",
    ),
    (
        "yunta pack list",
        "the installed packs, each checked against the lock",
    ),
    (
        "yunta pack audit acme/lint",
        "audit everything a pack holds and asks for",
    ),
    (
        "yunta pack add --global <source>",
        "install a pack every project reads",
    ),
    (
        "yunta pack update --global acme/lint <ref>",
        "update one of the user's packs to another reference",
    ),
    (
        "yunta pack remove --global acme/lint",
        "remove one of the user's packs",
    ),
    (
        "yunta pack list --global",
        "the user's packs, each checked against the lock",
    ),
    (
        "yunta pack audit --global acme/lint",
        "audit everything one of the user's packs holds and asks for",
    ),
    (
        "yunta gc --dry-run",
        "what reclaiming would remove; nothing is removed",
    ),
    (
        "yunta --help",
        "what yunta does, and every command it takes",
    ),
    ("git show 4f6c0d3", "the commit the run's work is held in"),
];

/// Each step no palette offers says what it does as the palette would: the sample of it a
/// person types as a line of the table says that line's words.
#[test]
fn a_step_no_palette_offers_is_an_order_or_what_it_shows() {
    let steps = every_step();
    for (typed, words) in SAID_AS_THE_PALETTE_SAYS {
        let step = steps
            .iter()
            .find(|step| line(step) == typed)
            .unwrap_or_else(|| panic!("no sample of a step is typed `{typed}`"));
        assert_eq!(does(step), words, "{typed}");
    }
}

/// The verbs the words beside a command never open with: each says what the command does in
/// the third person, where the palette orders the act or names what it shows.
const THIRD_PERSON: [&str; 20] = [
    "says", "tells", "shows", "reads", "answers", "draws", "checks", "prints", "opens", "runs",
    "prepares", "writes", "installs", "updates", "removes", "lists", "audits", "waits", "hands",
    "offers",
];

/// How many effects [`effect_number`] numbers: one per variant of `Effect`.
const EFFECTS: usize = 11;

/// Each effect by a number of its own. An effect added to `Effect` does not build here until
/// it has one, and [`every_effect`] then asks for it.
fn effect_number(effect: Effect) -> usize {
    match effect {
        Effect::ContinuesFromLog => 0,
        Effect::ContinuesWhereStopped => 1,
        Effect::WaitsForReset => 2,
        Effect::HandsBackOnceSettled => 3,
        Effect::RetriesOnceTreeChanged => 4,
        Effect::ReadsPlan => 5,
        Effect::ShowsWhatItWaitsOn => 6,
        Effect::Stops => 7,
        Effect::Closes => 8,
        Effect::Certifies => 9,
        Effect::Verifies => 10,
    }
}

/// Every effect an action can have, each number [`effect_number`] gives held once.
fn every_effect() -> [Effect; EFFECTS] {
    let every = [
        Effect::ContinuesFromLog,
        Effect::ContinuesWhereStopped,
        Effect::WaitsForReset,
        Effect::HandsBackOnceSettled,
        Effect::RetriesOnceTreeChanged,
        Effect::ReadsPlan,
        Effect::ShowsWhatItWaitsOn,
        Effect::Stops,
        Effect::Closes,
        Effect::Certifies,
        Effect::Verifies,
    ];
    let numbered: BTreeSet<usize> = every.into_iter().map(effect_number).collect();
    assert_eq!(numbered, (0..EFFECTS).collect(), "an effect is left out");
    every
}

/// Nothing beside a command is said in the third person, what a step does nor what an action
/// does to its run, so one block of next steps never mixes moods. The samples hold a step of
/// every kind and every effect, so a kind or an effect added later is held here too.
#[test]
fn nothing_beside_a_command_is_said_in_the_third_person() {
    let steps = every_step()
        .into_iter()
        .map(|step| (line(&step), does(&step)));
    let actions = every_effect().map(|effect| (format!("{effect:?}"), command::effect(effect)));
    for (said_of, words) in steps.chain(actions) {
        let first = words.split_whitespace().next().unwrap_or_default();
        assert!(
            !THIRD_PERSON.contains(&first),
            "`{said_of}` says `{words}`, in the third person"
        );
    }
}
