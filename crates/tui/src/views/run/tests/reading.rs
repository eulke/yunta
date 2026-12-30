//! What a person reads while the run goes on: the rows under their eyes stay there, what they
//! wrote stays written, and what stands in the way says so.

use yunta_domain::event::RunFollows;
use yunta_domain::id::SessionId;
use yunta_protocol::methods::Role;
use yunta_protocol::thread::{ThreadEntry, ThreadEntryBody, VisitState};
use yunta_protocol::views::VoiceMessage;
use yunta_render::run_window::Call;
use yunta_testkit::run_thread::RecordedRun;

use super::recorded::{one_answer, Watched};
use super::*;
use crate::intent::News;
use crate::run_calls::RunCall;
use crate::state::{InitialView, ScreenId};

fn plain() -> TuiTheme {
    TuiTheme::plain_unicode()
}

fn recorded(state: &str) -> RecordedRun {
    RecordedRun::in_state(state).expect("the run is recorded")
}

pub(super) fn fact(run: &RecordedRun, nth: usize) -> ThreadEntry {
    let last = run.thread.entries.last().expect("the run did something");
    ThreadEntry {
        id: format!("fact:{nth}"),
        at: last.at.saturating_add_millis(1),
        body: ThreadEntryBody::Fact {
            text: format!("Something else came, number {nth}"),
            mark: None,
        },
    }
}

/// The rows of the thread, without the row under them that counts what is below.
pub(super) fn rows_read(watched: &mut Watched) -> Vec<String> {
    let seen = watched.at.look();
    let thread = seen.thread();
    let rows = thread
        .lines()
        .skip(1)
        .filter(|row| !row.contains("more below"));
    rows.map(str::to_string).collect()
}

#[test]
fn somebody_at_the_end_goes_with_the_run() {
    let mut watched = Watched::open("building", WIDE, &plain());
    for nth in 0..40 {
        let fact = fact(&watched.run, nth);
        watched.adds(fact);
    }
    let seen = watched.at.look();
    let there = seen.says(&seen.thread(), "Something else came, number 39");
    assert_eq!(there, Ok(()), "{}", seen.grid());
    assert!(!seen.thread().contains("more below"), "{}", seen.grid());
}

/// Whatever comes, above what is read or below it, the rows on the screen are the same ones, and
/// the row under them counts what is new.
///
/// Reached by: `crates/render/src/run_window.rs`, `crates/testkit/data/run_thread.json`
#[test]
fn what_somebody_reads_stays_under_their_eyes() {
    let mut watched = Watched::open("ship", WIDE, &plain());
    watched.press(KeyCode::PageUp);
    let read = rows_read(&mut watched);
    for nth in 0..3 {
        let fact = fact(&watched.run, nth);
        watched.adds(fact);
    }
    assert_eq!(rows_read(&mut watched), read);
    let seen = watched.at.look();
    assert_eq!(
        seen.says(&seen.thread(), "3 new · G goes to the end"),
        Ok(())
    );

    // An entry over them says more than it did.
    let mut run = watched.run.clone();
    run.run.revision += 1;
    run.thread.revision += 1;
    let mut asked = run.thread.entries.iter_mut();
    if let Some(ThreadEntryBody::Request { text, .. }) = asked.next().map(|entry| &mut entry.body) {
        text.push_str("\nAnd say it in the guide.\nAnd in the changelog.");
    }
    watched.moves_to(run);
    assert_eq!(rows_read(&mut watched), read);

    watched.letter('G');
    let seen = watched.at.look();
    assert_eq!(seen.says(&seen.thread(), "number 2"), Ok(()));
    assert!(!seen.grid().contains(" new "), "{}", seen.grid());
}

/// A step at work is open, and folds when it ends. For somebody who reads above the end it stays
/// open until they are back there and something comes.
///
/// Reached by: `crates/render/src/run_window/rows_kept.rs`
#[test]
fn a_step_that_ends_folds_once_nobody_reads_it() {
    let open = |keys: &[KeyCode]| {
        let mut watched = Watched::open("building", SMALL, &plain());
        for key in keys {
            watched.press(*key);
        }
        let mut run = watched.run.clone();
        run.run.revision += 1;
        run.thread.revision += 1;
        let ended_at = Some(watched.at.app.now);
        let ended = run.thread.entries.iter_mut().find_map(|entry| {
            let ThreadEntryBody::Step {
                state,
                ended_at: at,
                ..
            } = &mut entry.body
            else {
                return None;
            };
            let works = *state == VisitState::Running;
            works.then(|| (*state, *at) = (VisitState::Done, ended_at))?;
            Some(entry.id.clone())
        });
        let ended = ended.expect("an agent works");
        assert_eq!(watched.screen().is_row_open(&ended), Some(true));
        watched.moves_to(run);
        (watched, ended)
    };
    let (follows, ended) = open(&[]);
    assert_eq!(follows.screen().is_row_open(&ended), Some(false));

    let (mut reads, ended) = open(&[KeyCode::Up]);
    reads.adds(fact(&reads.run, 0));
    assert_eq!(reads.screen().is_row_open(&ended), Some(true));
    reads.letter('G');
    reads.reconnects();
    let is_open = reads.screen().is_row_open(&ended);
    assert_eq!(is_open, Some(true), "nothing came yet");
    reads.adds(fact(&reads.run, 1));
    assert_eq!(reads.screen().is_row_open(&ended), Some(false));
}

#[test]
fn an_agent_that_talks_moves_nobody_who_reads_above_it() {
    let mut watched = Watched::open("building", SMALL, &plain());
    watched.press(KeyCode::Home);
    let read = rows_read(&mut watched);
    let working = watched
        .run
        .thread
        .entries
        .iter()
        .find_map(|entry| match &entry.body {
            ThreadEntryBody::Step {
                sessions,
                state: VisitState::Running,
                ..
            } => sessions.first().cloned(),
            _ => None,
        });
    let session = working.expect("an agent works");
    for frame in said_by(&watched.run, &session, 30) {
        watched.tell(News::VoiceReceived(frame));
    }
    assert_eq!(rows_read(&mut watched), read);
}

/// Who answers reads what comes of it, wherever they were reading before: their words go to the
/// end of the thread, and so do they.
#[test]
fn who_writes_to_the_run_goes_to_its_end() {
    let mut watched = Watched::open("building", SMALL, &plain());
    watched.press(KeyCode::Home);
    watched.letter('m');
    watched.types("Keep the name short.");
    assert!(watched.at.look().thread().contains("more below"));
    watched.press(KeyCode::Enter);
    let seen = watched.at.look();
    assert_eq!(seen.says(&seen.thread(), "Keep the name short."), Ok(()));
    assert!(!seen.thread().contains("more below"), "{}", seen.grid());
}

/// What a person opens was there already, so nothing says it is new.
#[test]
fn an_old_step_that_opens_is_no_news() {
    let mut watched = Watched::open("plan_gate", SMALL, &plain());
    watched.walk("a step", &|stop| matches!(stop, Stop::Row(_)));
    let closed = watched.at.look();
    watched.press(KeyCode::Enter);
    let open = watched.at.look();
    assert_ne!(open.thread(), closed.thread(), "it opens");
    assert_eq!(open.says(&open.thread(), "more below · G goes"), Ok(()));
}

/// `count` more sentences of `session`, each after the last one the recording has.
fn said_by(run: &RecordedRun, session: &SessionId, count: u64) -> Vec<VoiceMessage> {
    let last = run.voice.get(session).and_then(|said| said.last());
    let last = last.expect("the agent said something").clone();
    let more = (1..=count).map(|nth| {
        let mut frame = serde_json::to_value(&last).expect("a frame serializes");
        frame["seq"] = json!(last.seq + nth);
        frame["kind"] = json!("text");
        frame["text"] = json!(format!("Sentence {nth} of many.\n\n"));
        serde_json::from_value(frame).expect("a frame reads")
    });
    more.collect()
}

#[test]
fn what_opens_beside_the_thread_leaves_it_where_it_was() {
    for size in [WIDE, SMALL, (160, 40)] {
        for state in ["ship", "building"] {
            let mut watched = Watched::open(state, size, &plain());
            watched.press(KeyCode::PageUp);
            let read = rows_read(&mut watched);
            for key in ['r', 'a'] {
                watched.letter(key);
                watched.press(KeyCode::Esc);
                assert_eq!(
                    rows_read(&mut watched),
                    read,
                    "{state} at {size:?} after `{key}`"
                );
            }
        }
    }
}

/// A step of the rail takes the person to its last row in the thread.
#[test]
fn the_rail_goes_to_a_step() {
    let mut watched = Watched::open("delivered", WIDE, &plain());
    let node = |stop: &Stop| matches!(stop, Stop::Route(node) if node.as_str() == "approve-plan");
    watched.walk("a step of the rail", &node);
    watched.press(KeyCode::Enter);
    let node = watched
        .run
        .run
        .route
        .stops
        .iter()
        .find(|stop| stop.label == "approve-plan");
    let node = node
        .and_then(|stop| stop.node.clone())
        .expect("the gate is on the rail");
    let entry = watched.screen().window.entry_of(&node).map(str::to_string);
    let laid = &watched.screen().laid.thread;
    let shown = laid.roll.shown(laid.top, laid.height);
    let is_shown = shown
        .map(|(piece, _)| piece.id.entry())
        .any(|held| held == entry.as_deref());
    assert!(is_shown, "{}", watched.at.look().grid());
}

/// `yunta decide` opens a run ready to answer it, and `yunta status` ready to read it.
#[test]
fn a_run_opens_where_the_command_says() {
    let run = recorded("plan_gate");
    let id = run.run.id.clone();
    let on = |view| {
        let mut watched = Watched::at_a_terminal(run.clone(), view, WIDE, &plain());
        watched.starts();
        watched.screen().on.clone()
    };
    let decides = on(InitialView::Decide(id.clone()));
    assert!(
        matches!(decides, Some(Stop::Button(_))),
        "the keys are on {decides:?}"
    );
    assert_eq!(on(InitialView::Run(id.clone())), None);
}

#[test]
fn a_draft_is_there_when_somebody_comes_back() {
    let mut watched = Watched::open("building", WIDE, &plain());
    watched.letter('m');
    watched.types("Mind the overflow");
    watched.press(KeyCode::Esc);
    watched.press(KeyCode::Esc);
    assert_ne!(watched.at.app.screen, ScreenId::Run);

    let run = watched.run.run.clone();
    watched.opens_from_the_list(&run);
    let seen = watched.at.look();
    assert_eq!(seen.says(&seen.the_box(), "Mind the overflow"), Ok(()));
}

/// The letters shown on an error belong to the draft while the person writes.
/// Reached by: `crates/tui/src/state.rs`, `crates/tui/src/views/run.rs`, `crates/tui/src/views/mod.rs`
#[test]
fn error_shortcuts_leave_a_draft_alone() {
    let mut watched = Watched::open("building", SMALL, &plain());
    watched.tell(News::Error(ProtocolError::internal("Check failed.")));
    let reading = watched.at.look();
    assert_eq!(reading.says(&reading.over_the_keys(), "E details"), Ok(()));

    watched.letter('m');
    watched.types("EX");
    let writing = watched.at.look();
    assert_eq!(writing.says(&writing.the_box(), "EX"), Ok(()));
    assert_eq!(
        writing.says(&writing.over_the_keys(), "Check failed."),
        Ok(())
    );
    assert!(
        !writing.over_the_keys().contains("E details"),
        "{}",
        writing.grid()
    );
    watched.press(KeyCode::Esc);
    let reading = watched.at.look();
    assert_eq!(reading.says(&reading.over_the_keys(), "E details"), Ok(()));
}

/// A connection that drops says so over the keys, takes nothing the person wrote, and reads the
/// whole window again when it is back.
#[test]
fn a_dropped_connection_says_so_and_loses_nothing() {
    let mut watched = Watched::open("building", SMALL, &plain());
    watched.letter('m');
    watched.types("Mind the overflow");
    let link = |connected, resyncing| News::ConnectionChanged {
        connected,
        resyncing,
        detail: None,
    };
    watched.is_silent = true;
    watched.tell(link(false, false));
    let seen = watched.at.look();
    let offline = watched.screen().header().expect("the run was read");
    let says = &offline.lines.first().expect("the link has a line").text;
    assert_eq!(seen.says(&seen.over_the_keys(), says), Ok(()));
    assert_eq!(seen.says(&seen.the_box(), "Mind the overflow"), Ok(()));
    watched.press(KeyCode::Enter);
    let sent =
        |call: &RunCall| matches!(call, RunCall::Window(call) if matches!(**call, Call::Steer(..)));
    assert!(!watched.asked.iter().any(sent), "nothing goes to nobody");

    watched.is_silent = false;
    watched.asked.clear();
    // The run went on while nobody listened.
    watched.run = recorded("checks_failed");
    watched.tell(link(true, true));
    watched.tell(link(true, false));
    let (_, whole) = watched.at.the_run();
    assert_eq!(whole.says(&whole.header(), "Needs you"), Ok(()));
    // Its agent ended without it, so it stands in the thread as a message that was not sent.
    assert_eq!(whole.says(&whole.thread(), "Mind the overflow"), Ok(()));
}

/// Somebody who may only look has no box and no key that answers, and has the side chat.
#[test]
fn a_reader_who_cannot_answer_reads_and_asks() {
    let mut run = recorded("plan_gate");
    if let Some(decision) = run.run.decisions.iter_mut().find(|decision| decision.open) {
        decision.can_resolve = Some(false);
    }
    // The daemon names nobody they could write to.
    run.thread.addressees.clear();
    let view = InitialView::Run(run.run.id.clone());
    let mut watched = Watched::at_a_terminal(run, view, WIDE, &plain());
    watched.at.app.connected_role = Some(Role::Viewer);
    watched.starts();
    let keys: Vec<String> = watched
        .screen()
        .keys()
        .iter()
        .map(|key| key.keys.to_string())
        .collect();
    for answers in ["1", "2", "m", "x", "c"] {
        assert!(!keys.iter().any(|key| key == answers), "{keys:?}");
    }
    let seen = watched.at.look();
    assert_eq!(seen.frame(), None, "{}", seen.grid());
    let (_, whole) = watched.at.the_run();
    let question = &watched
        .run
        .decision
        .as_ref()
        .expect("the gate is open")
        .question;
    assert_eq!(whole.says(&whole.thread(), question), Ok(()));
    watched.chat = one_answer(&watched.run);
    watched.letter('a');
    let seen = watched.at.look();
    assert_eq!(
        seen.says(&seen.grid(), "Why 30 seconds and not 60?"),
        Ok(())
    );
}

/// A run whose workflow nobody can read any more says so where its thread would be, and the rest
/// of its window works.
///
/// Reached by: `crates/engine/src/thread/service.rs`, `crates/render/src/run_window.rs`
#[test]
fn a_thread_that_cannot_be_told_says_why_in_its_place() {
    let run = recorded("stopped");
    let why = "Its workflow is gone from the project. Restore the file, or start another run.";
    let mut watched = Watched::open_run(run.clone(), WIDE, &plain());
    let view = InitialView::Run(run.run.id.clone());
    let mut other = Watched::at_a_terminal(run, view, WIDE, &plain());
    other.is_silent = true;
    other.starts();
    let run = other.takes("for the run", |call| matches!(call, Call::ReadRun(_)));
    let thread = other.takes("for the thread", |call| matches!(call, Call::ReadThread(_)));
    let view = value(&other.run.run);
    other.tell_answer(run, Ok(view));
    let refused = refusal(ErrorCode::Unavailable, why);
    other.tell_answer(thread, Err(refused));

    let seen = other.at.look();
    assert_eq!(seen.says(&seen.thread(), why), Ok(()));
    assert!(
        !seen.over_the_keys().contains("Its workflow"),
        "{}",
        seen.grid()
    );
    let labels = |watched: &mut Watched| {
        let rail = watched.at.look().header();
        rail.lines().last().map(str::to_string)
    };
    assert_eq!(labels(&mut other), labels(&mut watched));
}

/// What came of something done to one run is not said over another.
#[test]
fn a_message_stays_with_its_run() {
    let mut watched = Watched::open("building", WIDE, &plain());
    let run = watched.run.run.clone();
    watched.letter('m');
    watched.types("Mind the overflow");
    watched.press(KeyCode::Enter);
    let steer = watched.takes("to send the words", |call| matches!(call, Call::Steer(..)));
    watched.press(KeyCode::Esc);
    watched.press(KeyCode::Esc);
    let other = recorded("stopped");
    watched.opens_from_the_list(&other.run);
    let why = "Its agent took no words.";
    watched.tell_answer(steer, Err(refusal(ErrorCode::Unavailable, why)));
    let seen = watched.at.look();
    assert!(seen.says(&seen.grid(), why).is_err(), "{}", seen.grid());
    assert_eq!(watched.screen().id, other.run.id);

    watched.press(KeyCode::Esc);
    watched.opens_from_the_list(&run);
    let (_, whole) = watched.at.the_run();
    assert_eq!(whole.says(&whole.thread(), why), Ok(()));
}

/// The run this one follows and the one that follows it stand in the thread, and each is an Enter
/// away with the way back here.
#[test]
fn the_runs_before_and_after_open_from_the_thread() {
    let earlier = recorded("closed").run.id;
    let later = recorded("delivered").run.id;
    let mut run = recorded("stopped");
    if let Some(ThreadEntryBody::Request { follows, .. }) =
        run.thread.entries.first_mut().map(|entry| &mut entry.body)
    {
        *follows = Some(RunFollows {
            run: earlier.clone(),
            includes: None,
        });
    }
    run.thread.entries.push(ThreadEntry {
        body: ThreadEntryBody::FollowedBy { run: later.clone() },
        ..fact(&run, 0)
    });
    for (says, to) in [("Follows", earlier), ("Followed by", later)] {
        let mut watched = Watched::open_run(run.clone(), WIDE, &plain());
        let here = watched.screen().id.clone();
        watched.walk(says, &|stop| *stop == Stop::OtherRun(to.clone()));
        let seen = watched.at.look();
        let words = format!("{says} {}", to.short_id());
        assert_eq!(seen.says(&seen.thread(), &words), Ok(()), "{}", seen.grid());

        watched.press(KeyCode::Enter);
        assert_eq!(watched.screen().id, to);
        watched.press(KeyCode::Esc);
        assert_eq!(watched.screen().id, here);
    }
}

#[test]
fn a_word_longer_than_the_screen_shows_every_letter() {
    let long: String = ('a'..='z').cycle().take(400).collect();
    let mut run = recorded("planning");
    if let Some(ThreadEntryBody::Request { text, .. }) =
        run.thread.entries.first_mut().map(|entry| &mut entry.body)
    {
        *text = format!("Explain {long} to me");
    }
    for size in [WIDE, SMALL] {
        let mut watched = Watched::open_run(run.clone(), size, &plain());
        let words = |stop: &Stop| matches!(stop, Stop::Words(_));
        if stops_have(&watched, &words) {
            watched.walk("the rest of the request", &words);
            watched.press(KeyCode::Enter);
        }
        let (_, whole) = watched.at.the_run();
        assert_eq!(whole.says(&whole.thread(), &long), Ok(()));
    }
}

fn stops_have(watched: &Watched, sought: Sought<'_>) -> bool {
    let laid = &watched.screen().laid.thread;
    laid.roll.stops().any(|(_, stop)| sought(stop))
}

/// A paste is text and never a key: it goes where the person writes, and nowhere while they read.
#[test]
fn a_paste_goes_where_somebody_writes() {
    let mut watched = Watched::open("plan_gate", WIDE, &plain());
    let before = watched.at.look().grid();
    let outcome = watched.at.app.handle_paste("1\nx\n");
    assert!(outcome.effects.is_empty());
    assert_eq!(watched.at.look().grid(), before);

    watched.letter('m');
    let outcome = watched.at.app.handle_paste("Say why\nit is 30");
    watched.gets(outcome.effects);
    let seen = watched.at.look();
    assert_eq!(
        seen.says_in_order(&seen.the_box(), ["Say why", "it is 30"]),
        Ok(())
    );
    assert!(watched.screen().confirmation().is_none());
}
