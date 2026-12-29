//! That the keys tell the truth: what the row at the bottom and `?` list does something where it
//! is listed, and a key neither lists does nothing.

use std::collections::BTreeSet;
use std::sync::Mutex;

use yunta_domain::plan::card::{PlanEvidence, PlanTarget};
use yunta_testkit::run_thread::RecordedRun;

use super::recorded::{one_answer, Watched};
use super::*;
use crate::state::run::evidence::About;
use crate::state::run::keys::Key;

/// Everything a terminal can report that the window could take, but for text.
fn every_key() -> Vec<KeyEvent> {
    let letters = (' '..='~').map(|letter| KeyEvent::plain(KeyCode::Char(letter)));
    let controls = ('a'..='z').map(ctrl);
    let moves = [
        KeyCode::Enter,
        KeyCode::Esc,
        KeyCode::Tab,
        KeyCode::BackTab,
        KeyCode::Up,
        KeyCode::Down,
        KeyCode::Left,
        KeyCode::Right,
        KeyCode::PageUp,
        KeyCode::PageDown,
        KeyCode::Home,
        KeyCode::End,
    ];
    let moves = moves.into_iter().flat_map(|code| {
        let shifted = KeyEvent {
            modifiers: KeyModifiers::SHIFT,
            ..KeyEvent::plain(code)
        };
        [KeyEvent::plain(code), shifted]
    });
    letters.chain(controls).chain(moves).collect()
}

/// What a person sees: the grid, where they write and what the cursor is on.
type Sight = (Vec<String>, Option<Position>, String);

fn sight(at: &mut Terminal) -> Sight {
    let seen = at.look();
    (seen.rows, seen.cursor, seen.lit)
}

/// Whether pressing `key` changes what a person sees `before`, sends something, or leaves the
/// terminal.
fn does_something(at: &Terminal, before: &Sight, key: KeyEvent) -> bool {
    let mut after = at.clone();
    let outcome = after.app.handle_key(key, false);
    if !outcome.effects.is_empty() || outcome.exit.is_some() || outcome.foreground.is_some() {
        return true;
    }
    sight(&mut after) != *before
}

/// Somewhere a person can be in the window of a run, by what they did to be there.
struct Place {
    what: &'static str,
    watched: Watched,
}

fn places(run: &RecordedRun, size: (u16, u16)) -> Vec<Place> {
    let theme = TuiTheme::plain_unicode();
    let opened = Watched::open_run(run.clone(), size, &theme);
    let mut asked = opened.clone();
    asked.chat = one_answer(run);
    let after = |what, keys: &[KeyCode]| {
        let mut watched = asked.clone();
        for key in keys {
            watched.press(*key);
        }
        Place { what, watched }
    };
    let letter = KeyCode::Char;
    let up_the_chat = [letter('a'), KeyCode::BackTab, KeyCode::BackTab];
    let mut places = vec![
        after("opens it", &[]),
        after("scrolls it", &[KeyCode::PageUp]),
        after("goes to its start", &[KeyCode::Home]),
        after("writes", &[letter('m')]),
        after("writes a word", &[letter('m'), letter('w')]),
        after("opens the side chat", &[letter('a')]),
        after("goes up the side chat", &up_the_chat),
        after("writes in the side chat", &[letter('a'), letter('w')]),
        after("opens the record", &[letter('r')]),
        after("answers", &[letter('1')]),
        after("stops the run", &[letter('x')]),
        after("raises a limit", &[letter('g')]),
    ];
    let mut cards = Vec::new();
    along_the_column(&opened, |stop, watched| {
        let what = match stop {
            Stop::PlanPlace { place, .. } => match place.part {
                Part::Step { .. } => "opens a step",
                _ => "writes about a place of a plan",
            },
            Stop::PlanLink { to, .. } => match to {
                PlanTarget::Block { .. } => "goes to another part of a plan",
                PlanTarget::Note { .. } => "leaves a note a link has",
                PlanTarget::Evidence { evidence } => match evidence {
                    PlanEvidence::Step { .. } => "opens a step by its number",
                    PlanEvidence::Proofs => "opens the proofs of a plan",
                    PlanEvidence::Touches => "opens what a plan touches",
                    PlanEvidence::Cost => "opens what a plan costs",
                    PlanEvidence::Sources => "opens where a plan comes from",
                    PlanEvidence::Change { .. } => "opens a change by its outcome",
                },
            },
            Stop::PlanPart { .. } => "goes to a part of a plan",
            Stop::PlanRound(_) => "opens a round of a plan",
            Stop::Leeway => "opens the ways the run can go",
            Stop::File { .. } => "opens a file",
            Stop::Warning(_) => "opens what a question warns of",
            Stop::Finding { .. } => "opens a finding",
            Stop::Recipient => "chooses whom to write to",
            _ => return,
        };
        if cards.contains(&what) {
            return;
        }
        cards.push(what);
        let mut watched = watched.clone();
        watched.press(KeyCode::Enter);
        places.push(Place {
            what,
            watched: watched.clone(),
        });
        watched.press(KeyCode::Down);
        places.push(Place { what, watched });
    });
    places
}

/// Goes with Tab through the run's column, from where it opens to where it is again, and shows
/// `on` each stop with the window there. Gives back all of them. Tab that comes back to any other
/// one goes no further than that.
pub(super) fn along_the_column(from: &Watched, mut on: impl FnMut(&Stop, &Watched)) -> Vec<Stop> {
    let mut watched = from.clone();
    let mut stops: Vec<Stop> = Vec::new();
    for _ in 0..MOST_KEYS {
        watched.press(KeyCode::Tab);
        let stop = watched.screen().on.clone();
        let Some(stop) = stop.filter(|stop| stops.first() != Some(stop)) else {
            return stops;
        };
        assert!(!stops.contains(&stop), "Tab goes around {stop:?}");
        on(&stop, &watched);
        stops.push(stop);
    }
    panic!("Tab has more stops than keys to press: {}", stops.len());
}

/// Runs `holds` on every recorded run at both sizes, a thread for each, and says each that fails.
fn on_every_run(holds: impl Fn(&RecordedRun, (u16, u16)) -> Vec<String> + Sync) {
    let runs = RecordedRun::all().expect("the recorded runs parse");
    let holds = &holds;
    let failed: Vec<String> = std::thread::scope(|scope| {
        let running: Vec<_> = (runs.iter())
            .flat_map(|run| [WIDE, SMALL].map(|size| scope.spawn(move || holds(run, size))))
            .collect();
        let ended = running.into_iter();
        ended
            .flat_map(|one| one.join().expect("a run is looked at"))
            .collect()
    });
    assert!(
        failed.is_empty(),
        "{} of them:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

/// Where the keys and the letters stand apart: a letter is a letter in a text, and a key there
/// only when it is listed.
fn takes_text(screen: &RunScreen) -> bool {
    screen.picking.is_none() && (screen.field().is_some() || screen.keyboard == Keyboard::Chat)
}

/// The keys tell the truth wherever a person can be, in every run and at both sizes:
/// - What the row and `?` list does something.
/// - A key neither lists does nothing.
/// - `?` lists the keys of the place, all of them, and gives the window back as it was.
/// - The row always says how to go back, and where the rest of the keys are.
/// - What the header names with a letter is a key of the place, unless it is what is open.
///
/// The second and the third are about the table of keys alone, so two places with the same table
/// are looked at once.
///
/// Reached by: `crates/render/src/run_window.rs`, `crates/render/src/run_window/**`, `crates/testkit/data/run_thread.json`
#[test]
fn the_keys_do_what_the_window_says_wherever_a_person_is() {
    let tables = Mutex::new(BTreeSet::new());
    on_every_run(|run, size| {
        let mut failed = Vec::new();
        for Place { what, mut watched } in places(run, size) {
            let before = sight(&mut watched.at);
            let keys = watched.screen().keys();
            let mut rules = vec![
                listed_keys_do_something(&watched, &before, &keys),
                the_row_keeps_the_way_back(&mut watched),
                the_header_names_keys_of_the_place(&mut watched, &keys),
            ];
            let screen = watched.screen();
            let named = keys.iter().map(|key| format!("{} {}", key.keys, key.word));
            let table: Vec<String> = named.collect();
            let is_new = (tables.lock().expect("no thread broke")).insert(table);
            if is_new && !takes_text(screen) {
                rules.push(no_other_key_does(&watched.at, &before, &keys));
                if screen.picking.is_none() {
                    rules.push(the_list_has_each(&watched.at, &before, &keys));
                }
            }
            let broken = rules.into_iter().filter_map(Result::err);
            failed.extend(broken.map(|why| {
                let state = &run.state;
                format!("{state} at {size:?}, somebody who {what}: {why}")
            }));
        }
        failed
    });
}

fn listed_keys_do_something(watched: &Watched, before: &Sight, keys: &[Key]) -> Outcome {
    let events = keys
        .iter()
        .flat_map(|key| key.events().into_iter().map(move |event| (key, event)));
    let idle: Vec<String> = events
        .filter(|(_, event)| !does_something(&watched.at, before, *event))
        .map(|(key, _)| format!("{} ({})", key.keys, key.word))
        .collect();
    if idle.is_empty() {
        return Ok(());
    }
    Err(format!("{} does nothing", idle.join(", ")))
}

fn no_other_key_does(at: &Terminal, before: &Sight, keys: &[Key]) -> Outcome {
    let listed: Vec<_> = (keys.iter().flat_map(Key::events))
        .map(|event| (event.code, event.modifiers))
        .collect();
    let others = every_key().into_iter().filter(|event| {
        let shifted = event.modifiers == KeyModifiers::SHIFT;
        // A terminal may say Shift of a Tab in either way.
        let is_back_tab = shifted && event.code == KeyCode::BackTab;
        !is_back_tab && !listed.contains(&(event.code, event.modifiers))
    });
    let does: Vec<KeyEvent> = others
        .filter(|event| does_something(at, before, *event))
        .collect();
    if does.is_empty() {
        return Ok(());
    }
    Err(format!("no list has {does:?}, and each does something"))
}

fn the_list_has_each(at: &Terminal, before: &Sight, keys: &[Key]) -> Outcome {
    let listed: Vec<String> = (keys.iter())
        .filter(|key| key.in_list())
        .map(|key| format!("{} {}", key.keys, key.word))
        .collect();
    let mut list = at.clone();
    list.press(KeyCode::Char('?'));
    // The list scrolls where the terminal is shorter than it.
    let mut seen = list.look();
    let mut read = seen.grid();
    for _ in 0..listed.len() {
        list.press(KeyCode::Down);
        let further = list.look();
        if further.rows == seen.rows {
            break;
        }
        read.push_str(&further.grid());
        seen = further;
    }
    seen.says_in_order(&read, listed.iter().map(String::as_str))?;
    let mut back = at.clone();
    back.press(KeyCode::Char('?'));
    back.press(KeyCode::Esc);
    if sight(&mut back) == *before {
        Ok(())
    } else {
        Err("the window moved under `?`".to_string())
    }
}

fn the_row_keeps_the_way_back(watched: &mut Watched) -> Outcome {
    let seen = watched.at.look();
    let screen = watched.screen();
    seen.says(seen.keys(), "Esc")?;
    if takes_text(screen) || screen.picking.is_some() {
        return Ok(());
    }
    seen.says(seen.keys(), "? Keys")
}

fn the_header_names_keys_of_the_place(watched: &mut Watched, keys: &[Key]) -> Outcome {
    let screen = watched.screen();
    if takes_text(screen) || screen.picking.is_some() {
        return Ok(());
    }
    let reads_the_record = screen.keyboard == Keyboard::Evidence
        && (screen.evidence.as_ref()).is_some_and(|open| matches!(open.about, About::Record(_)));
    let header = watched.at.look().header();
    let offers = [("r", "Record"), ("a", "Side chat")].into_iter();
    let idle: Vec<&str> = offers
        .filter(|(letter, words)| header.contains(&format!("{letter} {words}")))
        .filter(|(letter, _)| !(reads_the_record && *letter == "r"))
        .filter(|(letter, _)| !keys.iter().any(|key| key.keys == *letter))
        .map(|(_, words)| words)
        .collect();
    if idle.is_empty() {
        return Ok(());
    }
    Err(format!(
        "the header offers {}, which has no key",
        idle.join(" and ")
    ))
}

/// Enter on anything Tab goes to does what the row of keys says it does, and Tab goes to
/// everything there is.
///
/// Reached by: `crates/render/src/run_window.rs`, `crates/render/src/run_window/**`, `crates/testkit/data/run_thread.json`
#[test]
fn tab_goes_to_everything_and_enter_does_what_it_says_there() {
    on_every_run(|run, size| {
        let mut failed = Vec::new();
        let watched = Watched::open_run(run.clone(), size, &TuiTheme::plain_unicode());
        let stops = along_the_column(&watched, |stop, watched| {
            let place = format!("{} at {size:?}, on {stop:?}", run.state);
            let laid = &watched.screen().laid;
            let row = laid.thread.roll.row_with(stop);
            let shown = row.is_none_or(|row| laid.thread.shown().contains(&row));
            if !shown {
                failed.push(format!("{place}: it is out of sight"));
            }
            let keys = watched.screen().keys();
            let enter = keys.iter().find(|key| key.keys == "Enter");
            let mut at = watched.at.clone();
            let before = sight(&mut at);
            let does = does_something(&at, &before, KeyEvent::plain(KeyCode::Enter));
            match enter {
                Some(enter) if !does => {
                    failed.push(format!("{place}: Enter ({}) does nothing", enter.word));
                }
                None if does => failed.push(format!("{place}: Enter is not listed")),
                _ => {}
            }
        });
        let laid = &watched.screen().laid;
        let painted = laid
            .header
            .iter()
            .chain(laid.thread.roll.stops().map(|(_, stop)| stop));
        for stop in painted.filter(|stop| !stops.contains(stop)) {
            failed.push(format!(
                "{} at {size:?}: Tab does not go to {stop:?}",
                run.state
            ));
        }
        failed
    });
}
