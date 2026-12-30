//! What stands beside a card for one step of it: each file it changes, which a person reads and
//! points at as one text however many places of it change, and its proof. What somebody wrote on
//! any of it is where they wrote it.

use gpui::Modifiers;
use yunta_domain::document::{Part, Passage};
use yunta_domain::plan::card::PlanStepState;
use yunta_domain::plan::PlannedPiece;
use yunta_render::run_window::evidence::heading;

use super::{beside, has, noted, plain, says, shows_with, step_of, PLAN, WHOLE};
use crate::cards::card;
use crate::daemon::ScriptDaemon;
use crate::desk::{primary, Outcome, Painted};
use crate::window::Seen;

/// What stands beside the thread.
const BESIDE: &str = "run-evidence";

/// The step `step` of the card recorded as `name` beside it, once `prepares` changed what the
/// daemon has.
fn opens(name: &str, step: &str, prepares: impl FnOnce(&ScriptDaemon)) -> Outcome<Seen> {
    let mut seen = shows_with(name, WHOLE, prepares)?;
    let opens = format!("/step:{step}#open");
    let open = seen.desk.find(|at| at.id.ends_with(&opens));
    seen.desk.click(&open.ok_or("the card has the step")?.id)?;
    Ok(seen)
}

/// Everything beside the card, in the order it is read.
fn read(seen: &mut Seen) -> Vec<Painted> {
    let painted = seen.desk.painted().into_iter();
    painted.filter(|at| at.is_under(BESIDE)).collect()
}

/// Where in it something says `words`.
fn index_of(read: &[Painted], words: &str) -> Outcome<usize> {
    let says_it = |at: &Painted| at.label == words || at.value == words;
    let found = read.iter().position(says_it);
    found.ok_or_else(|| format!("nothing says `{words}` beside the card"))
}

/// How many bars there are to quote something of it.
fn bars(seen: &mut Seen) -> usize {
    let quotes = read(seen)
        .into_iter()
        .filter(|at| at.label == "Quote in note");
    quotes.count()
}

/// What a person points at.
fn chosen(seen: &mut Seen) -> Vec<String> {
    let lines = read(seen).into_iter();
    let lines = lines.filter(|at| at.role == "ListBoxOption" && at.on);
    lines.map(|at| at.label).collect()
}

fn copied(seen: &mut Seen) -> Outcome<String> {
    seen.desk.press(&primary("c"))?;
    let copied = seen.desk.cx.read_from_clipboard();
    copied
        .and_then(|item| item.text())
        .ok_or_else(|| "nothing was copied".to_string())
}

/// The lines of a file a step changes in two places are one text: each has a number of its own,
/// one bar says what to do with the ones a person points at, an arrow goes from the first place to
/// the next one, and a note on the whole file is under the last.
///
/// Reached by: `crates/domain/src/plan/files.rs`, `crates/testkit/data/plan_cards.json`.
#[test]
fn a_file_that_changes_in_two_places_is_one_text() -> Outcome {
    const FILE: &str = "tests/retry.rs";
    const WHOLE_FILE: &str = "Say why it is three days.";
    let cap: yunta_domain::id::TaskId = "cap".parse().expect("the plan has a step that caps");
    let mut seen = opens("fix/round-2", "cap", |daemon| {
        let (step, path) = (cap.clone(), FILE.to_string());
        noted(daemon, Part::Change { step, path }, None, WHOLE_FILE);
    })?;
    let panes = card("fix/round-2").panes.as_ref().ok_or("it has panes")?;
    let pane = panes.steps.iter().find(|pane| pane.step.id == cap);
    let files = &pane.ok_or("one is of the step")?.changes;
    let nth = files.iter().position(|file| file.path == FILE);
    let nth = nth.ok_or("it changes its tests")?;
    let pieces = files[nth].pieces.iter();
    let code: Vec<String> = pieces
        .flat_map(|piece| match piece {
            PlannedPiece::Code { code, .. } => code.lines().map(str::to_string).collect(),
            PlannedPiece::Words { .. } => Vec::new(),
        })
        .collect();
    assert!(files[nth].pieces.len() == 2 && code.len() == 6, "{code:?}");

    let line = |number: usize| format!("page/change:{nth}/code/{number}");
    let says = |number: usize| format!("{number}  {}", code[number - 1].trim());
    let all = read(&mut seen).into_iter();
    let lines = all.filter(|at| at.id.starts_with(&format!("page/change:{nth}/code/")));
    let lines: Vec<String> = lines
        .filter(|at| at.role == "ListBoxOption")
        .map(|at| at.label)
        .collect();
    assert_eq!(lines, (1..=6).map(says).collect::<Vec<_>>());
    let whole = read(&mut seen);
    let of_changes = whole.iter().filter(|at| at.id.starts_with("page/change:"));
    let names = of_changes.filter(|at| at.says() == FILE);
    assert_eq!(names.count(), 1, "the file is named once");
    let notes = whole.iter().filter(|at| at.says().contains(WHOLE_FILE));
    assert_eq!(notes.count(), 1, "the note is there once");
    let note = whole.iter().position(|at| at.says().contains(WHOLE_FILE));
    assert!(
        note > Some(index_of(&whole, &says(6))?),
        "under the last line"
    );

    let before = bars(&mut seen);
    seen.desk.click(&line(2))?;
    assert_eq!(chosen(&mut seen), [says(2)]);
    assert_eq!(bars(&mut seen), before + 1, "one bar");
    assert_eq!(copied(&mut seen)?.trim_end(), code[1]);
    for number in 3..=6 {
        seen.desk.press("down")?;
        assert_eq!(chosen(&mut seen), [says(number)], "the arrow goes on");
    }
    // From the end of the first place to the start of the next one.
    seen.desk.click(&line(3))?;
    let next = seen.desk.bounds(&line(4)).ok_or("the next one shows")?;
    seen.desk
        .cx
        .simulate_click(next.center(), Modifiers::shift());
    seen.desk.settle()?;
    assert_eq!(chosen(&mut seen), [says(3), says(4)]);
    assert_eq!(bars(&mut seen), before + 1, "one bar for both");
    assert_eq!(copied(&mut seen)?.trim_end(), code[2..4].join("\n"));
    Ok(())
}

/// What changes in a file with no code of it is a sentence, and no line of code: it has no number.
/// A person points at all of it, and does with it what they do with a line only then.
///
/// Reached by: `crates/domain/src/plan/files.rs`, `crates/testkit/data/plan_cards.json`.
#[test]
fn a_change_with_no_code_reads_as_a_sentence() -> Outcome {
    const SAYS: &str = "Frees 433 GB of the main database.";
    const NOTE: &str = "Keep a copy first.";
    let mut seen = opens("move/proposed", "delete-old", |daemon| {
        let of = Part::Change {
            step: "delete-old"
                .parse()
                .expect("the plan has a step that deletes"),
            path: "migrations/0084_drop_invoices.sql".to_string(),
        };
        noted(daemon, of, Some(Passage { start: 1, end: 1 }), NOTE);
    })?;
    let all = read(&mut seen);
    let change = all
        .iter()
        .find(|at| at.role == "ListBoxOption")
        .ok_or("a person points at the change")?;
    assert_eq!(change.label, SAYS);
    let note = all.iter().position(|at| at.says().contains(NOTE));
    let at = all.iter().position(|at| at.id == change.id);
    assert!(note > at, "the note is under it: {note:?}, {at:?}");

    let before = bars(&mut seen);
    seen.desk.click(&change.id)?;
    assert_eq!(chosen(&mut seen), [SAYS]);
    assert_eq!(bars(&mut seen), before + 1);
    seen.desk.click(&change.id)?;
    assert_eq!(chosen(&mut seen), [""; 0], "a second press lets it go");
    assert_eq!(bars(&mut seen), before);
    Ok(())
}

/// Why nothing proves a step stands under the same heading as the proof of any other.
///
/// Reached by: `crates/render/src/run_window/evidence.rs`.
#[test]
fn a_step_with_no_check_says_why_under_its_heading() -> Outcome {
    const WHY: &str = "Only the owner knows the keys.";
    let mut seen = opens("shop/proposed", "keys", |daemon| {
        let mut served = daemon.served();
        let steps = served.plan["plan"]["steps"].as_array_mut();
        let mut steps = steps.expect("the plan has steps").iter_mut();
        let keys = steps.find(|step| step["id"] == "keys");
        keys.expect("one is about the keys")["unproven"] = WHY.into();
    })?;
    let all = read(&mut seen);
    let why = index_of(&all, WHY)?;
    assert_eq!(all[why - 1].says(), heading::PROOF, "right over it");
    Ok(())
}

/// A proof somebody wrote on is open when the step is, with each note under the check it is about
/// and the ones on all of them under the last. A person can fold it, and it stays so.
///
/// Reached by: `crates/testkit/data/plans/fix-round-2.json`.
#[test]
fn a_proof_opens_for_what_somebody_wrote_on_it() -> Outcome {
    const FIRST: &str = "Is this one fast?";
    const ALL: &str = "Run them on Windows too.";
    let of = Part::Proof {
        step: "cap".parse().expect("the plan has a step that caps"),
    };
    let mut seen = opens("fix/round-2", "cap", |daemon| {
        noted(
            daemon,
            of.clone(),
            Some(Passage { start: 1, end: 1 }),
            FIRST,
        );
        noted(daemon, of.clone(), None, ALL);
    })?;
    let all = read(&mut seen);
    let place = |is: &dyn Fn(&Painted) -> bool| all.iter().position(is);
    let check = |nth: usize| {
        let id = format!("page/proves:cap/{nth}");
        place(&|at: &Painted| at.id.starts_with(&id)).ok_or(format!("check {nth} shows"))
    };
    let first = place(&|at| at.says().contains(FIRST)).ok_or("its note shows")?;
    let every = place(&|at| at.says().contains(ALL)).ok_or("the note on all shows")?;
    let checks = (check(0)?, check(1)?);
    assert!(
        checks.0 < first && first < checks.1 && checks.1 < every,
        "{checks:?}, {first}, {every}"
    );

    let fold = all.iter().find(|at| at.id.ends_with("#proof"));
    let fold = fold.ok_or("the proof has its line")?.id.clone();
    seen.desk.click(&fold)?;
    seen.goes_on(|_| {})?;
    assert!(!seen.desk.at(&fold)?.open, "it stays folded");
    assert!(!read(&mut seen).iter().any(|at| at.says().contains(FIRST)));
    Ok(())
}

/// The name of what stands beside the card is the one the daemon gave the step, read as a person
/// reads it.
///
/// Reached by: `crates/domain/src/plan/telling/panes.rs`.
#[test]
fn a_step_beside_the_card_has_the_name_of_its_pane() -> Outcome {
    const NAME: &str = "1. Cap the delay in `retry.rs`";
    let mut seen = opens("fix/proposed", "cap", |daemon| {
        let mut served = daemon.served();
        served.plan["panes"]["steps"][0]["title"] = NAME.into();
    })?;
    assert_eq!(seen.desk.label(BESIDE), plain(NAME));
    Ok(())
}

/// A step opens beside the card however it ended.
///
/// Reached by: `crates/domain/src/plan/card.rs`.
#[test]
fn a_step_opens_however_it_ended() -> Outcome {
    let mut seen = shows_with("fix/proposed", WHOLE, |_| {})?;
    let ends = [
        PlanStepState::Done,
        PlanStepState::Failed,
        PlanStepState::Stopped,
        PlanStepState::LeftOut,
    ];
    for state in ends {
        let mut ended = card("fix/built").card.clone();
        step_of(&mut ended, "guide").state = state;
        seen.goes_on(|daemon| {
            has(daemon, "fix/built");
            says(daemon, ended);
        })?;
        seen.desk
            .click(&format!("{PLAN}/block:steps/step:guide#open"))?;
        assert!(beside(&seen).is_some(), "one that is {state:?} opens");
        seen.desk.press("escape")?;
        assert!(beside(&seen).is_none());
    }
    Ok(())
}

/// What is sent word for word is one text: a person selects from one paragraph to the next, and
/// copies the blank line between them.
///
/// Reached by: `crates/testkit/data/plan_cards.json`.
#[test]
fn what_is_sent_is_copied_across_its_paragraphs() -> Outcome {
    const TEXT: &str = "Hello,\n\nyou tried our product in December.\nI would like to know why.";
    let mut seen = opens("study/proposed", "email", |daemon| {
        let mut served = daemon.served();
        let steps = served.plan["panes"]["steps"].as_array_mut();
        let mut steps = steps.expect("it has panes").iter_mut();
        let email = steps.find(|pane| pane["step"]["id"] == "email");
        email.expect("one sends an email")["wording"]["text"] = TEXT.into();
    })?;
    let last = TEXT.split('\n').count() - 1;
    let line = |nth: usize| format!("page/wording/text#says:wording#{nth}");
    let from = seen.desk.bounds(&line(0)).ok_or("the first line shows")?;
    let to = seen.desk.bounds(&line(last)).ok_or("the last line shows")?;
    let button = gpui::MouseButton::Left;
    let none = Modifiers::none();
    let start = from.origin + gpui::point(gpui::px(0.), gpui::px(4.));
    let end = to.bottom_right() - gpui::point(gpui::px(1.), gpui::px(4.));
    seen.desk.cx.simulate_mouse_down(start, button, none);
    seen.desk.cx.simulate_mouse_move(end, button, none);
    seen.desk.cx.simulate_mouse_up(end, button, none);
    seen.desk.settle()?;
    assert_eq!(copied(&mut seen)?, TEXT);
    Ok(())
}
