//! The card of a plan in the thread: that it says all the daemon gives and nothing else, that all
//! of it fits, that what leads somewhere goes there, and that it stays put under who reads it.
//!
//! The cards are the recorded ones of `plan_cards.json`, which every screen paints in its own
//! tests. Each stands in the thread of a run the engine recorded, in the place of its plan.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use ratatui::style::Modifier;
use ratatui::text::Line;
use surco_term::{ColorDepth, GlyphSet};
use surco_tokens::Theme;
use yunta_domain::id::{Digest, TaskId};
use yunta_domain::mark::Mark;
use yunta_domain::plan::card::{
    Painted, PlanBlock, PlanBlockBody, PlanCard, PlanEvidence, PlanPanes, PlanStanding,
    PlanStepState, PlanTarget, StepRow,
};
use yunta_domain::plan::PlanPlace;
use yunta_protocol::side_chat::ReferenceTarget;
use yunta_protocol::thread::{ThreadEntry, ThreadEntryBody};
use yunta_render::plan::drawing::WIDE as SIDE_BY_SIDE;
use yunta_render::run_window::evidence::heading;
use yunta_render::run_window::Call;
use yunta_render::views::built_so_far;
use yunta_testkit::plans;
use yunta_testkit::run_thread::RecordedRun;

use super::answering::{reads_on, waits};
use super::keys::along_the_column;
use super::recorded::{one_answer, Watched};
use super::*;
use crate::geometry::display_width;
use crate::run_calls::RunCall;
use crate::state::run::evidence::About;
use crate::state::run::laid::{Piece, PieceId};
use crate::views::run::pen::Pen;
use crate::views::run::plan;
use crate::views::totals::filled;

/// The cells a card is painted in: the thread of a window split in two, and terminals of 60, 80,
/// 100 and 140 columns.
const CELLS: [usize; 5] = [38, 58, 78, 98, 138];

#[derive(Clone, serde::Deserialize)]
struct Recorded {
    card: PlanCard,
    /// The plan it is the card of, by the name it is recorded with.
    plan: String,
    panes: Option<PlanPanes>,
}

static FILE: LazyLock<Value> = LazyLock::new(|| {
    let file = include_str!("../../../../../testkit/data/plan_cards.json");
    serde_json::from_str(file).expect("the recorded cards are data")
});

/// The recorded cards, by plan and moment: `move/waits`. Each drawing that no plan of them has
/// stands in one as well: `fix with a drawing of tree`.
static CARDS: LazyLock<BTreeMap<String, Recorded>> = LazyLock::new(|| {
    let mut cards: BTreeMap<String, Recorded> =
        serde_json::from_value(FILE["cards"].clone()).expect("the recorded cards parse");
    let drawings: BTreeMap<String, Painted> =
        serde_json::from_value(FILE["drawings"].clone()).expect("the recorded drawings parse");
    for (kind, drawing) in drawings {
        let mut drawn = cards["fix/proposed"].clone();
        for block in &mut drawn.card.blocks {
            if let PlanBlockBody::Picture { painted, .. } = &mut block.body {
                *painted = drawing.clone();
            }
        }
        cards.insert(format!("fix with a drawing of {kind}"), drawn);
    }
    cards
});

fn plain() -> TuiTheme {
    TuiTheme::plain_unicode()
}

/// A run whose last plan has the card `name`, at the moment of the run that goes with it.
fn a_run_with(name: &str) -> RecordedRun {
    let recorded = &CARDS[name];
    let state = match recorded.card.title.as_str() {
        "Plan in progress" | "Plan stopped" => "building",
        "Plan done" => "delivered",
        _ => "plan_gate",
    };
    let mut run = RecordedRun::in_state(state).expect("the run is recorded");
    *last_card(&mut run) = recorded.card.clone();
    // What opens beside a plan is recorded at one of its moments.
    let of_the_plan = CARDS.values().filter(|held| held.plan == recorded.plan);
    let mut panes = [recorded].into_iter().chain(of_the_plan);
    let panes = panes.find_map(|held| held.panes.clone());
    if let (Some(read), Some(panes)) = (&mut run.plan, panes) {
        read.plan = plans::named(&recorded.plan);
        read.panes = panes;
    }
    run
}

/// The card of the last plan of `run`.
fn last_card(run: &mut RecordedRun) -> &mut PlanCard {
    let entries = run.thread.entries.iter_mut().rev();
    let mut cards = entries.filter_map(|entry| match &mut entry.body {
        ThreadEntryBody::Plan { card, .. } => Some(card),
        _ => None,
    });
    cards.next().expect("the run has a plan")
}

fn open(name: &str, size: (u16, u16)) -> Watched {
    Watched::open_run(a_run_with(name), size, &plain())
}

/// The card `name` in so many cells, as the window it is in has it painted.
fn painted(watched: &Watched, theme: &TuiTheme, cells: usize) -> Vec<Piece> {
    let screen = watched.screen();
    let shown = screen.plans().next().expect("the run has a plan");
    let now = screen.card_now(shown);
    plan::paint(Pen { theme, cells }, shown.id, shown.card, &now)
}

/// The rows of one block among `pieces`, as text.
fn rows_of(pieces: &[Piece], block: &str) -> Vec<String> {
    let pieces = pieces
        .iter()
        .filter(|piece| piece.id.block() == Some(block));
    let rows = pieces.flat_map(|piece| &piece.rows);
    rows.map(|row| row.line.to_string()).collect()
}

// Every word of it.

/// The fields a painter goes by. No other one holds back a text from who reads the card.
const NOT_FOR_READING: [&str; 13] = [
    // Which painter a value is for.
    "kind", // Names of blocks and of places, for links and notes.
    "id", "block", "place", "to",
    // How something is drawn. The words beside it say the same.
    "anchor", "is", "mark", "shade", "stands", "state", "undo",
    // The picture itself, which a terminal has no way to show: its `says` tells it.
    "svg",
];

/// The fields whose numbers are read, and not measured.
const NUMBERS: [&str; 1] = ["number"];

/// The words this window adds to a card.
const ADDED: &str = "worse leaves a risk changed step steps and now";

/// The texts only one of the two forms of a card has a use for. Where the lanes show, their marks
/// say when each step happens, and it is said in words where they do not. With no columns, what
/// happens and what goes from one state to another read with no head over them, and no number
/// stands alone: `steps 1 and 2`.
fn is_left_to_the_other_form(at: &str, is_wide: bool, has_lanes: bool) -> bool {
    if is_wide {
        return has_lanes && at == "steps.rows.step.when";
    }
    let of_columns = [
        "steps.key.says",
        "steps.ticks.label",
        "risks.heads.0",
        "picture.numbers",
    ];
    of_columns.contains(&at) || at.starts_with("outcomes.heads.")
}

/// What only a map needs. Cells have no room for one, so what happens somewhere names its place,
/// and each day its path.
const ONLY_ON_A_MAP: [&str; 3] = [
    "picture.painted.route.days.goes",
    "picture.painted.route.places.pin.number",
    "picture.painted.route.scale.says",
];

/// What came out other than planned names its step in its own words: `Step 1 changed an existing
/// test`. Its number once more would say it twice.
const NAMES_ITS_STEP: &str = "differs.rows";

/// What `value` has to say, each text with where it is: `steps.rows.step.title.text`.
fn texts_in(value: &Value, at: &str, field: &str, texts: &mut Vec<(String, String)>) {
    if NOT_FOR_READING.contains(&field) {
        return;
    }
    match value {
        Value::String(text) => texts.push((at.to_string(), text.replace('`', ""))),
        Value::Number(number) if NUMBERS.contains(&field) => {
            texts.push((at.to_string(), number.to_string()));
        }
        Value::Array(values) => {
            for (nth, value) in values.iter().enumerate() {
                if field == "heads" {
                    texts_in(value, &format!("{at}.{nth}"), field, texts);
                } else {
                    texts_in(value, at, field, texts);
                }
            }
        }
        Value::Object(fields) => {
            let kind = fields.get("kind").and_then(Value::as_str);
            let at = match kind {
                Some(kind) if at.is_empty() => kind.to_string(),
                Some(kind) => format!("{at}.{kind}"),
                None => at.to_string(),
            };
            for (name, held) in fields {
                if name == "step" && at == NAMES_ITS_STEP {
                    continue;
                }
                let at = if name == "body" {
                    at.clone()
                } else {
                    format!("{at}.{name}")
                };
                texts_in(held, at.trim_start_matches('.'), name, texts);
            }
        }
        _ => {}
    }
}

/// `text` with nothing between its words.
fn joined(text: &str) -> String {
    text.split(is_between).collect()
}

/// The words of `text`, without what stands between them.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|letter: char| !letter.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

/// The rows of a block, letter by letter: what tells a text that stands in one piece, along them or
/// down a column, from one with other words in the middle.
struct Rows {
    /// Every letter of each row that is not a gap or a line of a drawing, with its cell.
    letters: Vec<Vec<(usize, char)>>,
    /// The cells where a column may start or end: where words do after a gap.
    edges: BTreeSet<usize>,
    /// All of them, one after another.
    whole: String,
}

impl Rows {
    fn of(rows: &[String]) -> Self {
        let mut edges: BTreeSet<usize> = [0, usize::MAX].into();
        let mut letters = Vec::new();
        for row in rows {
            let mut cell = 0;
            let mut gap = 0;
            let mut held = Vec::new();
            for letter in row.chars() {
                if is_between(letter) {
                    gap += 1;
                } else {
                    if gap > 1 {
                        edges.insert(cell);
                    }
                    // What a sign opens starts after it.
                    gap = if letter.is_alphanumeric() { 0 } else { gap };
                    held.push((cell, letter));
                }
                cell += display_width(letter.encode_utf8(&mut [0; 4]));
            }
            letters.push(held);
        }
        Self {
            letters,
            edges,
            whole: joined(&rows.join(" ")),
        }
    }

    fn hold_together(&self, text: &str) -> bool {
        let text = joined(text);
        if self.whole.contains(&text) {
            return true;
        }
        let first = text.chars().next();
        let starts = self.edges.iter().copied().filter(|start| {
            let mut rows = self.letters.iter();
            rows.any(|row| {
                row.iter()
                    .any(|(at, letter)| at == start && Some(*letter) == first)
            })
        });
        // Few texts go on in the middle of a row, so the columns that start with one go first.
        let starts = starts.chain(self.edges.iter().copied());
        let mut columns = starts.flat_map(|start| {
            let ends = self.edges.iter().copied().filter(move |end| *end > start);
            ends.map(move |end| start..end)
        });
        columns.any(|column| {
            let here = |(at, _): &&(usize, char)| column.contains(at);
            let letters = self.letters.iter().flat_map(|row| row.iter().filter(here));
            let down: String = letters.map(|(_, letter)| *letter).collect();
            down.contains(&text)
        })
    }
}

/// Nothing to read: a space, or a line of a drawing that goes through a text.
fn is_between(letter: char) -> bool {
    letter.is_whitespace() || letter == '│'
}

/// What `rows` leave out of what `block` says, and what they say besides. `left` is how long is
/// left until each moment it waits for, which the clock says.
fn unsaid_and_added(
    block: &PlanBlock,
    left: &[String],
    rows: &[String],
    cells: usize,
) -> Vec<String> {
    let mut texts = Vec::new();
    let mut value = serde_json::to_value(block).expect("a block is data");
    // Its name in the index is over the card.
    value
        .as_object_mut()
        .expect("a block has fields")
        .remove("index");
    texts_in(&value, "", "", &mut texts);
    texts.retain(|(at, _)| !ONLY_ON_A_MAP.contains(&at.as_str()));
    // A drawing says once what several of its parts share.
    let mut drawn = BTreeSet::new();
    texts.retain(|(at, text)| !at.starts_with("picture.painted.") || drawn.insert(text.clone()));
    let has_lanes = texts.iter().any(|(at, _)| at == "steps.ticks.label");
    let is_wide = cells >= SIDE_BY_SIDE;
    let (elsewhere, texts): (Vec<_>, Vec<_>) = texts
        .into_iter()
        .partition(|(at, _)| is_left_to_the_other_form(at, is_wide, has_lanes));

    let read = rows.join(" ");
    let read_along = Rows::of(rows);
    let mut failed = Vec::new();
    let mut held: BTreeMap<&str, usize> = BTreeMap::new();
    for word in words(&read) {
        *held.entry(word).or_default() += 1;
    }
    for (at, text) in &texts {
        let mut missing = Vec::new();
        for word in words(text) {
            match held.get_mut(word).filter(|left| **left > 0) {
                Some(left) => *left -= 1,
                None => missing.push(word),
            }
        }
        if !missing.is_empty() {
            failed.push(format!("{at} leaves {missing:?} of {text:?} unsaid"));
        } else if !read_along.hold_together(text) {
            failed.push(format!("{at} breaks {text:?} apart"));
        }
    }
    // The name of a column stands again on each row where there are no columns.
    let said = texts.iter().chain(&elsewhere).map(|(_, text)| text);
    let known = said.chain(left).map(String::as_str).chain([ADDED]);
    let known: BTreeSet<&str> = known.flat_map(words).collect();
    let added = held
        .into_iter()
        .filter(|(word, left)| *left > 0 && !known.contains(word));
    failed.extend(added.map(|(word, _)| format!("says {word:?} by itself")));
    failed
}

/// Every recorded card says all the daemon gives, block by block and in its order, and nothing
/// that the daemon did not say but the few words a window may add. A field the daemon adds fails
/// here until it is painted, or named among the ones that are not for reading.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/**`, `crates/render/src/plan/drawing.rs`
#[test]
fn a_card_says_what_the_daemon_gives_and_only_that() {
    let mut failed = Vec::new();
    for (name, Recorded { card, .. }) in &*CARDS {
        let watched = open(name, WIDE);
        for cells in CELLS {
            let pieces = painted(&watched, &plain(), cells);
            let mut order: Vec<&str> = pieces.iter().filter_map(|piece| piece.id.block()).collect();
            order.dedup();
            let blocks: Vec<&str> = card.blocks.iter().map(|block| block.id.as_str()).collect();
            assert_eq!(order, blocks, "{name} in {cells} cells");
            for block in &card.blocks {
                let rows = rows_of(&pieces, &block.id);
                let wrong = unsaid_and_added(block, &untils(block, &watched), &rows, cells);
                failed.extend(
                    wrong
                        .into_iter()
                        .map(|wrong| format!("{name} in {cells} cells, `{}`: {wrong}", block.id)),
                );
            }
            let over: Vec<String> = pieces
                .iter()
                .filter(|piece| piece.id.block().is_none())
                .flat_map(|piece| &piece.rows)
                .map(|row| row.line.to_string())
                .collect();
            let names = card
                .blocks
                .iter()
                .filter_map(|block| block.index.as_deref());
            let built = built_so_far(Some(&watched.run.run), card);
            let built = built.map(|built| Line::from(filled(&built, &plain())).to_string());
            let beside = built.as_deref().or(card.says.as_deref());
            let says = std::iter::once(card.title.as_str()).chain(beside);
            let says = says.chain(names);
            let says: String = says.map(joined).collect();
            assert_eq!(joined(&over.concat()), says, "{name} in {cells} cells");
        }
    }
    assert!(
        failed.is_empty(),
        "{} of them:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

/// What the window says of how long is left until each moment `block` waits for.
fn untils(block: &PlanBlock, watched: &Watched) -> Vec<String> {
    let steps = match &block.body {
        PlanBlockBody::Steps(view) => &view.rows[..],
        PlanBlockBody::Picture {
            painted: Painted::Calendar(view),
            ..
        } => &view.rows[..],
        _ => &[],
    };
    let shown = watched.screen().plans().next().expect("the run has a plan");
    let now = watched.screen().card_now(shown);
    let untils = steps.iter().filter_map(|row| match row {
        StepRow::Person { until, .. } => *until,
        _ => None,
    });
    let left = untils.map(|until| now.left_until(until).expect("the window says how long"));
    left.map(str::to_string).collect()
}

// Its cells.

/// A card has as many rows as it needs and none passes the cells there are. The terminal changes
/// how it looks and never what it says: with no color, with sixteen or with all of them, in the
/// dark or in the light. A plain one gets plain signs.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/render/src/plan/drawing.rs`
#[test]
fn a_card_fits_its_cells_and_says_the_same_in_every_look() {
    let looks = [
        (Theme::dark(), ColorDepth::Truecolor),
        (Theme::light(), ColorDepth::Truecolor),
        (Theme::dark(), ColorDepth::Ansi16),
        (Theme::light(), ColorDepth::Ansi16),
    ];
    let looks =
        looks.map(|(colors, depth)| TuiTheme::new(colors, depth, GlyphSet::Unicode, true, false));
    on_every_card(|name, watched| {
        let text = |theme: &TuiTheme, cells: usize| -> Vec<String> {
            let rows = painted(watched, theme, cells)
                .into_iter()
                .flat_map(|piece| piece.rows);
            rows.map(|row| row.line.to_string()).collect()
        };
        for cells in CELLS {
            let read = text(&plain(), cells);
            let over = read.iter().find(|row| display_width(row) > cells);
            assert_eq!(over, None, "{name} in {cells} cells");
            for theme in &looks {
                assert_eq!(text(theme, cells), read, "{name} in {cells} cells");
            }
            let odd = |letter: &char| !letter.is_ascii() && !letter.is_alphabetic();
            let signs = text(&TuiTheme::plain_ascii(), cells);
            let over = signs.iter().find(|row| display_width(row) > cells);
            assert_eq!(over, None, "{name} in {cells} cells");
            let signs = signs.concat();
            assert_eq!(signs.chars().find(odd), None, "{name} in {cells} cells");
        }
    });
}

/// Options stand side by side over what they are compared on while each has room for its words.
/// More of them go one under another, and each says what it is compared on.
///
/// Reached by: `crates/testkit/data/plan_cards.json`
#[test]
fn options_with_no_room_side_by_side_go_one_under_another() {
    let named = |name: &str, cells: usize| {
        let pieces = painted(&open(name, WIDE), &plain(), cells);
        let rows = rows_of(&pieces, "choices");
        let rows = rows.iter().filter(|row| row.contains("Rent a month"));
        rows.count()
    };
    assert_eq!(named("shop/proposed", 98), 1);
    assert_eq!(named("shop/more-ways", 98), 6);
    assert_eq!(named("shop/more-ways", 138), 1);
}

/// A step the run left in the middle has the mark of what stopped, and not of what failed.
///
/// Reached by: `crates/domain/src/plan/telling/steps.rs`
#[test]
fn a_step_that_was_cut_looks_stopped() {
    let pieces = painted(&open("move/stopped", WIDE), &plain(), 98);
    let rows = rows_of(&pieces, "steps");
    let cut = "Copy the 4.2 million old invoices";
    let row = rows.iter().find(|row| row.contains(cut));
    let row = row.expect("the step is there");
    let begins = format!("4 {}", plain().glyph(Mark::Stopped));
    assert!(row.starts_with(&begins), "{row}");
}

/// An arrow goes from what the round before said to what this one says, for the terminals that
/// draw no struck text.
///
/// Reached by: `crates/testkit/data/plan_cards.json`
#[test]
fn what_a_round_changed_reads_as_a_change_without_its_strike() {
    let pieces = painted(&open("fix/round-2", WIDE), &plain(), 138);
    let title = "Cap the wait at 30 seconds";
    for (block, change) in [
        ("outcomes", "about 8,600 → about 550".to_owned()),
        ("steps", format!("{title} → {title}, then at 10 minutes")),
    ] {
        let rows = rows_of(&pieces, block);
        let is_there = rows.iter().any(|row| row.contains(&change));
        assert!(is_there, "{change} in\n{}", rows.join("\n"));
    }
}

/// What a result would have been is struck. Its name and what it is today are still true.
///
/// Reached by: `crates/domain/src/plan/card.rs`
#[test]
fn a_result_that_did_not_come_strikes_only_what_it_would_have_been() {
    let pieces = painted(&open("move/stopped", WIDE), &plain(), 98);
    let pieces = pieces
        .iter()
        .filter(|piece| piece.id.block() == Some("outcomes"));
    let spans = pieces.flat_map(|piece| piece.rows.iter().flat_map(|row| &row.line.spans));
    let struck = spans.filter(|span| span.style.add_modifier.contains(Modifier::CROSSED_OUT));
    let struck: Vec<&str> = struck.map(|span| span.content.trim()).collect();
    assert_eq!(struck, ["about 1 h 50 min", "177 GB"]);
}

/// The window cuts nothing of a card: every row of it is on the screen, whole and in its order.
#[test]
fn a_window_shows_every_row_of_a_card_whole() {
    on_every_card(|name, watched| {
        for columns in [60, 80, 100, 140] {
            let mut watched = watched.clone();
            watched.at.size = (columns, WIDE.1);
            watched.at.app.on_resize(columns, WIDE.1);
            let _ = watched.at.paint();
            let mut whole = watched.at.taller();
            let seen = whole.look();
            let roll = &whole
                .screen()
                .expect("the run is on display")
                .laid
                .thread
                .roll;
            let rows = roll.shown(0, roll.rows());
            let of_the_card = rows.filter(|(piece, _)| piece.id.block().is_some());
            let mut read = seen.rows.iter();
            for (_, row) in of_the_card {
                let row = row.line.to_string();
                let row = row.trim();
                let there = read.any(|line| line.trim() == row);
                assert!(
                    there,
                    "{name} in {columns} columns, {row:?}:\n{}",
                    seen.grid()
                );
            }
        }
    });
}

/// Runs `holds` on every recorded card in the window of its run, a thread for each.
fn on_every_card(holds: impl Fn(&str, &Watched) + Sync) {
    let holds = &holds;
    std::thread::scope(|scope| {
        for name in CARDS.keys() {
            scope.spawn(move || holds(name, &open(name, WIDE)));
        }
    });
}

// Where it leads.

/// Everything in `value` that leads somewhere.
fn targets_in(value: &Value, targets: &mut Vec<PlanTarget>) {
    match value {
        Value::Array(values) => {
            for value in values {
                targets_in(value, targets);
            }
        }
        Value::Object(fields) => {
            let to = fields.get("to").cloned().unwrap_or_default();
            if let Ok(to) = serde_json::from_value(to) {
                targets.push(to);
                return;
            }
            let evidence = fields.get("evidence").cloned().unwrap_or_default();
            if let Ok(evidence) = serde_json::from_value(evidence) {
                targets.push(PlanTarget::Evidence { evidence });
            }
            fields.values().for_each(|value| targets_in(value, targets));
        }
        _ => {}
    }
}

fn shows(about: &About, evidence: &PlanEvidence) -> bool {
    match (about, evidence) {
        (About::Step { step, .. }, PlanEvidence::Step { step: sought }) => step == sought,
        (About::File { path }, PlanEvidence::Change { path: sought }) => path == sought,
        (About::Proofs { .. }, PlanEvidence::Proofs)
        | (About::Touches { .. }, PlanEvidence::Touches)
        | (About::Cost { .. }, PlanEvidence::Cost)
        | (About::Sources { .. }, PlanEvidence::Sources) => true,
        _ => false,
    }
}

/// Whether a stop is the place of a card with this address.
fn is_place(address: &'static str) -> impl Fn(&Stop) -> bool {
    move |stop| matches!(stop, Stop::PlanPlace { place, .. } if place.to_string() == address)
}

/// The words the keys are on.
fn lit(watched: &mut Watched) -> String {
    joined(&watched.at.look().lit)
}

/// Presses Enter on `stop`, where the cursor is, and says what is wrong with what came of it.
fn follow(stop: &Stop, watched: &Watched) {
    let mut watched = watched.clone();
    let before = lit(&mut watched);
    watched.press(KeyCode::Enter);
    let grid = watched.at.look().grid();
    match stop {
        Stop::PlanLink {
            to: PlanTarget::Evidence { evidence },
            ..
        } => {
            let open = watched.screen().evidence.as_ref();
            let there = open.is_some_and(|open| shows(&open.about, evidence));
            assert!(there, "{evidence:?} does not open:\n{grid}");
            watched.press(KeyCode::Esc);
            assert_eq!(
                watched.screen().on.as_ref(),
                Some(stop),
                "it is lost on the way back"
            );
        }
        Stop::PlanLink {
            to: PlanTarget::Block { block, place },
            ..
        } => {
            is_at(
                &watched,
                block,
                place.as_ref().map(ToString::to_string).as_deref(),
            );
        }
        Stop::PlanPart { block, .. } => is_at(&watched, block, None),
        Stop::PlanLink {
            to: PlanTarget::Note { text, .. },
            ..
        } => {
            let on = lit(&mut watched);
            assert!(on.contains(&joined("In your note")), "the keys are on {on}");
            let seen = watched.at.look();
            assert_eq!(seen.says(&seen.the_box(), text), Ok(()));
            watched.press(KeyCode::Enter);
            assert_eq!(lit(&mut watched), before);
            let seen = watched.at.look();
            assert!(seen.says(&seen.the_box(), text).is_err(), "{}", seen.grid());
        }
        _ => {}
    }
}

/// Somebody was taken to `place` of `block`, or to its start: it is on their screen and marked, and
/// the keys go on from there.
fn is_at(watched: &Watched, block: &str, place: Option<&str>) {
    let screen = watched.screen();
    let pane = &screen.laid.thread;
    let mark = screen.mark.as_ref().expect("where they are is marked");
    let shown: Vec<&PieceId> = (pane.roll.shown(pane.top, pane.height))
        .map(|(piece, _)| &piece.id)
        .filter(|id| mark.holds(id))
        .collect();
    let is_there = |id: &&PieceId| match id {
        PieceId::Block {
            block: held, row, ..
        } => held == block && place.is_none_or(|place| place == row),
        _ => false,
    };
    let there = shown.iter().find(|id| is_there(id));
    let there = there.unwrap_or_else(|| panic!("{block} {place:?} is not shown: {shown:?}"));
    let starts = pane.roll.row_of(there).expect("it is in the thread");
    let next = pane.roll.stops().find(|(row, _)| *row >= starts);
    assert_eq!(
        screen.on.as_ref(),
        next.map(|(_, stop)| stop),
        "{block} {place:?}"
    );
}

/// Everything the daemon says leads somewhere can be reached with Tab, and Enter goes there: to a
/// block or a place of the same card, which is marked, to what opens beside it, or to the note in
/// the box, which a second Enter takes out.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/render/src/run_window/writing.rs`
#[test]
fn what_leads_somewhere_goes_there() {
    on_every_card(|name, watched| {
        let mut watched = watched.clone();
        watched.press(KeyCode::Home);
        let stops = along_the_column(&watched, follow);
        let card = &CARDS[name].card;
        let part = |block: &str| {
            let is_it = |stop: &&Stop| match stop {
                Stop::PlanPart { block: held, .. } => held == block,
                _ => false,
            };
            stops.iter().filter(is_it).count()
        };
        for block in &card.blocks {
            assert_eq!(
                part(&block.id),
                usize::from(block.index.is_some()),
                "{name}, {}",
                block.id
            );
            let mut targets = Vec::new();
            let value = serde_json::to_value(block).expect("a block is data");
            targets_in(&value, &mut targets);
            for target in &targets {
                let says = targets.iter().filter(|held| *held == target).count();
                let leads = |stop: &&Stop| match stop {
                    Stop::PlanLink {
                        block: held, to, ..
                    } => *held == block.id && to == target,
                    _ => false,
                };
                let held = stops.iter().filter(leads).count();
                assert!(
                    held >= says,
                    "{name}, {}: {target:?} {held} times",
                    block.id
                );
            }
        }
    });
}

/// A step can be there to look at first for two reasons. Each is one thing to press, which quotes
/// its own words, and Tab goes on past both.
///
/// Reached by: `crates/domain/src/plan/telling.rs`, `crates/domain/src/plan/telling/differing.rs`
#[test]
fn two_reasons_about_one_step_are_two_things_to_press() {
    let mut watched = open("move/unsaid", WIDE);
    watched.press(KeyCode::Home);
    let mut quoted = Vec::new();
    along_the_column(&watched, |stop, watched| {
        if matches!(stop, Stop::PlanPlace { block, .. } if block == "first") {
            quoted.push(watched.screen().quoted().expect("it is quoted").words);
        }
    });
    assert_eq!(
        quoted,
        [
            "Nothing takes back step 7: Stop writing to the old one.",
            "Step 7 changes an existing test.",
            "No copy of the old table is kept after step 8.",
        ]
    );
}

/// Every place of a card takes a note: the key quotes it, or the key asks about it, with the
/// address the card has.
#[test]
fn every_place_of_a_card_can_be_written_on() {
    on_every_card(|name, watched| {
        let mut watched = watched.clone();
        watched.press(KeyCode::Home);
        let mut places = Vec::new();
        along_the_column(&watched, |stop, watched| {
            let Stop::PlanPlace { place, .. } = stop else {
                return;
            };
            places.push(place.to_string());
            let quoted = watched.screen().quoted().expect("the place can be quoted");
            assert_eq!(
                (&quoted.part, quoted.passage),
                (&place.part, place.passage),
                "{name}"
            );
            let mut watched = watched.clone();
            assert!(
                watched.at.look().keys().contains("Quote in"),
                "{name}, {place}"
            );
            // A question about it goes to the side chat with the same words.
            let mut asks = watched.clone();
            asks.letter('a');
            assert!(asks.screen().window.side_chat_is_open(), "{name}, {place}");
            watched.letter('n');
            let seen = watched.at.look();
            let place = quoted.place();
            assert_eq!(
                seen.says(&seen.the_box(), &place),
                Ok(()),
                "{name}, {place}"
            );
        });
        let mut held = Vec::new();
        for block in &CARDS[name].card.blocks {
            places_in(
                &serde_json::to_value(block).expect("a block is data"),
                &mut held,
            );
        }
        places.sort();
        held.sort();
        assert_eq!(places, held, "{name}");
    });
}

/// The addresses of the places somebody can write on in `value`, but the ones only a link goes to.
fn places_in(value: &Value, places: &mut Vec<String>) {
    match value {
        Value::Array(values) => values.iter().for_each(|value| places_in(value, places)),
        Value::Object(fields) => {
            for (name, value) in fields {
                match name.as_str() {
                    "to" => {}
                    // On a map it is the number of one, and nothing to write on.
                    "place" if value.is_object() => {
                        let place: PlanPlace =
                            serde_json::from_value(value.clone()).expect("a place has an address");
                        places.push(place.to_string());
                    }
                    _ => places_in(value, places),
                }
            }
        }
        _ => {}
    }
}

/// What two links left and what a person wrote on a third place go with their answer, each on its
/// own place.
///
/// Reached by: `crates/render/src/run_window/deciding.rs`, `crates/render/src/run_window/confirming.rs`
#[test]
fn the_notes_of_a_card_go_with_the_answer_each_on_its_place() {
    let mut watched = open("fix/proposed", WIDE);
    watched.press(KeyCode::Home);
    let leaves = |block: &'static str| {
        move |stop: &Stop| match stop {
            Stop::PlanLink {
                block: held,
                to: PlanTarget::Note { .. },
                ..
            } => held == block,
            _ => false,
        }
    };
    for block in ["choices", "limits"] {
        watched.walk(block, &leaves(block));
        watched.press(KeyCode::Enter);
    }
    watched.press(KeyCode::Home);
    watched.walk("the second choice", &is_place("choice:dead-address"));
    watched.letter('n');
    watched.types("Ask me first.");
    watched.press(KeyCode::Esc);
    watched.letter('2');
    assert!(
        watched.screen().confirmation().is_some(),
        "{}",
        watched.at.look().grid()
    );
    watched.letter(' ');
    waits(&mut watched);
    reads_on(&mut watched);
    watched.press(KeyCode::Enter);
    let sent = watched.takes("to answer", |call| matches!(call, Call::Resolve(..)));
    let RunCall::Window(call) = sent else {
        unreachable!("the window asked it");
    };
    let Call::Resolve(_, sent) = *call else {
        unreachable!("it is the answer");
    };
    let notes = serde_json::to_value(&sent.answer.notes).expect("notes are data");
    assert_eq!(
        notes,
        json!([
            {
                "part": { "kind": "choice", "id": "limit" },
                "text": "Prefer: A setting per customer",
            },
            {
                "part": { "kind": "left_out" },
                "passage": { "start": 1, "end": 1 },
                "text": "Add: Spreading the tries of different customers",
            },
            { "part": { "kind": "choice", "id": "dead-address" }, "text": "Ask me first." },
        ])
    );
}

// While somebody reads it.

/// The same run with another card for its last plan.
fn with_card(run: &RecordedRun, card: PlanCard) -> RecordedRun {
    let mut run = run.clone();
    run.run.revision += 1;
    run.thread.revision += 1;
    *last_card(&mut run) = card;
    run
}

/// `card` once its second step is done.
fn a_step_later(card: &PlanCard) -> PlanCard {
    let mut card = card.clone();
    let steps = card
        .blocks
        .iter_mut()
        .find_map(|block| match &mut block.body {
            PlanBlockBody::Steps(view) => Some(&mut view.rows),
            _ => None,
        });
    let mut lines = steps
        .expect("it has steps")
        .iter_mut()
        .filter_map(|row| match row {
            StepRow::Step(line) => Some(line),
            _ => None,
        });
    let second = lines.nth(1).expect("it has two steps");
    second.state = PlanStepState::Done;
    second.says = vec!["after 1".to_string()];
    card
}

/// The rows of `block` on the screen, with where each one is.
fn on_screen(watched: &Watched, block: &str) -> Vec<(usize, String)> {
    let pane = &watched.screen().laid.thread;
    let rows = pane.roll.shown(pane.top, pane.height).enumerate();
    let held = rows.filter(|(_, (piece, _))| piece.id.block() == Some(block));
    held.map(|(at, (_, row))| (at, row.line.to_string()))
        .collect()
}

/// The part somebody reads stays under their eyes when their plan is approved, though its card then
/// puts other parts before it.
#[test]
fn a_card_that_puts_other_parts_first_moves_nobody() {
    let mut watched = open("fix/proposed", WIDE);
    let of_the_risks = |stop: &Stop| match stop {
        Stop::PlanPlace { block, .. } => block == "risks",
        _ => false,
    };
    watched.press(KeyCode::Home);
    watched.walk("the risks", &of_the_risks);
    let read = on_screen(&watched, "risks");
    let on = watched.screen().on.clone();
    assert!(!read.is_empty(), "{}", watched.at.look().grid());

    let building = CARDS["fix/building"].card.clone();
    let order = |card: &PlanCard| {
        let at = |id: &str| card.blocks.iter().position(|block| block.id == id);
        at("steps") < at("outcomes")
    };
    assert!(
        order(&building) && !order(&CARDS["fix/proposed"].card),
        "the parts do not move"
    );
    watched.moves_to(with_card(&watched.run, building));
    let seen = watched.at.look();
    assert_eq!(
        seen.says(&watched.at.taller().look().thread(), "Plan in progress"),
        Ok(())
    );
    assert_eq!(on_screen(&watched, "risks"), read, "{}", seen.grid());
    assert_eq!(watched.screen().on, on);
}

/// A step that ends says so where it is. Who reads another one keeps the cursor, what they opened
/// beside the card and what they unfolded there.
#[test]
fn a_step_that_ends_leaves_what_is_open_as_it_was() {
    let mut watched = open("fix/building", (160, 40));
    watched.press(KeyCode::Home);
    watched.walk("the third step", &is_place("step:guide"));
    watched.press(KeyCode::Enter);
    let on_the_proof = |watched: &Watched| {
        let item = watched.screen().item();
        item.is_some_and(|item| {
            let mut rows = item.rows.iter();
            item.does.is_some() && rows.any(|row| row.to_string().contains("Its proof"))
        })
    };
    for _ in 0..MOST_KEYS {
        if on_the_proof(&watched) {
            break;
        }
        watched.press(KeyCode::Down);
    }
    assert!(on_the_proof(&watched), "{}", watched.at.look().grid());
    watched.press(KeyCode::Enter);
    let beside = |watched: &mut Watched| -> Vec<String> {
        let rows = watched.at.look().rows;
        let beside = rows.iter().filter_map(|row| row.split_once('│'));
        beside.map(|(_, beside)| beside.to_string()).collect()
    };
    let before = beside(&mut watched);
    let on = watched.screen().on.clone();
    let steps = on_screen(&watched, "steps");

    let next = a_step_later(&CARDS["fix/building"].card);
    watched.moves_to(with_card(&watched.run, next));
    assert_eq!(beside(&mut watched), before);
    assert_eq!(watched.screen().on, on);
    let after = on_screen(&watched, "steps");
    let changed = after
        .iter()
        .zip(&steps)
        .filter(|(after, before)| after != before);
    let changed: Vec<&str> = changed.map(|((_, row), _)| row.trim()).collect();
    assert_eq!(after.len(), steps.len());
    assert!(
        changed.iter().any(|row| row.starts_with("2 ✓")),
        "{changed:?}"
    );
}

/// A narrow terminal shows a step over the card. What is under it is in front of nobody, however
/// much of it would fit, and somebody reads it once they are back.
#[test]
fn a_card_under_one_of_its_steps_is_not_read() {
    let reads_the_choices = |watched: &Watched| {
        watched.asked.iter().any(|call| match call {
            RunCall::Window(call) => {
                matches!(&**call, Call::MarkOpened(params) if params.place == "choices")
            }
            _ => false,
        })
    };
    let mut watched = open("fix/proposed", SMALL);
    watched.press(KeyCode::Home);
    watched.walk("the first step", &is_place("step:cap"));
    watched.press(KeyCode::Enter);
    watched.at.size.1 = TALL;
    watched.at.app.on_resize(SMALL.0, TALL);
    watched.gets(Vec::new());
    assert!(!reads_the_choices(&watched));
    watched.press(KeyCode::Esc);
    assert!(reads_the_choices(&watched), "{}", watched.at.look().grid());
}

/// The row of a step goes from the thread once the step is done. What its agent said opens beside
/// the card as it did while it worked.
///
/// Reached by: `crates/testkit/data/run_thread.json`, `crates/engine/src/thread/plan.rs`
#[test]
fn a_finished_step_still_shows_what_its_agent_said() {
    let mut watched = Watched::open("ship", WIDE, &plain());
    let is_its_row = |entry: &ThreadEntry| match &entry.body {
        ThreadEntryBody::Step { label, .. } => label == "cap",
        _ => false,
    };
    assert!(!watched.run.thread.entries.iter().any(is_its_row));
    watched.press(KeyCode::Home);
    watched.walk("the first step", &is_place("step:cap"));
    watched.press(KeyCode::Enter);
    let seen = watched.at.taller().look();
    let said = [
        heading::TALK,
        "The delay grows without a limit.",
        "Attempt 9 now waits 30 seconds",
    ];
    assert_eq!(seen.says_in_order(&seen.thread(), said), Ok(()));
}

/// A run that moves and says the same of its plan paints nothing of the card again, and one that
/// says more paints it.
#[test]
fn a_card_that_says_the_same_is_not_painted_again() {
    let mut watched = open("fix/building", WIDE);
    let pieces = |watched: &Watched| -> Vec<*const Piece> {
        let roll = &watched.screen().laid.thread.roll;
        let pieces = roll.shown(0, roll.rows()).map(|(piece, _)| piece);
        let of_the_card = pieces.filter(|piece| piece.id.block().is_some());
        let mut pieces: Vec<*const Piece> = of_the_card.map(std::ptr::from_ref).collect();
        pieces.dedup();
        pieces
    };
    let card = CARDS["fix/building"].card.clone();
    let before = pieces(&watched);
    watched.moves_to(with_card(&watched.run, card.clone()));
    assert_eq!(pieces(&watched), before);
    watched.moves_to(with_card(&watched.run, a_step_later(&card)));
    assert_ne!(pieces(&watched), before);
}

/// What the side chat says of a choice leads to it also when another round replaced its plan. The
/// line of that round opens there, and nothing of the thread is new for it.
///
/// Reached by: `crates/protocol/src/side_chat.rs`
#[test]
fn a_choice_of_a_replaced_round_opens_where_it_is() {
    let mut run = RecordedRun::in_state("plan_gate_round_2").expect("the run is recorded");
    let mut first = CARDS["fix/proposed"].card.clone();
    (first.title, first.standing) = ("Plan, round 1".to_string(), PlanStanding::Replaced);
    let plans = run.thread.entries.iter_mut();
    let mut plans = plans.filter_map(|entry| match &mut entry.body {
        ThreadEntryBody::Plan { card, document, .. } => Some((card, document)),
        _ => None,
    });
    let (card, document) = plans.next().expect("the run has a first round");
    assert_eq!(card.standing, PlanStanding::Replaced, "nobody replaced it");
    *card = first;
    *document = Digest::parse(format!("sha256:{}", "b2".repeat(32))).expect("it is a digest");
    let to = ReferenceTarget::Choice {
        document: document.clone(),
        choice: TaskId::parse("dead-address").expect("it is the id of a choice"),
    };
    let mut watched = Watched::open_run(run, (160, 40), &plain());
    watched.chat = one_answer(&watched.run);
    watched.chat.exchanges[0].cites[0].to = to;
    watched.letter('a');
    for _ in 0..MOST_KEYS {
        if matches!(watched.screen().chat_on, Stop::Cite { .. }) {
            break;
        }
        watched.press(KeyCode::BackTab);
    }
    watched.press(KeyCode::Enter);

    let screen = watched.screen();
    let pane = &screen.laid.thread;
    let on_top = pane.roll.shown(pane.top, 1).next();
    let on_top = on_top.map(|(piece, _)| piece.id.clone());
    let is_it =
        |id: &PieceId| matches!(id, PieceId::Block { row, .. } if row == "choice:dead-address");
    let grid = watched.at.clone().look().grid();
    assert!(on_top.as_ref().is_some_and(is_it), "{on_top:?}\n{grid}");
    let mark = screen.mark.as_ref().expect("where they are is marked");
    assert!(on_top.is_some_and(|id| mark.holds(&id)), "{grid}");
    assert_eq!(screen.position.unread(pane), 0, "{grid}");
}

/// A round that another one replaces stays open while somebody reads it. It is a line when something
/// else comes after they went on, and opens again when it is pressed.
#[test]
fn a_replaced_round_stays_open_while_it_is_read() {
    let mut watched = open("fix/proposed", WIDE);
    watched.press(KeyCode::Home);
    let of_the_outcomes = |stop: &Stop| match stop {
        Stop::PlanPlace { block, .. } => block == "outcomes",
        _ => false,
    };
    watched.walk("what changes", &of_the_outcomes);
    let read = on_screen(&watched, "outcomes");

    let mut run = watched.run.clone();
    let first = last_card(&mut run);
    first.title = "Plan, round 1".to_string();
    first.says = Some("replaced by round 2".to_string());
    first.standing = PlanStanding::Replaced;
    let is_plan = |entry: &&ThreadEntry| matches!(entry.body, ThreadEntryBody::Plan { .. });
    let mut second = (run.thread.entries.iter().rev().find(is_plan))
        .expect("the run has a plan")
        .clone();
    let first = second.id.clone();
    second.id = "the second round".to_string();
    if let ThreadEntryBody::Plan { card, round, .. } = &mut second.body {
        *card = CARDS["fix/round-2"].card.clone();
        *round = 2;
    }
    run.run.revision += 1;
    run.thread.revision += 1;
    run.thread.entries.push(second);
    watched.moves_to(run);
    assert_eq!(
        on_screen(&watched, "outcomes"),
        read,
        "{}",
        watched.at.look().grid()
    );

    let rows = |watched: &Watched| {
        let roll = &watched.screen().laid.thread.roll;
        let held = roll.shown(0, roll.rows());
        let held = held.filter(|(piece, _)| piece.id.entry() == Some(&first));
        held.filter(|(_, row)| !row.is_blank()).count()
    };
    assert!(rows(&watched) > read.len());
    watched.letter('G');
    let mut goes_on = watched.run.clone();
    goes_on.run.revision += 1;
    goes_on.thread.revision += 1;
    watched.moves_to(goes_on);
    assert_eq!(rows(&watched), 1, "{}", watched.at.look().grid());
    let seen = watched.at.taller().look();
    let line = "Plan, round 1 · replaced by round 2";
    assert_eq!(seen.says(&seen.thread(), line), Ok(()));

    watched.press(KeyCode::Home);
    let is_the_line = |stop: &Stop| *stop == Stop::PlanRound(first.clone());
    watched.walk("the round", &is_the_line);
    watched.press(KeyCode::Enter);
    assert!(rows(&watched) > read.len(), "{}", watched.at.look().grid());
}
