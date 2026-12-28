//! How every card and every drawing lies in each width a person gives it: nothing goes out of the
//! card or of its row, nothing lies over something else, and the frame goes down in one piece.
//!
//! The letters of these tests are wider than the ones of any screen, so what fits here fits there.

use std::collections::BTreeSet;

use gpui::{point, px, Bounds, Pixels};
use yunta_domain::plan::card::{self, PlanBlockBody};

use super::{has, is_pressed, picture_of, says, shows, shows_at_work, PLAN};
use crate::cards::{card, cards};
use crate::desk::{Outcome, Painted};
use crate::window::{Seen, SMALLEST};

/// Tall enough for the longest card in the narrowest column.
const WHOLE: f32 = 24_000.;

/// What rounding to whole pixels moves.
const HAIR: f32 = 1.;

/// Something the window paints, and where.
struct Lies {
    is: Painted,
    at: Bounds<Pixels>,
}

impl Lies {
    fn is_text(&self) -> bool {
        self.is.id.ends_with("#0")
    }

    fn says(&self) -> String {
        format!("`{}` ({}) at {:?}", self.is.says(), self.is.id, self.at)
    }

    /// Whether it is inside `other`, as the number of a step is among the words of a sentence.
    fn is_within(&self, other: &Self) -> bool {
        let (one, other) = (self.at, other.at);
        one.left() >= other.left() - px(HAIR)
            && one.right() <= other.right() + px(HAIR)
            && one.top() >= other.top() - px(4. * HAIR)
            && one.bottom() <= other.bottom() + px(4. * HAIR)
    }

    fn is_over(&self, other: &Self) -> bool {
        let both = self.at.intersect(&other.at);
        both.size.width > px(HAIR) && both.size.height > px(HAIR)
    }
}

/// How far past the number of a step a pointer hits it, across and down.
const HIT: (f32, f32) = (1.5, 3.);

/// Whether it takes a place of its own. What holds others has theirs, and what a person does with a
/// part stands over the end of the row above on purpose.
fn takes_a_place(at: &Painted) -> bool {
    let is_an_act = ["#acts", "#quote", "#ask"]
        .iter()
        .any(|act| at.id.ends_with(act));
    at.id.starts_with(&format!("{PLAN}/"))
        && !is_an_act
        && !matches!(at.role.as_str(), "Figure" | "Group")
}

/// Where the frame of the card is cut. Each row paints its own stretch of it, all the way down.
fn cuts(seen: &mut Seen) -> Vec<String> {
    let painted = seen.desk.painted().into_iter();
    let of_card = painted.filter(|at| at.id.starts_with(&format!("{PLAN}/")));
    let rows: BTreeSet<_> = of_card
        .map(|at| super::row_of(&at.id).to_string())
        .collect();
    let mut cuts = Vec::new();
    for row in rows {
        let whole = seen.desk.bounds(&format!("row:{row}"));
        let framed = seen.desk.bounds(&format!("card:{row}"));
        let (Some(whole), Some(framed)) = (whole, framed) else {
            continue;
        };
        let (over, under) = (framed.top() - whole.top(), whole.bottom() - framed.bottom());
        if over.abs() > px(HAIR) || under.abs() > px(HAIR) {
            cuts.push(format!(
                "the frame is cut, {over:?} over `{row}` and {under:?} under it"
            ));
        }
    }
    cuts
}

/// What is wrong with how the card on show lies.
fn out_of_place(seen: &mut Seen) -> Vec<String> {
    let mut wrong = cuts(seen);
    let painted = seen.desk.painted().into_iter();
    let of_card: Vec<Painted> = painted.filter(takes_a_place).collect();
    let mut rows: Vec<(String, Vec<Lies>)> = Vec::new();
    for is in of_card {
        let Some(mut at) = seen.desk.bounds(&is.id) else {
            wrong.push(format!(
                "`{}` ({}) has no place: give it a debug selector with its id",
                is.says(),
                is.id
            ));
            continue;
        };
        if at.size.width <= px(1.) {
            // Heard, and not seen.
            continue;
        }
        if is.label.starts_with("Step ") && is_pressed(&is) {
            let (across, down) = HIT;
            at = Bounds::from_corners(
                at.origin + point(px(across), px(down)),
                at.bottom_right() - point(px(across), px(down)),
            );
        }
        let row = super::row_of(&is.id).to_string();
        let held = Lies { is, at };
        match rows.last_mut().filter(|(last, _)| *last == row) {
            Some((_, all)) => all.push(held),
            None => rows.push((row, vec![held])),
        }
    }
    for (row, all) in &rows {
        let card = seen.desk.bounds(&format!("card:{row}"));
        let card = card.unwrap_or_else(|| panic!("`{row}` is a row of the card"));
        if card.size.height <= px(1.) {
            // The names of the columns are heard alone where a row has none.
            continue;
        }
        for held in all {
            let (at, hair) = (held.at, px(HAIR));
            let across = at.left() >= card.left() - hair && at.right() <= card.right() + hair;
            let down = at.top() >= card.top() - hair && at.bottom() <= card.bottom() + hair;
            if !(across && down) {
                wrong.push(format!("goes out of {card:?}: {}", held.says()));
            }
        }
        for (nth, one) in all.iter().enumerate() {
            for other in &all[nth + 1..] {
                let one_in_other = one.is_within(other) && other.is_text()
                    || other.is_within(one) && (one.is_text() || is_pressed(&one.is));
                if one.is_over(other) && !one_in_other {
                    wrong.push(format!("{} lies over {}", one.says(), other.says()));
                }
            }
        }
    }
    wrong
}

/// Every card in a window this wide, once `prepares` left it as a person has it.
fn lies_well(width: f32, prepares: impl Fn(&mut Seen) -> Outcome) -> Outcome {
    let mut seen = shows("fix/proposed", WHOLE)?;
    seen.desk.is_this_big(width, WHOLE)?;
    let mut wrong = Vec::new();
    for name in cards().keys() {
        seen.goes_on(|daemon| has(daemon, name))?;
        prepares(&mut seen)?;
        let here = out_of_place(&mut seen).into_iter();
        wrong.extend(here.map(|what| format!("{name}: {what}")));
    }
    assert!(
        wrong.is_empty(),
        "{} in {width}:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    Ok(())
}

/// The line that says how far there is a way back is under the moments that have it: each under its
/// own, or one under all that share it where they are in one row. Under another one it would say of
/// a moment what is not true of it.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/card.rs`.
#[test]
fn a_way_back_is_under_the_moments_that_have_it() -> Outcome {
    let mut seen = shows("move/proposed", WHOLE)?;
    let stages = cards()["move/proposed"].card.blocks.iter();
    let mut stages = stages.filter_map(|block| match &block.body {
        PlanBlockBody::Picture {
            painted: card::Painted::Stages { stages, .. },
            ..
        } => Some(stages),
        _ => None,
    });
    let stages = stages.next().ok_or("the move is drawn in stages")?;
    for (width, in_a_row) in [(1_440., true), (430., false)] {
        seen.desk.is_this_big(width, WHOLE)?;
        let drawing = format!("{PLAN}/block:picture/drawing");
        let says_of = |nth: usize| format!("{drawing}#says:stage:{nth}/says#0");
        for (nth, stage) in stages.iter().enumerate() {
            let says = seen.desk.bounds(&says_of(nth));
            let says = says.ok_or(format!("stage {nth} says something"))?;
            let covers = stage.way_back.as_ref().map(|way| way.covers as usize);
            let own = covers.map(|covers| if in_a_row { covers } else { 1 });
            let line = seen.desk.bounds(&format!("{drawing}#stage:{nth}/back"));
            let Some(covers) = own.filter(|covers| *covers > 0) else {
                assert_eq!(line, None, "stage {nth} in {width} has no line of its own");
                continue;
            };
            let line = line.ok_or(format!("stage {nth} in {width} has a line"))?;
            assert!(
                (line.left() - says.left()).abs() <= px(HAIR),
                "the line of stage {nth} in {width} starts under another one: {line:?}, {says:?}"
            );
            let last = seen.desk.bounds(&says_of(nth + covers - 1));
            let last = last.ok_or("the last one it covers")?;
            assert!(
                line.right() > last.left(),
                "the line of stage {nth} in {width} covers {covers}: {line:?}, {last:?}"
            );
        }
    }
    Ok(())
}

/// The choice of the card `of` that compares its options.
fn compares(of: &str) -> card::ChoiceView {
    let blocks = cards()[of].card.blocks.iter();
    let choices = blocks.filter_map(|block| match &block.body {
        PlanBlockBody::Choices { rows } => Some(rows),
        _ => None,
    });
    let mut compared = choices.flatten().filter(|it| !it.compared_on.is_empty());
    compared.next().expect("it compares its options").clone()
}

/// More than fit side by side stand one under another, where each has room for its words: the parts
/// of a design, what a goal is made of, and the options of a choice, each value then beside the
/// name of what it is about. The few of most plans stand side by side.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/check.rs`.
#[test]
fn what_does_not_fit_side_by_side_stands_one_under_another() -> Outcome {
    let mut seen = shows("fix/proposed", WHOLE)?;
    seen.desk.is_this_big(1_440., WHOLE)?;
    let few = compares("shop/proposed");
    let many = compares("shop/more-ways");
    let row_of = |choice: &card::ChoiceView| {
        let place = choice.place.part.to_string();
        format!("{PLAN}/block:choices/place:{place}#says:")
    };
    let options = |choice: &card::ChoiceView| (row_of(choice), "option:%#0", choice.options.len());
    let picture = |what: &'static str, many: usize| {
        (format!("{PLAN}/block:picture/drawing#says:"), what, many)
    };
    let all = [
        ("drawing/parts", picture("part:%/name#0", 0), true),
        ("drawing/parts-full", picture("part:%/name#0", 7), false),
        ("drawing/tree", picture("result:%/what#0", 0), true),
        ("drawing/tree-full", picture("result:%/what#0", 7), false),
        ("shop/proposed", options(&few), true),
        ("shop/more-ways", options(&many), false),
    ];
    for (name, (row, what, many), side_by_side) in all {
        seen.goes_on(|daemon| has(daemon, name))?;
        let at = |nth: usize| format!("{row}{}", what.replace('%', &nth.to_string()));
        let tops = (0..).map_while(|nth| seen.desk.bounds(&at(nth)));
        let tops: Vec<f32> = tops.map(|at| f32::from(at.left())).collect();
        assert!(tops.len() > 1, "{name} has several: `{}`", at(0));
        assert!(many == 0 || tops.len() == many, "{name} has {}", tops.len());
        let apart = tops.windows(2).all(|two| two[1] > two[0] + HAIR);
        let under = tops.windows(2).all(|two| (two[1] - two[0]).abs() <= HAIR);
        assert_eq!(
            (apart, under),
            (side_by_side, !side_by_side),
            "{name}: {tops:?}"
        );
    }
    // The last card on show is the one with many options.
    for at in 0..many.options.len() {
        for nth in 0..many.compared_on.len() {
            let value = format!("{}on:{nth}/{at}", row_of(&many));
            let name = seen.desk.bounds(&format!("{value}/name#0"));
            let name = name.ok_or(format!("`{value}` has the name of what it is about"))?;
            let value = seen.desk.bounds(&format!("{value}#0"));
            let value = value.ok_or("and a value")?;
            assert!((name.top() - value.top()).abs() <= px(HAIR), "in one line");
            assert!(name.right() < value.left(), "the name goes first");
        }
    }
    Ok(())
}

/// The names of moments that would touch take lines of their own, and none goes out at an end.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/check.rs`.
#[test]
fn the_names_of_moments_never_touch() -> Outcome {
    let mut long = card("drawing/lanes-full").card.clone();
    let card::Painted::Lanes { ticks, .. } = picture_of(&mut long) else {
        return Err("it is drawn in lanes".to_string());
    };
    for tick in ticks {
        tick.label = format!("{} in the morning", tick.label);
    }
    let mut seen = shows("drawing/lanes-full", WHOLE)?;
    seen.goes_on(|daemon| says(daemon, long))?;
    for width in [1_440., 430.] {
        seen.desk.is_this_big(width, WHOLE)?;
        assert_eq!(out_of_place(&mut seen), Vec::<String>::new(), "in {width}");
    }
    Ok(())
}

/// Where nobody can answer, the options offer nothing, so the ground of the one the plan takes ends
/// with what it says and not with an empty line under it.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/render/src/run_window.rs`.
#[test]
fn a_table_that_offers_nothing_ends_with_its_values() -> Outcome {
    let under_the_values = |mut seen: Seen| -> Outcome<f32> {
        let choice = compares("shop/proposed");
        let row = format!("{PLAN}/block:choices/place:{}", choice.place.part);
        let whole = seen.desk.bounds(&format!("row:{row}"));
        let last = choice.compared_on.len() - 1;
        let values = (0..choice.options.len()).filter_map(|at| {
            let value = seen.desk.bounds(&format!("{row}#says:on:{last}/{at}#0"))?;
            Some(f32::from(value.bottom()))
        });
        let ends = values.fold(0., f32::max);
        Ok(f32::from(whole.ok_or("the card has it")?.bottom()) - ends)
    };
    let offers = under_the_values(shows("shop/proposed", WHOLE)?)?;
    let alone = under_the_values(shows_at_work("shop/proposed", WHOLE)?)?;
    assert!(offers > 20., "a link has {offers} under the values");
    assert!(alone < 8., "with none there is {alone} under them");
    Ok(())
}

/// A map keeps a shape a person can look at whatever the daemon says of it: a long thin one is
/// drawn smaller and not longer than the window.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/telling/route.rs`.
#[test]
fn a_map_of_any_shape_stays_in_sight() -> Outcome {
    let mut seen = shows("drawing/route-full", WHOLE)?;
    for longer in [1, 8] {
        let mut long = card("drawing/route-full").card.clone();
        let card::Painted::Route(map) = picture_of(&mut long) else {
            return Err("it is drawn on a map".to_string());
        };
        map.high *= longer;
        let of = f32::from(map.high) / f32::from(map.wide);
        seen.goes_on(|daemon| says(daemon, long))?;
        let drawn = seen.desk.find(|at| at.role == "Image");
        let drawn = drawn.ok_or("the map is an image")?;
        let drawn = seen.desk.bounds(&drawn.id).ok_or("it shows")?.size;
        assert!(
            drawn.height <= px(640.),
            "{longer} times as high: {drawn:?}"
        );
        let shape = f32::from(drawn.height) / f32::from(drawn.width);
        assert!(
            (shape - of).abs() < of * 0.05,
            "it is not squeezed: {shape} for {of}"
        );
    }
    Ok(())
}

fn as_it_opens(_: &mut Seen) -> Outcome {
    Ok(())
}

/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/card.rs`.
#[test]
fn a_card_lies_well_in_a_wide_window() -> Outcome {
    lies_well(1_440., as_it_opens)
}

/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/card.rs`.
#[test]
fn a_card_lies_well_in_a_window_of_a_laptop() -> Outcome {
    lies_well(1_024., as_it_opens)
}

/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/card.rs`.
#[test]
fn a_card_lies_well_in_half_a_screen() -> Outcome {
    lies_well(760., as_it_opens)
}

/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/card.rs`.
#[test]
fn a_card_lies_well_in_the_smallest_window() -> Outcome {
    lies_well(SMALLEST.0, as_it_opens)
}

/// A split leaves the thread less than any window does.
///
/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/card.rs`.
#[test]
fn a_card_lies_well_in_a_split() -> Outcome {
    lies_well(430., as_it_opens)
}

/// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/card.rs`.
#[test]
fn a_card_lies_well_beside_a_step() -> Outcome {
    lies_well(1_440., |seen| {
        seen.desk.press("j")?;
        assert!(
            seen.desk.bounds("run-evidence").is_some(),
            "a step is beside it"
        );
        assert!(
            seen.desk.bounds("run-thread").is_some(),
            "and does not cover it"
        );
        Ok(())
    })
}
