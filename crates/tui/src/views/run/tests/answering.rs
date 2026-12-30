//! What a person has to have seen, and where they have to be, before a key signs for them.

use yunta_protocol::thread::{AddresseeKind, ThreadEntryBody};
use yunta_render::run_window::{Call, Press};

use super::recorded::Watched;
use super::*;
use yunta_testkit::run_thread::RecordedRun;

use crate::run_calls::RunCall;
use crate::state::run::evidence::About;

fn plain() -> TuiTheme {
    TuiTheme::plain_unicode()
}

fn is_answer(call: &RunCall) -> bool {
    matches!(call, RunCall::Window(call) if matches!(**call, Call::Resolve(..)))
}

fn answers_sent(watched: &Watched) -> usize {
    watched.asked.iter().filter(|call| is_answer(call)).count()
}

/// Lets the clock go on until the window waits for nothing it said it waits for.
pub(super) fn waits(watched: &mut Watched) {
    for _ in 0..MOST_KEYS {
        let blocked = |watched: &Watched| {
            let open = watched.screen().confirmation();
            open.and_then(|open| open.blocked.clone())
        };
        if blocked(watched).is_none_or(|why| !why.contains("Arming")) {
            break;
        }
        let left = watched
            .at
            .app
            .next_tick()
            .expect("the window waits for the clock");
        let left = i64::try_from(left.as_millis()).unwrap_or(1).max(1);
        watched.at.app.now = watched.at.app.now.saturating_add_millis(left);
        let effects = watched.at.app.tick();
        watched.gets(effects);
    }
}

/// A person who pressed the first option of the plan's gate, went over the places the
/// confirmation names, and waited for it to be ready.
fn about_to_sign(size: (u16, u16)) -> Watched {
    signs_from(Watched::open("plan_gate", size, &plain()))
}

fn signs_from(mut watched: Watched) -> Watched {
    watched.letter('1');
    assert!(
        watched.screen().confirmation().is_some(),
        "{}",
        watched.at.look().grid()
    );
    if watched
        .screen()
        .confirmation()
        .is_some_and(|open| open.acknowledge.is_some())
    {
        watched.letter(' ');
    }
    waits(&mut watched);
    watched
}

/// Presses Enter while the row of keys says that it reads on, and says how many times that was.
pub(super) fn reads_on(watched: &mut Watched) -> usize {
    let mut pages = 0;
    while watched.at.look().keys().contains("Read on") {
        assert!(pages < MOST_KEYS, "it never ends");
        watched.press(KeyCode::Enter);
        assert_eq!(answers_sent(watched), 0, "it signed what nobody read");
        pages += 1;
    }
    pages
}

/// Enter signs only after the last row of what is signed was on the screen. Where it all fits it
/// was, and where it does not Enter reads on until then.
///
/// Reached by: `crates/render/src/run_window/confirming.rs`, `crates/testkit/data/run_thread.json`
#[test]
fn enter_reads_to_the_end_before_it_signs() {
    let mut short = about_to_sign(SMALL);
    assert!(
        reads_on(&mut short) > 0,
        "it does not fit:\n{}",
        short.at.look().grid()
    );
    short.press(KeyCode::Enter);
    assert_eq!(answers_sent(&short), 1, "{}", short.at.look().grid());

    let mut tall = about_to_sign((WIDE.0, 60));
    assert_eq!(
        reads_on(&mut tall),
        0,
        "it fits:\n{}",
        tall.at.look().grid()
    );
    tall.press(KeyCode::Enter);
    assert_eq!(answers_sent(&tall), 1);
}

/// The daemon answers a place opened here with every place this person opened, on any screen. It
/// hears of this one once it is back, when it was away.
///
/// Reached by: `crates/protocol/src/methods.rs`, `crates/render/src/run_window/deciding.rs`
#[test]
fn a_place_opened_on_another_screen_is_open_here() {
    let mut watched = Watched::open("plan_gate", WIDE, &plain());
    let left_to_open = |watched: &mut Watched| {
        watched.letter('1');
        let open = watched.screen().confirmation().expect("it asks to confirm");
        let places = open.acknowledge.iter().flat_map(|asks| &asks.places);
        let left: Vec<String> = places.map(|place| place.id.clone()).collect();
        watched.press(KeyCode::Esc);
        left
    };
    let left = left_to_open(&mut watched);
    assert!(!left.is_empty(), "{}", watched.at.look().grid());

    let marks = |call: &Call| matches!(call, Call::MarkOpened(_));
    let told = watched.takes("to mark a place", marks);
    watched.tell_answer(told, Err(refusal(ErrorCode::Unavailable, "It is away.")));
    watched.reconnects();
    let told = watched.takes("to mark the place again", marks);
    let opened = json!({ "ok": true, "detail": left.join(",") });
    watched.tell_answer(told, Ok(opened));
    assert_eq!(left_to_open(&mut watched), Vec::<String>::new());
}

/// A terminal made narrower breaks the lines in more rows, and the ones nobody saw are read.
#[test]
fn rows_nobody_saw_are_read_after_the_terminal_shrinks() {
    let mut watched = signs_from(Watched::open("plan_gate_round_2", (WIDE.0, 60), &plain()));
    assert_eq!(reads_on(&mut watched), 0);
    watched.at.size = SMALL;
    watched.at.app.on_resize(SMALL.0, SMALL.1);
    let _ = watched.at.paint();
    assert!(reads_on(&mut watched) > 0, "{}", watched.at.look().grid());
}

/// An answer that lacks a required one says which, and Enter goes there with nothing sent.
///
/// Reached by: `crates/render/src/run_window/deciding.rs`, `crates/render/src/run_window/confirming.rs`, `crates/testkit/data/run_thread.json`
#[test]
fn a_question_left_out_is_one_key_away() {
    let mut run = RecordedRun::in_state("questions").expect("the run is recorded");
    let decision = run
        .decision
        .as_mut()
        .and_then(|decision| decision.questions.as_mut());
    let asked = decision
        .and_then(|asked| asked.questions.first_mut())
        .expect("it asks something");
    asked.required = true;
    asked.assumes = None;
    let id = asked.id.clone();
    let mut watched = Watched::open_run(run, SMALL, &plain());
    watched.letter('1');
    waits(&mut watched);
    let _ = reads_on(&mut watched);
    assert!(
        watched.at.look().keys().contains("To the question"),
        "{}",
        watched.at.look().grid()
    );
    watched.press(KeyCode::Enter);
    assert_eq!(answers_sent(&watched), 0);
    let on = watched.screen().on.clone();
    let is_there = matches!(&on, Some(Stop::Question { question, .. } | Stop::Value { question, .. })
        if question.as_str() == id.as_str());
    assert!(is_there, "the keys are on {on:?}");
}

/// The words that warn of what is not in the plan lead to the first of those files, from the box
/// and from the row of a question that is not in it.
///
/// Reached by: `crates/render/src/run_window/deciding.rs`, `crates/engine/src/thread/beside.rs`,
/// `crates/testkit/data/run_thread.json`
#[test]
fn what_a_question_warns_of_opens_the_first_file() {
    const WARNS: &str = "Six files were not in the plan.";
    for may_answer in [true, false] {
        let mut run = RecordedRun::in_state("beside_to_ship").expect("the run is recorded");
        run.thread
            .addressees
            .retain(|to| may_answer || !matches!(to.to, AddresseeKind::Decision { .. }));
        let mut watched = Watched::open_run(run, WIDE, &plain());
        watched.walk("the warning", &|stop| matches!(stop, Stop::Warning(_)));
        let seen = watched.at.look();
        assert!(seen.lit.contains(WARNS), "{}", seen.lit);
        let (says, not) = match may_answer {
            true => (seen.the_box(), seen.thread()),
            false => (seen.thread(), seen.the_box()),
        };
        assert_eq!(seen.says(&says, WARNS), Ok(()));
        assert!(seen.says(&not, WARNS).is_err(), "{not}");
        let painted = watched.at.paint();
        let cells = painted.backend().buffer().content().iter();
        let links =
            cells.filter(|cell| cell.modifier.contains(ratatui::style::Modifier::UNDERLINED));
        let links: String = links.map(ratatui::buffer::Cell::symbol).collect();
        assert!(links.contains(WARNS), "{links}");
        watched.press(KeyCode::Enter);
        let open = watched.screen().evidence.as_ref();
        let about = open.map(|open| &open.about);
        assert!(
            matches!(about, Some(About::File { path }) if path == "tests/doubling.sh"),
            "{about:?}"
        );
    }
}

/// A question answered from a list shows the answer in force, the agent's before anybody chooses
/// and the person's after, and taking it back leaves the agent's again.
///
/// Reached by: `crates/testkit/data/run_thread.json`, `crates/render/src/run_window/deciding.rs`
#[test]
fn a_choice_shows_the_answer_in_force() {
    let mut watched = Watched::open("questions", WIDE, &plain());
    let stands = |watched: &mut Watched, says: &str, not: &str| {
        let seen = watched.at.look();
        let thread = seen.thread();
        assert_eq!(seen.says(&thread, says), Ok(()));
        assert!(seen.says(&thread, not).is_err(), "{thread}");
    };
    stands(&mut watched, "Assumed (●) Yes ( ) No", "(●) No");
    // The cursor stands before what it is on.
    watched.walk(
        "No",
        &|stop| matches!(stop, Stop::Value { value, .. } if value == "false"),
    );
    watched.press(KeyCode::Enter);
    stands(&mut watched, "( ) Yes ▸(●) No", "Assumed");
    // The cursor is still on it, and the same key takes it back.
    watched.press(KeyCode::Enter);
    stands(&mut watched, "Assumed (●) Yes ▸( ) No", "(●) No");
    // To choose what the agent assumed makes it the person's answer.
    watched.walk(
        "Yes",
        &|stop| matches!(stop, Stop::Value { value, .. } if value == "true"),
    );
    watched.press(KeyCode::Enter);
    stands(&mut watched, "▸(●) Yes ( ) No", "Assumed");
}

/// On a terminal where a step lies over the thread, who signs with it open sees the thread again:
/// what comes of their answer is there.
#[test]
fn who_signs_sees_the_thread() {
    let mut watched = Watched::open("plan_gate", SMALL, &plain());
    watched.walk("a step", &is_a_step);
    watched.press(KeyCode::Enter);
    let covered = |watched: &mut Watched| watched.at.look().grid().contains("Esc Close");
    assert!(covered(&mut watched));
    let mut watched = signs_from(watched);
    let _ = reads_on(&mut watched);
    watched.press(KeyCode::Enter);
    assert_eq!(answers_sent(&watched), 1);
    assert!(!covered(&mut watched), "{}", watched.at.look().grid());
}

/// A key held down reads on, as an arrow does, and never signs. Pressing it again does.
#[test]
fn a_held_key_reads_on_and_signs_nothing() {
    let mut watched = about_to_sign(SMALL);
    let enter = KeyEvent::plain(KeyCode::Enter);
    for _ in 0..MOST_KEYS {
        let outcome = watched.at.app.handle_key(enter, true);
        watched.gets(outcome.effects);
        let _ = watched.at.look();
    }
    assert_eq!(answers_sent(&watched), 0);
    let seen = watched.at.look();
    assert!(!seen.keys().contains("Read on"), "{}", seen.grid());
    let says = "Enter came too soon after the last one. Press it again.";
    assert_eq!(seen.says(&seen.over_the_keys(), says), Ok(()));
    watched.press(KeyCode::Enter);
    assert_eq!(answers_sent(&watched), 1);
}

/// Two presses close together are one act after another where neither signs: a person goes from the
/// confirmation to the question it lacks, and writes the answer.
#[test]
fn enter_goes_on_as_fast_as_somebody_presses_it() {
    let mut watched = Watched::open("questions", WIDE, &plain());
    let written = |stop: &Stop| matches!(stop, Stop::Question { .. });
    watched.walk("a question to write", &written);
    let outcome = watched
        .at
        .app
        .handle_key(KeyEvent::plain(KeyCode::Enter), true);
    watched.gets(outcome.effects);
    watched.types("Ready");
    assert!(watched.at.look().thread().contains("Ready"));
}

/// A terminal another window covers gets keys meant for something else, so it signs nothing until
/// a key that signs nothing says somebody is there.
#[test]
fn a_terminal_without_the_focus_signs_nothing() {
    let mut watched = about_to_sign((WIDE.0, 60));
    let effects = watched.at.app.on_focus(false);
    watched.gets(effects);
    watched.press(KeyCode::Enter);
    assert_eq!(answers_sent(&watched), 0);
    let seen = watched.at.look();
    let says = "This terminal may not have the focus.";
    assert_eq!(seen.says(&seen.over_the_keys(), says), Ok(()));

    let effects = watched.at.app.on_focus(true);
    watched.gets(effects);
    waits(&mut watched);
    let _ = reads_on(&mut watched);
    watched.press(KeyCode::Enter);
    assert_eq!(answers_sent(&watched), 1, "{}", watched.at.look().grid());
}

/// The person changed a file elsewhere and came back: what the decision offers is read again,
/// with no event to ask for it.
///
/// Reached by: `crates/render/src/run_window.rs`, `crates/render/src/run_window/deciding.rs`
#[test]
fn coming_back_reads_again_what_a_decision_offers() {
    let mut watched = Watched::open("checks_failed", WIDE, &plain());
    let mut view = watched.run.decision.clone().expect("the failure is open");
    let effects = watched.at.app.on_focus(false);
    watched.gets(effects);
    let retry = view.menu.first_mut().expect("it offers something");
    retry.label = "Retry with what changed".to_string();
    watched.run.decision = Some(view);
    let effects = watched.at.app.on_focus(true);
    watched.gets(effects);
    let seen = watched.at.look();
    assert_eq!(
        seen.says(&seen.the_box(), "Retry with what changed"),
        Ok(())
    );
}

#[test]
fn not_signing_leaves_everything_as_it_was() {
    let mut watched = Watched::open("plan_gate", SMALL, &plain());
    watched.letter('m');
    watched.types("Say why");
    watched.press(KeyCode::Tab);
    let option = |stop: &Stop| matches!(stop, Stop::Button(Press::Option(_)));
    watched.walk("an option", &option);
    let before = watched.at.look().grid();
    watched.press(KeyCode::Enter);
    assert!(watched.screen().confirmation().is_some());
    watched.press(KeyCode::Esc);
    assert_eq!(watched.at.look().grid(), before);
}

/// Words the daemon sends in a question are words, whatever a terminal would do with them.
///
/// Reached by: `crates/protocol/src/views.rs`
#[test]
fn a_question_cannot_drive_the_terminal() {
    let mut watched = Watched::open("cap", WIDE, &plain());
    let mut run = watched.run.clone();
    run.run.revision += 1;
    run.thread.revision += 1;
    let hostile = "Grant\u{1b}[2J\u{7}\u{202e} more?";
    for entry in &mut run.thread.entries {
        if let ThreadEntryBody::Decision { question, .. } = &mut entry.body {
            *question = hostile.to_string();
        }
    }
    if let Some(decision) = &mut run.decision {
        decision.question = hostile.to_string();
    }
    watched.moves_to(run);
    let grid = watched.at.look().grid();
    for control in ['\u{1b}', '\u{7}', '\u{202e}'] {
        assert!(!grid.contains(control), "{grid:?}");
    }
    assert!(grid.contains("Grant"), "{grid}");
}
