//! What a session is shown is what the engine takes, and whoever gets it wrong is told where.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::collections::BTreeSet;

use schemars::{schema_for, JsonSchema};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use yunta_contract::planning::PLANNING;
use yunta_domain::document::{
    FindingsDocument, QuestionsDocument, RecommendationDocument, SpecDocument,
};
use yunta_domain::plan::check::faults;
use yunta_domain::plan::PlanDocument;
use yunta_domain::shape;

/// Where a plan holds the parts the guide shows. A list takes one more.
const PARTS: [&str; 12] = [
    "/picture/draw",
    "/outcomes/0/checked",
    "/how/parts",
    "/how/follow",
    "/steps/0/criteria/-",
    "/steps/0/undo",
    "/steps/0/ask_first",
    "/steps/0/wording",
    "/shapes/-",
    "/outside/-",
    "/money",
    "/date",
];

/// Every piece of code of the guide that is JSON.
fn examples() -> Vec<Value> {
    let code = PLANNING.split('`').skip(1).step_by(2);
    let json = code.filter(|code| code.starts_with('{'));
    json.map(|json| serde_json::from_str(json).unwrap_or_else(|why| panic!("{why}: {json}")))
        .collect()
}

/// A plan with `part` where `place` says, and the pointer to it.
fn with(part: &Value, place: &str) -> (Value, String) {
    let mut plan = json!(PlanDocument::example());
    plan["starts"] = json!("2027-01-04");
    plan["how"] = json!({ "text": "It takes the smaller of two waits." });
    plan["shapes"] = json!([]);
    plan["outside"] = json!([]);
    // A step with no way back asks before it.
    plan["steps"][0]["ask_first"] = json!({ "what": "Let go of it" });
    let (holder, name) = place.rsplit_once('/').unwrap();
    let at = match plan.pointer_mut(holder).unwrap() {
        Value::Array(items) => {
            items.push(part.clone());
            format!("{holder}/{}", items.len() - 1)
        }
        fields => {
            fields[name] = part.clone();
            place.to_owned()
        }
    };
    (plan, at)
}

/// The plans that read with `example` in one of their places.
fn placed(example: &Value) -> Vec<(Value, String)> {
    let plans = PARTS.iter().map(|place| with(example, place));
    let plans: Vec<_> = plans
        .filter(|(plan, _)| shape::read::<PlanDocument>(plan).is_ok())
        .collect();
    assert!(!plans.is_empty(), "no part of a plan reads as {example}");
    plans
}

#[test]
fn every_example_of_the_guide_is_a_part_of_a_plan_the_engine_takes() {
    for example in examples() {
        for (plan, _) in placed(&example) {
            let plan = shape::read::<PlanDocument>(&plan).unwrap();
            assert_eq!(faults(&plan), [], "{example}");
        }
    }
}

/// The names under `schema` that its author has to get right: each field, and each word a field
/// takes.
fn names(schema: &Value, found: &mut BTreeSet<String>) {
    match schema {
        Value::Object(rules) => {
            if let Some(Value::Object(properties)) = rules.get("properties") {
                found.extend(properties.keys().cloned());
            }
            let words = rules.get("enum").and_then(Value::as_array);
            let words = words.into_iter().flatten().chain(rules.get("const"));
            found.extend(words.filter_map(Value::as_str).map(str::to_owned));
            rules.values().for_each(|value| names(value, found));
        }
        Value::Array(values) => values.iter().for_each(|value| names(value, found)),
        _ => {}
    }
}

#[test]
fn whoever_writes_a_plan_is_told_every_field_it_can_have() {
    let mut needed = BTreeSet::new();
    names(&schema_for!(PlanDocument).into(), &mut needed);
    let shape = json!(PlanDocument::example()).to_string();
    let told = |name: &String| {
        let (written, code) = (format!("\"{name}\""), format!("`{name}`"));
        let guide = PLANNING.contains(&written) || PLANNING.contains(&code);
        guide || shape.contains(&written)
    };
    let untold: Vec<_> = needed.into_iter().filter(|name| !told(name)).collect();
    assert_eq!(untold, [""; 0]);
}

/// The pointer of everything there is in `value`, which is at `at`, and its own first.
fn places(value: &Value, at: &str) -> Vec<String> {
    let mut all = vec![at.to_owned()];
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                all.extend(places(value, &format!("{at}/{name}")));
            }
        }
        Value::Array(items) => {
            for (place, item) in items.iter().enumerate() {
                all.extend(places(item, &format!("{at}/{place}")));
            }
        }
        _ => {}
    }
    all
}

/// `document` with a mistake at `at`, once for each kind of mistake somebody makes: something else
/// is there, nothing is, or there is one field more.
fn mistakes(document: &Value, at: &str) -> Vec<Value> {
    let others = [
        json!(null),
        json!(true),
        json!(-7.5),
        json!("?! ?!"),
        json!([]),
        json!({}),
    ];
    let others = others.into_iter().map(|other| {
        let mut document = document.clone();
        *document.pointer_mut(at).unwrap() = other;
        document
    });
    let mut all: Vec<Value> = others.collect();
    let (mut without, mut with) = (document.clone(), document.clone());
    if let Some((holder, name)) = at.rsplit_once('/') {
        if let Value::Object(fields) = without.pointer_mut(holder).unwrap() {
            fields.remove(name);
            all.push(without);
        }
    }
    if let Value::Object(fields) = with.pointer_mut(at).unwrap() {
        fields.insert("unheard_of".to_owned(), json!(1));
        all.push(with);
    }
    all
}

/// Makes every mistake there is under `part` of `document`. One its type refuses is told where it
/// is, and of the others nothing is said.
fn is_told_where<T: DeserializeOwned + JsonSchema>(document: &Value, part: &str) {
    for at in places(document.pointer(part).unwrap(), part) {
        for mut wrong in mistakes(document, &at) {
            let is_taken = T::deserialize(&wrong).is_ok();
            // An empty list reads as an object that needs none of its fields.
            if is_taken && wrong.pointer(&at) == Some(&json!([])) {
                continue;
            }
            // What a type takes is not looked at, so there is always one more mistake.
            if let Value::Object(fields) = &mut wrong {
                fields.insert("one_more".to_owned(), json!(1));
            }
            let told = shape::read::<T>(&wrong).err().unwrap().into_iter();
            let told = told.flat_map(|misfit| misfit.at);
            let told: Vec<String> = told.filter(|told| told != "/one_more").collect();
            assert_eq!(told.is_empty(), is_taken, "{at}: {told:?}\n{wrong}");
            // Without the field that tells its form, it is the whole object that does not fit.
            let holder = at.rsplit_once('/').map_or("", |(holder, _)| holder);
            let under = format!("{holder}/");
            let is_there = |told: &String| told == holder || told.starts_with(&under);
            assert!(told.iter().all(is_there), "{at}: {told:?}\n{wrong}");
        }
    }
}

/// Reached by: `crates/domain/src/shape.rs`, and every type a document is made of.
#[test]
fn a_mistake_in_any_place_of_a_document_is_told_where_it_is() {
    is_told_where::<PlanDocument>(&json!(PlanDocument::example()), "");
    for example in examples() {
        for (plan, at) in placed(&example) {
            is_told_where::<PlanDocument>(&plan, &at);
        }
    }
    is_told_where::<SpecDocument>(&json!(SpecDocument::example()), "");
    is_told_where::<QuestionsDocument>(&json!(QuestionsDocument::example()), "");
    is_told_where::<RecommendationDocument>(&json!(RecommendationDocument::example()), "");
    let mut findings = json!(FindingsDocument::example());
    is_told_where::<FindingsDocument>(&findings, "");
    let location = "/findings/0/location";
    *findings.pointer_mut(location).unwrap() = json!({
        "kind": "document",
        "read": "plan",
        "part": { "kind": "change", "step": "cap-wait", "path": "src/retry.rs" },
        "passage": { "start": 1, "end": 2 },
    });
    is_told_where::<FindingsDocument>(&findings, location);
}
