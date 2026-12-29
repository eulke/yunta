//! Every card and every drawing the daemon's own suite records, read word by word as somebody who
//! does not see it gets it, in a wide window and in a narrow one: what the card says is there as
//! many times as it says it, in the order of its blocks, and nothing is there that the card did not
//! say but the few words a screen may add.
//!
//! A field the daemon adds to the card fails here until a painter says it, or until it is named
//! among the ones that are not for reading.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::Range;

use serde_json::Value;
use yunta_domain::breakdown::BreakdownPart;
use yunta_domain::id::Timestamp;
use yunta_domain::plan::card;
use yunta_render::run_window::due;
use yunta_render::views::built_so_far;

use super::{block_of, has, painted_in, picture_of, plain, says, shows, PLAN, WHOLE};
use crate::cards::{card, cards};
use crate::desk::{Desk, Outcome, Painted, WIDE};
use crate::window::Seen;

/// The fields a painter goes by. No other one holds back a text from who reads the card.
///
/// `kind` is which painter a value is for. `id`, `block`, `place` and `to` are names, for links and
/// notes. `is` to `anchor` are how something is drawn, which the words beside it say too. `svg` is
/// the picture, which its `says` tells. `index` is read in the header, and `until` is said as how
/// long is left.
const NOT_FOR_READING: [&str; 15] = [
    "kind", "id", "block", "place", "to", "is", "mark", "stands", "state", "undo", "shade",
    "anchor", "svg", "index", "until",
];

/// The fields whose numbers are read.
const NUMBERS: [&str; 1] = ["number"];

/// The ones that measure a drawing, whose words say the same.
const MEASURES: [&str; 18] = [
    "after_bar",
    "at",
    "bar",
    "covers",
    "end",
    "flow",
    "from",
    "high",
    "now",
    "path",
    "place",
    "start",
    "to",
    "today_bar",
    "used",
    "wide",
    "x",
    "y",
];

/// What is so or not, with the words that say it.
const FLAGS: [(&str, Option<&str>); 7] = [
    ("past", Some(DONE)),
    ("picked", Some("the plan takes it")),
    ("unprotected", Some("leaves a risk")),
    ("worse", Some("worse")),
    // Unless it stands beside what it said before, which says it too.
    ("changed", Some(CHANGED)),
    // A line of a log that is not like the others, which only looks it.
    ("odd", None),
    // Which side of a comparison a line is on, which is written over it.
    ("after", None),
];

/// What says that a round changed something it does not say how.
const CHANGED: &str = "changed";

/// What a step that ended says, as what a person already did. Every other state is in the words of
/// the step.
const DONE: &str = "done";

/// What stands over the lanes of the steps. A narrow window has no lanes, and says in the words of
/// each step what they draw.
const OF_THE_LANES: [&str; 2] = ["key", "ticks"];

/// The words a screen may add to a card, the longest first.
const ADDED: [&str; 14] = [
    "the plan takes it",
    "Quote in note",
    "Ask about this",
    "waits for you",
    "leaves a risk",
    "In your note",
    "not finished",
    "left out",
    CHANGED,
    "working",
    "failed",
    "waits",
    "steps",
    "worse",
];

/// The same, that can be part of a longer one.
const SHORT: [&str; 4] = ["Step", "step", DONE, "now"];

/// What a card has to say, and what is so in it.
struct Told {
    texts: Vec<String>,
    /// How many times each word of [`FLAGS`] is so. One that never is has to be said nowhere.
    flags: BTreeMap<&'static str, usize>,
    until: Vec<Timestamp>,
}

impl Default for Told {
    fn default() -> Self {
        let words = FLAGS.iter().filter_map(|(_, word)| *word);
        Self {
            texts: Vec::new(),
            flags: words.map(|word| (word, 0)).collect(),
            until: Vec::new(),
        }
    }
}

impl Told {
    fn walk(&mut self, field: &str, value: &Value) {
        match value {
            Value::Object(state) if field == "state" => {
                if state["kind"] == DONE {
                    *self.flags.entry(DONE).or_default() += 1;
                }
            }
            Value::Object(fields) => {
                if NOT_FOR_READING.contains(&field) {
                    return;
                }
                // Who does not see what is struck hears of the title of a step that it changed.
                let says_how = fields.contains_key("was") && field != "title";
                for (name, value) in fields {
                    let is_said = match name.as_str() {
                        "changed" => says_how,
                        "step" => names_its_step(fields),
                        _ => false,
                    };
                    if !is_said {
                        self.walk(name, value);
                    }
                }
            }
            Value::Array(all) => all.iter().for_each(|one| self.walk(field, one)),
            Value::String(text) if !NOT_FOR_READING.contains(&field) => {
                self.texts.push(plain(text));
            }
            Value::Number(at) if field == "until" => {
                let at = at.as_i64().expect("a moment is a whole number");
                self.until.push(Timestamp::from_millis(at));
            }
            Value::Number(number) => {
                if NUMBERS.contains(&field) {
                    self.texts.push(number.to_string());
                } else {
                    let known = MEASURES.contains(&field);
                    assert!(known, "is the number `{field}` read? Name it in one list");
                }
            }
            Value::Bool(so) => {
                let known = FLAGS.iter().find(|(name, _)| *name == field);
                let (_, word) = known.unwrap_or_else(|| panic!("who says that it is `{field}`?"));
                if let Some(word) = word.filter(|_| *so) {
                    *self.flags.entry(word).or_default() += 1;
                }
            }
            Value::String(_) | Value::Null => {}
        }
    }
}

/// Whether the words of a row start with the step it is about, `Step 1` or `Steps 7 and 8`, whose
/// number then stands there alone.
fn names_its_step(row: &serde_json::Map<String, Value>) -> bool {
    let number = row.get("step").and_then(|step| step["number"].as_u64());
    let what = row.get("what").and_then(Value::as_str);
    number.zip(what).is_some_and(|(number, what)| {
        let named = ["Step", "Steps"].map(|word| format!("{word} {number} "));
        named.iter().any(|named| what.starts_with(named))
    })
}

impl Told {
    /// What is wrong with `read`, which is all that says it.
    fn compared_with(mut self, read: &str, now: Timestamp) -> Vec<String> {
        let left = self.until.iter().map(|until| due(*until, now));
        // The longest first: what is part of a longer text is no text of its own there.
        let mut texts: BTreeMap<(Reverse<usize>, String), usize> = BTreeMap::new();
        for text in self.texts.iter().cloned().chain(left) {
            // A text of the card can be one of the words that say what is so: `done`, in a key.
            if let Some(times) = self.flags.get_mut(&*text) {
                *times += 1;
            } else if !text.is_empty() {
                *texts.entry((Reverse(text.len()), text)).or_default() += 1;
            }
        }
        let mut wrong = Vec::new();
        let mut rest = read.to_string();
        for ((_, text), times) in texts {
            let stands = stands_in(&rest, &text);
            if stands.len() < times {
                let said = stands.len();
                wrong.push(format!("says `{text}` {said} times and not {times}"));
            }
            let is_a_sentence = text.ends_with(['.', '!', '?']);
            for at in stands.into_iter().rev() {
                if is_a_sentence && rest[at.end..].starts_with('.') {
                    wrong.push(format!("ends `{text}` with two stops"));
                }
                rest.replace_range(at, "\n");
            }
        }
        for (word, times) in &self.flags {
            let said = stands_in(&rest, word).len();
            if said != *times {
                wrong.push(format!("says `{word}` {said} times and not {times}"));
            }
        }
        let besides = besides(rest);
        if !besides.is_empty() {
            wrong.push(format!("says by itself `{besides}`"));
        }
        if !wrong.is_empty() {
            wrong.push(format!("it reads\n{read}"));
        }
        wrong
    }
}

/// Where `text` stands in `read` in whole words.
fn stands_in(read: &str, text: &str) -> Vec<Range<usize>> {
    let goes_on = |one: Option<char>, other: Option<char>| {
        let is_of_a_word = |letter: Option<char>| letter.is_some_and(char::is_alphanumeric);
        is_of_a_word(one) && is_of_a_word(other)
    };
    let found = read.match_indices(text);
    let found = found.map(|(at, text)| at..at + text.len());
    let whole = found.filter(|at| {
        let (before, after) = (&read[..at.start], &read[at.end..]);
        !goes_on(before.chars().next_back(), text.chars().next())
            && !goes_on(text.chars().next_back(), after.chars().next())
    });
    whole.collect()
}

/// What `painted` says to who hears it, a line each.
fn read_of(painted: &[Painted]) -> String {
    let said = painted.iter().flat_map(|at| {
        let said = [&at.label, &at.value, &at.description, &at.placeholder];
        said.map(|words| words.split_whitespace().collect::<Vec<_>>().join(" "))
    });
    said.collect::<Vec<_>>().join("\n")
}

/// The same of a block, with what it shows one at a time: every case of a screen, one by one.
fn read_whole(desk: &mut Desk, block: &str) -> Outcome<String> {
    let painted = painted_in(desk, block);
    let mut read = vec![read_of(&painted)];
    for case in painted.iter().filter(|at| at.id.contains("#case:")) {
        desk.click(&case.id)?;
        assert!(desk.at(&case.id)?.on, "`{}` is the one on show", case.label);
        read.push(read_of(&painted_in(desk, block)));
    }
    Ok(read.join("\n"))
}

/// What `rest` has, which no text of the card says, besides the words a screen may add.
fn besides(mut rest: String) -> String {
    for word in ADDED.into_iter().chain(SHORT) {
        for at in stands_in(&rest, word).into_iter().rev() {
            rest.replace_range(at, "\n");
        }
    }
    // What joins two texts in one line, or goes from one to the other.
    let joins = |c: char| c.is_whitespace() || "·,.:→".contains(c);
    let left = rest.split(joins).filter(|word| !word.is_empty());
    left.collect::<Vec<_>>().join(" ")
}

/// Every text of the card reaches who does not see it, its blocks in their order, and with it only
/// the words a screen may add. What the card says with a flag is said in words.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/card.rs`,
/// `crates/render/src/run_window/saying.rs`.
#[test]
fn a_card_says_what_the_daemon_worded_and_only_that() -> Outcome {
    says_what_is_worded(WIDE)
}

/// The same where the columns of a table have no room, and what is side by side in a wide window
/// stands one under another.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/card.rs`,
/// `crates/render/src/run_window/saying.rs`.
#[test]
fn a_card_says_the_same_in_a_narrow_window() -> Outcome {
    says_what_is_worded(430.)
}

/// What the header says of a plan that is being built, in place of the words of the card: it draws
/// how much of it is.
fn built_says(seen: &Seen, card: &card::PlanCard) -> Option<String> {
    let run = seen.desk.daemon.served().at.run.clone();
    let of = built_so_far(Some(&run), card)?;
    let done = format!("{}/{} steps done", of.done(), of.total());
    let beside = of.exceptions().map(BreakdownPart::said);
    let says: Vec<String> = std::iter::once(done).chain(beside).collect();
    Some(says.join(", "))
}

fn says_what_is_worded(width: f32) -> Outcome {
    let mut seen = shows("fix/proposed", WHOLE)?;
    seen.desk.is_this_big(width, 3. * WHOLE)?;
    let mut wrong = Vec::new();
    for (name, held) in cards() {
        seen.goes_on(|daemon| has(daemon, name))?;
        let painted = seen.desk.painted();
        let mut shown: Vec<&str> = painted.iter().filter_map(|at| block_of(&at.id)).collect();
        shown.dedup();
        let blocks: Vec<&str> = held.card.blocks.iter().map(|it| &*it.id).collect();
        assert_eq!(shown, blocks, "the blocks of `{name}`");

        let now = seen
            .desk
            .store
            .read_with(&seen.desk.cx, |s, _| s.clock.now());
        let json = held.json["blocks"].as_array().expect("a card has blocks");
        for (id, block) in blocks.iter().zip(json) {
            let mut told = Told::default();
            let mut block = block.clone();
            if width < WIDE && block["body"]["kind"] == "steps" {
                let body = block["body"].as_object_mut();
                let body = body.expect("the body of a block has fields");
                body.retain(|name, _| !OF_THE_LANES.contains(&name.as_str()));
            }
            told.walk("", &block);
            let read = read_whole(&mut seen.desk, id)?;
            let says = told.compared_with(&read, now);
            wrong.extend(says.into_iter().map(|what| format!("{name}, {id}: {what}")));
        }

        let header = painted
            .iter()
            .filter(|at| at.id.starts_with(&format!("{PLAN}#")));
        let header: Vec<Painted> = header.cloned().collect();
        let index = held.card.blocks.iter().filter_map(|it| it.index.as_deref());
        let index: Vec<&str> = index.collect();
        let names = header.iter().filter(|at| at.id.contains("#index:"));
        assert_eq!(
            names.map(|at| &*at.label).collect::<Vec<_>>(),
            index,
            "{name}"
        );
        let mut texts = vec![held.card.title.clone()];
        texts.extend(built_says(&seen, &held.card).or_else(|| held.card.says.clone()));
        texts.extend(index.into_iter().map(str::to_string));
        let told = Told {
            texts,
            ..Told::default()
        };
        let says = told.compared_with(&read_of(&header), now);
        wrong.extend(
            says.into_iter()
                .map(|what| format!("{name}, the header: {what}")),
        );
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    Ok(())
}

/// An image nobody can look at is told in its own words, in the ink and on the ground of the card:
/// one that is none, one that breaks off, and one the library has nothing to draw of.
///
/// Reached by: `crates/testkit/data/plan_cards.json`.
#[test]
fn an_image_that_cannot_be_drawn_is_told() -> Outcome {
    let mut seen = shows("drawing/image", WHOLE)?;
    let is_drawn = |seen: &mut Seen| seen.desk.find(|at| at.role == "Image").is_some();
    assert!(is_drawn(&mut seen), "the one that was recorded is drawn");
    let nothing = r#"<svg xmlns="http://www.w3.org/2000/svg" width="0" height="0"/>"#;
    for bad in ["", "<path d=\"M0 0\"/>", "<svg><path d=\"", nothing] {
        let mut told = card("drawing/image").card.clone();
        let card::Painted::Image { svg, says: words } = picture_of(&mut told) else {
            return Err("it has an image".to_string());
        };
        *svg = bad.to_string();
        let words = words.clone();
        seen.goes_on(|daemon| says(daemon, told))?;
        assert!(!is_drawn(&mut seen), "{bad:?} is no image");
        let read = seen.desk.find(|at| at.role == "Label" && at.label == words);
        assert!(read.is_some(), "{bad:?} is told: {words}");
    }
    Ok(())
}
