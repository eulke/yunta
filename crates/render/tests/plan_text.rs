//! A plan as text: every card and drawing of `plan_cards.json` as Markdown, as a terminal of 80
//! columns prints it, and each drawing at the widths a terminal has.
//!
//! The files of `plan_text/` hold them, for a person to read. `YUNTA_RECORD=1` writes them again,
//! and their diff is what a reviewer reads. The other tests say what must hold whatever the files
//! say.

// The recorded cards come from a crate that builds on Unix alone.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use pulldown_cmark::{Event, Parser, Tag};
use serde_json::{json, Value};
use surco_cli::{ColorDepth, GlyphSet, Terminal};
use surco_core::Document;
use surco_term::display_width;
use surco_tokens::Theme;
use yunta_domain::document::FindingSeverity;
use yunta_domain::event::DecisionKind;
use yunta_domain::id::Timestamp;
use yunta_domain::mark::Marked;
use yunta_domain::plan::card::{
    LaneKey, LaneMark, OutcomeStands, Painted, PlanBlockBody, PlanCard, PlanPanes, PlanStepState,
    StepRow, StepsView,
};
use yunta_domain::plan::{PlanDocument, PlanPlace};
use yunta_protocol::thread::RunPlan;
use yunta_protocol::views::{DecisionView, FindingView, NoteView};
use yunta_render::columns::{fitted, plain_spaces};
use yunta_render::plan::card::{section_of, Reader, Reading};
use yunta_render::plan::drawing::{self, Runs};
use yunta_render::plan::{render_decision, render_run_plan, review_brief};
use yunta_render::stories::sample_plan_review_decision;

/// Set it to write the files instead of comparing with them.
const RECORDS: &str = "YUNTA_RECORD";

/// From the narrowest terminal a drawing is made for to one with room to spare.
const WIDTHS: [usize; 5] = [36, 60, 72, 80, 120];

/// The columns of a plain terminal.
const TERMINAL: usize = 80;

/// Two hours and a half before the moment the card `move/waits` waits for.
const NOW: i64 = 1_798_795_800_000 - 9_000_000;

struct Told {
    plan: String,
    card: PlanCard,
    panes: Option<PlanPanes>,
}

fn file() -> Value {
    serde_json::from_str(include_str!("../../testkit/data/plan_cards.json")).unwrap()
}

/// The recorded cards, by plan and moment: `move/waits`.
fn cards() -> BTreeMap<String, Told> {
    let file = file();
    let cards = file["cards"].as_object().unwrap().iter();
    let told = cards.map(|(name, told)| {
        let told = Told {
            plan: told["plan"].as_str().unwrap().to_owned(),
            card: serde_json::from_value(told["card"].clone()).unwrap(),
            panes: serde_json::from_value(told["panes"].clone()).unwrap(),
        };
        (name.clone(), told)
    });
    told.collect()
}

/// How the name of a drawing ends that has the most a plan may hold of its kind.
const FULL: &str = "-full";

/// Every drawing there is: the pictures of the cards by their kind, and the ones no card has by
/// their name.
fn drawings() -> BTreeMap<String, Painted> {
    let file = file();
    let alone = file["drawings"].as_object().unwrap().iter();
    let alone = alone.map(|(name, it)| (name.clone(), serde_json::from_value(it.clone()).unwrap()));
    let blocks = cards().into_values().flat_map(|told| told.card.blocks);
    let pictures = blocks.filter_map(|block| match block.body {
        PlanBlockBody::Picture { painted, .. } => {
            let written = serde_json::to_value(&painted).unwrap();
            Some((written["kind"].as_str().unwrap().to_owned(), painted))
        }
        _ => None,
    });
    alone.chain(pictures).collect()
}

fn text(line: &Runs) -> String {
    line.iter().map(|run| run.text.as_str()).collect()
}

fn texts(lines: &[Runs]) -> String {
    let lines = lines.iter().map(|line| text(line) + "\n");
    lines.collect()
}

/// `doc` as a terminal of so many columns prints it without colour.
fn terminal(doc: &Document, columns: usize) -> String {
    let (theme, glyphs) = (Theme::dark(), GlyphSet::Unicode);
    let width = u16::try_from(columns).unwrap();
    let terminal = Terminal::new(width, theme, ColorDepth::Plain, glyphs, false);
    plain_spaces(&terminal.draw(&fitted(doc, columns)))
}

fn reading() -> Reading {
    Reading::at(Timestamp::from_millis(NOW))
}

/// The page of a card. Who `writes` on it sees the address of each part.
fn page(card: &PlanCard, reading: Reading, writes: bool) -> Document {
    let reader = Reader {
        writes,
        ..Reader::only_reads(reading)
    };
    Document::new().with(section_of(card, &reader))
}

fn recorded(name: &str, says: &str) {
    let path: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/plan_text")
        .join(name);
    if std::env::var_os(RECORDS).is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, says).unwrap();
        return;
    }
    let kept = std::fs::read_to_string(&path).unwrap_or_default();
    assert_eq!(
        kept, says,
        "tests/plan_text/{name}. If the change is meant, write it again with `{RECORDS}=1`"
    );
}

/// Reached by: `crates/testkit/data/plan_cards.json`
#[test]
fn every_drawing_reads_as_it_is_on_file() {
    let drawings = drawings();
    let kinds = drawings.keys().filter(|name| !name.ends_with(FULL));
    assert_eq!(kinds.count(), 10 + 1, "the ten drawings and the calendar");
    for (name, drawing) in drawings {
        let mut says = String::new();
        // The fullest ones are long, so the narrowest and the plain terminal speak for them.
        let widths = if name.ends_with(FULL) {
            vec![WIDTHS[0], TERMINAL]
        } else {
            WIDTHS.to_vec()
        };
        for width in widths {
            says.push_str(&format!("{width} columns\n\n"));
            says.push_str(&texts(&drawing::painted(&drawing, width)));
            says.push('\n');
        }
        recorded(&format!("drawings/{name}.txt"), &says);
    }
}

/// Longer than the narrowest terminal, with a word that is longer too.
const LONG: &str = "Everything the stream of the main bills carries, as in \
                    src/bills/streams/of_every_customer_there_is.rs";

/// Where the texts of `value` are.
fn texts_in(value: &Value, at: &str) -> Vec<String> {
    let under = |(key, held): (String, &Value)| texts_in(held, &format!("{at}/{key}"));
    match value {
        Value::String(_) => vec![at.to_owned()],
        Value::Array(held) => {
            let held = held.iter().enumerate();
            held.map(|(nth, held)| (nth.to_string(), held))
                .flat_map(under)
                .collect()
        }
        Value::Object(held) => {
            let held = held.iter();
            held.map(|(key, held)| (key.clone(), held))
                .flat_map(under)
                .collect()
        }
        _ => Vec::new(),
    }
}

/// `drawing` with [`LONG`] for each of its texts. A word of a closed set, as the look of a part, is
/// no text: with another one there nothing reads the drawing.
fn with_long_texts(drawing: &Painted) -> Painted {
    let mut written = serde_json::to_value(drawing).unwrap();
    for at in texts_in(&written, "") {
        let was = std::mem::replace(written.pointer_mut(&at).unwrap(), json!(LONG));
        if serde_json::from_value::<Painted>(written.clone()).is_err() {
            *written.pointer_mut(&at).unwrap() = was;
        }
    }
    serde_json::from_value(written).unwrap()
}

#[test]
fn no_line_of_a_drawing_passes_its_columns() {
    let mut wide = Vec::new();
    for (kind, drawing) in drawings() {
        let long = with_long_texts(&drawing);
        assert_ne!(long, drawing, "{kind} has a text");
        for width in WIDTHS {
            let lines = [&drawing, &long].map(|drawing| drawing::painted(drawing, width));
            let mut lines = lines.iter().flatten().map(text);
            let first = lines.find(|line| display_width(line) > width);
            wide.extend(first.map(|line| format!("{kind} at {width}: {line}")));
        }
    }
    assert!(wide.is_empty(), "{wide:#?}");
}

/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/telling.rs`
#[test]
fn every_card_reads_as_it_is_on_file() {
    let alone = drawings().into_iter();
    let alone = alone.filter(|(name, _)| !name.ends_with(FULL));
    let alone = alone.map(|(kind, painted)| {
        let block = json!({
            "id": "picture", "body": {
                "kind": "picture", "place": { "part": { "kind": "picture" } }, "painted": painted, "links": [],
                "note": "What the drawing leaves out.",
            },
        });
        let card = json!({ "title": "Plan", "standing": "proposed", "blocks": [block] });
        (
            format!("drawings/{kind}"),
            serde_json::from_value(card).unwrap(),
        )
    });
    let cards = cards().into_iter();
    let cards = cards.map(|(name, told)| (format!("cards/{}", name.replace('/', "-")), told.card));
    for (name, card) in cards.chain(alone) {
        let page = page(&card, reading(), false);
        recorded(&format!("{name}.md"), &surco_markdown::page(&page));
        recorded(&format!("{name}-80.txt"), &terminal(&page, TERMINAL));
    }
}

fn plan(name: &str) -> PlanDocument {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../testkit/data/plans");
    let file = std::fs::read(path.join(format!("{name}.json"))).unwrap();
    serde_json::from_slice(&file).unwrap()
}

/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/telling/panes.rs`
#[test]
fn every_plan_read_whole_is_as_it_is_on_file() {
    for (name, told) in cards() {
        let Some(panes) = told.panes else {
            continue;
        };
        let shown = RunPlan {
            plan: plan(&told.plan),
            card: told.card,
            panes,
            base_criteria: Vec::new(),
            proof_files: BTreeMap::new(),
        };
        let page = render_run_plan(&shown, reading());
        let name = format!("whole/{}", name.replace('/', "-"));
        recorded(&format!("{name}.md"), &surco_markdown::page(&page));
        recorded(&format!("{name}-80.txt"), &terminal(&page, TERMINAL));
    }
}

#[test]
fn no_line_of_a_card_passes_the_terminal() {
    for (name, told) in cards() {
        for width in WIDTHS {
            let page = page(&told.card, reading().in_columns(width), true);
            for line in terminal(&page, width).lines() {
                assert!(display_width(line) <= width, "{name} at {width}: {line}");
                assert!(!line.contains('…'), "{name} is cut at {width}: {line}");
            }
        }
    }
}

/// The places a person can write on: the ones of the blocks, and not the ones a link names.
fn places(value: &Value, into: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                match (name.as_str(), value) {
                    ("link" | "links" | "to", _) => {}
                    // A place of a map goes by its number in the list of them.
                    ("place", Value::Number(_)) => {}
                    ("place", place) => {
                        let place: PlanPlace = serde_json::from_value(place.clone()).unwrap();
                        into.push(place.to_string());
                    }
                    _ => places(value, into),
                }
            }
        }
        Value::Array(values) => values.iter().for_each(|value| places(value, into)),
        _ => {}
    }
}

/// Reached by: `crates/domain/src/plan/card.rs`
#[test]
fn each_part_shows_its_address_once_to_who_can_write_on_it() {
    for (name, told) in cards() {
        let mut addresses = Vec::new();
        places(&serde_json::to_value(&told.card).unwrap(), &mut addresses);
        assert!(!addresses.is_empty(), "{name} has parts");
        let writes = surco_markdown::page(&page(&told.card, reading(), true));
        let reads = surco_markdown::page(&page(&told.card, reading(), false));
        for address in addresses {
            let code = format!("`{address}`");
            let shown = |page: &str| page.matches(&code).count();
            assert_eq!(shown(&writes), 1, "{name}: {address} in\n{writes}");
            assert_eq!(shown(&reads), 0, "{name}: {address} in\n{reads}");
        }
    }
}

/// What a plan can quote and nobody meant as Markdown, as a tag or as somebody's name.
const QUOTED: &str =
    " # Title - item > quote | cell **bold** _it_ ~~gone~~ [here](https://evil.example/a) \
     https://evil.example @somebody #12 <b>tag</b> <br> <!channel> &amp; ![x](y.png) $x$ :tada:";

/// Adds [`QUOTED`] at both ends of every sentence of a card. A word alone can be a kind of the
/// protocol, so it stays.
fn quoting(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            let own = |name: &str| !matches!(name, "place" | "src" | "path" | "files");
            let fields = fields.iter_mut().filter(|(name, _)| own(name));
            fields.for_each(|(_, value)| quoting(value));
        }
        Value::Array(values) => values.iter_mut().for_each(quoting),
        Value::String(says) if says.contains(' ') => {
            *says = format!("{} {says}{QUOTED}", QUOTED.trim());
        }
        _ => {}
    }
}

#[test]
fn what_a_plan_quotes_reads_as_plain_text() {
    for (name, told) in cards() {
        let honest = shape(&surco_markdown::page(&page(&told.card, reading(), true)));
        let mut card = serde_json::to_value(&told.card).unwrap();
        quoting(&mut card);
        let card: PlanCard = serde_json::from_value(card).unwrap();
        let markdown = surco_markdown::page(&page(&card, reading(), true));
        assert_eq!(shape(&markdown), honest, "{name}:\n{markdown}");
        for event in Parser::new(&markdown) {
            match event {
                Event::InlineHtml(tag) if &*tag == A_LINE_BREAK => {}
                Event::Start(Tag::Link { .. } | Tag::Image { .. } | Tag::HtmlBlock)
                | Event::Html(_)
                | Event::InlineHtml(_)
                | Event::Start(Tag::Emphasis) => panic!("{name}: {event:?} in\n{markdown}"),
                Event::Text(says) => {
                    for word in ["@somebody", "https://", "#12", ":tada:", "**"] {
                        let bare = says.contains(word) && !in_code_block(&markdown, &says);
                        assert!(!bare, "{name}: {word} is bare in {says:?}");
                    }
                }
                _ => {}
            }
        }
    }
}

/// How Markdown breaks a line inside a cell.
const A_LINE_BREAK: &str = "<br>";

/// How many headings a page has, and how many lines it breaks inside a cell.
fn shape(markdown: &str) -> (usize, usize) {
    let count = |is_one: &dyn Fn(&Event<'_>) -> bool| Parser::new(markdown).filter(is_one).count();
    (
        count(&|it| matches!(it, Event::Start(Tag::Heading { .. }))),
        count(&|it| matches!(it, Event::InlineHtml(tag) if &**tag == A_LINE_BREAK)),
    )
}

/// Whether `says` is a line of a drawing, where nothing is read as Markdown.
fn in_code_block(markdown: &str, says: &str) -> bool {
    let mut inside = false;
    let mut lines = markdown.lines().filter(|line| {
        let fence = line.trim_start().starts_with("```");
        inside ^= fence;
        inside && !fence
    });
    lines.any(|line| says.contains(line) && !line.is_empty())
}

/// Every meaning a screen shows with a colour has a word or a sign of its own.
#[test]
fn a_text_without_colour_says_how_each_thing_goes() {
    let mut seen = 0;
    for (name, told) in cards() {
        let markdown = surco_markdown::page(&page(&told.card, reading(), false));
        // A row of a table opens with its bar and an item with its number.
        let line_of = |opens: &str, words: &str| {
            let words = words.replace('`', "");
            let mut lines = markdown.lines().map(|line| line.replace(['`', '*'], ""));
            let line = lines.find(|line| line.starts_with(opens) && line.contains(&words));
            line.unwrap_or_else(|| panic!("{name}: no line says {words:?} in\n{markdown}"))
        };
        for block in &told.card.blocks {
            match &block.body {
                PlanBlockBody::Steps(steps) => {
                    for row in &steps.rows {
                        let StepRow::Step(step) = row else { continue };
                        let line = line_of(&format!("{}. ", step.step.number), &step.title.text);
                        let says = match step.state {
                            PlanStepState::Done => "✓",
                            PlanStepState::Failed => "✕",
                            PlanStepState::Proposed | PlanStepState::Pending => continue,
                            PlanStepState::Running
                            | PlanStepState::Waiting { .. }
                            | PlanStepState::Stopped
                            | PlanStepState::LeftOut => step.state.word(),
                        };
                        assert!(line.contains(says), "{name}: {says:?} in {line}");
                        seen += 1;
                    }
                }
                PlanBlockBody::Outcomes { rows, .. } => {
                    for row in rows {
                        let line = line_of("| ", &row.what);
                        let dropped = row.stands == OutcomeStands::Dropped;
                        for (says, holds) in [
                            ("(worse)", row.worse && !dropped),
                            ("(did not happen)", dropped),
                            ("✓", row.stands == OutcomeStands::Holds),
                            ("✕", row.stands == OutcomeStands::Fails),
                        ] {
                            assert_eq!(line.contains(says), holds, "{name}: {says} in {line}");
                            seen += usize::from(holds);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    assert!(seen > 10, "the cards show {seen} things that go somehow");
}

/// A screen leads there with a press, and a text has nothing to press.
#[test]
fn a_warning_says_where_the_rest_of_it_is() {
    let cards = cards();
    let printed = |name: &str| {
        let printed = terminal(&page(&cards[name].card, reading(), false), TERMINAL);
        let words = printed.replace('┃', " ");
        words.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    for (name, ends) in [
        (
            "page/proposed",
            "You decide if that is fine. See the other two ways under “Choices made for you”.",
        ),
        (
            "move/proposed",
            "The way back was tried on the test database. See step 7.",
        ),
        (
            "shop/proposed",
            "You get the answer before you sign. See more under “Limits”.",
        ),
        // A note a person can write is a press and nothing else.
        ("move/proposed", "It is not in the plan. Today and after"),
    ] {
        let printed = printed(name);
        assert!(printed.contains(ends), "{name}: {ends:?} in\n{printed}");
    }
}

/// Two marks a person can find in the same lanes never look the same. `sets` is of a plan nobody
/// builds yet, and `done` of one that has begun.
#[test]
fn each_mark_of_a_lane_has_a_sign_of_its_own() {
    use LaneMark::*;
    let ahead = [Sets, Loose, Spare, Wait, You, After];
    let begun = [
        Done, Working, Failed, Held, Stopped, Left, Spare, Wait, You, After,
    ];
    for marks in [&ahead[..], &begun] {
        let mut signs = BTreeMap::new();
        for mark in marks {
            let steps = StepsView {
                key: vec![LaneKey {
                    mark: *mark,
                    says: "it".to_owned(),
                }],
                ticks: Vec::new(),
                now: None,
                rows: Vec::new(),
            };
            let key = texts(&drawing::lane_key(&steps, TERMINAL));
            if let Some(other) = signs.insert(key.clone(), mark) {
                panic!("{key:?} is {mark:?} and {other:?}");
            }
        }
    }
}

/// The page of the gate `edit` changed, for who reads it at [`NOW`].
fn gate(edit: impl FnOnce(&mut DecisionView)) -> String {
    let mut view = sample_plan_review_decision();
    edit(&mut view);
    surco_markdown::page(&render_decision(&view, reading()))
}

/// The text of `page` under the heading that says `heading`.
fn under<'a>(page: &'a str, heading: &str) -> &'a str {
    let at = page.match_indices("\n#");
    let mut parts = at.map(|(at, _)| page.get(at..).unwrap());
    let part = parts.find(|part| part.trim_start().lines().next().unwrap().contains(heading));
    let part = part.unwrap_or_else(|| panic!("no heading says {heading:?} in\n{page}"));
    let next = part.get(1..).unwrap().find("\n#");
    next.map_or(part, |next| part.get(..=next).unwrap())
}

/// Reached by: `crates/protocol/src/views.rs`
#[test]
fn what_was_said_of_a_part_is_read_beside_it() {
    let finding = |id: &str, severity, location: Option<&str>| FindingView {
        id: id.into(),
        severity,
        summary: format!("What {id} found"),
        detail: None,
        location: location.map(str::to_owned),
        settled: false,
        proposed_criterion: None,
        answer: None,
    };
    let page = gate(|view| {
        view.findings = vec![
            finding("F-1", FindingSeverity::Major, Some("step:global-flag")),
            finding("F-2", FindingSeverity::Minor, Some("2@risks")),
            finding("F-3", FindingSeverity::Minor, Some("choice:person-store")),
            finding("F-4", FindingSeverity::Blocking, None),
            finding("F-5", FindingSeverity::Minor, None),
        ];
        let on = |place: &str| {
            let place = PlanPlace::parse(place).unwrap();
            NoteView {
                text: format!("A note on {}", place.to_string().replace('@', " of ")),
                part: place.part,
                passage: place.passage,
                quoted_lines: Vec::new(),
                ..sample_plan_review_decision().notes.remove(0)
            }
        };
        let places = [
            "plan",
            "1@left_out",
            "choice:person-store",
            "step:global-flag",
        ];
        view.notes = places.into_iter().map(on).collect();
    });
    for (heading, says) in [
        ("Plan", "[blocking] F-4: What F-4 found"),
        ("Plan", "[your note] A note on plan"),
        ("Plan", "1 red on base"),
        ("Choices made", "[minor] F-3: What F-3 found"),
        ("Choices made", "[your note] A note on choice:person-store"),
        ("Choices made", "Deterministic cross-platform person store."),
        ("go wrong", "[minor] F-2: What F-2 found"),
        ("`step:global-flag`", "[major] F-1: What F-1 found"),
        (
            "`step:global-flag`",
            "[your note] A note on step:global-flag",
        ),
        ("Its proof", "1 red on base"),
        ("Where this plan comes from", "builder · GPT 6.2 Sol"),
        ("options", "review-plan recommends approve"),
        // The list of all of them keeps the ones that are about no part.
        ("findings", "F-5"),
    ] {
        let part = under(&page, heading);
        assert!(
            part.contains(says),
            "{says:?} is not under {heading:?}:\n{page}"
        );
    }
    let left_out = page.find("A note on 1 of left_out").unwrap();
    let item = page.find("`1@left_out`").unwrap();
    assert!(item < left_out, "{page}");
}

/// Whoever reads a gate as text reads what a yes starts and how far the run goes then right over
/// the answers, and under them each way to go on, with the value to type for it or why nobody can
/// pick it. A decision that is about no plan says none of it.
///
/// Reached by: `crates/domain/src/plan/telling/approval.rs`, `crates/render/src/stories.rs`
#[test]
fn a_gate_says_how_far_a_yes_goes_and_what_else_can_be_picked() {
    let why = "Your organization picked “Always ask first”. Here you can only be stricter.";
    let page = gate(|view| {
        let approval = view.approval.as_mut().unwrap();
        approval.options[1].blocked = Some(why.to_owned());
    });
    let page = page.replace('\\', "");
    let at = |line: &str| {
        page.find(line)
            .unwrap_or_else(|| panic!("{line:?} is not in\n{page}"))
    };
    let lines = [
        "Changes 1 file on a branch.",
        "It works on its own. It asks you again before it ships, or if it gets stuck.",
        "1. Approve plan (approve)",
        "Only for this plan",
        "Go on and say so (go_on) (now) - You see it on the step, and again before it ships.",
        &format!("Always ask first (ask) [unavailable: {why}]"),
        "Stay inside the plan (never) - The step does without it and says so.",
    ];
    assert!(lines.map(at).is_sorted(), "{page}");

    let page = gate(|view| view.approval = None);
    assert!(!page.contains("on its own") && !page.contains("Only for this plan"));
}

/// Reached by: `crates/protocol/src/views.rs`
#[test]
fn a_brief_says_what_the_plan_is_about_and_nothing_of_a_run_that_failed() {
    let card = cards().remove("move/proposed").unwrap();
    let mut view = sample_plan_review_decision();
    view.plan = Some(plan(&card.plan));
    view.card = Some(card.card.clone());
    let said = review_brief(&view).plan;
    let mut expected = Vec::new();
    for block in &card.card.blocks {
        match &block.body {
            PlanBlockBody::Claim { text, .. } => expected.push(text.clone()),
            PlanBlockBody::Facts { facts } => {
                assert_eq!(facts.len(), 4);
                expected.extend(
                    facts
                        .iter()
                        .map(|fact| format!("{}: {}", fact.name, fact.value)),
                );
            }
            PlanBlockBody::First { rows } => {
                expected.extend(rows.iter().map(|row| format!("Look first: {}", row.what)));
            }
            _ => {}
        }
    }
    assert_eq!(said.len(), expected.len(), "{said:?}");
    for (said, expected) in said.iter().zip(expected) {
        assert!(said.starts_with(&expected), "{said:?} is not {expected:?}");
        assert!(!said.contains('\n'));
    }
    view.kind = DecisionKind::Failure;
    assert!(review_brief(&view).plan.is_empty());
}
