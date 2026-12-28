//! Plans for tests: the seven about seven kinds of work that every surface shows, and the least a
//! plan can say with no fault, for a test that is about something else.
//!
//! A test about one or two fields writes those and takes the rest from here: [`plan`] and [`step`]
//! with `..` for a Rust value, [`filled`] for the JSON an agent submits. A field every plan has to
//! say is then added in this file and not in each test.

// Only tests call this module, and one that names no plan or no step has to stop there.
#![allow(clippy::panic)]

use serde_json::{Map, Value};
use yunta_domain::document::TaskCriterion;
use yunta_domain::id::{DurationSpec, TaskId};
use yunta_domain::plan::{
    LeftOut, Limits, PlanDocument, PlanShape, PlanSources, PlanStep, PlannedChange, Risk, Undo, Why,
};

/// The plans as an agent wrote them, by name. `fix-round-2` is the one `fix` became after a note.
const WRITTEN: [(&str, &str); 8] = [
    ("word", include_str!("../data/plans/word.json")),
    ("fix", include_str!("../data/plans/fix.json")),
    (
        "fix-round-2",
        include_str!("../data/plans/fix-round-2.json"),
    ),
    ("move", include_str!("../data/plans/move.json")),
    ("page", include_str!("../data/plans/page.json")),
    ("study", include_str!("../data/plans/study.json")),
    ("shop", include_str!("../data/plans/shop.json")),
    ("trip", include_str!("../data/plans/trip.json")),
];

/// Every recorded plan with its name.
///
/// # Panics
///
/// When a recorded plan does not read as a [`PlanDocument`].
#[must_use]
pub fn all() -> Vec<(&'static str, PlanDocument)> {
    WRITTEN
        .map(|(name, json)| (name, read(name, json)))
        .to_vec()
}

/// The recorded plan called `name`.
///
/// # Panics
///
/// When there is no such plan, or it does not read as a [`PlanDocument`].
#[must_use]
pub fn named(name: &str) -> PlanDocument {
    let written = WRITTEN.iter().find(|(known, _)| *known == name);
    let (name, json) = written.unwrap_or_else(|| panic!("no recorded plan is called `{name}`"));
    read(name, json)
}

fn read(name: &str, json: &str) -> PlanDocument {
    serde_json::from_str(json)
        .unwrap_or_else(|why| panic!("the plan `{name}` does not read: {why}"))
}

/// A plan that makes `claim` true with `steps` and says no more than every plan has to.
#[must_use]
pub fn plan(claim: &str, steps: Vec<PlanStep>) -> PlanDocument {
    PlanDocument {
        claim: claim.to_owned(),
        why: Why {
            reason: "Somebody asked for it".to_owned(),
            from: vec!["The request".to_owned()],
        },
        picture: None,
        look_first: Vec::new(),
        outcomes: Vec::new(),
        how: None,
        steps,
        starts: None,
        date: None,
        money: None,
        work_cost: None,
        way_back: None,
        meanwhile: None,
        outside: Vec::new(),
        shapes: Vec::new(),
        choices: Vec::new(),
        risks: Vec::new(),
        limits: leaving_out(&[]),
        sources: PlanSources {
            read: vec!["The request".to_owned()],
            missed: Vec::new(),
        },
    }
}

/// A step with a name and nothing else of its own. It has no criterion, which a plan somebody
/// builds asks for.
///
/// # Panics
///
/// When `id` is not a valid name for a step.
#[must_use]
pub fn step(id: &str, title: &str) -> PlanStep {
    /// Five minutes, in seconds: long enough to be a step and short enough to be read at a glance.
    const TAKES: u64 = 300;
    PlanStep {
        id: TaskId::parse(id).unwrap_or_else(|why| panic!("`{id}` names no step: {why}")),
        title: title.to_owned(),
        does: title.to_owned(),
        takes: DurationSpec(TAKES),
        scope: Vec::new(),
        criteria: Vec::new(),
        changes: Vec::new(),
        uses: Vec::new(),
        depends_on: Vec::new(),
        invariants: Vec::new(),
        notes: None,
        unproven: None,
        not_before: None,
        who: None,
        leaves: None,
        wording: None,
        phase: None,
        ask_first: None,
        undo: Undo::Free,
    }
}

/// The plan of one step on a parser that [`SpecDocument::example`] proves: the step owns a shape and
/// has a criterion with its proof in a file of the plan.
///
/// [`SpecDocument::example`]: yunta_domain::document::SpecDocument::example
#[must_use]
pub fn parser() -> PlanDocument {
    let owner = TaskId::example();
    let empty = PlanStep {
        scope: vec!["src/parse.rs".to_owned(), "tests/parse.rs".to_owned()],
        criteria: vec![TaskCriterion::Cmd {
            cmd: "cargo test empty_slice".to_owned(),
            proves: "Empty input returns ParseError::Empty".to_owned(),
            proof: vec!["tests/parse.rs".to_owned()],
            guard: false,
            environment: None,
        }],
        changes: vec![PlannedChange {
            at: "src/parse.rs".to_owned(),
            what: "Return Err(ParseError::Empty) when input is empty".to_owned(),
            code: None,
        }],
        ..step(owner.as_str(), "Handle empty slice cleanly")
    };
    PlanDocument {
        shapes: vec![PlanShape {
            name: "ParseError".to_owned(),
            owner,
            file: "src/parse.rs".to_owned(),
            code: Some("pub enum ParseError { Empty }".to_owned()),
        }],
        risks: vec![risk(
            "Existing callers expecting default may need updating.",
        )],
        limits: leaving_out(&["Streaming parser support."]),
        ..plan("Fix off-by-one bug in parser", vec![empty])
    }
}

/// A risk with how it shows and what is done then.
#[must_use]
pub fn risk(what: &str) -> Risk {
    Risk {
        what: what.to_owned(),
        shows: "A test fails".to_owned(),
        then: "Somebody mends it".to_owned(),
        steps: Vec::new(),
    }
}

/// The limits of a plan that leaves `left_out` out.
#[must_use]
pub fn leaving_out(left_out: &[&str]) -> Limits {
    let left_out = left_out.iter().map(|what| LeftOut {
        what: (*what).to_owned(),
        why: "Nobody asked for it".to_owned(),
        unprotected: false,
    });
    Limits {
        same: vec!["Everything the steps do not name".to_owned()],
        left_out: left_out.collect(),
        unchecked: Vec::new(),
    }
}

/// The JSON of a plan that has the fields of `written`, and of [`plan`] and [`step`] the ones it
/// leaves out. A step `does` what its title says.
///
/// # Panics
///
/// When `written` is not an object, or one of its steps has no `id`.
#[must_use]
pub fn filled(written: Value) -> Value {
    let mut filled = object(plan("A change somebody asked for", Vec::new()));
    let Value::Object(mut written) = written else {
        panic!("a plan is an object: {written}")
    };
    if let Some(Value::Array(steps)) = written.get_mut("steps") {
        for written in steps {
            let id = written["id"].as_str().unwrap_or_default();
            let title = written["title"].as_str().unwrap_or(id);
            let mut filled = object(step(id, title));
            if let Value::Object(own) = written.take() {
                filled.extend(own);
            }
            *written = Value::Object(filled);
        }
    }
    filled.extend(written);
    Value::Object(filled)
}

fn object(of: impl serde::Serialize) -> Map<String, Value> {
    match serde_json::to_value(of) {
        Ok(Value::Object(fields)) => fields,
        other => panic!("a plan and its steps are objects: {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use yunta_domain::plan::check::faults;

    #[test]
    fn a_test_says_only_what_it_is_about() {
        let written = filled(json!({
            "claim": "The wait is capped",
            "steps": [{ "id": "cap", "leaves": "A shorter wait" }],
        }));
        let read: PlanDocument = serde_json::from_value(written).unwrap();
        let step = PlanStep {
            leaves: Some("A shorter wait".to_owned()),
            ..step("cap", "cap")
        };
        assert_eq!(read, plan("The wait is capped", vec![step]));
        assert_eq!(faults(&read), []);
    }

    #[test]
    fn every_recorded_plan_has_its_name() {
        let names: Vec<_> = all().into_iter().map(|(name, _)| name).collect();
        assert_eq!(names.len(), 8);
        for (name, plan) in all() {
            assert_eq!(named(name), plan);
            assert_eq!(faults(&plan), [], "{name}");
        }
    }
}
