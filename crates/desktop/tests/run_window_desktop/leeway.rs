//! How far a run goes by itself, picked where its plan is approved: with the keys alone, with the
//! mouse, and in each width a person gives the window.

use crate::desk::{Outcome, Painted, SHORT, TALL};
use crate::window::{Seen, SMALLEST};

/// The words of the line, which open the ways.
const OPENS: &str = "run-leeway-opens";
const GO_ON: &str = "run-way-go_on";
const SOME: &str = "run-way-ask_in_some_cases";
const ASK: &str = "run-way-ask";
const NEVER: &str = "run-way-never";

/// A run that asks for the yes of a plan, under an organization that picked one of the ways.
const WITH_A_FLOOR: &str = "plan_gate_with_a_floor";
const THE_FLOOR: &str =
    "Your organization picked “Ask first in some cases”. Here you can only be stricter.";

/// What rounding to whole pixels moves.
const HAIR: f32 = 1.;

impl Seen {
    fn is_open(&mut self) -> bool {
        self.desk.find_id(OPENS).is_some_and(|words| words.open)
    }

    fn focused_on(&mut self) -> String {
        self.desk.focused().map(|at| at.id).unwrap_or_default()
    }

    fn picked(&mut self) -> Vec<String> {
        let painted = self.desk.painted().into_iter();
        let ways = painted.filter(|at| at.role == "RadioButton" && at.on);
        ways.map(|at| at.id).collect()
    }

    /// The bottom and the top of `id` stay between the ones of `holds`.
    fn shows_whole(&mut self, id: &str, holds: &str) -> Outcome {
        let mut at = |id: &str| {
            let bounds = self.desk.bounds(id);
            bounds.ok_or_else(|| format!("`{id}` is not painted"))
        };
        let (here, all) = (at(id)?, at(holds)?);
        let top = f32::from(all.top() - here.top());
        let bottom = f32::from(here.bottom() - all.bottom());
        if top > HAIR || bottom > HAIR {
            return Err(format!("`{id}` is cut in `{holds}`: {here:?} in {all:?}"));
        }
        Ok(())
    }
}

/// The words are a stop like the others of the box. The arrows go through the ways and pick none,
/// Enter and the space bar pick the one they are on and leave them open, and Escape closes them
/// with the person on the words.
///
/// Reached by: `crates/desktop/src/views/ways.rs`, `crates/render/src/run_window.rs`
#[test]
fn the_keys_open_the_ways_go_through_them_and_pick_one() -> Outcome {
    let mut seen = Seen::at("plan_gate", SHORT)?;
    seen.desk.tabs_to(OPENS)?;
    seen.desk.press("enter")?;
    assert!(seen.is_open());
    assert_eq!(seen.focused_on(), OPENS);
    seen.desk.press("tab")?;
    assert_eq!(
        seen.focused_on(),
        GO_ON,
        "they are one stop, on what is picked"
    );
    for (key, on) in [
        ("down", ASK),
        ("right", NEVER),
        ("down", GO_ON),
        ("up", NEVER),
        ("left", ASK),
        ("home", GO_ON),
        ("end", NEVER),
    ] {
        seen.desk.press(key)?;
        assert_eq!(seen.focused_on(), on, "{key}");
        assert_eq!(seen.picked(), [GO_ON], "an arrow picks nothing");
    }
    for (key, on) in [("enter", NEVER), ("up space", ASK)] {
        seen.desk.press(key)?;
        assert_eq!(seen.picked(), [on]);
        assert_eq!(seen.focused_on(), on);
        assert!(seen.is_open(), "a key leaves them open");
    }
    seen.desk.press("escape")?;
    assert!(!seen.is_open());
    assert_eq!(seen.focused_on(), OPENS);
    let line = seen.desk.label("run-leeway");
    assert!(
        line.starts_with("It asks you before it goes outside the plan"),
        "{line}"
    );
    assert!(seen.sent().is_empty());
    Ok(())
}

/// A way that nobody can pick is reached with the keys and says why, on screen and to who does not
/// see it, and no key picks it.
///
/// Reached by: `crates/desktop/src/views/ways.rs`
#[test]
fn a_way_nobody_can_pick_is_reached_and_says_why() -> Outcome {
    let mut seen = Seen::at(WITH_A_FLOOR, SHORT)?;
    seen.desk.tabs_to(OPENS)?;
    let without = seen.desk.bounds(OPENS).expect("the words show");
    seen.desk.press("space tab")?;
    let group = seen.desk.at("run-ways")?;
    assert_eq!(
        (group.role.as_str(), group.label.as_str()),
        ("RadioGroup", "Only for this plan")
    );
    assert_eq!(seen.focused_on(), SOME);
    let tall = |seen: &mut Seen| {
        let way = seen.desk.bounds(GO_ON).expect("it shows");
        f32::from(way.size.height)
    };
    let was = tall(&mut seen);
    seen.desk.press("up")?;
    assert_eq!(seen.focused_on(), GO_ON);
    assert!(tall(&mut seen) > was, "whoever is on it reads why");
    let heard = seen.desk.at(GO_ON)?;
    assert_eq!(heard.role, "RadioButton");
    assert_eq!(heard.label, "Go on and say so");
    assert_eq!(heard.description.lines().last(), Some(THE_FLOOR));
    seen.desk.press("enter space")?;
    assert_eq!(seen.picked(), [SOME]);
    assert!(seen.is_open());
    seen.desk.press("escape")?;
    let now = seen.desk.bounds(OPENS).expect("the words show");
    assert_eq!(now, without, "the words are where they were");
    Ok(())
}

/// A pick with the mouse closes the ways and leaves the person on the words, which say it. One that
/// nobody can pick leaves them open.
#[test]
fn a_pick_with_the_mouse_closes_the_ways() -> Outcome {
    let mut seen = Seen::at(WITH_A_FLOOR, TALL)?;
    seen.desk.click(OPENS)?;
    assert!(seen.is_open());
    seen.desk.click(GO_ON)?;
    assert!(seen.is_open());
    assert_eq!(seen.picked(), [SOME]);
    seen.desk.click(NEVER)?;
    assert!(!seen.is_open());
    assert_eq!(seen.focused_on(), OPENS);
    let line = seen.desk.label("run-leeway");
    assert!(line.contains("inside the plan"), "{line}");
    assert!(line.ends_with("Only for this plan."), "{line}");
    seen.desk.press("enter")?;
    assert_eq!(seen.picked(), [NEVER]);
    Ok(())
}

/// One press of Escape closes the ways and nothing else: the evidence beside them stays for the
/// next one, and so does what a person is writing.
///
/// Reached by: `crates/desktop/src/views/run_window/keys.rs`
#[test]
fn escape_closes_the_ways_and_nothing_else_with_them() -> Outcome {
    let mut seen = Seen::at("plan_gate", SHORT)?;
    seen.desk.press("j")?;
    seen.desk.write("run-text", "Not yet")?;
    for closes_from in [OPENS, "run-text"] {
        seen.desk.click(OPENS)?;
        if closes_from != OPENS {
            seen.desk.click(closes_from)?;
        }
        assert!(seen.is_open());
        seen.desk.press("escape")?;
        assert!(!seen.is_open(), "from {closes_from}");
        assert!(seen.desk.shows("run-evidence"), "from {closes_from}");
        let text = seen.text();
        assert_eq!(text.value, "Not yet");
        assert_eq!(
            text.focused,
            closes_from != OPENS,
            "they stay where they were"
        );
    }
    seen.desk.press("escape")?;
    assert!(!seen.desk.shows("run-evidence"), "the next one closes it");
    Ok(())
}

/// The ways open under the line and the answers stay where they were, in every width. What the
/// person is on shows whole, in the part of the box that scrolls.
///
/// Reached by: `crates/desktop/src/views/run_window/writing.rs`, `crates/desktop/src/views/ways.rs`
#[test]
fn the_answers_stay_in_sight_while_the_ways_are_open() -> Outcome {
    for (width, height) in [(1440., 900.), (1024., 768.), (760., 600.), SMALLEST] {
        let mut seen = Seen::at(WITH_A_FLOOR, SHORT)?;
        seen.desk.is_this_big(width, height)?;
        let answers: Vec<Painted> = {
            let painted = seen.desk.painted().into_iter();
            painted
                .filter(|at| at.id.starts_with("run-option-"))
                .collect()
        };
        assert!(!answers.is_empty(), "the box has its answers");
        let places = |seen: &mut Seen| -> Vec<_> {
            let of = |at: &Painted| seen.desk.bounds(&at.id).expect("an answer shows");
            answers.iter().map(of).collect()
        };
        let were = places(&mut seen);
        seen.desk.tabs_to(OPENS)?;
        seen.desk.press("enter tab home")?;
        assert_eq!(places(&mut seen), were, "at {width}");
        for id in [GO_ON, SOME, ASK, NEVER] {
            assert_eq!(seen.focused_on(), id, "at {width}");
            seen.shows_whole(id, "run-above")
                .map_err(|why| format!("at {width}: {why}"))?;
            seen.desk.press("down")?;
        }
        seen.desk.press("escape")?;
        seen.shows_whole(OPENS, "run-above")
            .map_err(|why| format!("at {width}: {why}"))?;
        assert_eq!(places(&mut seen), were, "at {width}");
    }
    Ok(())
}
