//! Plans made at random, whatever they are about, and how many agents build one.

use std::num::NonZeroUsize;

use jiff::civil::{date, Date};
use proptest::prelude::*;
use yunta_domain::document::TaskCriterion;
use yunta_domain::id::{DurationSpec, TaskId};
use yunta_domain::plan::check::faults;
use yunta_domain::plan::{
    Amount, AskFirst, Checked, KeyDate, Outcome, PlanDocument, PlanStep, PlannedChange, Undo,
};

const MINUTE: u64 = 60;
/// The most steps a plan made here has: enough for every way two of them can wait for each other.
pub const STEPS: usize = 7;

fn id(at: usize) -> TaskId {
    TaskId::parse(format!("step-{}", at + 1)).unwrap()
}

/// What makes one step, as numbers that any plan can read its own way.
type Seed = (u64, u8, u8, u8, u8, u16);

fn seeds() -> impl Strategy<Value = Vec<Seed>> {
    let seed = (
        1..600_u64,
        any::<u8>(),
        any::<u8>(),
        any::<u8>(),
        any::<u8>(),
        any::<u16>(),
    );
    prop::collection::vec(seed, 1..=STEPS)
}

/// A step that waits for some of the ones before it, and may ask, cost or have no way back.
fn step(at: usize, seed: Seed, dated: bool) -> PlanStep {
    let (length, waits, undo, asks, who, day) = seed;
    let depends_on = (0..at).filter(|before| waits >> before & 1 == 1).map(id);
    let somebody = who % 5 == 0;
    let starts = first_day();
    let day = starts
        .checked_add(jiff::Span::new().days(i64::from(day % 40)))
        .unwrap();
    let ask_first = (asks % 3 == 0 || undo % 7 == 0).then(|| AskFirst {
        what: "Let go of it".to_owned(),
        when: (asks % 2 == 0).then(|| "after some time with no difference".to_owned()),
        wait: (asks % 5 == 0).then_some(DurationSpec(length * MINUTE * 3)),
        on: (dated && asks % 4 == 0).then_some(day),
    });
    let path = format!("src/part_{}.rs", at % 3);
    let unit = if dated || length % 11 == 0 {
        24 * 60
    } else {
        1
    };
    PlanStep {
        id: id(at),
        title: format!("Do part {}", at + 1),
        does: "It does one part.".to_owned(),
        takes: DurationSpec(length % 30 * MINUTE * unit + MINUTE),
        depends_on: depends_on.collect(),
        scope: if somebody {
            Vec::new()
        } else {
            vec![path.clone()]
        },
        criteria: if somebody {
            Vec::new()
        } else {
            vec![TaskCriterion::Cmd {
                cmd: "cargo test part".to_owned(),
                proves: "The part is there".to_owned(),
                proof: vec!["tests/part.rs".to_owned()],
                guard: who % 4 == 1,
                environment: None,
            }]
        },
        changes: if somebody || who % 3 == 0 {
            Vec::new()
        } else {
            vec![PlannedChange {
                at: path,
                what: "The part".to_owned(),
                code: None,
            }]
        },
        not_before: (dated && who % 6 == 0).then_some(day),
        who: somebody.then(|| "The notary".to_owned()),
        leaves: somebody.then(|| "The deed, signed".to_owned()),
        phase: (at > 0).then(|| if at < 3 { "Prepare" } else { "Switch" }.to_owned()),
        ask_first,
        undo: match undo % 7 {
            0 => Undo::Never("The old one is gone".to_owned()),
            1 => Undo::Costs("the hotel keeps $558".to_owned()),
            _ => Undo::Free,
        },
        ..PlanStep::example()
    }
}

fn first_day() -> Date {
    date(2027, 1, 4)
}

/// Any plan the engine takes, of minutes, of days or of dates.
pub fn plans() -> impl Strategy<Value = PlanDocument> {
    let whole = (any::<bool>(), any::<bool>(), 0..60_i64, any::<bool>());
    (seeds(), whole).prop_filter_map("it has a fault", |(seeds, whole)| {
        let (dated, about_a_day, day, said) = whole;
        let steps = seeds.into_iter().enumerate();
        let steps: Vec<PlanStep> = steps.map(|(at, seed)| step(at, seed, dated)).collect();
        let outcomes = steps.iter().map(|step| Outcome {
            what: format!("What {} brings", step.id),
            today: None,
            after: "there".to_owned(),
            checked: Checked::By {
                step: step.id.clone(),
                how: None,
            },
            worse: false,
        });
        let on = first_day()
            .checked_add(jiff::Span::new().days(day))
            .unwrap();
        let example = PlanDocument::example();
        let plan = PlanDocument {
            outcomes: outcomes.collect(),
            steps,
            starts: dated.then(first_day),
            date: (dated && about_a_day).then(|| KeyDate {
                name: "Opens".to_owned(),
                on,
                until: None,
            }),
            picture: None,
            look_first: Vec::new(),
            choices: Vec::new(),
            risks: Vec::new(),
            work_cost: said.then_some(Amount::from_hundredths(140)),
            ..example
        };
        faults(&plan).is_empty().then_some(plan)
    })
}

pub fn agents() -> impl Strategy<Value = Option<NonZeroUsize>> {
    (0..5_usize).prop_map(NonZeroUsize::new)
}
