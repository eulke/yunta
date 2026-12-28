//! What holds of every plan, whatever it is about and however its run goes: plans and runs made at
//! random, held to what a person counts on when they read a card.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::num::NonZeroUsize;

use jiff::civil::{date, Date};
use proptest::prelude::*;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use yunta_domain::document::TaskCriterion;
use yunta_domain::id::{DurationSpec, TaskId};
use yunta_domain::outline::TaskProof;
use yunta_domain::plan::card::{
    Anchor, LaneBar, LaneMark, Painted, PlanBlockBody, PlanCard, PlanPanes, PlanStepState,
    PlanTarget, RouteMap, Share, StepRow,
};
use yunta_domain::plan::check::faults;
use yunta_domain::plan::forecast::{Built, Forecast, Said, WorkCost};
use yunta_domain::plan::schedule::{moment, Began, Crew, Lived, Schedule, Slot, Stretch};
use yunta_domain::plan::telling::{
    Ahead, Approval, Around, Asks, Before, Did, LeftOutBy, Progress, Review, Stands, StepProgress,
    Telling, TestChange, Unplanned, Worked,
};
use yunta_domain::plan::{
    Amount, AskFirst, Checked, KeyDate, Outcome, PlanDocument, PlanStep, PlannedChange, Undo,
};

const MINUTE: u64 = 60;
/// The most steps a plan made here has: enough for every way two of them can wait for each other.
const STEPS: usize = 7;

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
fn plans() -> impl Strategy<Value = PlanDocument> {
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

/// A run that built part of `plan`, with `agents` at once: the ones that began, each for as long
/// as `ends` says, and the first of the others asked about, failed or left out.
fn progress(
    plan: &PlanDocument,
    agents: Option<NonZeroUsize>,
    dice: &[u16],
    over: bool,
) -> Progress {
    let crew = Crew {
        at_once: agents,
        ..Crew::AS_SAID
    };
    let planned = Schedule::at(plan, crew, &Lived::default()).unwrap();
    let now = planned.end * u64::from(dice[0]) / u64::from(u16::MAX);
    let mut steps = BTreeMap::new();
    let mut left_out = BTreeMap::new();
    let mut late = BTreeSet::new();
    for (slot, dice) in planned.steps.iter().zip(dice.iter().cycle().skip(1)) {
        let waits_for_a_late_one = plan
            .waits_for(plan.step(&slot.step).unwrap())
            .into_iter()
            .any(|before| late.contains(before));
        if slot.from > now || waits_for_a_late_one || left_out.contains_key(&slot.step) {
            late.insert(slot.step.clone());
            if dice % 5 == 0 && slot.from > now {
                let by = LeftOutBy {
                    who: "You".to_owned(),
                    words: (dice % 2 == 0).then(|| "Keep it until June.".to_owned()),
                };
                left_out.insert(slot.step.clone(), by);
            }
            continue;
        }
        let ended = (slot.to <= now && dice % 6 != 0).then_some(slot.to);
        if ended.is_none() {
            late.insert(slot.step.clone());
        }
        let half = slot.from + (slot.to.min(now) - slot.from) / 2;
        let tried = (dice % 4 == 0 && half > slot.from).then_some(Stretch {
            from: slot.from,
            to: half,
        });
        let at = tried.map_or(slot.from, |tried| tried.to);
        let test = TestChange {
            expected: Some("the old wait".to_owned()),
            expects: Some("the new one".to_owned()),
            review: Review::NotYet,
        };
        let also = Unplanned {
            path: "tests/there.rs".to_owned(),
            did: Did::Changed((dice % 3 == 0).then_some(test)),
            answered_by: (dice % 7 == 0).then(|| "you".to_owned()),
            why: (dice % 2 == 0).then(|| "It checked the old wait.".to_owned()),
        };
        let state = match (ended, dice % 3) {
            (Some(_), _) => PlanStepState::Done,
            (None, 0) => PlanStepState::NeedsYou,
            (None, _) => PlanStepState::Working,
        };
        steps.insert(
            slot.step.clone(),
            StepProgress {
                state,
                worked: Worked::At(Began {
                    failed: tried.into_iter().collect(),
                    at,
                    ended,
                }),
                until: None,
                proof: match state {
                    PlanStepState::Done => TaskProof::Passes,
                    _ => TaskProof::FailsToday,
                },
                also: if dice % 5 == 1 {
                    vec![also]
                } else {
                    Vec::new()
                },
            },
        );
    }
    Progress {
        now,
        steps,
        left_out,
        over,
        spent: dice[0]
            .is_multiple_of(2)
            .then_some(Amount::from_hundredths(62)),
        files: over.then_some(3),
        ..Progress::default()
    }
}

fn earlier_runs() -> Forecast {
    let runs = [900, 1_500, 2_100, 2_600].map(|took| Built {
        said: Said {
            length: 1_200,
            work: 1_500,
        },
        took,
        after: 240,
        cost: Some(WorkCost {
            steps: Amount::from_hundredths(120),
            after: Amount::from_hundredths(35),
        }),
    });
    Forecast::of(&runs).unwrap()
}

fn ahead(agents: Option<NonZeroUsize>) -> Ahead {
    Ahead {
        builder: Some("builder".to_owned()),
        at_once: agents,
        then: vec!["review".to_owned()],
        asks: Some(Asks {
            who: "You".to_owned(),
            why: "before opening the pull request".to_owned(),
            ships: true,
        }),
    }
}

/// Every text a person reads, with where it is.
fn texts(value: &Value, at: &str, found: &mut Vec<(String, String)>) {
    match value {
        Value::String(text) => found.push((at.to_owned(), text.clone())),
        Value::Array(items) => items.iter().enumerate().for_each(|(nth, item)| {
            texts(item, &format!("{at}/{nth}"), found);
        }),
        Value::Object(fields) => fields
            .iter()
            .for_each(|(name, item)| texts(item, &format!("{at}/{name}"), found)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// What is wrong with a text a person reads.
fn badly_written(text: &str) -> Option<&'static str> {
    let words: Vec<&str> = text.split(' ').collect();
    let pairs = || words.windows(2).map(|pair| (pair[0], pair[1]));
    let one_of_several = [
        "days", "steps", "files", "things", "runs", "weeks", "minutes",
    ];
    let units = ["min", "h", "days", "steps", "files", "things", "runs"];
    match text {
        _ if text != text.trim() || text.is_empty() => Some("a space at an end, or nothing"),
        _ if text.contains("  ") => Some("two spaces"),
        _ if text.contains("..") => Some("two full stops"),
        _ if text.contains(" ,") || text.contains(" .") => Some("a space before a sign"),
        _ if text.contains(",,") => Some("two commas"),
        _ if pairs().any(|(n, unit)| n == "1" && one_of_several.contains(&unit)) => {
            Some("one of several")
        }
        _ if pairs().any(|(n, unit)| n == "0" && units.contains(&unit)) => {
            Some("none of something")
        }
        _ => None,
    }
}

/// Holds every text of `told` to how a person reads it, and to come out of its JSON as it went in.
fn well_written<T: Serialize + DeserializeOwned + PartialEq + Debug>(told: &T) {
    let json = serde_json::to_value(told).unwrap();
    let mut said = Vec::new();
    texts(&json, "", &mut said);
    for (at, text) in &said {
        let wrong = badly_written(text);
        assert_eq!(wrong, None, "{at}: {text}");
    }
    let again: T = serde_json::from_value(json).unwrap();
    assert_eq!(&again, told, "it does not travel whole");
}

fn panes(telling: &Telling<'_>) -> PlanPanes {
    telling.panes(Around {
        in_base: &|path| path.ends_with("0.rs"),
        planned_by: None,
    })
}

fn holds_together(plan: &PlanDocument, card: &PlanCard) {
    well_written(card);

    let ids: BTreeSet<&str> = card.blocks.iter().map(|block| block.id.as_str()).collect();
    assert_eq!(ids.len(), card.blocks.len(), "two blocks have one name");
    for link in card.blocks.iter().flat_map(|block| links(&block.body)) {
        if let PlanTarget::Block { block, .. } = link {
            assert!(
                ids.contains(block.as_str()),
                "a link goes to `{block}`, which is not there"
            );
        }
    }
    let steps = card.blocks.iter().find_map(|block| match &block.body {
        PlanBlockBody::Steps(steps) => Some(steps),
        _ => None,
    });
    let steps = steps.unwrap();
    let numbers = steps.rows.iter().filter_map(|row| match row {
        StepRow::Step(line) => Some(line.step.number),
        _ => None,
    });
    let every: Vec<u32> = (1..).take(plan.steps.len()).collect();
    assert_eq!(numbers.collect::<Vec<_>>(), every);
    let bars: Vec<&LaneBar> = steps.rows.iter().flat_map(bars).collect();
    for bar in &bars {
        assert!(bar.from <= bar.to && bar.to <= Share::WHOLE, "{bar:?}");
    }
    let marks: BTreeSet<String> = bars.iter().map(|bar| format!("{:?}", bar.mark)).collect();
    let key: BTreeSet<String> = steps
        .key
        .iter()
        .map(|key| format!("{:?}", key.mark))
        .collect();
    let unexplained: Vec<_> = marks
        .difference(&key)
        .filter(|mark| *mark != "Spare")
        .collect();
    assert!(unexplained.is_empty(), "no key for {unexplained:?}");
    assert!(
        key.is_subset(&marks),
        "a key for no mark: {key:?} {marks:?}"
    );
}

fn bars(row: &StepRow) -> &[LaneBar] {
    match row {
        StepRow::Step(line) => &line.bars,
        StepRow::Person { bars, .. } | StepRow::After { bars, .. } => bars,
        StepRow::Phase { .. } | StepRow::Line { .. } => &[],
    }
}

fn links(body: &PlanBlockBody) -> Vec<&PlanTarget> {
    match body {
        PlanBlockBody::Since { rows } => rows.iter().filter_map(|row| row.to.as_ref()).collect(),
        PlanBlockBody::Differs { rows } => rows.iter().map(|row| &row.link.to).collect(),
        PlanBlockBody::First { rows } => {
            let links = rows.iter().flat_map(|row| &row.links);
            links.map(|link| &link.to).collect()
        }
        _ => Vec::new(),
    }
}

fn agents() -> impl Strategy<Value = Option<NonZeroUsize>> {
    (0..5_usize).prop_map(NonZeroUsize::new)
}

fn dice() -> impl Strategy<Value = Vec<u16>> {
    prop::collection::vec(any::<u16>(), STEPS + 1)
}

/// The steps agents build.
fn built<'a>(plan: &'a PlanDocument, schedule: &'a Schedule) -> impl Iterator<Item = &'a Slot> {
    let slots = schedule.steps.iter();
    slots.filter(|slot| plan.step(&slot.step).unwrap().is_built())
}

/// How many steps agents build at `moment`.
fn at_once(plan: &PlanDocument, schedule: &Schedule, moment: u64) -> usize {
    let there = built(plan, schedule).filter(|slot| slot.from <= moment && moment < slot.to);
    there.count()
}

/// The soonest `step` can begin: what it waits for is done, the person answered and its day came.
fn could_begin(plan: &PlanDocument, schedule: &Schedule, step: &PlanStep) -> u64 {
    let ends = plan.waits_for(step).into_iter();
    let ends = ends.map(|before| schedule.slot(before).unwrap().to);
    let ready = ends.max().unwrap_or(0);
    let day = |day: Date| moment(plan, day);
    let answered = step.ask_first.as_ref().map_or(ready, |ask| {
        let waited = ready + ask.wait.map_or(0, |wait| wait.as_secs());
        waited.max(ask.on.map_or(0, day))
    });
    answered.max(step.not_before.map_or(0, day))
}

/// The most places a map may have.
const PLACES: usize = 12;

/// A trip of up to a week, over places that are in one spot, in a town, in a country or anywhere,
/// with some of them close together in one corner of the ground.
fn trips() -> impl Strategy<Value = Value> {
    let place = (
        "[A-Za-z ]{1,28}",
        -100..=100_i32,
        -100..=100_i32,
        any::<bool>(),
    );
    let degrees = prop::sample::select(vec![0.0, 0.0001, 0.01, 0.3]);
    let row = prop::option::of(0..PLACES);
    let day = (
        prop::collection::vec(0..PLACES, 0..6),
        prop::collection::vec(row, 0..8),
    );
    let places = prop::collection::vec(place, 1..=PLACES);
    let days = prop::collection::vec(day, 1..=7);
    (places, degrees, days).prop_map(|(places, degrees, days)| {
        let names = places.iter().enumerate();
        let names: Vec<_> = names
            .map(|(nth, (name, ..))| format!("{name}{nth}"))
            .collect();
        let name = |place: &usize| &names[place % names.len()];
        let gone: BTreeSet<usize> = days
            .iter()
            .flat_map(|(path, rows)| path.iter().chain(rows.iter().flatten()))
            .map(|place| place % names.len())
            .collect();
        // A place no day goes to is refused, so the first one goes by the ones that are left.
        let left: Vec<usize> = (0..names.len()).filter(|at| !gone.contains(at)).collect();
        let days = days.iter().enumerate().map(|(nth, (path, rows))| {
            let left = left.iter().filter(|_| nth == 0);
            let path = path.iter().chain(left);
            let rows = rows.iter().map(|place| match place {
                Some(place) => json!({ "at": "9:00", "what": "Meet", "place": name(place) }),
                None => json!({ "at": "9:00", "what": "Rest" }),
            });
            json!({
                "name": format!("Day {nth}"),
                "path": path.map(name).collect::<Vec<_>>(),
                "rows": rows.collect::<Vec<_>>(),
            })
        });
        let places = places
            .iter()
            .zip(&names)
            .map(|((_, north, east, in_the_corner), name)| {
                let from = |middle: i32| match in_the_corner {
                    true => 100.0 + f64::from(middle) / 10_000.0,
                    false => f64::from(middle),
                };
                let (north, east) = (from(*north) * degrees, from(*east) * degrees);
                // Some of them are at the other side of where the day changes.
                let east = (350.0 + east).rem_euclid(360.0) - 180.0;
                json!({ "name": name, "lat": 40.0 + north, "lon": east })
            });
        let places: Vec<_> = places.collect();
        json!({ "kind": "route", "places": places, "days": days.collect::<Vec<_>>() })
    })
}

/// The map of a plan that is the trip somebody drew.
fn map_of(trip: Value) -> RouteMap {
    let mut plan: Value =
        serde_json::from_str(include_str!("../../testkit/data/plans/trip.json")).unwrap();
    plan["picture"]["draw"] = trip;
    let plan: PlanDocument = serde_json::from_value(plan).unwrap();
    assert_eq!(faults(&plan), []);
    let blocks = Telling::alone(&plan).card().blocks;
    let painted = blocks.into_iter().find_map(|block| match block.body {
        PlanBlockBody::Picture { painted, .. } => Some(painted),
        _ => None,
    });
    match painted {
        Some(Painted::Route(map)) => map,
        other => panic!("{other:?}"),
    }
}

/// Something of a map: what it says, and the points it takes from left to right and down.
#[derive(Debug, Clone)]
struct OnTheMap {
    says: String,
    across: (i32, i32),
    down: (i32, i32),
    is_round: bool,
}

impl OnTheMap {
    /// How many points of the two share, along the side where they share least.
    fn shares_with(&self, other: &Self) -> i32 {
        let shared = |one: (i32, i32), other: (i32, i32)| one.1.min(other.1) - one.0.max(other.0);
        if !self.is_round || !other.is_round {
            let across = shared(self.across, other.across);
            return across.min(shared(self.down, other.down));
        }
        let middle = |(from, to): (i32, i32)| f64::from(from + to) / 2.0;
        let apart = |one, other| middle(one) - middle(other);
        let far = apart(self.across, other.across).hypot(apart(self.down, other.down));
        let radius = |of: &Self| of.across.1 - middle(of.across) as i32;
        radius(self) + radius(other) - far.floor() as i32
    }
}

/// Every number, dot, name and scale of `map`, with a letter of 6 points by 13 as the words have.
fn on_the_map(map: &RouteMap) -> Vec<OnTheMap> {
    let wide = |text: &str| i32::try_from(text.chars().count()).unwrap() * 6;
    let mut all = Vec::new();
    for place in &map.places {
        let (x, y) = (i32::from(place.at.x), i32::from(place.at.y));
        let radius = match (&place.pin, &place.label) {
            (Some(_), _) => 10,
            (None, Some(_)) => 4,
            (None, None) => continue,
        };
        all.push(OnTheMap {
            says: format!("the mark of {}", place.name),
            across: (x - radius, x + radius),
            down: (y - radius, y + radius),
            is_round: true,
        });
        if let Some(label) = &place.label {
            let (x, y) = (i32::from(label.at.x), i32::from(label.at.y));
            let left = match label.anchor {
                Anchor::Start => x,
                Anchor::Middle => x - wide(&place.name) / 2,
                Anchor::End => x - wide(&place.name),
            };
            all.push(OnTheMap {
                says: place.name.clone(),
                across: (left, left + wide(&place.name)),
                down: (y - 10, y + 3),
                is_round: false,
            });
        }
    }
    all.extend(map.scale.as_ref().map(|scale| {
        let (x, y) = (i32::from(scale.at.x), i32::from(scale.at.y));
        let middle = x + i32::from(scale.wide) / 2;
        let half = i32::from(scale.wide).max(wide(&scale.says)) / 2;
        OnTheMap {
            says: scale.says.clone(),
            across: (middle - half, middle + half),
            down: (y - 19, y + 3),
            is_round: false,
        }
    }));
    all
}

proptest! {
    #[test]
    fn a_plan_reads_well_before_the_yes(plan in plans(), agents in agents(), known in any::<bool>()) {
        let (ahead, runs) = (ahead(agents), earlier_runs());
        let telling = Telling {
            ahead: Some(&ahead),
            forecast: known.then_some(&runs),
            ..Telling::alone(&plan)
        };
        let card = telling.card();
        holds_together(&plan, &card);
        prop_assert_eq!(&card, &telling.card());
        let steps = card.blocks.iter().find(|block| block.id == "steps").unwrap();
        let PlanBlockBody::Steps(steps) = &steps.body else { panic!() };
        let drawn: Vec<LaneMark> = steps.rows.iter().flat_map(bars).map(|bar| bar.mark).collect();
        prop_assert!(drawn.is_empty() || drawn.contains(&LaneMark::Sets), "{drawn:?}");
        well_written(&panes(&telling));
    }

    #[test]
    fn a_plan_reads_well_while_it_is_built(
        plan in plans(),
        agents in agents(),
        dice in dice(),
        over in any::<bool>(),
        known in any::<bool>(),
    ) {
        let (ahead, runs) = (ahead(agents), earlier_runs());
        let progress = progress(&plan, agents, &dice, over);
        let all = progress.steps.values().filter(|step| step.state == PlanStepState::Done);
        let gone = plan.with_dependents(progress.left_out.keys().cloned().collect());
        let is_built = all.count() + gone.len() == plan.steps.len();
        let telling = Telling {
            ahead: Some(&ahead),
            forecast: known.then_some(&runs),
            stands: if is_built { Stands::Built(&progress) } else { Stands::Building(&progress) },
            approved: Approval::Reader,
            ..Telling::alone(&plan)
        };
        holds_together(&plan, &telling.card());
        well_written(&panes(&telling));
    }

    #[test]
    fn a_round_reads_well_after_any_other(before in plans(), now in plans(), known in any::<bool>()) {
        let runs = earlier_runs();
        let was = Before { plan: &before, notes: None, picks: BTreeMap::new() };
        let telling = Telling {
            round: 2,
            before: Some(&was),
            forecast: known.then_some(&runs),
            ..Telling::alone(&now)
        };
        holds_together(&now, &telling.card());
    }

    /// Nothing on a map covers another thing or goes out of it, and each row leads to the number of
    /// its place, which is one however many rows go there.
    #[test]
    fn a_map_shows_each_thing_whole(trip in trips()) {
        /// Points two things may share: each of them stands on a whole one.
        const ROUND: i32 = 1;
        let map = map_of(trip);
        let all = on_the_map(&map);
        let (wide, high) = (i32::from(map.wide), i32::from(map.high));
        for (nth, one) in all.iter().enumerate() {
            let inside = one.across.0 >= 0 && one.across.1 <= wide && one.down.0 >= 0 && one.down.1 <= high;
            prop_assert!(inside, "{} goes out of {wide} by {high}: {one:?}", one.says);
            for other in &all[nth + 1..] {
                let is_apart = one.shares_with(other) <= ROUND;
                prop_assert!(is_apart, "{} is over {}: {one:?} {other:?}", one.says, other.says);
            }
        }
        let rows = map.days.iter().flat_map(|day| &day.rows);
        let numbers: Vec<u32> = rows
            .filter_map(|row| row.place)
            .map(|place| map.places[place as usize].pin.unwrap().number)
            .collect();
        let mut seen = BTreeSet::new();
        for number in numbers {
            let next = u32::try_from(seen.len()).unwrap() + 1;
            prop_assert!(seen.contains(&number) || number == next, "{number} after {seen:?}");
            seen.insert(number);
        }
        let marked = map.places.iter().filter(|place| place.pin.is_some());
        prop_assert_eq!(marked.count(), seen.len());
        // Whatever the map and the rows leave out of a path, the day says.
        for day in &map.days {
            let path: Vec<_> = day.path.iter().map(|place| &map.places[*place as usize]).collect();
            let unsaid = path.iter().any(|place| place.pin.is_none() && place.label.is_none());
            let names: Vec<_> = path.iter().map(|place| place.name.as_str()).collect();
            prop_assert_eq!(day.goes.clone(), unsaid.then(|| names.join(" → ")));
        }
    }

    /// Every step begins as soon as it can. Only one that agents build may wait for more than its
    /// plan says, and only while every agent is at work on another.
    #[test]
    fn a_schedule_keeps_what_the_plan_says(plan in plans(), agents in agents()) {
        let crew = Crew { at_once: agents, ..Crew::AS_SAID };
        let schedule = Schedule::at(&plan, crew, &Lived::default()).unwrap();
        prop_assert_eq!(schedule.steps.len(), plan.steps.len());
        for step in &plan.steps {
            let slot = schedule.slot(&step.id).unwrap();
            prop_assert_eq!(slot.to - slot.from, step.takes.as_secs());
            prop_assert!(slot.asked.is_none_or(|asked| asked.at <= slot.from));
            let could = could_begin(&plan, &schedule, step);
            let Some(agents) = agents.filter(|_| step.is_built() && slot.from != could) else {
                prop_assert_eq!(slot.from, could, "{}", step.id);
                continue;
            };
            let free = built(&plan, &schedule).map(|other| other.to);
            let free = free.filter(|free| (could..slot.from).contains(free));
            for moment in free.chain([could]) {
                prop_assert_eq!(at_once(&plan, &schedule, moment), agents.get(), "{}", step.id);
            }
        }
        for slot in built(&plan, &schedule) {
            let together = at_once(&plan, &schedule, slot.from);
            prop_assert!(agents.is_none_or(|agents| together <= agents.get()));
        }
    }

    /// The time to spare of a step is time it can lose: with all of it gone, the end and every day
    /// agreed with a person are where they were, and one second more moves something.
    #[test]
    fn a_step_can_use_the_time_it_has_to_spare_and_no_more(plan in plans(), agents in agents(), nth in 0..STEPS) {
        let crew = Crew { at_once: agents, ..Crew::AS_SAID };
        let schedule = Schedule::at(&plan, crew, &Lived::default()).unwrap();
        let slot = &schedule.steps[nth % schedule.steps.len()];
        let spare = schedule.spare(&plan, crew, &slot.step);
        let asked = |schedule: &Schedule, step: &TaskId| schedule.slot(step).unwrap().asked.unwrap();
        let on_a_day = plan.steps.iter().filter(|step| step.ask_first.as_ref().is_some_and(|ask| ask.on.is_some()));
        let on_a_day: Vec<&TaskId> = on_a_day.map(|step| &step.id).collect();
        let holds_with = |more: u64| {
            let mut slower = plan.clone();
            let step = slower.steps.iter_mut().find(|step| step.id == slot.step).unwrap();
            step.takes = DurationSpec(step.takes.as_secs() + more);
            let after = Schedule::at(&slower, crew, &Lived::default()).unwrap();
            after.end <= schedule.end
                && on_a_day.iter().all(|step| asked(&after, step).at == asked(&schedule, step).at)
                && schedule.free.as_ref().is_none_or(|free| asked(&after, &free.before).since <= free.from)
        };
        prop_assert!(holds_with(spare), "{} has not {}", slot.step, spare);
        prop_assert!(!holds_with(spare + 1), "{} has more than {}", slot.step, spare);
    }
}
