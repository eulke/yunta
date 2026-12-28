//! What an agent reads before it writes a plan, after the shape of the document.
//!
//! The shape says which parts a plan has, and `rules` which plans come back. This is prose, in
//! `planning.md`: what each part does for the person who answers, and which drawing tells what
//! they would ask. Its examples are ones the engine takes.

/// How to write a plan.
pub const PLANNING: &str = include_str!("planning.md");

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde::de::DeserializeOwned;
    use serde_json::Value;
    use yunta_domain::document::TaskCriterion;
    use yunta_domain::plan::check::faults;
    use yunta_domain::plan::picture::Drawing;
    use yunta_domain::plan::{
        AskFirst, Budget, Checked, Follow, How, HowParts, KeyDate, Outside, Picture, PlanDocument,
        PlanShape, Undo, Wording,
    };

    use super::PLANNING;

    /// Every piece of code of the guide that is JSON.
    fn examples() -> Vec<Value> {
        let code = PLANNING.split('`').skip(1).step_by(2);
        let json = code.filter(|code| code.starts_with('{'));
        json.map(|json| serde_json::from_str(json).unwrap_or_else(|why| panic!("{why}: {json}")))
            .collect()
    }

    /// The example of the guide's shape with `part` put where it goes, when it reads as `T`.
    fn with<T: DeserializeOwned>(
        example: &Value,
        put: impl Fn(&mut PlanDocument, T),
    ) -> Option<PlanDocument> {
        let part = serde_json::from_value(example.clone()).ok()?;
        let mut plan = PlanDocument::example();
        plan.starts = Some("2027-01-04".parse().unwrap());
        put(&mut plan, part);
        Some(plan)
    }

    /// `example` in a plan, in every place that takes one of its shape.
    fn placed(example: &Value) -> Vec<PlanDocument> {
        let how = |plan: &mut PlanDocument, change: &dyn Fn(&mut How)| {
            change(plan.how.get_or_insert_default());
        };
        [
            with(example, |plan, draw: Drawing| {
                plan.picture = Some(Picture {
                    title: "What changes".to_owned(),
                    note: None,
                    draw,
                });
            }),
            with(example, |plan, checked: Checked| {
                plan.outcomes[0].checked = checked;
            }),
            with(example, |plan, parts: HowParts| {
                how(plan, &|how| how.parts = Some(parts.clone()));
            }),
            with(example, |plan, follow: Follow| {
                how(plan, &|how| how.follow = Some(follow.clone()));
            }),
            with(example, |plan, criterion: TaskCriterion| {
                plan.steps[0].criteria.push(criterion);
            }),
            with(example, |plan, undo: Undo| {
                plan.steps[0].undo = undo;
                plan.steps[0].ask_first = Some(AskFirst {
                    what: "Let go of it".to_owned(),
                    when: None,
                    wait: None,
                    on: None,
                });
            }),
            with(example, |plan, ask: AskFirst| {
                plan.steps[0].ask_first = Some(ask);
            }),
            with(example, |plan, wording: Wording| {
                plan.steps[0].wording = Some(wording);
            }),
            with(example, |plan, shape: PlanShape| plan.shapes.push(shape)),
            with(example, |plan, outside: Outside| plan.outside.push(outside)),
            with(example, |plan, money: Budget| plan.money = Some(money)),
            with(example, |plan, date: KeyDate| plan.date = Some(date)),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    #[test]
    fn every_example_is_a_part_of_a_plan_the_engine_takes() {
        for example in examples() {
            let plans = placed(&example);
            assert!(!plans.is_empty(), "no part of a plan reads as {example}");
            for plan in plans {
                assert_eq!(faults(&plan), [], "{example}");
            }
        }
    }

    /// The names under `schema` that its author has to get right: each field, and each word a
    /// field takes.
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
        names(&schemars::schema_for!(PlanDocument).into(), &mut needed);
        let shape = serde_json::to_string(&PlanDocument::example()).unwrap();
        let told = |name: &String| {
            let (written, code) = (format!("\"{name}\""), format!("`{name}`"));
            let guide = PLANNING.contains(&written) || PLANNING.contains(&code);
            guide || shape.contains(&written)
        };
        let untold: Vec<_> = needed.into_iter().filter(|name| !told(name)).collect();
        assert_eq!(untold, [""; 0]);
    }
}
