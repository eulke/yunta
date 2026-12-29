//! A run in each state the engine recorded, whole on the terminal.
//!
//! `grids` holds the window of every state at both sizes, as a person reads it. A change that
//! means to change one writes them again with `YUNTA_RECORD=1`, and its diff is what a reviewer
//! reads.

use std::path::Path;

use yunta_domain::mark::Marked;
use yunta_domain::plan::card::{PlanCard, PlanStanding};
use yunta_protocol::thread::{ChecksState, DecisionState, ThreadEntryBody};
use yunta_render::run_window::evidence::short_commit;
use yunta_render::run_window::{checks_say, failure_says};
use yunta_render::views::built_so_far;
use yunta_testkit::run_thread::RecordedRun;

use super::recorded::{one_answer, Watched};
use super::script::entry_lines;
use super::*;

/// Set it to write the grids instead of comparing with them.
const RECORDS: &str = "YUNTA_RECORD";

/// Room for the run and its side chat, one beside the other.
const BESIDE: (u16, u16) = (160, 34);

fn recorded() -> Vec<RecordedRun> {
    RecordedRun::all().expect("the recorded runs parse")
}

/// Compares `grid` with the file `name`, or writes it.
pub(super) fn holds(name: &str, grid: &str) -> Outcome {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/views/run/tests/grids")
        .join(format!("{name}.txt"));
    let rows: Vec<&str> = grid.lines().map(str::trim_end).collect();
    let grid = format!("{}\n", rows.join("\n"));
    if std::env::var_os(RECORDS).is_some() {
        return std::fs::write(&file, grid).map_err(|err| format!("{}: {err}", file.display()));
    }
    let held = std::fs::read_to_string(&file).unwrap_or_default();
    if held == grid {
        return Ok(());
    }
    Err(format!(
        "{name}: the terminal has\n{grid}\nand {} has\n{held}",
        file.display()
    ))
}

pub(super) fn all_hold(outcomes: impl IntoIterator<Item = Outcome>) {
    let failed: Vec<String> = outcomes.into_iter().filter_map(Result::err).collect();
    assert!(failed.is_empty(), "{}", failed.join("\n\n"));
}

/// Reached by: `crates/testkit/data/run_thread.json`, `crates/render/src/run_window.rs`, `crates/render/src/run_window/**`, `crates/protocol/src/thread.rs`
#[test]
fn every_state_of_a_run_reads_as_its_grid() {
    let theme = TuiTheme::plain_unicode();
    all_hold(recorded().into_iter().flat_map(|run| {
        [WIDE, SMALL].map(|size| {
            let name = format!("{}-{}x{}", run.state, size.0, size.1);
            let grid = Watched::open_run(run.clone(), size, &theme)
                .at
                .look()
                .grid();
            holds(&name, &grid)
        })
    }));
}

/// One state with something open beside it, and without color or the glyphs of a rich terminal.
///
/// Reached by: `crates/testkit/data/run_thread.json`, `crates/render/src/run_window.rs`, `crates/render/src/run_window/**`
#[test]
fn what_opens_beside_a_run_reads_as_its_grid() {
    let theme = TuiTheme::plain_unicode();
    let asked = |size| {
        let mut watched = Watched::open("plan_gate", size, &theme);
        watched.chat = one_answer(&watched.run);
        watched.letter('a');
        watched.at.look().grid()
    };
    let evidence = |state: &str, sought: Sought<'_>, size| {
        let mut watched = Watched::open(state, size, &theme);
        watched.walk("its card", sought);
        watched.press(KeyCode::Enter);
        watched.at.look().grid()
    };
    let is_file = |stop: &Stop| matches!(stop, Stop::File { .. });
    let ascii = Watched::open("ship", SMALL, &TuiTheme::plain_ascii())
        .at
        .look()
        .grid();
    assert!(ascii.is_ascii(), "{ascii}");
    all_hold([
        holds("side-chat-110x34", &asked(WIDE)),
        holds("side-chat-160x34", &asked(BESIDE)),
        holds("side-chat-60x24", &asked(SMALL)),
        holds("file-110x34", &evidence("ship", &is_file, WIDE)),
        holds("file-160x34", &evidence("ship", &is_file, BESIDE)),
        holds("file-60x24", &evidence("ship", &is_file, SMALL)),
        holds("step-110x34", &evidence("building", &is_a_step, WIDE)),
        holds("ship-ascii-60x24", &ascii),
    ]);
}

/// Reached by: `crates/testkit/data/run_thread.json`, `crates/render/src/method_views/**`, `crates/protocol/src/views.rs`
#[test]
fn every_section_of_the_record_reads_as_its_grid() {
    let theme = TuiTheme::plain_unicode();
    let mut watched = Watched::open("delivered", WIDE, &theme);
    watched.letter('r');
    let sections = ["events", "receipt", "usage", "steps", "details"].map(|section| {
        if section == "receipt" {
            watched.letter('v');
        }
        let grid = watched.at.look().grid();
        watched.letter(']');
        holds(&format!("record-{section}-110x34"), &grid)
    });
    all_hold(sections);
}

/// The title of checks, in the parts a terminal paints apart: the count of their visits stands
/// between the name and what came of them, and a card counts with signs.
pub(super) fn checks_words(entry: &ThreadEntryBody) -> Vec<String> {
    let ThreadEntryBody::Checks {
        label,
        state,
        passed,
        failed,
        sign,
        over,
        ..
    } = entry
    else {
        return Vec::new();
    };
    let mut words = vec![label.clone()];
    words.extend(sign.as_ref().map(|sign| format!("↻ {}", sign.total)));
    let is_card = !over && matches!(state, ChecksState::Asking | ChecksState::Failed);
    let says = checks_say(label, *state, *passed, *failed);
    words.push(match (is_card, *passed) {
        (true, 0) if *failed == 1 => format!("{label} ✕ {}", state.word()),
        (true, passed) => format!("{passed}/{}", passed + failed),
        (false, _) => says.replacen(label, "", 1),
    });
    words
}

/// The title of a plan in the same way: what is built of it is counted with signs.
pub(super) fn plan_words(card: &PlanCard) -> Vec<String> {
    let count = built_so_far(None, card);
    let count = count.map(|built| format!("{}/{}", built.done(), built.total()));
    let beside = count.or_else(|| card.says.clone());
    std::iter::once(card.title.clone()).chain(beside).collect()
}

/// What an entry carries is on the grid, a scroll away at most.
fn words_of(entry: &ThreadEntryBody) -> Vec<String> {
    let mut words = match entry {
        // A card says these counts with signs.
        ThreadEntryBody::Checks { .. } => checks_words(entry),
        ThreadEntryBody::Outcome { .. } => {
            let lines = entry_lines(entry).into_iter();
            let short = lines.map(|line| match line.strip_prefix("Commit ") {
                Some(commit) => format!("Commit {}", short_commit(commit)),
                None => line,
            });
            short.collect()
        }
        ThreadEntryBody::Plan { .. } => Vec::new(),
        _ => entry_lines(entry),
    };
    match entry {
        ThreadEntryBody::Request { text, .. } | ThreadEntryBody::Message { text, .. } => {
            words.push(text.clone());
        }
        ThreadEntryBody::Step { label, .. } => words.push(label.clone()),
        ThreadEntryBody::Plan { card, .. } => {
            words.extend(plan_words(card));
            // A round that another one replaced is a line until somebody opens it.
            if card.standing != PlanStanding::Replaced {
                let blocks = card.blocks.iter();
                words.extend(blocks.filter_map(|block| block.heading.clone()));
                words.extend(card.steps().map(|line| line.title.text.clone()));
            }
        }
        ThreadEntryBody::Changes { files, .. } => {
            words.extend(files.iter().map(|file| file.path.clone()));
        }
        ThreadEntryBody::Checks { failures, over, .. } if !over => {
            for failure in failures {
                words.push(failure.name.clone());
                words.push(failure_says(failure));
                words.extend(failure.output.lines().map(str::to_string));
            }
        }
        ThreadEntryBody::Checks { .. } => {}
        ThreadEntryBody::Decision {
            question,
            detail,
            caution,
            not_in_the_plan,
            state,
            ..
        } => {
            if matches!(state, DecisionState::Open { .. }) {
                words.extend([question.clone(), detail.clone()]);
                words.extend(caution.clone());
                words.extend(not_in_the_plan.as_ref().map(|files| files.says.clone()));
            }
        }
        ThreadEntryBody::Fact { text, .. } => words.push(text.clone()),
        ThreadEntryBody::Outcome { headline, .. } => words.push(headline.clone()),
        ThreadEntryBody::FollowedBy { run } => {
            words.push(format!("Followed by {}", run.short_id()));
        }
    }
    words
}

/// Whatever the engine says of a run, the terminal shows: every entry of every state, and the
/// question of every open decision with all that stands under it.
///
/// Reached by: `crates/testkit/data/run_thread.json`, `crates/protocol/src/thread.rs`, `crates/render/src/run_window.rs`, `crates/render/src/run_window/**`
#[test]
fn every_word_of_every_entry_is_a_scroll_away_at_most() {
    let theme = TuiTheme::plain_unicode();
    let states = recorded()
        .into_iter()
        .flat_map(|run| [(run.clone(), WIDE), (run, SMALL)]);
    all_hold(states.map(|(run, size)| {
        let watched = Watched::open_run(run, size, &theme);
        let (_, whole) = watched.at.the_run();
        let grid = whole.grid();
        let entries = watched.run.thread.entries.iter();
        let words = entries.flat_map(|entry| words_of(&entry.body));
        whole
            .says_each(&grid, words)
            .map_err(|why| format!("{} at {size:?}: {why}", watched.run.state))
    }));
}
