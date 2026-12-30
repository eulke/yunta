//! What a person presses in a card, with the pointer and with the keyboard: a link that names a
//! part goes there, one that names evidence opens it beside, and one that writes a note writes it
//! on its place and takes it out with a second press. What a person wrote on the card goes with
//! their answer, by the place it is on.

use std::collections::{BTreeMap, BTreeSet};

use gpui::{point, px, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent};
use serde_json::{json, Value};
use yunta_desktop::run_window::{Evidence, PlanPage};
use yunta_domain::document::Part;
use yunta_domain::id::{Digest, TaskId};
use yunta_domain::plan::card::{self, PlanBlockBody, PlanEvidence, PlanTarget};
use yunta_protocol::methods::{DecisionGetParams, Method};
use yunta_protocol::thread::ThreadEntryBody;

use super::{
    beside, block_of, document_of, has, is_pressed, names_of, painted_in, picture_of, plain,
    row_of, says, shows, shows_at_work, shows_with, PLAN, WHOLE,
};
use crate::cards::{card, cards};
use crate::desk::{Desk, Outcome, Painted, SHORT, TALL, WIDE};
use crate::window::Seen;

/// Longer than what a confirmation waits before it can be signed.
const ARMED: i64 = 500;

/// Something of a card that leads somewhere.
#[derive(Debug)]
struct Leads {
    /// What the thing a person presses says, or ends with. One that writes a note says after it
    /// what it is about.
    says: String,
    to: PlanTarget,
}

impl Leads {
    fn is(&self, label: &str) -> bool {
        match self.to {
            PlanTarget::Note { .. } => label.starts_with(&format!("{}: ", self.says)),
            _ => label.ends_with(&self.says),
        }
    }
}

/// Everything in `value` that leads somewhere.
fn leads_in(value: &Value) -> Vec<Leads> {
    let fields = match value {
        Value::Array(all) => return all.iter().flat_map(leads_in).collect(),
        Value::Object(fields) => fields,
        _ => return Vec::new(),
    };
    let word = |field: &str| fields.get(field).and_then(Value::as_str);
    let to = fields.get("to").cloned().map(serde_json::from_value);
    if let Some(Ok(to)) = to {
        let says = word("label").map_or_else(
            || {
                [word("what"), word("says")]
                    .map(Option::unwrap_or_default)
                    .join(" ")
            },
            str::to_string,
        );
        return vec![Leads {
            says: plain(&says),
            to,
        }];
    }
    let evidence = fields.get("evidence").cloned().map(serde_json::from_value);
    let own = evidence.and_then(Result::ok).map(|evidence| Leads {
        // `$1.40` alone says nothing to who does not see `Cost` beside it.
        says: match word("name").zip(word("value")) {
            Some((name, value)) => format!("{}: {}", plain(name), plain(value)),
            None => plain(word("checked").unwrap_or_default()),
        },
        to: PlanTarget::Evidence { evidence },
    });
    let within = fields.values().flat_map(leads_in);
    own.into_iter().chain(within).collect()
}

/// What stands beside the card of `document` for what a link names.
fn opened_by(evidence: &PlanEvidence, document: &Digest) -> Evidence {
    let document = document.clone();
    let page = match evidence {
        PlanEvidence::Step { step } => {
            let step = step.clone();
            return Evidence::Step { document, step };
        }
        PlanEvidence::Change { path } => return Evidence::File { path: path.clone() },
        PlanEvidence::Proofs => PlanPage::Proofs,
        PlanEvidence::Touches => PlanPage::Touches,
        PlanEvidence::Cost => PlanPage::Cost,
        PlanEvidence::Sources => PlanPage::Sources,
    };
    Evidence::Plan { document, page }
}

/// What the notes in the box say.
fn notes(desk: &mut Desk) -> Vec<String> {
    let painted = desk.painted().into_iter();
    let notes = painted.filter(|at| at.id.starts_with("run-note-") && at.label.starts_with("Note"));
    notes.map(|note| note.label).collect()
}

/// Presses `id`, which says `leads`, and finds what it says it does.
fn follows(seen: &mut Seen, id: &str, leads: &Leads) -> Outcome {
    let document = document_of(seen);
    let offers = seen.desk.label(id);
    seen.desk.click(id)?;
    match &leads.to {
        PlanTarget::Evidence { evidence } => {
            assert_eq!(
                beside(seen),
                Some(opened_by(evidence, &document)),
                "{leads:?}"
            );
        }
        PlanTarget::Block { block, place } => {
            let at = seen.desk.focused()?;
            assert_eq!(block_of(&at.id), Some(&**block), "{leads:?} goes to {at:?}");
            let row = row_of(&at.id).to_string();
            if let Some(place) = place {
                let there = match &place.part {
                    Part::Step { step } => format!("/step:{step}"),
                    part => format!("/place:{part}"),
                };
                assert!(row.contains(&there), "{leads:?} goes to {row}");
            }
            let marked = seen.desk.bounds(&format!("marked:{row}"));
            assert!(marked.is_some(), "`{row}` is marked: {leads:?}");
        }
        PlanTarget::Note { text, .. } => {
            // A person who only hears it knows which of several it is, before and after.
            let (says, about) = (offers.split_once(": ")).ok_or("it says what it is about")?;
            assert_eq!(says, leads.says);
            let about_it = about.trim_end_matches('.');
            let part = row_of(id);
            let row = seen.desk.painted().into_iter();
            let mut row = row.filter(|at| row_of(&at.id) == part && at.id != id);
            let is_about = plain(text).contains(about_it) || row.any(|at| at.says() == about);
            assert!(is_about, "{offers}");
            assert!(!about.contains('`'), "{offers}");
            assert_eq!(seen.desk.label(id), format!("In your note: {about}"));
            let held = notes(&mut seen.desk);
            let has_it = held.len() == 1 && plain(&held[0]).contains(&plain(text));
            assert!(has_it, "{leads:?} leaves {held:?}");
            seen.desk.click(id)?;
            assert_eq!(seen.desk.label(id), offers, "a second press takes it out");
            assert_eq!(notes(&mut seen.desk), Vec::<String>::new(), "{leads:?}");
        }
    }
    Ok(())
}

/// Presses every link of the cards that `are` some of the recorded ones.
fn follows_the_links_of(are: impl Fn(&str) -> bool) -> Outcome {
    let mut seen = shows("fix/proposed", WHOLE)?;
    for (name, held) in cards().iter().filter(|(name, _)| are(name)) {
        seen.goes_on(|daemon| has(daemon, name))?;
        let blocks = held.json["blocks"].as_array().expect("a card has blocks");
        for (block, json) in held.card.blocks.iter().zip(blocks) {
            let mut used: Vec<String> = Vec::new();
            for leads in leads_in(json) {
                let painted = painted_in(&mut seen.desk, &block.id).into_iter();
                let mut says_it = painted
                    .filter(|at| is_pressed(at) && leads.is(&at.label) && !used.contains(&at.id));
                let press = says_it.next();
                let press = press.ok_or_else(|| format!("nothing in `{name}` is {leads:?}"))?;
                used.push(press.id.clone());
                follows(&mut seen, &press.id, &leads)?;
            }
        }
    }
    Ok(())
}

const CHANGES_CODE: &str = "fix/";
const MOVES_DATA: &str = "move/";

/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/render/src/run_window.rs`.
#[test]
fn a_link_of_a_fix_does_what_it_says() -> Outcome {
    follows_the_links_of(|name| name.starts_with(CHANGES_CODE))
}

/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/render/src/run_window.rs`.
#[test]
fn a_link_of_a_move_does_what_it_says() -> Outcome {
    follows_the_links_of(|name| name.starts_with(MOVES_DATA))
}

/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/render/src/run_window.rs`.
#[test]
fn a_link_of_any_other_plan_does_what_it_says() -> Outcome {
    let known = [CHANGES_CODE, MOVES_DATA];
    follows_the_links_of(|name| !known.iter().any(|known| name.starts_with(known)))
}

/// The number of every step a card names, by the id of the step.
fn numbers_in(value: &Value, numbers: &mut BTreeMap<u64, TaskId>) {
    match value {
        Value::Array(all) => all.iter().for_each(|one| numbers_in(one, numbers)),
        Value::Object(fields) => {
            if let (Some(Value::String(id)), Some(number)) =
                (fields.get("id"), fields.get("number"))
            {
                let number = number.as_u64().expect("the number of a step is whole");
                let id = id.parse().expect("the id of a step reads");
                numbers.insert(number, id);
            }
            fields.values().for_each(|one| numbers_in(one, numbers));
        }
        _ => {}
    }
}

/// A number is the way to its step wherever it stands: in a table, a sentence or a drawing.
///
/// Reached by: `crates/testkit/data/plan_cards.json`.
#[test]
fn the_number_of_a_step_opens_it() -> Outcome {
    let mut seen = shows("fix/proposed", WHOLE)?;
    let mut blocks = 0;
    for (name, held) in cards() {
        seen.goes_on(|daemon| has(daemon, name))?;
        let document = document_of(&seen);
        let mut numbers = BTreeMap::new();
        numbers_in(&held.json, &mut numbers);
        // What stands beside a drawing on its own is the plan of the script, without those steps.
        if held.panes.is_none() {
            continue;
        }
        let painted = seen.desk.painted().into_iter();
        let chips = painted.filter(|at| block_of(&at.id).is_some() && is_pressed(at));
        let chips = chips.filter(|at| at.label.starts_with("Step ") && at.id.contains("step:"));
        // One of each block is pressed, since they are the same thing in every one.
        let mut pressed: BTreeMap<String, (Painted, TaskId)> = BTreeMap::new();
        for chip in chips {
            let number = chip.label.trim_start_matches("Step ");
            let number: u64 = number.parse().expect("it says the number alone");
            let step = numbers[&number].clone();
            assert!(chip.id.ends_with(&format!("step:{step}")), "{chip:?}");
            let block = block_of(&chip.id).unwrap_or_default().to_string();
            pressed.insert(block, (chip, step));
        }
        blocks += pressed.len();
        for (chip, step) in pressed.into_values() {
            seen.desk.click(&chip.id)?;
            let document = document.clone();
            assert_eq!(
                beside(&seen),
                Some(Evidence::Step { document, step }),
                "{chip:?}"
            );
        }
    }
    assert!(
        blocks > cards().len(),
        "the numbers are in several blocks of most cards"
    );
    Ok(())
}

/// Each note goes with the answer on the place it was left at, which the card gave.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/render/src/run_window/deciding.rs`.
#[test]
fn a_note_goes_with_the_answer_on_its_own_place() -> Outcome {
    let mut seen = shows("fix/proposed", WHOLE)?;
    let first = |seen: &mut Seen, block: &str, label: &str| {
        let painted = painted_in(&mut seen.desk, block).into_iter();
        let mut says_it = painted.filter(|at| is_pressed(at) && at.label.starts_with(label));
        says_it
            .next()
            .map(|at| at.id)
            .ok_or(format!("no `{label}` in `{block}`"))
    };
    let prefer = first(&mut seen, "choices", "Prefer this")?;
    seen.desk.click(&prefer)?;
    let add = first(&mut seen, "limits", "Add it")?;
    seen.desk.click(&add)?;
    quotes(
        &mut seen,
        &format!("{PLAN}/block:choices/place:choice:dead-address"),
    )?;
    seen.desk.write("run-text", "Ask me first.")?;
    seen.desk.click("run-option-adjust")?;
    // The window asks what the notes would do before it lets anybody sign.
    let daemon = std::sync::Arc::clone(&seen.desk.daemon);
    daemon.answer(&[Method::DecisionGet], |params| {
        let asked: DecisionGetParams =
            serde_json::from_value(params.clone()).map_err(|error| error.to_string())?;
        Ok(json!(daemon.served().at.decision(&asked.decision_id)?))
    })?;
    seen.desk.settle()?;
    if seen.desk.shows("run-accept") {
        seen.desk.click("run-accept")?;
    }
    seen.desk.passes(ARMED)?;
    seen.desk.click("run-confirm")?;
    let sent = seen.sent().into_iter();
    let mut sent = sent.filter(|sent| sent.method == Method::DecisionResolve);
    let sent = sent.next().ok_or("the answer went")?;
    assert_eq!(sent.params["option"], "adjust");
    let stated = json!([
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
    ]);
    assert_eq!(without_nulls(&sent.params["notes"]), stated);
    Ok(())
}

/// A picture is quoted from its heading and from nowhere else, whatever draws it: also a calendar,
/// whose steps are rows of their own.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/card.rs`.
#[test]
fn a_picture_is_quoted_from_its_heading() -> Outcome {
    let mut seen = shows("fix/proposed", WHOLE)?;
    let mut calendars = 0;
    for (name, held) in cards() {
        let blocks = held.card.blocks.iter();
        let pictures = blocks.filter_map(|block| match &block.body {
            PlanBlockBody::Picture { painted, .. } => Some((block, painted)),
            _ => None,
        });
        for (block, painted) in pictures {
            seen.goes_on(|daemon| has(daemon, name))?;
            let of = format!("{PLAN}/block:{}", block.id);
            let quoted = painted_in(&mut seen.desk, &block.id).into_iter();
            let quoted = quoted.filter(|at| at.id.ends_with("#quote"));
            let quoted: Vec<String> = quoted.map(|at| at.id).collect();
            assert_eq!(quoted, [format!("{of}#quote")], "{name}");
            quotes(&mut seen, &of)?;
            let box_says = seen.desk.label("run-quote");
            assert!(box_says.contains("the picture"), "{name}: {box_says}");
            seen.desk.click("run-drop-quote")?;
            calendars += usize::from(matches!(painted, card::Painted::Calendar(_)));
        }
    }
    assert!(calendars > 0, "one of them is a calendar");
    Ok(())
}

fn without_nulls(value: &Value) -> Value {
    match value {
        Value::Array(all) => all.iter().map(without_nulls).collect(),
        Value::Object(fields) => {
            let fields = fields.iter().filter(|(_, value)| !value.is_null());
            fields
                .map(|(name, value)| (name.clone(), without_nulls(value)))
                .collect()
        }
        value => value.clone(),
    }
}

/// Takes the part of the row to the box, as somebody who points at it does.
fn quotes(seen: &mut Seen, row: &str) -> Outcome {
    seen.desk.points_at(&format!("row:{row}"))?;
    seen.desk.click(&format!("{row}#quote"))
}

/// The words a person selected of a part are the ones an agent gets, and not all of it.
#[test]
fn an_agent_gets_the_words_a_person_selected() -> Outcome {
    let mut seen = shows_at_work("fix/building", TALL)?;
    let row = format!("{PLAN}/block:claim");
    let claim = seen.desk.at(&format!("{row}#says:claim#0"))?;
    let word = claim
        .label
        .split(' ')
        .next()
        .expect("the claim says something");
    let at = seen.desk.bounds(&claim.id).ok_or("the claim shows")?;
    let position = point(at.left() + px(2.), at.top() + px(8.));
    let button = MouseButton::Left;
    let (modifiers, click_count) = (Modifiers::none(), 2);
    seen.desk.cx.simulate_event(MouseDownEvent {
        position,
        button,
        modifiers,
        click_count,
        first_mouse: false,
    });
    seen.desk.cx.simulate_event(MouseUpEvent {
        position,
        button,
        modifiers,
        click_count,
    });
    seen.desk.settle()?;
    seen.desk.click(&format!("{row}#quote"))?;
    let agent = seen.desk.at("run-recipient")?.value;
    seen.desk.cx.simulate_input("Why this one?");
    seen.desk.settle()?;
    seen.desk.pick("run-recipient", &agent)?;
    seen.desk.click("run-send")?;
    let sent = seen.sent().into_iter();
    let mut sent = sent.filter(|sent| sent.method == Method::SessionSteer);
    let sent = sent.next().ok_or("the message went")?;
    assert_eq!(
        sent.params["message"],
        format!("> the claim  {word}\nWhy this one?")
    );
    Ok(())
}

/// More than anything has before the card.
const MOST: usize = 60;

/// Goes with Tab through everything a person presses in the card on show, in the order it is read,
/// also what is not on show yet, and says what it was.
fn goes_through(seen: &mut Seen) -> Outcome<Vec<String>> {
    seen.desk.is_this_big(WIDE, WHOLE)?;
    let painted = seen.desk.painted().into_iter();
    let stops: Vec<String> = painted
        .filter(|at| at.id.starts_with(PLAN) && is_pressed(at) && !at.id.ends_with("#ask"))
        .map(|at| at.id)
        .collect();
    seen.desk.is_this_big(WIDE, SHORT)?;
    seen.desk.press("home")?;
    let mut before = Vec::new();
    while at(seen) != stops[0] {
        before.push(at(seen));
        assert!(
            before.len() < MOST,
            "Tab does not come to {}: {before:?}",
            stops[0]
        );
        seen.desk.press("tab")?;
    }
    for stop in &stops {
        assert_eq!(at(seen), *stop);
        seen.desk.press("tab")?;
    }
    Ok(stops)
}

/// What the keyboard is on.
fn at(seen: &mut Seen) -> String {
    seen.desk.focused().map(|at| at.id).unwrap_or_default()
}

/// Two rows about one step are two things: Tab goes by one after the other, and each is quoted with
/// its own words. So are the actions of one result of a tree.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/telling/facts.rs`.
#[test]
fn two_rows_about_one_step_are_two_things() -> Outcome {
    let mut seen = shows("move/unsaid", WHOLE)?;
    let goes_by_each = |seen: &mut Seen| -> Outcome<Vec<String>> {
        let stops = goes_through(seen)?;
        let named: BTreeSet<&String> = stops.iter().collect();
        assert_eq!(
            named.len(),
            stops.len(),
            "each is one of its own: {stops:?}"
        );
        Ok(stops)
    };
    goes_by_each(&mut seen)?;

    let mut blocks = card("move/unsaid").card.blocks.iter();
    let rows = blocks.find_map(|block| match &block.body {
        PlanBlockBody::First { rows } => Some(rows),
        _ => None,
    });
    let rows = rows.ok_or("it says what to look at first")?;
    assert_eq!(rows[0].place, rows[1].place, "two are about one step");
    // What an agent at work gets says which of them it is about.
    let mut seen = shows_at_work("move/unsaid", WHOLE)?;
    let painted = painted_in(&mut seen.desk, "first").into_iter();
    let quoted = painted.filter(|at| at.id.ends_with("#quote"));
    let quoted: Vec<String> = quoted.map(|at| row_of(&at.id).to_string()).collect();
    assert_eq!(quoted.len(), rows.len());
    for (row, id) in rows.iter().zip(&quoted) {
        quotes(&mut seen, id)?;
        let text = seen.text().value;
        let line = text.lines().next().unwrap_or_default();
        assert!(line.contains(&plain(&row.what)), "{id} quotes `{line}`");
    }

    let mut tree = card("drawing/tree-full").card.clone();
    let card::Painted::Tree { results, .. } = picture_of(&mut tree) else {
        return Err("it is a tree".to_string());
    };
    let mut both = results.iter_mut().filter(|it| it.actions.len() > 1);
    let both = both.next().ok_or("one result has two actions")?;
    both.actions[1].step = both.actions[0].step.clone();
    let mut seen = shows("drawing/tree-full", WHOLE)?;
    seen.goes_on(|daemon| says(daemon, tree))?;
    let stops = goes_by_each(&mut seen)?;
    let steps = stops.iter().filter(|id| id.contains("step:")).count();
    assert!(steps > 7, "the results are done by {steps} actions");
    Ok(())
}

/// Tab goes through everything a person presses in a card. It stops once at what they do with a
/// part: an arrow goes to the other one.
#[test]
fn the_keyboard_presses_what_the_pointer_does() -> Outcome {
    let mut seen = shows("page/proposed", WHOLE)?;
    let stops = goes_through(&mut seen)?;
    let parts = stops.iter().filter(|id| id.ends_with("#quote"));
    assert!(parts.count() > 5, "it has parts");
    assert!(stops.iter().any(|id| id.contains("#case:")), "it has cases");

    seen.desk.press("shift-tab")?;
    assert_eq!(at(&mut seen), stops[stops.len() - 1]);
    let is_a_part = |at: &str| at.ends_with("#quote");
    while !is_a_part(&at(&mut seen)) {
        seen.desk.press("shift-tab")?;
    }
    let quote = at(&mut seen);
    let ask = quote.replace("#quote", "#ask");
    for (key, there) in [("right", &ask), ("left", &quote), ("right", &ask)] {
        seen.desk.press(key)?;
        assert_eq!(at(&mut seen), *there, "after {key}");
    }
    // Both are one stop, with the same ones before and after it.
    let stop = stops
        .iter()
        .position(|id| *id == quote)
        .ok_or("it is one of the stops")?;
    seen.desk.press("shift-tab")?;
    assert_eq!(at(&mut seen), stops[stop - 1]);
    for key in ["tab", "right", "tab"] {
        seen.desk.press(key)?;
    }
    assert_eq!(at(&mut seen), stops[stop + 1]);
    while !at(&mut seen).ends_with("#open") {
        seen.desk.press("shift-tab")?;
    }
    seen.desk.press("enter")?;
    let opened = beside(&seen);
    assert!(
        matches!(opened, Some(Evidence::Step { .. })),
        "Enter opens it"
    );
    Ok(())
}

/// The keys that go from step to step follow the card, where the last one can stand before the
/// others.
#[test]
fn the_keys_follow_the_order_of_the_card() -> Outcome {
    for name in ["move/waits", "trip/proposed"] {
        let mut seen = shows_at_work(name, TALL)?;
        let document = document_of(&seen);
        let painted = seen.desk.painted().into_iter();
        let steps = painted.filter(|at| at.id.starts_with(PLAN) && at.id.ends_with("#open"));
        let steps: Vec<Evidence> = steps
            .map(|at| {
                let (_, step) = at.id.rsplit_once("/step:").expect("the row of a step");
                let step = step.trim_end_matches("#open");
                let step = step.parse().expect("the id of a step reads");
                Evidence::Step {
                    document: document.clone(),
                    step,
                }
            })
            .collect();
        assert!(steps.len() > 2, "`{name}` has steps");
        for step in &steps {
            seen.desk.press("j")?;
            assert_eq!(beside(&seen).as_ref(), Some(step), "next in `{name}`");
        }
        for step in steps.iter().rev().skip(1) {
            seen.desk.press("k")?;
            assert_eq!(beside(&seen).as_ref(), Some(step), "previous in `{name}`");
        }
    }
    Ok(())
}

/// The parts its decision asks a person to read count as opened once they are in front of them,
/// each one time. What the thread goes by on its way to a part was in front of nobody.
///
/// Reached by: `crates/testkit/data/run_window_script.json`, `crates/render/src/run_window.rs`.
#[test]
fn a_part_is_opened_once_it_is_in_front_of_the_person() -> Outcome {
    let mut seen = shows("fix/proposed", SHORT)?;
    let opened = |seen: &Seen| {
        let served = seen.desk.daemon.served();
        let of_the_card = ["choices", "risks", "left_out"];
        let parts = served
            .opened
            .iter()
            .filter(|part| of_the_card.contains(&&***part));
        parts.cloned().collect::<Vec<_>>()
    };
    assert_eq!(opened(&seen), [""; 0], "none of them shows");
    seen.desk.click(&index_of("limits"))?;
    assert_eq!(opened(&seen), ["left_out"]);
    seen.desk.press("home")?;
    seen.desk.click(&index_of("choices"))?;
    assert_eq!(opened(&seen), ["left_out", "choices"]);
    seen.desk.press("home")?;
    seen.desk.click(&index_of("limits"))?;
    assert_eq!(opened(&seen), ["left_out", "choices"], "once is enough");

    // A plan of before has parts of the same names, and nobody decides on it.
    const BEFORE: &str = "plan:plan:0";
    let mut seen = shows_with("fix/proposed", SHORT, |daemon| {
        let mut served = daemon.served();
        let entries = &mut served.at.thread.entries;
        let of_now = entries.iter().position(|entry| entry.id == PLAN);
        let of_now = of_now.expect("the thread has the plan");
        let mut before = entries[of_now].clone();
        before.id = BEFORE.to_string();
        if let ThreadEntryBody::Plan {
            document, decision, ..
        } = &mut before.body
        {
            *document = Digest::of_bytes(b"the plan of before");
            *decision = None;
        }
        entries.insert(of_now, before);
    })?;
    seen.desk.press("home")?;
    seen.desk.click(&format!("{BEFORE}#index:limits"))?;
    assert_eq!(opened(&seen), [""; 0], "it is of another plan");
    seen.desk.press("end")?;
    let limits = [format!("over/{}", index_of("limits")), index_of("limits")];
    let limits = limits.iter().find(|name| seen.desk.bounds(name).is_some());
    seen.desk.click(limits.ok_or("the plan of now shows")?)?;
    assert!(opened(&seen).contains(&"left_out".to_string()));
    Ok(())
}

/// The name in the header the keyboard goes to is in sight, also in a window that shows only the
/// first ones.
#[test]
fn the_keyboard_brings_a_name_of_the_header_in_sight() -> Outcome {
    let mut seen = shows("fix/proposed", WHOLE)?;
    seen.desk.is_this_big(430., SHORT)?;
    seen.desk.press("home")?;
    let index = names_of("fix/proposed").into_iter().map(index_of);
    let index: Vec<String> = index.collect();
    let strip = format!("{PLAN}#names");
    let is_in_sight = |seen: &mut Seen, name: &str| {
        let (strip, name) = (seen.desk.bounds(&strip), seen.desk.bounds(name));
        let (strip, name) = strip.zip(name).expect("the header shows");
        name.left() >= strip.left() - px(1.) && name.right() <= strip.right() + px(1.)
    };
    let last = index.last().ok_or("the card has names")?;
    assert!(!is_in_sight(&mut seen, last), "not all of them fit");
    while at(&mut seen) != index[0] {
        seen.desk.press("tab")?;
    }
    for name in &index {
        assert_eq!(at(&mut seen), *name);
        assert!(is_in_sight(&mut seen, name), "`{name}` is in sight");
        seen.desk.press("tab")?;
    }
    Ok(())
}

/// The name of a block in the header of the card.
pub fn index_of(block: &str) -> String {
    format!("{PLAN}#index:{block}")
}
