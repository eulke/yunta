//! A step the run came back to: the count after its name, the words that open the rows of its
//! earlier visits, and the way to one of them. The run is the recorded one that repairs `check`
//! three times.

use ratatui::style::Modifier;
use yunta_domain::outline::StepStanding;
use yunta_protocol::thread::{ThreadEntry, ThreadEntryBody, VisitState};
use yunta_render::run_window::{visits_say, EarlierRow};
use yunta_testkit::run_thread::RecordedRun;

use super::reading::{fact, rows_read};
use super::recorded::Watched;
use super::states::{all_hold, holds};
use super::*;
use crate::views::{buffer_to_plain_lines, render_app_to_buffer};

fn repaired() -> RecordedRun {
    RecordedRun::in_state("repaired").expect("the run is recorded")
}

/// The row of `run` that has others inside.
fn holder(run: &RecordedRun) -> ThreadEntry {
    let mut rows = run.thread.entries.iter();
    let held = rows.find(|row| !row.inside().is_empty());
    held.expect("a step repeated").clone()
}

fn is_row<'a>(row: &'a ThreadEntry) -> impl Fn(&Stop) -> bool + 'a {
    |stop| matches!(stop, Stop::Row(id) if *id == row.id)
}

const fn is_visits(stop: &Stop) -> bool {
    matches!(stop, Stop::Visits(_))
}

/// The window with the step open and the rows of its earlier visits listed, by the keys.
fn listed(size: (u16, u16), theme: &TuiTheme) -> Watched {
    let run = repaired();
    let check = holder(&run);
    let mut watched = Watched::open_run(run, size, theme);
    watched.walk("the step", &is_row(&check));
    watched.press(KeyCode::Enter);
    watched.walk("its visits", &is_visits);
    watched.press(KeyCode::Enter);
    watched
}

/// Reached by: `crates/testkit/data/run_thread.json`, `crates/render/src/run_window/earlier.rs`, `crates/render/src/run_window/record.rs`, `crates/tui/src/theme.rs`
#[test]
fn a_step_the_run_came_back_to_reads_as_its_grid() {
    let unicode = TuiTheme::plain_unicode();
    let ascii = listed(SMALL, &TuiTheme::plain_ascii()).at.look().grid();
    assert!(ascii.is_ascii(), "{ascii}");
    let mut record = Watched::open_run(repaired(), WIDE, &unicode);
    record.letter('r');
    for _ in 0..3 {
        record.letter(']');
    }
    all_hold([
        holds(
            "repaired-open-110x34",
            &listed(WIDE, &unicode).at.look().grid(),
        ),
        holds(
            "repaired-open-60x24",
            &listed(SMALL, &unicode).at.look().grid(),
        ),
        holds("repaired-open-ascii-60x24", &ascii),
        holds("record-steps-repaired-110x34", &record.at.look().grid()),
    ]);
}

/// The step says that it repeated and how. What each visit did is there once a person asks for it.
///
/// Reached by: `crates/render/src/run_window/earlier.rs`, `crates/engine/src/thread/repeats.rs`
#[test]
fn the_earlier_visits_are_listed_when_somebody_opens_them() {
    let theme = TuiTheme::plain_unicode();
    let run = repaired();
    let check = holder(&run);
    let sentence = visits_say(&check.body).expect("it repeated");
    let lines = check.inside().iter().map(|row| {
        let EarlierRow { nth, says, came } = EarlierRow::of(&row.body, &check.body);
        format!("{nth} {says} {came}")
    });
    let lines: Vec<String> = lines.collect();

    let mut watched = Watched::open_run(run, WIDE, &theme);
    let closed = watched.at.look();
    assert_eq!(closed.says(&closed.thread(), "check ↻ 4 exit 0"), Ok(()));
    assert!(closed.says(&closed.thread(), &sentence).is_err());

    watched.walk("the step", &is_row(&check));
    watched.press(KeyCode::Enter);
    let open = watched.at.look();
    assert_eq!(open.says(&open.thread(), &sentence), Ok(()));
    assert!(open.says(&open.thread(), &lines[0]).is_err());

    watched.walk("its visits", &is_visits);
    let lit = watched.at.look().lit;
    assert!(lit.contains(&sentence), "the keys are on {lit}");
    watched.press(KeyCode::Enter);
    let listed = watched.at.look();
    let shown = lines.iter().map(String::as_str);
    assert_eq!(listed.says_in_order(&listed.thread(), shown), Ok(()));

    watched.press(KeyCode::Enter);
    let folded = watched.at.look();
    assert!(folded.says(&folded.thread(), &lines[0]).is_err());
}

/// Tab reaches each row of the list while it is open, in the order they read, and Enter opens
/// what that visit had inside.
///
/// Reached by: `crates/engine/src/thread/repeats.rs`
#[test]
fn a_row_of_the_list_opens_as_any_other() {
    let theme = TuiTheme::plain_unicode();
    let check = holder(&repaired());
    for size in [WIDE, SMALL] {
        let mut watched = listed(size, &theme);
        for row in check.inside() {
            watched.press(KeyCode::Tab);
            let on = watched.screen().on.clone();
            assert_eq!(on, Some(Stop::Row(row.id.clone())), "{size:?}");
        }
        let failed = &check.inside()[0];
        let ThreadEntryBody::Step { output, .. } = &failed.body else {
            panic!("a visit of a step");
        };
        let printed = output.as_deref().expect("it printed something").trim();
        watched.walk("the first visit", &is_row(failed));
        let closed = watched.at.look();
        let times = |seen: &Seen| {
            squash(&seen.thread(), &theme)
                .matches(&squash(printed, &theme))
                .count()
        };
        assert_eq!(times(&closed), 1, "{}", closed.grid());
        watched.press(KeyCode::Enter);
        let open = watched.at.look();
        assert_eq!(open.says(&open.thread(), printed), Ok(()));
        assert_ne!(open.thread(), closed.thread(), "it opens");
        let says = open.says(&open.thread(), "1st failed exit 1");
        assert_eq!(says, Ok(()), "what it printed is under it");
    }
}

/// The rail names a step whose only rows are inside another one.
///
/// Reached by: `crates/engine/src/thread/repeats.rs`, `crates/render/src/run_window.rs`
#[test]
fn the_rail_leads_to_a_step_inside_another() {
    for size in [WIDE, SMALL] {
        let run = repaired();
        let check = holder(&run);
        let last = check.inside().last().expect("rows inside").clone();
        let ThreadEntryBody::Step { node, .. } = &last.body else {
            panic!("a step");
        };
        let mut watched = Watched::open_run(run, size, &TuiTheme::plain_unicode());
        watched.walk(
            "the stop of the rail",
            &|stop| matches!(stop, Stop::Route(at) if at == node),
        );
        watched.press(KeyCode::Enter);
        let laid = &watched.screen().laid.thread;
        let is_shown = (laid.roll.shown(laid.top, laid.height))
            .any(|(piece, _)| piece.id.entry() == Some(&last.id));
        let seen = watched.at.look();
        assert!(is_shown, "{size:?}\n{}", seen.grid());
        let EarlierRow { says, came, .. } = EarlierRow::of(&last.body, &check.body);
        // In a small window what it cost takes the end of its line.
        let line: String = format!("{says} {came}").chars().take(30).collect();
        assert_eq!(seen.says(&seen.thread(), &line), Ok(()));
    }
}

/// The recorded run once `check` ended its visit number `visit`, under more lines than fit.
fn repaired_as_of(visit: u32) -> RecordedRun {
    let mut run = RecordedRun::repaired_as_of(visit).expect("the run is recorded");
    let longer: Vec<_> = (0..40).map(|nth| fact(&run, nth)).collect();
    run.thread.entries.splice(0..0, longer);
    run
}

/// The visits of `check` that have a row of their own, by their numbers.
fn visits_apart(watched: &Watched) -> Vec<u32> {
    let rows = watched.screen().entries().iter();
    let visits = rows.filter_map(|row| row.id.strip_prefix("step:check:"));
    let numbers = visits.map(|visit| visit.parse().expect("a number"));
    numbers.collect()
}

fn is_first_visit(stop: &Stop) -> bool {
    matches!(stop, Stop::Row(row) if row == "step:check:1")
}

/// Somebody reads a failure above the end, with the cursor on it or somewhere else, while the run
/// comes back to the step. What they see stays as it is, in a terminal that gets shorter too, and
/// each visit comes under the ones before it.
///
/// Reached by: `crates/render/src/run_window/rows_kept.rs`, `crates/engine/src/thread/repeats.rs`
#[test]
fn nothing_that_is_read_above_the_end_moves() {
    let (width, height) = SMALL;
    for has_the_cursor in [true, false] {
        let size = (width, height + 3);
        let mut watched = Watched::open_run(repaired_as_of(1), size, &TuiTheme::plain_unicode());
        if has_the_cursor {
            watched.walk("the failure", &is_first_visit);
        } else {
            watched.press(KeyCode::Up);
        }
        let mut read = rows_read(&mut watched);
        assert!(read.iter().any(|row| row.contains("exit 1")), "{read:?}");
        for visit in 2..=4 {
            watched.moves_to(repaired_as_of(visit));
            assert_eq!(rows_read(&mut watched), read, "visit {visit}");
            assert_eq!(visits_apart(&watched), Vec::from_iter(1..=visit));
            watched.at.size.1 -= 1;
            watched.at.app.on_resize(width, watched.at.size.1);
            read.truncate(rows_read(&mut watched).len());
        }
        watched.letter('G');
        watched.reconnects();
        assert_eq!(visits_apart(&watched), [1, 2, 3, 4], "nothing came yet");
        watched.adds(fact(&watched.run, 40));
        assert_eq!(visits_apart(&watched), [4]);
    }
}

/// At the end of the thread a visit takes in the ones before it, all but the row that somebody
/// has the cursor in or opened something in.
///
/// Reached by: `crates/render/src/run_window/rows_kept.rs`
#[test]
fn at_the_end_a_row_in_use_stays_by_itself() {
    // End lets go of what has the cursor, and Down does not.
    let (closes, opens) = (KeyCode::Enter, KeyCode::Enter);
    for (keys, stands) in [
        (&[KeyCode::Up, KeyCode::Down][..], true),
        (&[KeyCode::Up, KeyCode::End], false),
        (&[closes, opens, KeyCode::Up, KeyCode::End], true),
        (&[closes, KeyCode::Up, KeyCode::End], false),
    ] {
        let mut watched = Watched::open_run(repaired_as_of(1), SMALL, &TuiTheme::plain_unicode());
        watched.walk("the failure", &is_first_visit);
        for key in keys {
            watched.press(*key);
        }
        assert!(watched.screen().position.follows(), "{keys:?}");
        watched.moves_to(repaired_as_of(2));
        let expected: &[u32] = if stands { &[1, 2] } else { &[2] };
        assert_eq!(visits_apart(&watched), expected, "{keys:?}");
    }
}

/// What a list opens was there already, so nothing says it is new.
///
/// Reached by: `crates/tui/src/state/run/laid.rs`
#[test]
fn an_open_list_is_no_news() {
    let check = holder(&repaired());
    let mut watched = listed(SMALL, &TuiTheme::plain_unicode());
    for row in &check.inside()[..2] {
        watched.walk("a visit", &is_row(row));
        watched.press(KeyCode::Enter);
    }
    let seen = watched.at.look();
    assert_eq!(seen.says(&seen.thread(), "more below · G goes"), Ok(()));
}

/// A failure that a later visit went over is one closed line with no ink of its own. The last one
/// keeps its color and is open.
///
/// Reached by: `crates/engine/src/thread/repeats.rs`, `crates/tui/src/theme.rs`
#[test]
fn only_the_last_failure_stands_out() {
    let theme = TuiTheme::plain_unicode();
    let run = RecordedRun::in_state("cap").expect("the run is recorded");
    let mut watched = Watched::open_run(run, WIDE, &theme);
    let grid = render_app_to_buffer(&mut watched.at.app, WIDE.0, WIDE.1, &theme);
    let rows = buffer_to_plain_lines(&grid);
    let failed = rows.iter().enumerate().filter_map(|(at, row)| {
        let sign = row.find('✕')?;
        let column = row[..sign].chars().count();
        let ink = grid.content[at * usize::from(WIDE.0) + column].modifier;
        Some((ink.contains(Modifier::DIM), row.trim_end().ends_with('▴')))
    });
    let failed: Vec<(bool, bool)> = failed.collect();
    assert_eq!(failed, [(true, false), (true, false), (false, true)]);
}

/// A step at work shows what it does by itself, and that it repeated. What came before waits for
/// somebody to ask.
///
/// Reached by: `crates/domain/src/visits.rs`, `crates/render/src/run_window/earlier.rs`
#[test]
fn a_step_at_work_is_open_with_its_list_closed() {
    let mut run = repaired();
    let check = holder(&run);
    let row = run.thread.entries.iter_mut().find(|row| row.id == check.id);
    let row = row.expect("the step has a row");
    if let ThreadEntryBody::Step {
        state, ended_at, ..
    } = &mut row.body
    {
        (*state, *ended_at) = (VisitState::Running, None);
    }
    for stop in &mut run.run.route.stops {
        if stop.label == "check" {
            stop.standing = StepStanding::Running;
        }
    }
    let watched = Watched::open_run(run, WIDE, &TuiTheme::plain_unicode());
    let (seen, _) = watched.at.the_run();
    let sentence = visits_say(&check.body).expect("it repeated");
    assert_eq!(seen.says(&seen.thread(), &sentence), Ok(()));
    assert_eq!(seen.says(&seen.header(), "● check ↻ 4"), Ok(()));
    let EarlierRow { came, .. } = EarlierRow::of(&check.inside()[0].body, &check.body);
    assert!(seen.says(&seen.thread(), &came).is_err(), "{}", seen.grid());
}
