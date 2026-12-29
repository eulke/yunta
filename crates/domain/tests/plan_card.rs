//! What a person reads of a plan, for the seven plans about seven kinds of work and at every
//! moment each of them goes through.
//!
//! `plan_cards.json` holds the cards, and every surface paints that file in its own tests.
//! `YUNTA_RECORD=1` writes it again, and its diff is what a reviewer reads. The other tests here say
//! by hand what must hold whatever the file says.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::Path;
use std::slice;

use jiff::civil::date;
use serde_json::{json, Value};
use yunta_domain::document::SpecDocument;
use yunta_domain::event::DecisionKind;
use yunta_domain::id::{TaskId, Timestamp, SECS_PER_DAY};
use yunta_domain::mark::Answerer;
use yunta_domain::meter::{Meter, Metered};
use yunta_domain::outline::TaskProof;
use yunta_domain::outside_plan::Leeway;
use yunta_domain::plan::card::{
    LaneMark, OutcomeStands, Painted, PlanBlockBody, PlanCard, PlanEvidence, PlanFact,
    PlanStanding, PlanStepState, PlanTarget, RouteMap, Share, StepLine, StepRow, StepsView,
};
use yunta_domain::plan::check::{faults, PlanRule};
use yunta_domain::plan::existing_tests::ExistingTests;
use yunta_domain::plan::figures::{self, Scale};
use yunta_domain::plan::forecast::{Built, Forecast, Said, WorkCost};
use yunta_domain::plan::schedule::{Began, Stretch};
use yunta_domain::plan::telling::{
    self, Ahead, Approval, Around, Asks, Before, Did, LeftOutBy, Pick, Progress, Review, Several,
    Stands, StepProgress, Telling, TestChange, Unplanned, Worked,
};
use yunta_domain::plan::{Amount, PlanDocument, Undo};
use yunta_domain::run_change::{FileFate, TouchedFile};
use yunta_domain::spend::{Measure, Prices, SpendLimit, Usd, Used};

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;

/// Set it to write the file instead of comparing with it.
const RECORDS: &str = "YUNTA_RECORD";

const PLANS: [(&str, &str); 8] = [
    ("word", include_str!("../../testkit/data/plans/word.json")),
    ("fix", include_str!("../../testkit/data/plans/fix.json")),
    (
        "fix-round-2",
        include_str!("../../testkit/data/plans/fix-round-2.json"),
    ),
    ("move", include_str!("../../testkit/data/plans/move.json")),
    ("page", include_str!("../../testkit/data/plans/page.json")),
    ("study", include_str!("../../testkit/data/plans/study.json")),
    ("shop", include_str!("../../testkit/data/plans/shop.json")),
    ("trip", include_str!("../../testkit/data/plans/trip.json")),
];

fn plan(name: &str) -> PlanDocument {
    changed(name, |_| ())
}

/// The plan called `name` with something else in it.
fn changed(name: &str, change: impl FnOnce(&mut Value)) -> PlanDocument {
    let (_, json) = PLANS.iter().find(|(known, _)| *known == name).unwrap();
    let mut plan = serde_json::from_str(json).unwrap();
    change(&mut plan);
    serde_json::from_value(plan).unwrap()
}

/// What every test from before the run says here.
const SAID_THERE: &str = "it expects 512\n";

/// Which of the tests `there` it changes, with the proofs another step wrote ahead.
fn tests_changed_by(
    plan: &PlanDocument,
    ahead: Option<&SpecDocument>,
    there: &[&str],
) -> ExistingTests {
    let said = |_: &str| Some(SAID_THERE.to_owned());
    ExistingTests::changed_by(plan, ahead, |path| there.contains(&path), said)
}

fn id(step: &str) -> TaskId {
    TaskId::parse(step).unwrap()
}

fn cents(count: i64) -> Amount {
    Amount::from_hundredths(count)
}

fn usd(cents: u64) -> Usd {
    Usd::from_micros(cents * Usd::CENT.micros())
}

/// What agents that cost so many cents used, as a meter says it.
fn used(cents: u64) -> Option<Meter> {
    used_with(cents, 0)
}

/// The same with some tokens nobody prices.
fn used_with(cents: u64, unpriced: u64) -> Option<Meter> {
    Meter::read(Metered {
        spent: Used {
            cost: usd(cents),
            tokens: cents * 20_000 + unpriced,
            unpriced_tokens: unpriced,
        },
        ..Metered::default()
    })
}

fn your_pick(option: &str) -> Pick {
    Pick {
        whose: "your".to_owned(),
        option: option.to_owned(),
    }
}

/// A workflow that builds the plan, reviews it and asks before it ships.
fn build_review_ship() -> Ahead {
    Ahead {
        builder: Some("builder · Opus 5.6".to_owned()),
        at_once: NonZeroUsize::new(3),
        then: vec!["review".to_owned()],
        asks: Some(Asks {
            who: "You".to_owned(),
            why: "before opening the pull request".to_owned(),
            ships: true,
        }),
    }
}

/// A workflow that builds the plan where people already use it, so nothing is left to ask after.
fn builds() -> Ahead {
    Ahead {
        then: Vec::new(),
        asks: None,
        ..build_review_ship()
    }
}

/// Twenty runs whose plans said 20 minutes. The middle half took from 20 to 22, and went on 7 to
/// 10 more.
fn earlier_runs() -> Forecast {
    let runs = [
        (900, 5),
        (950, 6),
        (1_000, 7),
        (1_000, 7),
        (1_000, 8),
        (1_000, 8),
        (1_050, 9),
        (1_100, 10),
        (1_150, 11),
        (1_500, 20),
    ];
    let runs = runs.iter().chain(&runs).map(|(pace, after)| Built {
        said: Said {
            length: 20 * MINUTE,
            work: 24 * MINUTE,
        },
        took: 20 * MINUTE * pace / 1_000,
        after: after * MINUTE,
        cost: Some(WorkCost {
            steps: usd(120),
            after: usd(35),
        }),
    });
    Forecast::of(&runs.collect::<Vec<_>>()).unwrap()
}

/// How a step goes that began at `at` and, when it is done, ended at `ended`.
fn worked(at: u64, ended: Option<u64>) -> StepProgress {
    StepProgress {
        state: match ended {
            Some(_) => PlanStepState::Done,
            None => PlanStepState::Running,
        },
        answerer: Answerer::Reader,
        worked: Worked::At(Began::first(at, ended)),
        until: None,
        proof: match ended {
            Some(_) => TaskProof::Passes,
            None => TaskProof::FailsToday,
        },
        also: Vec::new(),
    }
}

/// What a step did with a file the plan does not name, with nobody asked.
fn unplanned(path: &str, did: Did, why: &str) -> Unplanned {
    Unplanned {
        was: None,
        several: None,
        path: path.to_owned(),
        did,
        answered_by: None,
        why: Some(why.to_owned()),
    }
}

fn changed_test(review: Review) -> Vec<Unplanned> {
    let test = TestChange {
        expected: Some("The tenth try after 512 seconds.".to_owned()),
        expects: Some("30".to_owned()),
        review,
    };
    let why = "It checked the old wait. With the limit in place it could no longer pass.";
    vec![unplanned(
        "tests/delivery.rs",
        Did::Changed(Some(test)),
        why,
    )]
}

fn changed_guide() -> Vec<Unplanned> {
    let why = "It repeated the old text. Nobody had listed it.";
    vec![unplanned("docs/limits.md", Did::Changed(None), why)]
}

/// The fix eleven minutes in: one step done, two at work.
fn fix_building() -> Progress {
    let steps = [
        (
            id("cap"),
            StepProgress {
                also: changed_test(Review::NotYet),
                ..worked(0, Some(9 * MINUTE))
            },
        ),
        (id("attempt"), worked(9 * MINUTE, None)),
        (
            id("guide"),
            StepProgress {
                also: changed_guide(),
                ..worked(9 * MINUTE, None)
            },
        ),
    ];
    Progress {
        now: 11 * MINUTE,
        steps: steps.into(),
        spent: used(58),
        ..Progress::default()
    }
}

fn touched(path: &str, fate: FileFate) -> TouchedFile {
    TouchedFile {
        path: path.to_owned(),
        was: None,
        fate,
        test: None,
    }
}

/// The second round of the fix, built and reviewed, with its question open.
fn fix_built() -> Progress {
    let review = Review::Agrees("512 seconds is the wait this plan removes.".to_owned());
    let steps = [
        (
            id("cap"),
            StepProgress {
                also: changed_test(review),
                ..worked(0, Some(11 * MINUTE))
            },
        ),
        (id("attempt"), worked(11 * MINUTE, Some(20 * MINUTE))),
        (
            id("guide"),
            StepProgress {
                also: changed_guide(),
                ..worked(11 * MINUTE, Some(16 * MINUTE))
            },
        ),
    ];
    Progress {
        now: 27 * MINUTE,
        steps: steps.into(),
        asked: Some(27 * MINUTE),
        spent: used(162),
        // These and the two that the plan does not name.
        files: Some(6),
        named: Some(
            [
                touched("docs/webhooks.md", FileFate::Changed),
                touched("src/attempt.rs", FileFate::Changed),
                touched("src/retry.rs", FileFate::Changed),
                touched("tests/retry.rs", FileFate::Added),
            ]
            .into(),
        ),
        ..Progress::default()
    }
}

/// The move on its third day: the invoices are copied and a person has to answer.
fn move_waits_for_a_person() -> Progress {
    let steps = [
        (id("create"), worked(0, Some(8 * HOUR))),
        (id("write-both"), worked(8 * HOUR, Some(20 * HOUR))),
        (id("compare"), worked(20 * HOUR, Some(28 * HOUR))),
        (id("copy"), worked(20 * HOUR, Some(43 * HOUR))),
        (
            id("read-new"),
            StepProgress {
                state: PlanStepState::Waiting {
                    on: DecisionKind::StartStep,
                },
                worked: Worked::NotYet,
                ..worked(0, None)
            },
        ),
    ];
    Progress {
        now: 67 * HOUR,
        steps: steps.into(),
        spent: used(410),
        ..Progress::default()
    }
}

/// The move as its run left it when it ended in the middle of the copy.
fn move_cut_short() -> Progress {
    let mut progress = move_waits_for_a_person();
    progress.over = true;
    progress.steps.insert(id("copy"), worked(20 * HOUR, None));
    progress
}

/// The move with its first six steps done, each when it was.
fn move_done_to_the_report() -> BTreeMap<TaskId, StepProgress> {
    let steps = [
        ("create", 0, 8),
        ("write-both", 8, 20),
        ("compare", 20, 28),
        ("copy", 20, 43),
        ("read-new", 67, 115),
        ("report", 115, 129),
    ];
    let steps = steps.map(|(step, at, ended)| (id(step), worked(at * HOUR, Some(ended * HOUR))));
    steps.into()
}

/// The move while the four days before its point of no return pass.
fn move_waits_for_a_day() -> Progress {
    /// Friday 1 January 2027 at 9:30 in UTC.
    const ASKS_AT: i64 = 1_798_795_800_000;
    let mut steps = move_done_to_the_report();
    let waits = StepProgress {
        state: PlanStepState::Pending,
        worked: Worked::NotYet,
        until: Some(Timestamp::from_millis(ASKS_AT)),
        ..worked(0, None)
    };
    steps.insert(id("stop-old"), waits);
    Progress {
        now: 129 * HOUR,
        steps,
        spent: used(720),
        ..Progress::default()
    }
}

/// The move that somebody ended before its point of no return, with a file of every kind that the
/// plan does not name.
fn move_built_with_steps_left_out() -> Progress {
    let mut steps = move_done_to_the_report();
    let mut also = |step: &str, file: Unplanned| steps.get_mut(&id(step)).unwrap().also.push(file);
    let why = "Without it the monthly report took 40 seconds.";
    also(
        "create",
        unplanned("migrations/0043_report.sql", Did::Added, why),
    );
    let gone = TestChange {
        expected: Some("every invoice in the old table".to_owned()),
        expects: None,
        review: Review::Disagrees("nothing checks that table until step 7.".to_owned()),
    };
    let why = "Two tables hold them now.";
    also(
        "write-both",
        unplanned("tests/old_table.rs", Did::Removed(Some(gone)), why),
    );
    let you = Some("you".to_owned());
    let asked = |path: &str, did: Did, why: &str| Unplanned {
        answered_by: you.clone(),
        ..unplanned(path, did, why)
    };
    let why = "An alert would tell before the next minute.";
    also("compare", asked("config/alerts.toml", Did::Without, why));
    also(
        "copy",
        asked(
            "docs/backup.md",
            Did::Changed(None),
            "It named the old size.",
        ),
    );
    let fixed = Unplanned {
        why: None,
        ..unplanned("src/billing/total.rs", Did::Changed(None), "")
    };
    let by = LeftOutBy {
        who: "You".to_owned(),
        words: Some("Keep the old table until June.".to_owned()),
    };
    Progress {
        now: 135 * HOUR,
        steps,
        left_out: [(id("stop-old"), by)].into(),
        others: vec![("Fix findings".to_owned(), fixed)],
        asked: Some(135 * HOUR),
        spent: used(765),
        // These and the four that the plan does not name.
        files: Some(16),
        named: Some(
            [
                touched("config/flags.toml", FileFate::Changed),
                touched("jobs/copy_invoices.rs", FileFate::Added),
                touched("migrations/0081_invoices.sql", FileFate::Added),
                touched("src/invoices/compare.rs", FileFate::Added),
                touched("src/invoices/read.rs", FileFate::Changed),
                touched("src/invoices/store.rs", FileFate::Changed),
                touched("src/reports/monthly.rs", FileFate::Changed),
                touched("tests/compare.rs", FileFate::Added),
                touched("tests/invoices.rs", FileFate::Added),
                touched("tests/read.rs", FileFate::Added),
                touched("tests/reports.rs", FileFate::Added),
                touched("tests/schema.rs", FileFate::Added),
            ]
            .into(),
        ),
        ..Progress::default()
    }
}

/// The card of the plan called `plan` in its file.
fn told(plan: &str, telling: &Telling<'_>) -> Value {
    json!({ "plan": plan, "card": telling.card() })
}

/// Where the plans of the samples write files that were not there.
const NEW_THERE: [&str; 4] = ["jobs/", "migrations/", "src/invoices/compare.rs", "tests/"];

/// A card with what opens beside it.
fn opened(plan: &str, telling: &Telling<'_>) -> Value {
    let around = Around {
        in_base: &|path| !NEW_THERE.iter().any(|new| path.starts_with(new)),
        planned_by: Some("planner · Opus 5.6 · in 1 min 12 s"),
    };
    json!({ "plan": plan, "card": telling.card(), "panes": telling.panes(around) })
}

/// Every plan at every moment it goes through, by the names of both.
fn cards() -> BTreeMap<String, Value> {
    let mut cards = BTreeMap::new();
    let (ahead, builds) = (build_review_ship(), builds());
    let forecast = earlier_runs();
    for name in ["word", "move", "page", "study", "shop", "trip"] {
        let plan = plan(name);
        // Its steps are the work of people, so no run builds the last three.
        let built_here = plan.steps.iter().all(|step| step.is_built());
        let telling = Telling {
            ahead: built_here.then_some(if name == "move" { &builds } else { &ahead }),
            ..Telling::alone(&plan)
        };
        cards.insert(format!("{name}/proposed"), opened(name, &telling));
    }

    let (fix, round_2) = (plan("fix"), plan("fix-round-2"));
    let runs = |plan| Telling {
        ahead: Some(&ahead),
        forecast: Some(&forecast),
        ..Telling::alone(plan)
    };
    cards.insert("fix/proposed".to_owned(), opened("fix", &runs(&fix)));
    let progress = fix_building();
    let building = Telling {
        stands: Stands::Building(&progress),
        approved: Approval::Reader,
        ..runs(&fix)
    };
    cards.insert("fix/building".to_owned(), told("fix", &building));

    let before = Before {
        plan: &fix,
        notes: Some("your note".to_owned()),
        picks: [(
            id("dead-address"),
            your_pick("Every 10 minutes after the first hour"),
        )]
        .into(),
    };
    let after_a_note = |stands| Telling {
        round: 2,
        before: Some(&before),
        stands,
        approved: Approval::Reader,
        ..runs(&round_2)
    };
    let telling = after_a_note(Stands::Proposed);
    cards.insert("fix/round-2".to_owned(), told("fix-round-2", &telling));
    let built = fix_built();
    let telling = after_a_note(Stands::Built(&built));
    cards.insert("fix/built".to_owned(), opened("fix-round-2", &telling));

    let plan = plan("move");
    let at = |stands| Telling {
        ahead: Some(&builds),
        stands,
        approved: Approval::Reader,
        ..Telling::alone(&plan)
    };
    let progress = move_waits_for_a_person();
    let telling = at(Stands::Building(&progress));
    cards.insert("move/needs-you".to_owned(), told("move", &telling));
    let progress = move_waits_for_a_day();
    let telling = at(Stands::Building(&progress));
    cards.insert("move/waits".to_owned(), told("move", &telling));
    let progress = move_cut_short();
    let telling = at(Stands::Building(&progress));
    cards.insert("move/stopped".to_owned(), told("move", &telling));
    let progress = move_built_with_steps_left_out();
    let telling = at(Stands::Built(&progress));
    cards.insert("move/built".to_owned(), opened("move", &telling));

    // What its author did not say to look at: a step nothing takes back, which also changes a test
    // that was there.
    let plan = changed("move", |plan| {
        plan["look_first"].as_array_mut().unwrap().remove(0);
        let change = json!({
            "at": "tests/old_table.rs",
            "what": "It counts the invoices of the new table",
        });
        plan["steps"][6]["changes"]
            .as_array_mut()
            .unwrap()
            .push(change);
    });
    let there = tests_changed_by(&plan, None, &["tests/old_table.rs"]);
    let telling = Telling {
        existing_tests: Some(&there),
        ahead: Some(&builds),
        ..Telling::alone(&plan)
    };
    cards.insert("move/unsaid".to_owned(), told("move", &telling));

    // More ways than fit side by side.
    let plan = changed("shop", |plan| {
        let others = plan["choices"][0]["others"].as_array_mut().unwrap();
        let more = [
            (
                "Market hall, stand 14",
                ["$1,150", "890", "none", "6 months"],
            ),
            (
                "The corner of the station",
                ["$5,300", "1,240", "2 weeks", "5 years"],
            ),
            (
                "Two rooms on the first floor",
                ["$1,900", "35", "8 weeks", "2 years"],
            ),
        ];
        others.extend(more.map(|(name, values)| json!({ "name": name, "values": values })));
    });
    let telling = Telling::alone(&plan);
    cards.insert("shop/more-ways".to_owned(), told("shop", &telling));
    cards
}

/// The drawings none of the seven plans has, over the steps of a small one, and each kind again with
/// the most a plan may hold of it: `parts-full`.
fn drawings() -> BTreeMap<String, Value> {
    let step = |id: &str, title: &str, who: &str| {
        json!({
            "id": id, "title": title, "who": who, "does": title, "takes": "1d",
            "leaves": "It is done",
        })
    };
    let steps = [
        step("first-week", "Write the first week, day by day", "Ana"),
        step("person", "Give each one a person to ask", "each team"),
        step("computer", "Order the computer when they sign", "Pablo"),
        step("accounts", "Open the accounts the day before", "Pablo"),
        step("half-hour", "Block 30 minutes on both calendars", "Ana"),
    ];
    let tree = json!({
        "kind": "tree",
        "goal": "9 of 10 new people stay after three months",
        "today": "today, 6 of 10",
        "results": [
            {
                "what": "They know what to do from day one",
                "measure": "2 of 10 say so today, 9 after",
                "steps": ["first-week", "person"],
            },
            {
                "what": "Everything works when they arrive",
                "measure": "5 of 10 today, all after",
                "steps": ["computer", "accounts"],
            },
            {
                "what": "They talk with their lead every week",
                "measure": "3 of 10 today, 9 after",
                "steps": ["half-hour"],
            },
        ],
    });
    let amounts = json!({
        "kind": "amounts",
        "sign": "$",
        "rows": [
            { "what": "Eating out", "today": 420, "after": 180, "steps": ["first-week"] },
            { "what": "Subscriptions", "today": 130, "after": 40, "steps": ["person"] },
            { "what": "Car", "today": 510, "after": 310, "steps": ["computer"] },
            { "what": "Energy", "today": 220, "after": 150 },
        ],
        "total": "A month",
    });
    let parts = json!({
        "kind": "parts",
        "parts": [
            {
                "name": "Invoices page", "is": "changes", "does": "asks for the months",
                "steps": ["first-week"],
            },
            {
                "name": "Queue", "is": "new", "does": "holds each request", "steps": ["person"],
            },
            { "name": "File store", "is": "as_today", "does": "keeps it for 7 days" },
        ],
    });
    let image = json!({
        "kind": "image",
        "svg": "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 120 60\"><title>The room</title><rect x=\"2\" y=\"2\" width=\"116\" height=\"56\" fill=\"none\" stroke=\"currentColor\"/><circle cx=\"60\" cy=\"30\" r=\"14\" fill=\"none\" stroke=\"currentColor\"/></svg>",
        "says": "The round table goes in the middle of the room, 1 m from each wall.",
    });
    let plain = [tree, amounts, parts, image].map(|draw| ("", draw));
    let full = full_drawings().map(|draw| ("-full", draw));
    let drawn = plain.into_iter().chain(full).map(|(suffix, draw)| {
        let plan = json!({
            "claim": "New people stay",
            "why": { "reason": "Four of ten leave", "from": ["Exit talks"] },
            "picture": { "title": "Three things have to be true", "draw": draw },
            "steps": steps,
            "limits": { "same": ["Their pay"] },
            "sources": { "read": ["Exit talks"] },
        });
        let plan: PlanDocument = serde_json::from_value(plan).unwrap();
        let refused = faults(&plan).into_iter();
        let refused: Vec<_> = refused.filter(|it| it.rule == PlanRule::Picture).collect();
        assert!(refused.is_empty(), "{refused:?}");
        let card = Telling::alone(&plan).card();
        let painted = painted(&card).clone();
        let painted = serde_json::to_value(painted).unwrap();
        let kind = painted["kind"].as_str().unwrap();
        (format!("{kind}{suffix}"), painted)
    });
    drawn.collect()
}

/// Drawings with as many things as a plan may have, and names as long as people write them.
fn full_drawings() -> [Value; 8] {
    let part = |name: &str, is: &str, does: &str, steps: &[&str]| json!({ "name": name, "is": is, "does": does, "steps": steps });
    let parts = json!({ "kind": "parts", "parts": [
        part(
            "Customer notifications service",
            "changes",
            "asks each customer how they want to hear about their invoices",
            &["first-week", "person", "computer"],
        ),
        part("Queue", "new", "holds each request", &["person"]),
        part("File store", "as_today", "keeps it for 7 days", &[]),
        part(
            "Internationalization",
            "changes",
            "puts the words of each language in their place",
            &["accounts"],
        ),
        part("Mail", "as_today", "sends it", &[]),
        part("Audit log", "new", "says who asked for what, and when", &["half-hour"]),
        part("Monthly reports", "changes", "count them", &["first-week", "half-hour"]),
    ]});
    let result = |what: &str, measure: &str, steps: &[&str]| json!({ "what": what, "measure": measure, "steps": steps });
    let tree = json!({
        "kind": "tree",
        "goal": "9 of 10 new people stay after three months, in every team and in every country",
        "today": "today, 6 of 10",
        "results": [
            result(
                "They know what to do from day one",
                "2 of 10 say so today, 9 after",
                &["first-week", "person", "first-week"],
            ),
            result("Everything works when they arrive", "5 of 10 today, all after", &["computer", "accounts"]),
            result("They talk with their lead every week", "3 of 10 today, 9 after", &["half-hour"]),
            result("Somebody outside their team knows them", "nobody counts it today, 8 after", &["person"]),
            result("They ship something in their first month", "4 of 10 today, 8 after", &["first-week"]),
            result("Their pay arrives whole", "9 of 10 today, all after", &["accounts"]),
            result("They say what went wrong", "1 of 10 today, all after", &["half-hour", "person"]),
        ],
    });
    let amount = |what: &str, today: f64, after: f64, steps: &[&str]| json!({ "what": what, "today": today, "after": after, "steps": steps });
    let amounts = json!({
        "kind": "amounts",
        "sign": "US$",
        "rows": [
            amount("Databases, with the copy of every night", 101_250_000.5, 98_640_000.25, &["first-week", "person"]),
            amount("Servers", 2_480_500., 2_480_500., &[]),
            amount("Internationalization", 0., 118_250., &["accounts"]),
            amount("Mail", 86_400., 0., &["computer"]),
            amount("Searching", 412_000., 398_750., &["half-hour"]),
            amount("Support", 975_300., 1_020_000., &[]),
            amount("Everything else that nobody looks at", 1., 1., &["person"]),
        ],
        "total": "A year, for the three countries",
    });
    let lane = |name: &str, says: &str, every: u64, after: bool, steps: &[&str]| {
        let at: Vec<u64> = (0..=1_000 / every).map(|nth| nth * every).collect();
        json!({ "name": name, "says": says, "at": at, "after": after, "steps": steps })
    };
    let lanes = json!({
        "kind": "lanes",
        "end": 1_000,
        "ticks": [
            { "at": 0, "label": "Monday" }, { "at": 250, "label": "Tuesday" },
            { "at": 500, "label": "Wednesday" }, { "at": 750, "label": "Thursday" },
            { "at": 1_000, "label": "Friday" },
        ],
        "lanes": [
            lane("Today", "3 tries", 500, false, &[]),
            lane("After the first of the changes", "11 tries", 100, true, &["first-week", "person"]),
            lane("After all of them", "201 tries", 5, true, &["first-week", "person", "computer", "accounts"]),
            lane("If nobody answers", "401 tries, and then an email to who set the address up", 3, true, &["half-hour"]),
        ],
    });
    let places = [
        "Main database",
        "New database",
        "Search",
        "Reports of the month",
    ];
    let flow = |from: &str, to: &str, does: &str| json!({ "from": from, "to": to, "does": does });
    let moment = |name: &str, steps: &[&str], way_back: Value| {
        let flows = [
            flow("Your site", places[0], "writes"),
            flow("Your site", places[1], "writes"),
            flow(places[1], "Your site", "reads"),
            flow(places[0], places[1], "copies"),
            flow(places[1], places[0], "compares"),
            flow(places[1], places[2], "announces"),
            flow(places[0], places[3], "copies"),
        ];
        json!({
            "name": name, "says": "The old invoices are copied at night, and compared by day.",
            "flows": flows, "steps": steps, "way_back": way_back,
        })
    };
    let open = json!({ "open": "One switch goes back, in a minute" });
    let stages = json!({
        "kind": "stages",
        "user": "Your site",
        "places": places,
        "stages": [
            moment("Today", &[], Value::Null),
            moment("Write to both of them", &["first-week", "person", "computer"], open.clone()),
            moment("Compare what they have", &["accounts"], open.clone()),
            moment("Read from the new one, 5% of customers first", &["half-hour"], open.clone()),
            moment("Read from the new one, everybody", &[], open),
            moment("Stop writing to the old one", &[], json!({ "closed": "No way back from here" })),
            moment("After", &[], json!({ "closed": "No way back from here" })),
        ],
    });
    let town = |name: &str, lat: f64, lon: f64| json!({ "name": name, "lat": lat, "lon": lon });
    let towns = [
        town("Airport", -32.83, -68.79),
        town("City", -32.89, -68.845),
        town("Potrerillos lake", -32.955, -69.2),
        town("Luján de Cuyo", -33.04, -68.885),
        town("Maipú", -32.98, -68.78),
        town("Chacras de Coria", -32.98, -68.87),
        town("Villavicencio", -32.53, -69.02),
        town("Uspallata", -32.59, -69.35),
        town("Cacheuta hot springs", -33.03, -69.12),
        town("Tupungato", -33.37, -69.15),
        town("San Martín", -33.08, -68.47),
        town("Lavalle", -32.72, -68.59),
    ];
    let stop =
        |at: &str, what: &str, place: &str| json!({ "at": at, "what": what, "place": place });
    let day = |name: &str, path: &[&str]| {
        let ends = path.last().unwrap();
        let path: Vec<_> = [&["City"], path, &["City"]].concat();
        json!({ "name": name, "path": path, "rows": [
            stop("9:00", "Breakfast where everybody sleeps", "City"),
            stop("10:30", "On the road", ends),
            stop("Afternoon", "Talk about the first month, in two groups", "City"),
            stop("20:30", "Dinner for nine", "City"),
        ]})
    };
    let route = json!({
        "kind": "route",
        "places": towns,
        "days": [
            day("Monday 12", &["Airport"]),
            day("Tuesday 13", &["Cacheuta hot springs", "Potrerillos lake"]),
            day("Wednesday 14", &["Chacras de Coria", "Luján de Cuyo"]),
            day("Thursday 15", &["Lavalle", "Villavicencio"]),
            day("Friday 16", &["Tupungato"]),
            day("Saturday 17", &["Uspallata"]),
            day("Sunday 18", &["Maipú", "San Martín"]),
        ],
    });
    let screen = |lines: usize| {
        let rows = (0..lines).map(|nth| {
            json!({ "is": "row", "says": [format!("No. {}", 4_412 - nth), "29 Dec", "US$1,180.00", "waits for payment"] })
        });
        let top = [
            json!({ "is": "button", "says": ["Download the invoices of these months"], "step": "first-week" }),
            json!({ "is": "field", "says": ["From October to December"], "step": "person" }),
            json!({ "is": "link", "says": ["invoices-from-october-to-december-2026.pdf"], "step": "computer" }),
            json!({ "is": "text", "says": ["The link works for 7 days."] }),
        ];
        json!({ "name": "Invoices", "items": top.into_iter().chain(rows).collect::<Vec<_>>() })
    };
    let case = |when: &str, lines: usize| json!({ "when": when, "screen": screen(lines) });
    let screens = json!({
        "kind": "screens",
        "today": screen(8),
        "after": [
            case("the file is ready", 8),
            case("there is nothing in those months", 0),
            case("it takes more than a minute, so an email says when it is ready", 4),
            case("it fails", 2),
        ],
    });
    let branch =
        |answer: &str, then: &str, odd: bool| json!({ "answer": answer, "then": then, "odd": odd });
    let fork = json!({
        "kind": "fork",
        "question": "What did 40% or more of the 1,054 people who left in the last quarter do before they left?",
        "step": "half-hour",
        "branches": [
            branch("They never got to their first report", "Make the setup shorter. First idea.", false),
            branch("They used little and left at the prices", "Try a smaller plan. Second idea.", false),
            branch("They only looked around", "Change nothing in the product.", false),
            branch("They asked for help and nobody answered in the same day", "Answer first and build later.", false),
            branch("They moved to something their company already pays for", "Nothing to do.", false),
            branch("No reason reaches 40%", "Say so. More conversations would be another plan.", true),
            branch("Two reasons do", "The bigger one goes first, and the page shows both.", true),
        ],
    });
    [parts, tree, amounts, lanes, stages, route, screens, fork]
}

/// `value` with its keys in alphabetical order. Built with the whole workspace, an object keeps
/// them as they were written, and this crate alone sorts them.
fn in_order(value: Value) -> Value {
    match value {
        Value::Object(fields) => {
            let fields = fields.into_iter();
            let sorted: BTreeMap<_, _> = fields.map(|(name, it)| (name, in_order(it))).collect();
            Value::Object(sorted.into_iter().collect())
        }
        Value::Array(items) => items.into_iter().map(in_order).collect(),
        value => value,
    }
}

#[test]
fn every_card_reads_as_it_is_recorded() {
    let told = in_order(json!({ "cards": cards(), "drawings": drawings() }));
    let told = serde_json::to_string_pretty(&told).unwrap() + "\n";
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../testkit/data/plan_cards.json");
    if std::env::var_os(RECORDS).is_some() {
        std::fs::write(&file, &told).unwrap();
    }
    let recorded = std::fs::read_to_string(&file).unwrap_or_default();
    for (nth, (told, recorded)) in told.lines().zip(recorded.lines()).enumerate() {
        assert_eq!(
            told,
            recorded,
            "line {} of `plan_cards.json`: `{RECORDS}=1` writes the file again",
            nth + 1
        );
    }
    assert_eq!(told.lines().count(), recorded.lines().count());
}

fn body<'a>(card: &'a PlanCard, id: &str) -> &'a PlanBlockBody {
    let block = card.blocks.iter().find(|block| block.id == id);
    &block
        .unwrap_or_else(|| panic!("no `{id}` in the card"))
        .body
}

fn painted(card: &PlanCard) -> &Painted {
    match body(card, "picture") {
        PlanBlockBody::Picture { painted, .. } => painted,
        other => panic!("{other:?}"),
    }
}

/// `Time: about 4 min, estimated`, for each fact.
fn facts(card: &PlanCard) -> Vec<String> {
    let PlanBlockBody::Facts { facts } = body(card, "facts") else {
        panic!("the facts are not facts");
    };
    let say = |fact: &PlanFact| match &fact.small {
        None => format!("{}: {}", fact.name, fact.value),
        Some(small) => format!("{}: {} / {small}", fact.name, fact.value),
    };
    facts.iter().map(say).collect()
}

#[test]
fn four_facts_say_how_long_how_much_what_and_how_far_back() {
    let ahead = build_review_ship();
    for (name, expected) in [
        (
            "word",
            [
                "Time: about 4 min / estimated",
                "Cost: about $0.15 / estimated",
                "Touches: 1 screen / and 1 file",
                "Undo: All of it / until you ship",
            ],
        ),
        (
            "fix",
            [
                "Time: about 15 min / estimated",
                "Cost: about $1.40 / estimated",
                "Touches: 3 files / and their tests",
                "Undo: All of it / one revert",
            ],
        ),
        (
            "move",
            [
                "Time: about 10 days / estimated, and it asks you 3 times",
                "Cost: $11 / then $64 more a month",
                "Touches: 2 databases / and 8 files",
                "Undo: Until step 7 / one switch, in a minute",
            ],
        ),
        (
            "study",
            [
                "Ready: Fri 15 January / after 5 days",
                "Cost: $620 / at most $1,040",
                "Touches: 30 people / one email each, and 14 of them talk",
                "Undo: Until Monday / emails cannot be unsent",
            ],
        ),
        (
            "shop",
            [
                "Opens: Sat 13 March / 6 days to spare",
                "Cost: $48,300 / at most $55,000",
                "Touches: 5 people / and 3 contracts",
                "Undo: Free until 11 January / then leaving costs the deposit, $6,400",
            ],
        ),
        (
            "trip",
            [
                "When: 14 to 16 April / Wednesday to Friday",
                "Cost: $3,708 / $412 each, at most $4,000",
                "Touches: 9 people / and 5 bookings",
                "Undo: Free until 20 March / then the hotel keeps $558",
            ],
        ),
    ] {
        let plan = plan(name);
        let telling = Telling {
            ahead: Some(&ahead),
            ..Telling::alone(&plan)
        };
        assert_eq!(facts(&telling.card()), expected, "{name}");
    }
}

/// Only a person can say that a step of somebody else is done, so the run comes back for each. One
/// that does not build the plan comes back for none.
#[test]
fn a_step_of_somebody_else_is_one_more_time_that_it_asks() {
    let builds = agents(1);
    let time = |others: usize, ahead: Option<&Ahead>| {
        let plan = changed("fix", |plan| {
            for step in 0..others {
                plan["steps"][step]["who"] = "Ana".into();
            }
        });
        let telling = Telling {
            ahead,
            ..Telling::alone(&plan)
        };
        facts(&telling.card()).remove(0)
    };
    for (others, ahead, says) in [
        (0, Some(&builds), "/ estimated"),
        (1, Some(&builds), "/ estimated, and it asks you once"),
        (3, Some(&builds), "/ estimated, and it asks you 3 times"),
        (3, None, "/ estimated"),
    ] {
        let time = time(others, ahead);
        assert!(time.ends_with(says), "{others}: {time}");
    }
}

/// The stop after a plan is told by what a yes does there, and counted with the ones of the plan.
#[test]
fn a_stop_says_who_answers_and_what_their_yes_does() {
    let (fix, plan) = (plan("fix"), plan("move"));
    let says = |who: &str, why: &str, ships: bool| {
        let ahead = Ahead {
            asks: Some(Asks {
                who: who.to_owned(),
                why: why.to_owned(),
                ships,
            }),
            ..build_review_ship()
        };
        let told = |plan| Telling {
            ahead: Some(&ahead),
            ..Telling::alone(plan)
        };
        let card = told(&plan).card();
        let PlanBlockBody::Steps(view) = body(&card, "steps") else {
            panic!("the steps are not steps");
        };
        let Some(StepRow::Person { who, what, .. }) = view.rows.last() else {
            panic!("it does not end with a person: {:?}", view.rows);
        };
        let time = |card: &PlanCard| facts(card).remove(0);
        assert_eq!(time(&told(&fix).card()), "Time: about 15 min / estimated");
        (format!("{who} {what}"), time(&card))
    };
    let days = |asks: &str| format!("Time: about 10 days / estimated, and it asks you {asks}");
    assert_eq!(
        says("You", "before opening a PR to main", true),
        (
            "You approve the change before opening a PR to main".to_owned(),
            days("3 times")
        )
    );
    assert_eq!(
        says("An approver", "before opening a PR to main", true),
        (
            "An approver has to approve the change before opening a PR to main".to_owned(),
            days("twice")
        )
    );
    assert_eq!(
        says("You", "to settle the findings", false).0,
        "You settle the findings"
    );
    assert_eq!(says("You", "at look", false).0, "You decide at look");
}

#[test]
fn what_is_left_of_a_limit_is_for_everybody() {
    let left = |name: &str| {
        let card = Telling::alone(&plan(name)).card();
        let PlanBlockBody::Money(money) = body(&card, "money") else {
            panic!("the money is not money");
        };
        money.cap.as_ref().map(|cap| cap.says.clone())
    };
    let says = |text: &str| Some(text.to_owned());
    assert_eq!(left("shop"), says("$6,700 to spare · $55,000 at most"));
    assert_eq!(
        left("trip"),
        says("For all 9: $292 to spare · $4,000 at most")
    );
}

#[test]
fn earlier_runs_and_the_real_work_take_the_place_of_the_guess() {
    let (fix, round_2) = (plan("fix"), plan("fix-round-2"));
    let (ahead, forecast) = (build_review_ship(), earlier_runs());
    let runs = |plan| Telling {
        ahead: Some(&ahead),
        forecast: Some(&forecast),
        limit: SpendLimit::only(Measure::Cost, usd(500).micros()),
        ..Telling::alone(plan)
    };
    let two = |telling: Telling<'_>| facts(&telling.card())[..2].to_vec();
    assert_eq!(
        two(runs(&fix)),
        [
            "Time: 20 to 30 min / from 20 past runs",
            "Cost: about $1.40 / the limit is $5",
        ]
    );
    let before = Before {
        plan: &fix,
        notes: None,
        picks: BTreeMap::new(),
    };
    let second = Telling {
        round: 2,
        before: Some(&before),
        ..runs(&round_2)
    };
    assert_eq!(
        two(second),
        [
            "Time: 25 to 35 min / was 20 to 30 min",
            "Cost: about $1.60 / was about $1.40",
        ]
    );
    let (building, built) = (fix_building(), fix_built());
    assert_eq!(
        two(Telling {
            stands: Stands::Building(&building),
            ..runs(&fix)
        }),
        [
            "Time: 11 min / of 20 to 30 min",
            "Cost: $0.58 / of about $1.40"
        ]
    );
    assert_eq!(
        facts(
            &Telling {
                stands: Stands::Built(&built),
                ..second
            }
            .card()
        ),
        [
            "Time: 27 min / planned 25 to 35 min",
            "Cost: $1.62 / planned about $1.60",
            "Touches: 6 files / 2 not in the plan",
            "Undo: All of it / nothing has left the branch",
        ]
    );
    let delivered = Progress {
        answered: true,
        over: true,
        delivered: Some("pull request #212".to_owned()),
        ..built
    };
    let card = Telling {
        stands: Stands::Built(&delivered),
        ..second
    }
    .card();
    assert_eq!(
        facts(&card)[3],
        "Undo: Revert one change / pull request #212"
    );
}

#[test]
fn a_machine_that_hides_prices_says_none() {
    let fix = plan("fix");
    let forecast = earlier_runs();
    let progress = fix_building();
    for stands in [Stands::Proposed, Stands::Building(&progress)] {
        let telling = Telling {
            forecast: Some(&forecast),
            limit: SpendLimit::only(Measure::Cost, usd(500).micros()),
            prices: Prices::Hidden,
            stands,
            ..Telling::alone(&fix)
        };
        let card = telling.card();
        assert_eq!(facts(&card)[1], "Cost: Not shown / on this machine");
        let around = Around {
            in_base: &|_| true,
            planned_by: None,
        };
        let all = json!([card, telling.panes(around)]).to_string();
        assert!(!all.contains('$'), "{all}");
    }
    // What a plan itself spends is what it is about, not what the agents cost.
    let shop = plan("shop");
    let telling = Telling {
        prices: Prices::Hidden,
        ..Telling::alone(&shop)
    };
    assert_eq!(facts(&telling.card())[1], "Cost: $48,300 / at most $55,000");
}

/// Reached by: `crates/domain/src/spend.rs`
#[test]
fn whatever_limits_the_run_is_said_beside_its_cost() {
    let (fix, forecast) = (plan("fix"), earlier_runs());
    let unknown = changed("fix", |plan| {
        plan.as_object_mut().unwrap().remove("work_cost");
    });
    let cost = |plan: &PlanDocument, forecast: Option<&Forecast>, limit| {
        let telling = Telling {
            forecast,
            limit,
            ..Telling::alone(plan)
        };
        facts(&telling.card()).remove(1)
    };
    let dollars = SpendLimit::only(Measure::Cost, usd(500).micros());
    let tokens = SpendLimit::only(Measure::Tokens, 40_000_000);
    let both = SpendLimit {
        tokens: tokens.tokens,
        ..dollars
    };
    for (limit, says) in [
        (dollars, "the limit is $5"),
        (tokens, "the limit is 40M tokens"),
        (both, "the limit is $5 or 40M tokens"),
    ] {
        assert_eq!(
            cost(&fix, Some(&forecast), limit),
            format!("Cost: about $1.40 / {says}")
        );
        assert_eq!(
            cost(&fix, None, limit),
            format!("Cost: about $1.40 / estimated, {says}")
        );
        assert_eq!(
            cost(&unknown, None, limit),
            format!("Cost: not known yet / too few past runs, {says}")
        );
    }
}

/// Somebody pays for both, so they read both before the yes.
#[test]
fn what_a_plan_buys_never_hides_what_its_agents_cost() {
    let around = Around {
        in_base: &|_| true,
        planned_by: None,
    };
    let told = |buys: i64, work: Value, built: bool| {
        let plan = changed("fix", |plan| {
            plan["money"] = json!({
                "currency": "$", "title": "The new servers", "total": buys,
                "rows": [{ "what": "Servers", "amount": buys }],
            });
            plan["work_cost"] = work;
            if !built {
                for step in plan["steps"].as_array_mut().unwrap() {
                    step["who"] = json!("Ana");
                }
            }
        });
        let telling = Telling::alone(&plan);
        let pane = telling.panes(around).cost;
        let rows = pane.rows.iter().map(|row| row.amount.clone());
        let pane = [vec![pane.title], rows.collect(), pane.notes].concat();
        (facts(&telling.card()).remove(1), pane.join(" / "))
    };
    let says = |fact: &str, pane: &str| (fact.to_owned(), pane.to_owned());
    assert_eq!(
        told(0, json!(12), true),
        says(
            "Cost: about $12 / estimated",
            "About $12 / Estimated by the planner. / The new servers: $0."
        )
    );
    assert_eq!(
        told(30, json!(12), true),
        says(
            "Cost: $30 / about $12 for the agents",
            "The new servers / $30 / Besides, about $12 for the agents."
        )
    );
    // Nobody can say what the work costs yet.
    assert_eq!(
        told(30, Value::Null, true),
        says("Cost: $30", "The new servers / $30")
    );
    assert_eq!(
        told(0, Value::Null, false),
        says("Cost: $0", "The new servers / $0")
    );
}

/// Reached by: `crates/domain/src/meter.rs`
#[test]
fn tokens_nobody_prices_are_never_left_out_of_what_a_plan_cost() {
    let fix = plan("fix");
    let around = Around {
        in_base: &|_| true,
        planned_by: None,
    };
    let read = |spent, is_built| {
        let progress = Progress {
            spent,
            ..fix_built()
        };
        let telling = Telling {
            stands: match is_built {
                true => Stands::Built(&progress),
                false => Stands::Building(&progress),
            },
            ..Telling::alone(&fix)
        };
        let pane = telling.panes(around).cost;
        let notes = pane.notes.join(" ");
        (facts(&telling.card()).remove(1), pane.title, notes)
    };
    let says = |fact: &str, title: &str, note: &str| {
        let notes = format!("{note} Planned about $1.40 by the planner.");
        (fact.to_owned(), title.to_owned(), notes)
    };
    assert_eq!(
        read(used_with(162, 2_100_000), true),
        says(
            "Cost: $1.62 / + 2.10M tokens",
            "It cost $1.62",
            "2.10M tokens more have no price."
        )
    );
    for (is_built, title) in [
        (true, "It used 2.10M tokens"),
        (false, "2.10M tokens so far"),
    ] {
        assert_eq!(
            read(used_with(0, 2_100_000), is_built),
            says(
                "Cost: 2.10M tokens / no price",
                title,
                "They have no price."
            )
        );
    }
}

#[test]
fn the_receipt_says_what_it_does_not_know() {
    let fix = plan("fix");
    let progress = Progress {
        spent: None,
        ..fix_built()
    };
    let around = Around {
        in_base: &|_| true,
        planned_by: None,
    };
    let built = Telling {
        stands: Stands::Built(&progress),
        ..Telling::alone(&fix)
    };
    assert_eq!(
        facts(&built.card())[1],
        "Cost: not known / planned about $1.40"
    );
    let cost = built.panes(around).cost;
    assert_eq!(cost.title, "What it cost");
    assert_eq!(
        cost.notes,
        [
            "Its price was not reported.",
            "Planned about $1.40 by the planner."
        ]
    );
    let nobody_guessed = changed("fix", |plan| {
        plan.as_object_mut().unwrap().remove("work_cost");
    });
    let built = Telling {
        plan: &nobody_guessed,
        ..built
    };
    assert_eq!(
        facts(&built.card())[1],
        "Cost: not known / its price was not reported"
    );
}

#[test]
fn earlier_runs_with_no_price_say_how_long_and_not_how_much() {
    let fix = changed("fix", |plan| {
        plan.as_object_mut().unwrap().remove("work_cost");
    });
    let around = Around {
        in_base: &|_| true,
        planned_by: None,
    };
    let of = |runs: &[Option<WorkCost>]| {
        let said = Said {
            length: 20 * MINUTE,
            work: 24 * MINUTE,
        };
        let runs = runs.iter().map(|cost| Built {
            said,
            took: 20 * MINUTE,
            after: 0,
            cost: *cost,
        });
        let forecast = Forecast::of(&runs.collect::<Vec<_>>());
        let telling = Telling {
            forecast: forecast.as_ref(),
            ..Telling::alone(&fix)
        };
        let cost = facts(&telling.card()).remove(1);
        (cost, telling.panes(around).cost.notes.remove(0))
    };
    let priced = Some(WorkCost {
        steps: usd(120),
        after: Usd::ZERO,
    });
    let says = |cost: &str, note: &str| (cost.to_owned(), note.to_owned());
    assert_eq!(
        of(&[]),
        says(
            "Cost: not known yet / too few past runs",
            "Nobody knows yet: too few past runs."
        )
    );
    assert_eq!(
        of(&[None; 4]),
        says(
            "Cost: not known yet / past runs have no price",
            "Nobody knows yet: past runs have no price."
        )
    );
    // The number of runs beside a price is the one of the runs that have it.
    assert_eq!(
        of(&[priced, None, priced, None, priced]).1,
        "From the last 3 runs of this workflow."
    );
}

#[test]
fn the_days_somebody_agreed_to_are_no_guess_about_agents() {
    let forecast = earlier_runs();
    for name in ["study", "shop", "trip"] {
        let plan = plan(name);
        let alone = Telling::alone(&plan);
        let runs = Telling {
            forecast: Some(&forecast),
            ..alone
        };
        assert_eq!(facts(&runs.card()), facts(&alone.card()), "{name}");
    }
    // One with a first day and no date to reach has its own days too.
    let days = changed("study", |plan| {
        plan.as_object_mut().unwrap().remove("date");
    });
    let alone = Telling::alone(&days);
    let runs = Telling {
        forecast: Some(&forecast),
        ..alone
    };
    assert_eq!(facts(&runs.card()), facts(&alone.card()));
}

#[test]
fn a_plan_with_a_date_says_how_late_it_goes() {
    let shop = plan("shop");
    let when = |step: &str, ended: u64| {
        let progress = Progress {
            now: ended * SECS_PER_DAY,
            steps: [(id(step), worked(0, Some(ended * SECS_PER_DAY)))].into(),
            ..Progress::default()
        };
        let card = Telling {
            stands: Stands::Building(&progress),
            ..Telling::alone(&shop)
        }
        .card();
        let PlanBlockBody::Picture { painted, .. } = body(&card, "picture") else {
            panic!("the shop has no calendar");
        };
        let Painted::Calendar(view) = painted else {
            panic!("the shop has no calendar");
        };
        let asked = view.rows.iter().find_map(|row| match row {
            StepRow::Person { when, .. } => when.clone(),
            _ => None,
        });
        (facts(&card).remove(0), asked.unwrap())
    };
    let says = |fact: &str, asked: &str| (fact.to_owned(), asked.to_owned());
    // Two days late on the first step take two of the six days that were free.
    assert_eq!(
        when("check-place", 6),
        says("Opens: Sat 13 March / 6 days to spare", "Monday 11 January")
    );
    assert_eq!(
        when("check-place", 9),
        says(
            "Opens: Sat 13 March / 4 days to spare",
            "Wednesday 13 January, 2 days late"
        )
    );
    let opens = |ended| when("check-place", ended).0;
    assert_eq!(opens(16), "Opens: Sat 13 March / no days to spare");
    assert_eq!(opens(19), "Opens: Sat 13 March / 3 days late");
}

#[test]
fn a_plan_touches_what_its_steps_still_do() {
    let touches = |telling: &Telling<'_>| facts(&telling.card()).remove(2);
    // A step that names no change says where it may write.
    let places = changed("fix", |plan| {
        for step in plan["steps"].as_array_mut().unwrap() {
            step["changes"] = json!([]);
            step["scope"] = json!(["src/**", "docs/**"]);
        }
    });
    let alone = Telling::alone(&places);
    assert_eq!(
        touches(&alone),
        "Touches: 2 places / where its steps may write"
    );
    let around = Around {
        in_base: &|_| true,
        planned_by: None,
    };
    let rows = alone.panes(around).touches.rows;
    let rows = rows
        .iter()
        .map(|row| (&*row.says, &*row.what, row.steps.len()));
    let rows: Vec<_> = rows.collect();
    assert_eq!(
        rows,
        [
            ("may change", "tests/retry.rs", 2),
            ("may change", "src/**", 3),
            ("may change", "docs/**", 3),
        ]
    );

    // Nobody knows what a plan with no file left out, so it does not say that there is nothing.
    let nothing_else = |plan: &PlanDocument| {
        let touches = Telling::alone(plan).panes(around).touches;
        touches.nothing_outside.unwrap()
    };
    let inside = changed("fix", |plan| plan["outside"] = json!([]));
    assert_eq!(nothing_else(&inside), "Nothing outside this repository.");
    let nowhere = changed("trip", |plan| plan["outside"] = json!([]));
    assert_eq!(nothing_else(&nowhere), "Nothing it names.");

    // The guide is the only one of the three files that no other step touches.
    let fix = plan("fix");
    let by = LeftOutBy {
        who: "You".to_owned(),
        words: None,
    };
    let progress = Progress {
        left_out: [(id("guide"), by.clone())].into(),
        ..fix_building()
    };
    let telling = Telling {
        stands: Stands::Building(&progress),
        ..Telling::alone(&fix)
    };
    assert_eq!(touches(&telling), "Touches: 2 files / and their tests");
    let mut fewer = progress.clone();
    fewer.left_out.insert(id("attempt"), by);
    let of_one = Telling {
        stands: Stands::Building(&fewer),
        ..Telling::alone(&fix)
    };
    assert_eq!(touches(&of_one), "Touches: 1 file / and its tests");
    let rows = telling.panes(around).touches.rows;
    assert!(!rows.iter().any(|row| row.what == "docs/webhooks.md"));
}

/// A plan tells the changes worth reading, not each one. A file it only lets a step write is one
/// more that a yes changes, and one more test from before the run.
#[test]
fn a_file_counts_also_when_the_plan_does_not_tell_its_change() {
    let untold = changed("fix", |plan| {
        plan["steps"][0]["scope"] = json!(["src/**", "tests/delivery.rs", "tests/retry.rs"]);
        plan["steps"][1]["scope"] = json!(["src/attempt.rs", "tests/retry.rs", "jobs"]);
        plan["steps"][2]["changes"] = json!([]);
    });
    let there = tests_changed_by(&untold, None, &["tests/delivery.rs"]);
    let telling = Telling {
        existing_tests: Some(&there),
        ..Telling::alone(&untold)
    };
    let card = telling.card();
    assert_eq!(facts(&card)[2], "Touches: 4 files / and their tests");
    let (_, lines) = steps(&card);
    let files: Vec<_> = lines.iter().map(|line| line.files.join(", ")).collect();
    let of_each = [
        "src/retry.rs, tests/delivery.rs",
        "src/attempt.rs",
        "docs/webhooks.md",
    ];
    assert_eq!(files, of_each);
    let box_says = telling.approval(&Leeway::default(), None, Vec::new());
    assert!(
        box_says.starts.starts_with("Changes 4 files on a branch."),
        "{}",
        box_says.starts
    );

    let PlanBlockBody::First { rows } = body(&card, "first") else {
        panic!("not what goes first");
    };
    let test = rows
        .iter()
        .find(|row| row.what == "Step 1 changes an existing test.");
    let test = test.map(|row| row.why.as_str());
    assert_eq!(
        test,
        Some("`tests/delivery.rs`: the plan does not say how.")
    );

    let around = Around {
        in_base: &|path| path != "docs/webhooks.md",
        planned_by: None,
    };
    let rows = telling.panes(around).touches.rows;
    let rows = rows.iter().map(|row| format!("{} {}", row.says, row.what));
    assert_eq!(
        rows.collect::<Vec<_>>(),
        [
            "changes src/retry.rs",
            "changes tests/retry.rs",
            "changes src/attempt.rs",
            "may change tests/delivery.rs",
            "may change jobs",
            "new docs/webhooks.md",
        ]
    );
}

/// Each file or place under `What it touches`: `new tests/a.rs [1, 2] its proof`.
fn touched_rows(telling: &Telling<'_>, in_base: &dyn Fn(&str) -> bool) -> Vec<String> {
    let around = Around {
        in_base,
        planned_by: None,
    };
    let rows = telling.panes(around).touches.rows.into_iter().map(|row| {
        let steps = row.steps.iter().map(|step| step.number.to_string());
        let steps = steps.collect::<Vec<_>>().join(", ");
        let note = row.note.map_or_else(String::new, |note| format!(" {note}"));
        format!("{} {} [{steps}]{note}", row.says, row.what)
    });
    rows.collect()
}

/// A plan of one step that tells three changes, may write in two directories and is proven by two
/// files: `checks/own.rs`, which it writes itself, and `checks/ahead.rs`, which came before it.
fn one_step_with_places() -> (PlanDocument, SpecDocument) {
    let plan = changed("word", |plan| {
        plan["steps"] = json!([{
            "id": "cap", "title": "Cap it", "does": "It caps it.", "takes": "5m",
            "scope": ["src/**", "gen/**"],
            "criteria": [
                { "cmd": "check", "proves": "It is capped", "proof": ["checks/own.rs"] },
            ],
            "changes": [
                { "at": "src/retry.rs", "what": "The limit" },
                { "at": "src/wait.rs", "what": "Goes to the clock" },
                { "at": "docs/a.md", "what": "Tells the limit" },
            ],
        }]);
    });
    let ahead = json!({ "tasks": { "cap": { "tests": [], "files": [
        { "path": "checks/ahead.rs", "content": "" },
    ] } } });
    (plan, serde_json::from_value(ahead).unwrap())
}

#[test]
fn what_a_plan_touches_has_its_proofs_and_every_place_it_may_write_in() {
    let (plan, ahead) = one_step_with_places();
    let telling = Telling {
        proofs: Some(&ahead),
        ..Telling::alone(&plan)
    };
    let told = [
        "changes src/retry.rs [1] The limit",
        "changes src/wait.rs [1] Goes to the clock",
        "new docs/a.md [1] Tells the limit",
    ];
    assert_eq!(
        touched_rows(&telling, &|path| path.starts_with("src/")),
        [
            &told[..],
            &[
                "new checks/ahead.rs [1] its proof",
                "new checks/own.rs [1] its proof",
                "may change gen/** [1] where it may write",
            ]
        ]
        .concat()
    );
    // Who wrote a proof ahead did change it. Whether the step changes its own nobody knows yet.
    let there = touched_rows(&telling, &|path| path != "docs/a.md");
    assert_eq!(
        there[3..5],
        [
            "changes checks/ahead.rs [1] its proof",
            "may change checks/own.rs [1] its proof",
        ]
    );
}

/// A place says where a step may write, and no longer matters once it did.
#[test]
fn a_built_plan_touches_what_did_change() {
    let (plan, ahead) = one_step_with_places();
    let rows = |changed: Option<&[TouchedFile]>| {
        let progress = Progress {
            now: 5 * MINUTE,
            steps: [(id("cap"), worked(0, Some(5 * MINUTE)))].into(),
            named: changed.map(Into::into),
            ..Progress::default()
        };
        let telling = Telling {
            stands: Stands::Built(&progress),
            proofs: Some(&ahead),
            ..Telling::alone(&plan)
        };
        touched_rows(&telling, &|_| true)
    };
    let moved = |was: &str, path: &str| TouchedFile {
        was: Some(was.to_owned()),
        ..touched(path, FileFate::Changed)
    };
    let mut changed = vec![
        touched("checks/ahead.rs", FileFate::Added),
        // The plan tells of it by the name it had.
        moved("src/wait.rs", "src/clock.rs"),
        touched("src/old.rs", FileFate::Removed),
        touched("src/retry.rs", FileFate::Changed),
        moved("src/one.rs", "src/two.rs"),
    ];
    let told = [
        "changed src/retry.rs [1] The limit",
        "removed src/wait.rs [1] Goes to the clock",
        "not changed docs/a.md [1] Tells the limit",
        "added checks/ahead.rs [1] its proof",
    ];
    let untold = [
        "added src/clock.rs [1]",
        "removed src/old.rs [1]",
        "changed src/two.rs [1] was src/one.rs",
    ];
    assert_eq!(rows(Some(&changed)), [&told[..], &untold].concat());

    // More than somebody reads one by one.
    let many = |place: &str| {
        let files = (0..13).map(|n| touched(&format!("{place}/{n}.rs"), FileFate::Added));
        files.collect::<Vec<_>>()
    };
    changed.extend(many("gen"));
    changed.extend(many("src/more"));
    let in_both = [
        "changed gen/** [1] 13 files",
        "changed src/** [1] 16 more files",
    ];
    assert_eq!(rows(Some(&changed)), [&told[..], &in_both].concat());

    let unknown = rows(None);
    assert_eq!(unknown[0], "changes src/retry.rs [1] The limit");
    assert_eq!(unknown[5], "may change gen/** [1] where it may write");
}

fn order(card: &PlanCard) -> Vec<&str> {
    card.blocks.iter().map(|block| block.id.as_str()).collect()
}

#[test]
fn a_card_opens_with_what_its_reader_wants_to_know_then() {
    let fix = plan("fix");
    let (building, built) = (fix_building(), fix_built());
    let at = |stands| {
        Telling {
            stands,
            ..Telling::alone(&fix)
        }
        .card()
    };
    let proposed = [
        "claim", "why", "picture", "facts", "first", "outcomes", "how", "steps", "choices",
        "risks", "limits", "source",
    ];
    assert_eq!(order(&at(Stands::Proposed)), proposed);
    assert_eq!(order(&at(Stands::Settled)), proposed);
    assert_eq!(
        order(&at(Stands::Building(&building))),
        [
            "claim", "why", "steps", "picture", "facts", "outcomes", "how", "choices", "risks",
            "limits", "source",
        ]
    );
    assert_eq!(
        order(&at(Stands::Built(&built))),
        [
            "differs", "claim", "why", "picture", "facts", "outcomes", "how", "steps", "choices",
            "risks", "limits", "source",
        ]
    );
    // The dates are the steps, so no card has both.
    assert_eq!(
        order(&Telling::alone(&plan("shop")).card()),
        [
            "claim", "why", "picture", "facts", "first", "outcomes", "money", "choices", "risks",
            "limits", "source",
        ]
    );
    // What has nothing to say says so in one line, and a card this short has no index.
    let word = Telling::alone(&plan("word")).card();
    assert_eq!(
        order(&word),
        ["claim", "why", "picture", "facts", "steps", "nothing", "source"]
    );
    assert!(word.blocks.iter().all(|block| block.index.is_none()));
}

#[test]
fn a_run_that_ended_says_its_plan_stopped() {
    let fix = plan("fix");
    let mut progress = fix_building();
    progress.over = true;
    for id in [id("attempt"), id("guide")] {
        let step = progress.steps.get_mut(&id).unwrap();
        step.state = PlanStepState::Failed;
        step.worked = Worked::At(Began::first(9 * MINUTE, Some(11 * MINUTE)));
    }
    let card = Telling {
        stands: Stands::Building(&progress),
        ..Telling::alone(&fix)
    }
    .card();
    assert_eq!(card.title, "Plan stopped");
    assert_eq!(card.says.unwrap(), "1 of 3 steps done, 2 failed");
}

#[test]
fn what_a_run_cut_is_not_finished_and_what_it_never_began_asks_nothing() {
    let plan = plan("move");
    let progress = move_cut_short();
    let telling = Telling {
        stands: Stands::Building(&progress),
        ahead: Some(&build_review_ship()),
        ..Telling::alone(&plan)
    };
    let card = telling.card();
    assert_eq!(card.says.as_deref(), Some("3 of 8 steps done, 1 stopped"));
    let (view, lines) = steps(&card);
    let states: Vec<_> = lines.iter().map(|step| step.state).collect();
    let (done, waits) = (PlanStepState::Done, PlanStepState::Pending);
    assert_eq!(
        states,
        [
            done,
            done,
            done,
            PlanStepState::Stopped,
            waits,
            waits,
            waits,
            waits
        ]
    );
    let says: Vec<_> = lines[3..5].iter().map(|step| step.says.last()).collect();
    assert_eq!(
        says,
        [Some(&"stopped".to_owned()), Some(&"not started".to_owned())]
    );
    // It was cut when the run ended, and nothing after it has a place in time.
    let marks: Vec<_> = lines[3].bars.iter().map(|bar| (bar.mark, bar.to)).collect();
    assert_eq!(marks, [(LaneMark::Stopped, Share::WHOLE)]);
    assert!(lines[4..]
        .iter()
        .all(|step| step.bars.is_empty() && step.when.is_none()));
    let asks = |row: &StepRow| matches!(row, StepRow::Person { .. } | StepRow::After { .. });
    assert!(!view.rows.iter().any(asks));
}

#[test]
fn a_run_that_ended_leaves_what_it_was_at_where_it_was() {
    let fix = plan("fix");
    let mut progress = fix_building();
    progress.now = 12 * MINUTE;
    progress.over = true;
    let second = progress.steps.get_mut(&id("attempt")).unwrap();
    *second = worked(9 * MINUTE, None);
    let cut = Telling {
        stands: Stands::Building(&progress),
        ..Telling::alone(&fix)
    };
    // The plan gave it 8 minutes.
    let card = cut.card();
    let (_, lines) = steps(&card);
    assert_eq!(lines[1].when.as_deref(), Some("3 min"));
    assert_eq!(checked(&cut, 1), "Step 2 was not finished");
    // A proof that fails says more than that.
    let mut failed = progress.clone();
    let second = failed.steps.get_mut(&id("attempt")).unwrap();
    (second.state, second.proof) = (PlanStepState::Failed, TaskProof::Fails);
    let failed = Telling {
        stands: Stands::Building(&failed),
        ..Telling::alone(&fix)
    };
    assert_eq!(checked(&failed, 1), "Its proof fails");
}

#[test]
fn a_step_tried_again_shows_the_time_of_every_try() {
    let fix = plan("fix");
    let mut progress = fix_building();
    let again = Began {
        failed: vec![Stretch {
            from: 9 * MINUTE,
            to: 12 * MINUTE,
        }],
        at: 14 * MINUTE,
        ended: Some(19 * MINUTE),
    };
    let step = progress.steps.get_mut(&id("attempt")).unwrap();
    (step.state, step.worked) = (PlanStepState::Done, Worked::At(again));
    progress.now = 20 * MINUTE;
    let card = Telling {
        stands: Stands::Building(&progress),
        ..Telling::alone(&fix)
    }
    .card();
    let (_, lines) = steps(&card);
    assert_eq!(lines[1].says, ["after 1", "second try"]);
    assert_eq!(lines[1].when.as_deref(), Some("8 min"));
    let marks: Vec<_> = lines[1].bars.iter().map(|bar| bar.mark).collect();
    assert_eq!(marks, [LaneMark::Failed, LaneMark::Done]);
}

#[test]
fn a_step_left_out_does_not_count_as_done() {
    let fix = plan("fix");
    let by = LeftOutBy {
        who: "You".to_owned(),
        words: None,
    };
    let says = |done: &[&str]| {
        let mut steps = fix_building().steps;
        steps.retain(|step, _| done.contains(&step.as_str()));
        for step in steps.values_mut() {
            step.state = PlanStepState::Done;
        }
        let progress = Progress {
            steps,
            left_out: [(id("cap"), by.clone())].into(),
            ..fix_building()
        };
        let telling = Telling {
            stands: Stands::Building(&progress),
            ..Telling::alone(&fix)
        };
        telling.card().says.unwrap()
    };
    assert_eq!(says(&[]), "3 steps left out");
    // Built for the plan of the round before, and still what this one asks for.
    assert_eq!(says(&["attempt"]), "1 of 1 step done, 2 left out");
}

/// What the row of an outcome says of how it is checked, by its place.
fn checked(telling: &Telling<'_>, nth: usize) -> String {
    match body(&telling.card(), "outcomes") {
        PlanBlockBody::Outcomes { rows, .. } => rows[nth].checked.clone(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn only_a_step_with_a_proof_proves_an_outcome() {
    let fix = plan("fix");
    assert_eq!(checked(&Telling::alone(&fix), 1), "Step 2 checks it");
    let unproven = changed("fix", |plan| {
        plan["steps"][1]["criteria"][0]["guard"] = json!(true);
    });
    let alone = Telling::alone(&unproven);
    assert_eq!(checked(&alone, 1), "Step 2 shows it");
    // Somebody else can write its test before it is built.
    let proofs: SpecDocument = serde_json::from_value(json!({
        "tasks": { "attempt": {
            "files": [{ "path": "tests/attempt.rs", "content": "" }],
            "tests": [{ "cmd": "cargo test attempt", "proves": "Attempt 64 gives a number" }],
        } },
    }))
    .unwrap();
    let ahead = Telling {
        proofs: Some(&proofs),
        ..alone
    };
    assert_eq!(checked(&ahead, 1), "Step 2 checks it");
}

/// What the round moved, one line for each row, with `→` before the block or the evidence it goes
/// to.
fn since(before: &PlanDocument, now: &PlanDocument, picks: &[(&str, &str)]) -> Vec<String> {
    let picks = picks
        .iter()
        .map(|(choice, option)| (id(choice), your_pick(option)));
    let before = Before {
        plan: before,
        notes: None,
        picks: picks.collect(),
    };
    let card = Telling {
        round: 2,
        before: Some(&before),
        ..Telling::alone(now)
    }
    .card();
    let PlanBlockBody::Since { rows } = body(&card, "since") else {
        panic!("not what moved");
    };
    let blocks = order(&card);
    let rows = rows.iter().map(|row| {
        let to = match &row.to {
            Some(PlanTarget::Block { block, .. }) => {
                assert!(
                    blocks.contains(&block.as_str()),
                    "`{block}` is not in the card"
                );
                format!(" → {block}")
            }
            Some(PlanTarget::Evidence { .. }) => " → evidence".to_owned(),
            Some(PlanTarget::Note { .. }) => " → note".to_owned(),
            None => String::new(),
        };
        format!("{}: {}{to}", row.what, row.says)
    });
    rows.collect()
}

#[test]
fn a_round_tells_every_part_it_moved_and_nothing_else() {
    let fix = plan("fix");
    let after = |change: fn(&mut Value)| since(&fix, &changed("fix", change), &[]);
    assert_eq!(since(&fix, &fix, &[]), ["Nothing: the plan is the same"]);
    // What its author read is not what it proposes.
    let read = |plan: &mut Value| plan["sources"]["read"] = json!(["src/retry.rs"]);
    assert_eq!(after(read), ["Nothing: the plan is the same"]);
    assert_eq!(
        after(|plan| plan["risks"][0]["then"] = json!("Raise it.")),
        ["Changed: the risks → risks"]
    );
    assert_eq!(
        after(|plan| plan["look_first"] = json!([])),
        ["Changed: what to look at first"]
    );
    assert_eq!(
        after(|plan| {
            plan["why"]["reason"] = json!("Three customers asked.");
            plan["limits"]["same"] = json!(["The first five tries."]);
            plan["meanwhile"] = json!("Nothing reaches customers.");
        }),
        ["Changed: the reason, the limits and what stays true until the next question"]
    );
    assert_eq!(
        after(|plan| {
            plan["steps"][2]["undo"] = json!({ "costs": "one more release" });
            plan["outcomes"][0]["today"] = json!("17 minutes");
        }),
        [
            "Step 3: how it goes back → steps",
            "Also: today and after → outcomes"
        ]
    );
    assert_eq!(
        after(|plan| {
            let first = plan["steps"][1].take();
            plan["steps"][1] = plan["steps"][2].take();
            plan["steps"][2] = first;
        }),
        ["Changed: the order of the steps → steps"]
    );
}

#[test]
fn a_choice_is_yours_only_when_the_round_took_it() {
    let (fix, round_2) = (plan("fix"), plan("fix-round-2"));
    let taken = "Every 10 minutes after the first hour";
    let choice = |option| since(&fix, &round_2, &[("dead-address", option)]).remove(0);
    let says = |yours: &str| format!("Choice: {taken}{yours} → choices");
    assert_eq!(choice(taken), says(", your pick"));
    assert_eq!(choice("It stops after 17 tries"), says(""));
}

#[test]
fn a_round_that_moves_the_date_or_the_money_says_both_ends() {
    let shop = plan("shop");
    let later = changed("shop", |plan| {
        plan["date"]["on"] = json!("2027-03-20");
        plan["steps"][7]["ask_first"]["on"] = json!("2027-03-15");
        plan["money"]["rows"][0]["amount"] = json!(18_017.5);
        plan["money"]["total"] = json!(48_817.5);
    });
    let rows = since(&shop, &later, &[]);
    let told = |what: &str| rows.iter().find(|row| row.starts_with(what)).cloned();
    assert_eq!(
        told("Opens").as_deref(),
        Some("Opens: Sat 20 March, not Sat 13 March → facts")
    );
    assert_eq!(told("Cost").as_deref(), Some("Cost: $517.50 more → facts"));
    // Its date is what it says of its time: two days sooner is not two days more of work.
    assert_eq!(told("Time"), None);
    let sooner = changed("shop", |plan| plan["starts"] = json!("2027-01-02"));
    assert_eq!(
        since(&shop, &sooner, &[]),
        ["Starts: Sat 2 January, not Mon 4 January → facts"]
    );
    // It read `about 15 min`, and reads `about 25 min`.
    let fix = plan("fix");
    let longer = changed("fix", |plan| plan["steps"][1]["takes"] = json!("14m"));
    assert_eq!(
        since(&fix, &longer, &[]),
        [
            "Step 2: how long it takes → steps",
            "Time: 10 min more → facts"
        ]
    );
    // One currency cannot be taken away from another.
    let euros = changed("shop", |plan| plan["money"]["currency"] = json!("€"));
    assert_eq!(
        since(&shop, &euros, &[]),
        ["Cost: €48,300, not $48,300 → facts"]
    );
    // The same total made of other amounts.
    let moved = changed("shop", |plan| {
        plan["money"]["rows"][0]["what"] = json!("The building work, painted");
    });
    assert_eq!(since(&shop, &moved, &[]), ["Changed: the money → money"]);
}

/// What `What differs` says happened, and why.
fn differs(card: &PlanCard) -> Vec<(&str, &str)> {
    let PlanBlockBody::Differs { rows } = body(card, "differs") else {
        panic!("not what differs");
    };
    let rows = rows.iter();
    rows.map(|row| (row.what.as_str(), row.why.as_str()))
        .collect()
}

#[test]
fn what_differs_goes_from_a_lost_test_to_the_steps_left_out() {
    let plan = plan("move");
    let mut progress = move_built_with_steps_left_out();
    let report = progress.steps.get_mut(&id("report")).unwrap();
    report.also = changed_test(Review::Nobody);
    let card = Telling {
        stands: Stands::Built(&progress),
        ..Telling::alone(&plan)
    }
    .card();
    assert_eq!(card.says.as_deref(), Some("6 things differ"));
    let what: Vec<_> = differs(&card).into_iter().map(|(what, _)| what).collect();
    assert_eq!(
        what,
        [
            "Step 2 removed an existing test",
            "Step 6 changed an existing test",
            "Step 1 also added `migrations/0043_report.sql`",
            "Step 4 also changed `docs/backup.md`",
            "Fix findings also changed `src/billing/total.rs`",
            "Steps 7 and 8 were left out",
        ]
    );
}

#[test]
fn a_test_says_what_the_review_thinks_of_its_change() {
    let fix = plan("fix");
    for (review, says) in [
        (Review::Nobody, "No review looked at it."),
        (Review::NotYet, "The review has not looked at it yet."),
        (
            Review::Agrees("the wait is shorter now.".to_owned()),
            "The review agrees: the wait is shorter now.",
        ),
        (
            Review::Disagrees("30 is still too long.".to_owned()),
            "The review does not agree: 30 is still too long.",
        ),
        (Review::Before, "It changed again after the review."),
    ] {
        let mut progress = fix_built();
        for step in progress.steps.values_mut() {
            step.also.clear();
        }
        let first = progress.steps.get_mut(&id("cap")).unwrap();
        first.also = changed_test(review);
        let telling = Telling {
            stands: Stands::Built(&progress),
            ..Telling::alone(&fix)
        };
        let expected = "`tests/delivery.rs` expected the tenth try after 512 seconds. \
                        Now it expects 30.";
        assert_eq!(differs(&telling.card())[0].1, format!("{expected} {says}"));
        let around = Around {
            in_base: &|_| true,
            planned_by: None,
        };
        let pane = telling.panes(around).steps.remove(0);
        assert_eq!(pane.also[0].review.as_deref(), Some(says));
        assert_eq!(
            pane.also[0].why.as_deref(),
            Some(
                "It expected the tenth try after 512 seconds. Now it expects 30. \
                 It checked the old wait. With the limit in place it could no longer pass."
            )
        );
    }
}

#[test]
fn a_file_counts_once_and_only_when_somebody_touched_it() {
    let fix = plan("fix");
    let mut progress = fix_built();
    let touches = |progress: &Progress| {
        let telling = Telling {
            stands: Stands::Built(progress),
            ..Telling::alone(&fix)
        };
        facts(&telling.card())[2].clone()
    };
    assert_eq!(touches(&progress), "Touches: 6 files / 2 not in the plan");
    let again = changed_guide().remove(0);
    progress.others.push(("Fix findings".to_owned(), again));
    let first = progress.steps.get_mut(&id("cap")).unwrap();
    let refused = unplanned("AGENTS.md", Did::Without, "It names the old wait.");
    first.also.push(refused);
    assert_eq!(touches(&progress), "Touches: 6 files / 2 not in the plan");
    let card = Telling {
        stands: Stands::Built(&progress),
        ..Telling::alone(&fix)
    }
    .card();
    assert!(!differs(&card)
        .iter()
        .any(|(what, _)| what.contains("AGENTS.md")));
}

#[test]
fn a_file_several_steps_changed_is_one_row_that_names_them() {
    let fix = plan("fix");
    let mut progress = fix_built();
    let test = |expects: &str, review: Review| {
        Did::Changed(Some(TestChange {
            expected: Some("the tenth try after 30 seconds".to_owned()),
            expects: Some(expects.to_owned()),
            review,
        }))
    };
    let agrees = Review::Agrees("29 leaves room for the clock.".to_owned());
    let path = "tests/delivery.rs";
    let mut again = unplanned(path, test("29", agrees), "The clock drifts by one second.");
    again.answered_by = Some("Ana".to_owned());
    progress.others.push(("Fix findings".to_owned(), again));
    let card = Telling {
        stands: Stands::Built(&progress),
        ..Telling::alone(&fix)
    }
    .card();
    assert_eq!(card.says.as_deref(), Some("2 things differ"));
    let expected = "`tests/delivery.rs` expected the tenth try after 512 seconds. \
                    Now it expects 29. \
                    Fix findings also changed it, which Ana allowed: \
                    the clock drifts by one second. \
                    The review agrees: 29 leaves room for the clock.";
    assert_eq!(
        differs(&card)[0],
        ("Step 1 changed an existing test", expected)
    );
}

/// Nobody reads five hundred rows, and a test that moved is not one that is gone.
#[test]
fn a_file_that_moved_has_both_names_and_many_of_a_kind_are_one_row() {
    let fix = plan("fix");
    let mut progress = fix_built();
    for step in progress.steps.values_mut() {
        step.also.clear();
    }
    let mut moved = changed_test(Review::Nobody).remove(0);
    moved.was = Some("tests/old.rs".to_owned());
    let mut generated = unplanned("generated/api/", Did::Added, "The build writes them.");
    generated.several = Some(Several {
        files: 480,
        first: "generated/api/a.rs".to_owned(),
    });
    let first = progress.steps.get_mut(&id("cap")).unwrap();
    first.also = vec![moved, generated];
    let telling = Telling {
        stands: Stands::Built(&progress),
        ..Telling::alone(&fix)
    };
    let card = telling.card();
    assert_eq!(
        differs(&card),
        [
            (
                "Step 1 changed an existing test",
                "`tests/delivery.rs` (was `tests/old.rs`) expected the tenth try after 512 \
                 seconds. Now it expects 30. No review looked at it."
            ),
            (
                "Step 1 also added 480 files in `generated/api/`",
                "The build writes them."
            ),
        ]
    );
    assert_eq!(facts(&card)[2], "Touches: 6 files / 481 not in the plan");
    let PlanBlockBody::Differs { rows } = body(&card, "differs") else {
        panic!("not what differs");
    };
    let opens = |nth: usize| match &rows[nth].link.to {
        PlanTarget::Evidence {
            evidence: PlanEvidence::Change { path },
        } => (rows[nth].link.label.as_str(), path.as_str()),
        other => panic!("it opens {other:?}"),
    };
    assert_eq!(opens(0), ("See the change", "tests/delivery.rs"));
    assert_eq!(opens(1), ("See the first one", "generated/api/a.rs"));
}

/// It is all a person reads of it before they ship, so the first file is the one that matters most.
#[test]
fn the_question_that_ships_says_how_many_files_and_opens_the_first() {
    let gone = || {
        let mut file = changed_test(Review::Nobody).remove(0);
        file.path = "tests/gone.rs".to_owned();
        file.did = Did::Removed(None);
        file
    };
    let lost_test = || Unplanned {
        did: Did::Removed(Some(TestChange {
            expected: None,
            expects: None,
            review: Review::Nobody,
        })),
        ..gone()
    };
    let test = || changed_test(Review::Nobody).remove(0);
    let guide = || changed_guide().remove(0);
    let without = || unplanned("AGENTS.md", Did::Without, "It names the old wait.");
    let many = Unplanned {
        several: Some(Several {
            files: 40,
            first: "generated/a.rs".to_owned(),
        }),
        ..unplanned("generated/", Did::Added, "The build writes them.")
    };
    for (files, says) in [
        (vec![], None),
        (vec![without()], None),
        (
            vec![guide()],
            Some(("One file was not in the plan.", "docs/limits.md")),
        ),
        (
            vec![test()],
            Some((
                "One file was not in the plan. It is an existing test.",
                "tests/delivery.rs",
            )),
        ),
        (
            vec![guide(), test()],
            Some((
                "Two files were not in the plan. One is an existing test.",
                "tests/delivery.rs",
            )),
        ),
        (
            vec![test(), lost_test(), test()],
            Some((
                "Two files were not in the plan. Both are existing tests.",
                "tests/gone.rs",
            )),
        ),
        (
            vec![many, test(), lost_test()],
            Some((
                "42 files were not in the plan. Two are existing tests.",
                "tests/gone.rs",
            )),
        ),
    ] {
        let caution = telling::caution(&files);
        let read = caution
            .as_ref()
            .map(|it| (it.says.as_str(), it.opens.as_str()));
        assert_eq!(read, says);
    }
}

#[test]
fn what_differs_names_who_approved_and_who_allowed() {
    let fix = plan("fix");
    let mut progress = fix_built();
    let first = progress.steps.get_mut(&id("cap")).unwrap();
    first.also[0].answered_by = Some("Ana".to_owned());
    let heading = |approved| {
        let telling = Telling {
            stands: Stands::Built(&progress),
            approved,
            ..Telling::alone(&fix)
        };
        let card = telling.card();
        assert!(differs(&card)[0]
            .1
            .contains("Now it expects 30. Ana allowed it. The review"));
        card.blocks[0].heading.clone().unwrap()
    };
    assert_eq!(
        [Approval::Reader, Approval::Another, Approval::Nobody].map(heading),
        [
            "What differs from the plan you approved",
            "What differs from the approved plan",
            "What differs from the plan",
        ]
    );
    let telling = Telling {
        stands: Stands::Built(&progress),
        ..Telling::alone(&fix)
    };
    let around = Around {
        in_base: &|_| true,
        planned_by: None,
    };
    assert_eq!(
        telling.panes(around).steps[0].also[0].heading,
        "An existing test it also changed, which Ana allowed"
    );
}

#[test]
fn a_step_left_out_takes_with_it_the_ones_that_wait_for_it() {
    let plan = plan("move");
    let by = LeftOutBy {
        who: "Ana".to_owned(),
        words: None,
    };
    let mut done = move_done_to_the_report();
    done.retain(|step, _| ["create", "write-both", "copy"].contains(&step.as_str()));
    let progress = Progress {
        now: 43 * HOUR,
        steps: done,
        left_out: [(id("compare"), by)].into(),
        ..Progress::default()
    };
    let telling = Telling {
        stands: Stands::Building(&progress),
        ..Telling::alone(&plan)
    };
    let card = telling.card();
    assert_eq!(card.says.as_deref(), Some("3 of 3 steps done, 5 left out"));
    let (view, lines) = steps(&card);
    let says: Vec<_> = lines.iter().map(|step| step.says.join(", ")).collect();
    let with = "left out with 3";
    assert_eq!(says[2..], ["left out", "after 2", with, with, with, with]);
    // The questions went with their steps, and so did what nothing takes back.
    let asks = |row: &StepRow| matches!(row, StepRow::Person { .. } | StepRow::Line { .. });
    assert!(!view.rows.iter().any(asks));
    assert_eq!(facts(&card)[3], "Undo: All of it / one switch, in a minute");
    let around = Around {
        in_base: &|_| true,
        planned_by: None,
    };
    let panes = telling.panes(around).steps;
    let why: Vec<_> = panes.iter().map(|pane| pane.left_out.as_deref()).collect();
    let with = Some("It waits for step 3, which was left out.");
    assert_eq!(why[2..5], [Some("Ana left it out."), None, with]);
}

#[test]
fn an_outcome_no_step_brings_any_more_says_so() {
    let plan = plan("move");
    let checks = |stands| {
        let card = Telling {
            stands,
            ..Telling::alone(&plan)
        }
        .card();
        let PlanBlockBody::Outcomes { rows, .. } = body(&card, "outcomes") else {
            panic!("not the outcomes");
        };
        rows.iter().map(|row| row.checked.clone()).take(2).collect()
    };
    let before: Vec<String> = checks(Stands::Proposed);
    assert_eq!(
        before,
        ["The first night after step 8 shows it", "Step 8 shows it"]
    );
    let progress = move_built_with_steps_left_out();
    let after: Vec<String> = checks(Stands::Built(&progress));
    assert_eq!(after, ["Step 8 was left out", "Step 8 was left out"]);
}

/// It gets worse where it comes true. Without the step that brings it, it stays as it is today.
#[test]
fn what_does_not_come_true_is_no_worse() {
    let plan = plan("fix-round-2");
    let worse = |left_out: &[&str]| {
        let by = LeftOutBy {
            who: "You".to_owned(),
            words: None,
        };
        let left_out = left_out.iter().map(|step| (id(step), by.clone()));
        let progress = Progress {
            left_out: left_out.collect(),
            ..Progress::default()
        };
        let card = Telling {
            stands: Stands::Building(&progress),
            ..Telling::alone(&plan)
        }
        .card();
        let PlanBlockBody::Outcomes { rows, .. } = body(&card, "outcomes") else {
            panic!("not the outcomes");
        };
        let mut rows = rows.iter();
        let row = rows.find(|row| row.what == "Tries in 3 days, if nobody answers");
        let row = row.unwrap();
        (row.worse, row.stands)
    };
    assert_eq!(worse(&[]), (true, OutcomeStands::Open));
    assert_eq!(worse(&["cap"]), (false, OutcomeStands::Dropped));
}

#[test]
fn a_test_the_plan_changes_is_told_before_the_yes() {
    let expects = |at: &str, what: &str| json!({ "at": at, "what": what });
    let changing = |changes: &[Value]| {
        changed("fix", |plan| {
            let told = plan["steps"][0]["changes"].as_array_mut().unwrap();
            told.retain(|change| change["at"] == "src/retry.rs");
            told.extend(changes.iter().cloned());
        })
    };
    let row = |telling: &Telling<'_>| {
        let card = telling.card();
        let PlanBlockBody::First { rows } = body(&card, "first") else {
            panic!("not what goes first");
        };
        let mut rows = rows.iter();
        let row = rows.find(|row| row.what.starts_with("Step 1 changes"))?;
        Some((format!("{} {}", row.what, row.why), row.changed))
    };
    let there = ["tests/a.rs", "tests/b.rs", "tests/c.rs", "tests/retry.rs"];
    let says = |changes: &[Value], ahead: Option<&SpecDocument>| {
        let plan = changing(changes);
        let tests = tests_changed_by(&plan, ahead, &there);
        let telling = Telling {
            proofs: ahead,
            existing_tests: Some(&tests),
            ..Telling::alone(&plan)
        };
        row(&telling).map(|(says, _)| says)
    };
    let a = expects("tests/a.rs", "The tenth try comes after 30 seconds");
    let b = expects("tests/b.rs", "All of them take 3 minutes.");
    let c = expects("tests/c.rs", "Nothing waits longer.");
    let one =
        "Step 1 changes an existing test. `tests/a.rs`: The tenth try comes after 30 seconds.";
    assert_eq!(says(slice::from_ref(&a), None).as_deref(), Some(one));
    // Two pieces of one file.
    let again = expects("tests/a.rs", "So does the eleventh.");
    let twice = format!("{one} So does the eleventh.");
    assert_eq!(says(&[a.clone(), again], None), Some(twice));
    assert_eq!(
        says(&[a.clone(), b.clone()], None).as_deref(),
        Some(
            "Step 1 changes 2 existing tests. `tests/a.rs`: The tenth try comes after 30 seconds. \
             `tests/b.rs`: All of them take 3 minutes."
        )
    );
    assert_eq!(
        says(&[a.clone(), b, c], None).as_deref(),
        Some("Step 1 changes 3 existing tests. `tests/a.rs`, `tests/b.rs` and `tests/c.rs`.")
    );
    // A file the step writes for the first time is no test that was there, and nobody can say yet
    // what the proof it writes for itself does to one.
    let new = expects("tests/new.rs", "The tenth try comes after 30 seconds.");
    assert_eq!(says(&[new], None), None);
    let own = expects("tests/retry.rs", "The tenth try comes after 30 seconds.");
    assert_eq!(says(&[own], None), None);
    // One that another step wrote ahead is there to read.
    let ahead = |content: &str| -> SpecDocument {
        let file = json!({ "path": "tests/retry.rs", "content": content });
        serde_json::from_value(json!({ "tasks": { "cap": { "files": [file], "tests": [] } } }))
            .unwrap()
    };
    assert_eq!(
        says(&[], Some(&ahead("it expects 30\n"))).as_deref(),
        Some("Step 1 changes an existing test. `tests/retry.rs`: its proof shows what it expects now.")
    );
    let adds = ahead(&format!("{SAID_THERE}it expects 30\n"));
    assert_eq!(says(&[], Some(&adds)), None);

    // The round before said it with the same words, or it did not.
    let plan = changing(&[a]);
    let tests = tests_changed_by(&plan, None, &there);
    let is_new = |before: &PlanDocument| {
        let before = Before {
            plan: before,
            notes: None,
            picks: BTreeMap::new(),
        };
        let telling = Telling {
            round: 2,
            before: Some(&before),
            existing_tests: Some(&tests),
            ..Telling::alone(&plan)
        };
        row(&telling).unwrap().1
    };
    assert!(!is_new(&plan));
    assert!(is_new(&changing(&[])));
}

#[test]
fn a_round_another_one_replaced_says_which() {
    let fix = plan("fix");
    let card = Telling {
        stands: Stands::Replaced(2),
        ..Telling::alone(&fix)
    }
    .card();
    assert_eq!(card.title, "Plan, round 1");
    assert_eq!(card.says.as_deref(), Some("replaced by round 2"));
    assert_eq!(card.standing, PlanStanding::Replaced);
    let proposed = Telling::alone(&fix).card();
    assert_eq!(proposed.standing, PlanStanding::Proposed);
    let proposed: Vec<_> = proposed.blocks.into_iter().map(|b| b.id).collect();
    let kept: Vec<_> = card.blocks.into_iter().map(|b| b.id).collect();
    assert_eq!(kept, proposed);
}

/// The steps of a card, with nothing between them.
fn steps(card: &PlanCard) -> (&StepsView, Vec<&StepLine>) {
    let PlanBlockBody::Steps(view) = body(card, "steps") else {
        panic!("not the steps");
    };
    let lines = view.rows.iter().filter_map(|row| match row {
        StepRow::Step(step) => Some(step),
        _ => None,
    });
    (view, lines.collect())
}

/// The day all of a plan happens on would tell no step from another.
#[test]
fn a_plan_of_one_day_says_how_long_each_step_takes() {
    let one_day = changed("fix", |plan| plan["starts"] = "2027-03-01".into());
    let two_days = changed("fix", |plan| {
        plan["starts"] = "2027-03-01".into();
        plan["steps"][2]["not_before"] = "2027-03-02".into();
    });
    let when = |plan: &PlanDocument| {
        let card = Telling::alone(plan).card();
        let (view, steps) = steps(&card);
        let ticks = view.ticks.iter().map(|tick| tick.label.clone());
        let when = steps.iter().filter_map(|step| step.when.clone());
        (when.collect::<Vec<_>>(), ticks.collect::<Vec<_>>())
    };
    assert_eq!(when(&one_day), when(&plan("fix")));
    assert_eq!(when(&two_days).0, ["Mon", "Mon", "Tue"]);
}

/// An author starts each text of theirs as they like, and it goes on inside a line of the card. A
/// name keeps its capital there: it is a word the plan never writes small, or the one of somebody
/// who does a step.
#[test]
fn the_words_of_an_author_go_on_inside_a_line() {
    let trip = |ask: Value, costs: &str, missed: &str| {
        let plan = changed("trip", |plan| {
            plan["steps"][3]["ask_first"] = ask;
            plan["steps"][3]["undo"] = json!({ "costs": costs });
            plan["sources"]["missed"] = json!([missed]);
            plan["steps"][0]["does"] = "Ask about prices after the hotel answers.".into();
        });
        let card = Telling::alone(&plan).card();
        let (view, _) = steps(&card);
        let mut says: Vec<String> = Vec::new();
        for row in &view.rows {
            match row {
                StepRow::Person {
                    who, what, when, ..
                } => {
                    says.push(format!("{who} {what}"));
                    says.extend(when.clone());
                }
                StepRow::Line { says: line, .. } => says.push(line.clone()),
                _ => {}
            }
        }
        let PlanBlockBody::Source { missed, .. } = body(&card, "source") else {
            panic!("the sources are not sources");
        };
        says.extend(missed.clone());
        says.extend(facts(&card).pop());
        says
    };
    assert_eq!(
        trip(
            json!({ "what": "Sign the price?", "when": "After the hotel answers." }),
            "The hotel keeps $558.",
            "Prices of the trains",
        ),
        [
            "You sign the price",
            "after the hotel answers",
            "From here, the hotel keeps $558",
            "Could not read prices of the trains",
            "Undo: Free until step 4 / then the hotel keeps $558",
        ]
    );
    assert_eq!(
        trip(
            json!({ "what": "Pay, or call it off", "when": "Irene has the money" }),
            "Irene loses $558",
            "Tomás and his calendar",
        ),
        [
            "You pay, or call it off",
            "Irene has the money",
            "From here, Irene loses $558",
            "Could not read Tomás and his calendar",
            "Undo: Free until step 4 / then Irene loses $558",
        ]
    );

    // A short plan writes a word once, and somebody can be called as a thing is.
    let kept = |kept: &str| {
        let plan = changed("word", |plan| {
            plan["limits"]["same"] = json!([kept]);
            plan["steps"][0]["does"] = "Grace marks the word, by the grace of nobody.".into();
            plan["steps"][0]["who"] = "Grace".into();
        });
        let card = Telling::alone(&plan).card();
        let PlanBlockBody::Nothing { text } = body(&card, "nothing") else {
            panic!("the plan says more of its limits");
        };
        text.clone()
    };
    let rest = "No choices were made for you. No risks found.";
    assert_eq!(
        kept("Everything the step does not name."),
        format!("Stays the same: everything the step does not name. {rest}")
    );
    assert_eq!(
        kept("Grace keeps her page."),
        format!("Stays the same: Grace keeps her page. {rest}")
    );
}

/// What an author writes of one thing stands beside a value, where nothing else is a sentence.
#[test]
fn the_words_of_an_author_beside_a_value_are_no_sentence() {
    let of_nobody = changed("trip", |plan| {
        plan["money"] = Value::Null;
        plan["work_cost"] = json!(0);
        plan["way_back"] = "Cancel the hotel before March.".into();
        plan["outside"] = json!([{ "what": "The guests", "note": "Each one says when they come.",
                     "touch": "changes", "count": 9, "unit": "person" }]);
        for step in plan["steps"].as_array_mut().unwrap() {
            step["undo"] = json!("free");
        }
    });
    let facts = facts(&Telling::alone(&of_nobody).card());
    // A guess of zero is no guess, and no agent works on this one.
    let expected = [
        "Cost: Nothing it names",
        "Touches: 9 people / each one says when they come",
        "Undo: All of it / cancel the hotel before March",
    ];
    assert_eq!(facts[1..], expected);
}

fn agents(at_once: usize) -> Ahead {
    Ahead {
        at_once: NonZeroUsize::new(at_once),
        ..Ahead::default()
    }
}

#[test]
fn a_step_that_waits_for_an_agent_says_so() {
    // Four steps that wait for nobody.
    let (_, page) = PLANS.iter().find(|(name, _)| *name == "page").unwrap();
    let mut page: Value = serde_json::from_str(page).unwrap();
    for step in page["steps"].as_array_mut().unwrap() {
        step["depends_on"] = json!([]);
    }
    let page: PlanDocument = serde_json::from_value(page).unwrap();
    let says = |at_once: usize| {
        let ahead = agents(at_once);
        let card = Telling {
            ahead: Some(&ahead),
            ..Telling::alone(&page)
        }
        .card();
        let (_, steps) = steps(&card);
        let first = |step: &&StepLine| step.says.first().cloned().unwrap_or_default();
        steps.iter().map(first).collect::<Vec<_>>()
    };
    let free = "when an agent is free";
    assert!(!says(4).contains(&free.to_owned()));
    assert_eq!(says(2)[2..], [free, free]);
    // One agent goes by the plan's order.
    assert_eq!(says(1)[1..], ["after 1", "after 2", "after 3"]);
}

#[test]
fn nobody_draws_when_a_step_happened_if_the_run_does_not_know() {
    let fix = plan("fix");
    let alone = agents(1);
    let mut progress = Progress {
        now: 12 * MINUTE,
        ..Progress::default()
    };
    let states = [
        PlanStepState::Done,
        PlanStepState::Running,
        PlanStepState::Pending,
    ];
    for (step, state) in fix.steps.iter().zip(states) {
        let step_progress = StepProgress {
            state,
            worked: match state {
                PlanStepState::Pending => Worked::NotYet,
                _ => Worked::Unseen,
            },
            ..worked(0, None)
        };
        progress.steps.insert(step.id.clone(), step_progress);
    }
    let card = Telling {
        stands: Stands::Building(&progress),
        ahead: Some(&alone),
        ..Telling::alone(&fix)
    }
    .card();
    let (view, steps) = steps(&card);
    assert!(view.ticks.is_empty() && view.key.is_empty() && view.now.is_none());
    assert!(steps.iter().all(|step| step.bars.is_empty()));
    let when: Vec<_> = steps.iter().map(|step| step.when.as_deref()).collect();
    assert_eq!(when, [None, Some("8 min"), Some("4 min")]);
}

/// The names over the lanes of the fix, or of another plan that began, `now` seconds in.
fn marks(plan: &PlanDocument, now: u64) -> Vec<String> {
    let first = plan.steps[0].id.clone();
    let progress = Progress {
        now,
        steps: [(first, worked(0, None))].into(),
        ..Progress::default()
    };
    let card = Telling {
        stands: Stands::Building(&progress),
        ..Telling::alone(plan)
    }
    .card();
    let ticks = steps(&card).0.ticks.iter();
    ticks.map(|tick| tick.label.clone()).collect()
}

#[test]
fn the_line_of_a_plan_has_five_marks_at_most() {
    let fix = plan("fix");
    // The unit once, on the last one. The one of now covers the marks beside it.
    assert_eq!(marks(&fix, 0), ["5", "10", "15 min"]);
    // A plan of minutes that takes hours goes on in hours.
    assert_eq!(marks(&fix, 4 * HOUR), ["0", "1", "2", "3 h"]);
    assert_eq!(marks(&fix, 5 * HOUR), ["0", "2", "4 h"]);
    assert_eq!(marks(&fix, 100 * HOUR), ["0", "24", "48", "72 h"]);
    // Weeks while they fit, and months after.
    let dated = |days: u64| {
        changed("fix", |plan| {
            plan["starts"] = json!("2027-01-04");
            plan["steps"][0]["takes"] = json!(format!("{days}d"));
        })
    };
    assert_eq!(
        marks(&dated(6), 0),
        ["Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
    );
    assert_eq!(marks(&dated(20), 0), ["11 Jan", "18 Jan"]);
    assert_eq!(marks(&dated(80), 0), ["1 Feb", "1 Mar"]);
}

#[test]
fn a_line_of_days_ends_on_the_last_one_when_its_marks_can() {
    let days = |days: u64| {
        changed("fix", |plan| {
            // The steps after it go on into one day more.
            plan["steps"][0]["takes"] = json!(format!("{}d", days - 1));
        })
    };
    assert_eq!(marks(&days(10), 0), ["Day 4", "7", "Day 10"]);
    assert_eq!(marks(&days(11), 0), ["Day 6", "Day 11"]);
    assert_eq!(marks(&days(12), 0), ["Day 4", "7", "Day 10"]);
}

#[test]
fn only_a_plan_a_note_can_still_change_offers_one() {
    let offers = |telling: Telling<'_>| {
        let card = serde_json::to_string(&telling.card()).unwrap();
        card.matches(r#""kind":"note""#).count()
    };
    for (name, _) in PLANS {
        let plan = plan(name);
        let progress = Progress::default();
        if name != "word" {
            assert!(offers(Telling::alone(&plan)) > 0, "{name}");
        }
        for stands in [
            Stands::Settled,
            Stands::Replaced(2),
            Stands::Building(&progress),
            Stands::Built(&progress),
        ] {
            let telling = Telling {
                stands,
                ..Telling::alone(&plan)
            };
            assert_eq!(offers(telling), 0, "{name}");
        }
    }
}

#[test]
fn what_nothing_takes_back_goes_first_when_its_author_does_not_name_it() {
    let mut plan = plan("move");
    let first = |plan: &PlanDocument| match body(&Telling::alone(plan).card(), "first") {
        PlanBlockBody::First { rows } => rows[0].what.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        first(&plan),
        "The way back ends at step 7. From then on the old table misses the newest invoices."
    );
    plan.look_first.remove(0);
    assert_eq!(
        first(&plan),
        "Nothing takes back step 7: Stop writing to the old one."
    );
    // The mark says whether this round brought it.
    let marked = |was: &PlanDocument| {
        let was = Before {
            plan: was,
            notes: None,
            picks: BTreeMap::new(),
        };
        let card = Telling {
            round: 2,
            before: Some(&was),
            ..Telling::alone(&plan)
        }
        .card();
        match body(&card, "first") {
            PlanBlockBody::First { rows } => rows[0].changed,
            other => panic!("{other:?}"),
        }
    };
    let mut other_words = plan.clone();
    other_words.why.reason = "Something else.".to_owned();
    assert!(!marked(&other_words));
    let mut could_go_back = plan.clone();
    could_go_back.steps[6].undo = Undo::Free;
    assert!(marked(&could_go_back));
}

#[test]
fn what_is_left_starts_after_what_already_happened() {
    let plan = plan("fix");
    // The first step took twice as long, and the other two have not begun.
    let progress = Progress {
        now: 20 * MINUTE,
        steps: [(id("cap"), worked(0, Some(18 * MINUTE)))].into(),
        ..Progress::default()
    };
    let card = Telling {
        stands: Stands::Building(&progress),
        ..Telling::alone(&plan)
    }
    .card();
    let PlanBlockBody::Steps(steps) = body(&card, "steps") else {
        panic!("the steps are not steps");
    };
    let bars = steps.rows.iter().filter_map(|row| match row {
        StepRow::Step(step) => Some((step.bars[0].from, step.bars[0].to)),
        _ => None,
    });
    let bars: Vec<_> = bars.collect();
    let now = steps.now.unwrap();
    assert!(bars[0].1 < now, "{bars:?} {now:?}");
    assert_eq!((bars[1].0, bars[2].0), (now, now));
}

/// How far two places of a map are, in kilometres, by the map's own scale.
fn km(map: &RouteMap, from: &str, to: &str) -> f64 {
    let spot = |name: &str| {
        let place = map.places.iter().find(|place| place.name == name).unwrap();
        (f64::from(place.at.x), f64::from(place.at.y))
    };
    let (from, to) = (spot(from), spot(to));
    let of_a_point = 10.0 / f64::from(map.scale.as_ref().unwrap().wide);
    (from.0 - to.0).hypot(from.1 - to.1) * of_a_point
}

#[test]
fn a_map_keeps_the_distances_of_the_ground() {
    let card = Telling::alone(&plan("trip")).card();
    let Painted::Route(map) = painted(&card) else {
        panic!("the trip has no map");
    };
    assert_eq!(map.scale.as_ref().unwrap().says, "10 km");
    let named = map.places.iter().filter(|place| place.label.is_some());
    assert_eq!(named.count(), 4, "there is room for every name");
    // As a line over the ground gives them, to half a kilometre.
    for (from, to, expected) in [
        ("Airport", "City", 8.4),
        ("City", "Potrerillos lake", 34.0),
        ("City", "Luján de Cuyo", 17.1),
    ] {
        let km = km(map, from, to);
        assert!((km - expected).abs() < 0.5, "{from} to {to}: {km}");
    }
}

#[test]
fn a_length_is_said_as_finely_as_it_is_known() {
    let said = |seconds: &[u64]| {
        let said = seconds.iter().map(|seconds| figures::length(*seconds));
        said.collect::<Vec<_>>()
    };
    assert_eq!(
        said(&[0, 20, 9 * MINUTE + 20, 89 * MINUTE]),
        ["1 min", "1 min", "9 min", "89 min"]
    );
    assert_eq!(
        said(&[100 * MINUTE, 3 * HOUR, 12 * HOUR + 20 * MINUTE, 23 * HOUR]),
        ["1 h 30 min", "3 h", "12 h", "23 h"]
    );
    assert_eq!(
        said(&[SECS_PER_DAY, 40 * HOUR, 10 * SECS_PER_DAY]),
        ["1 day", "2 days", "10 days"]
    );
}

#[test]
fn a_range_opens_outwards_and_room_is_rounded_down() {
    for (low, high, expected) in [
        (4 * MINUTE, 7 * MINUTE, "4 to 7 min"),
        (22 * MINUTE, 28 * MINUTE, "20 to 30 min"),
        (22 * MINUTE, 22 * MINUTE, "about 20 min"),
        (2 * MINUTE, 28 * MINUTE, "up to 30 min"),
        (80 * MINUTE, 130 * MINUTE, "1 h to 2 h 30 min"),
        (95 * MINUTE, 140 * MINUTE, "1 h 30 min to 2 h 30 min"),
        (2 * HOUR, 4 * HOUR, "2 to 4 h"),
        (30 * HOUR, 40 * HOUR, "1 to 2 days"),
    ] {
        let range = figures::Range::between(low, high);
        assert_eq!(range.to_string(), expected, "{low} {high}");
    }
    // Two of them are taken away as they are read: 30 minutes and 35.
    let range = |low: u64, high: u64| figures::Range::between(low * MINUTE, high * MINUTE);
    let more = Some(("5 min".to_owned(), true));
    assert_eq!(range(24, 31).longer_than(range(22, 28)), more);
    // The far end is the one that says by when.
    let more = Some(("10 min".to_owned(), true));
    assert_eq!(range(5, 20).longer_than(range(2, 10)), more);
    assert_eq!(range(23, 27).longer_than(range(21, 29)), None);
    for (seconds, scale, expected) in [
        (59, Scale::Minutes, None),
        (4 * MINUTE + 50, Scale::Minutes, Some("4 min to spare")),
        (100 * MINUTE, Scale::Hours, Some("1 h 30 min to spare")),
        (23 * HOUR, Scale::Days, None),
        (47 * HOUR, Scale::Dates, Some("1 day to spare")),
        (54 * SECS_PER_DAY, Scale::Dates, Some("7 weeks to spare")),
    ] {
        assert_eq!(
            figures::to_spare(seconds, scale).as_deref(),
            expected,
            "{seconds}"
        );
    }
}

#[test]
fn a_date_says_its_year_only_when_it_is_another() {
    let (january, march) = (date(2027, 1, 4), date(2027, 3, 13));
    let next = date(2028, 1, 2);
    assert_eq!(figures::key_date(march, None, 2027), "Sat 13 March");
    assert_eq!(figures::key_date(next, None, 2027), "Sun 2 January 2028");
    let may = date(2027, 5, 2);
    assert_eq!(
        figures::key_date(date(2027, 4, 30), Some(may), 2027),
        "30 April to 2 May"
    );
    assert_eq!(figures::days(january, date(2027, 1, 9), 2027), "4 to 9 Jan");
    assert_eq!(
        figures::days(january, date(2027, 2, 26), 2027),
        "4 Jan to 26 Feb"
    );
    assert_eq!(figures::days(january, january, 2027), "4 Jan");
}

#[test]
fn a_cost_nobody_paid_yet_is_rounded_as_a_guess_is() {
    let rough = |count| figures::money("$", figures::rough(usd(count)));
    let said = [1, 14, 97, 143, 996, 1_449, 4_830_049].map(rough);
    assert_eq!(
        said,
        ["$0.05", "$0.15", "$0.95", "$1.40", "$10", "$14", "$48,300"]
    );
    assert_eq!(figures::money("$", cents(-1_250)), "-$12.50");
}

#[test]
fn several_of_a_thing_take_its_plural() {
    let several = [
        "file",
        "person",
        "database",
        "copy",
        "day",
        "box",
        "branch",
        "phone call",
    ];
    assert_eq!(
        several.map(figures::plural),
        [
            "files",
            "people",
            "databases",
            "copies",
            "days",
            "boxes",
            "branches",
            "phone calls",
        ]
    );
}
