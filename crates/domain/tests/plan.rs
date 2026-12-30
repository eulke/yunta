//! Seven plans about seven kinds of work, read, checked, put in time and compared.
//!
//! Every surface shows these same plans in its own tests, so a plan that stops making sense fails
//! here first.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::num::NonZeroUsize;

use serde_json::{json, Value};
use yunta_domain::id::{TaskId, SECS_PER_DAY};
use yunta_domain::plan::check::{faults, PlanRule};
use yunta_domain::plan::forecast::{Built, Forecast, Pace, Said, WorkCost};
use yunta_domain::plan::rounds::{Moved, OutcomeMoved, StepMoved};
use yunta_domain::plan::schedule::{Asked, Began, Crew, Lived, Schedule};
use yunta_domain::plan::{Amount, PlanDocument};
use yunta_domain::spend::Usd;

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

fn written(name: &str) -> Value {
    let (_, json) = PLANS.iter().find(|(known, _)| *known == name).unwrap();
    serde_json::from_str(json).unwrap()
}

fn read(plan: Value) -> PlanDocument {
    serde_json::from_value(plan).unwrap_or_else(|why| panic!("the plan does not read: {why}"))
}

fn plan(name: &str) -> PlanDocument {
    read(written(name))
}

#[test]
fn seven_kinds_of_work_fit_one_document_and_none_has_a_fault() {
    for (name, _) in PLANS {
        let plan = plan(name);
        assert_eq!(
            serde_json::to_value(&plan).unwrap(),
            written(name),
            "{name}"
        );
        assert_eq!(faults(&plan), [], "{name}");
    }
    assert_eq!(faults(&PlanDocument::example()), []);
}

/// One line for each step: when it happens, how much room it has, and `end` for one that moves the
/// end, or a day somebody agreed to, when it ends later.
fn told(name: &str, unit: u64) -> Vec<String> {
    let plan = plan(name);
    let schedule = Schedule::of(&plan).unwrap();
    let steps = schedule.steps.iter().map(|slot| {
        let in_units = |seconds: u64| {
            let tenths = seconds * 10 / unit;
            format!("{}.{}", tenths / 10, tenths % 10)
        };
        let room = match schedule.spare(&plan, Crew::AS_SAID, &slot.step) {
            0 => "end".to_owned(),
            room => in_units(room),
        };
        format!(
            "{} {}-{} {room}",
            slot.step,
            in_units(slot.from),
            in_units(slot.to)
        )
    });
    steps.collect()
}

#[test]
fn a_step_has_room_until_something_else_would_move() {
    assert_eq!(
        told("fix", 60),
        [
            "cap 0.0-9.0 end",
            "attempt 9.0-17.0 end",
            "guide 9.0-13.0 4.0"
        ]
    );
    assert_eq!(
        told("page", 60),
        [
            "panel 0.0-16.0 13.0",
            "build 0.0-20.0 end",
            "email 20.0-29.0 end",
            "clean 20.0-26.0 3.0"
        ]
    );
}

#[test]
fn a_question_waits_for_its_time_before_the_step_starts() {
    assert_eq!(
        told("move", SECS_PER_DAY),
        [
            "create 0.0-0.3 end",
            "write-both 0.3-0.7 end",
            "compare 0.3-0.6 1.1",
            "copy 0.7-1.7 end",
            "read-new 2.7-4.7 end",
            "report 4.7-5.3 end",
            "stop-old 9.3-9.6 end",
            "delete-old 9.6-10.0 end"
        ]
    );
}

#[test]
fn a_question_nobody_answered_is_still_ahead() {
    let plan = plan("move");
    let first = Schedule::of(&plan).unwrap();
    let done = first.steps.iter().take(4);
    let done = done.map(|slot| (slot.step.clone(), Began::first(slot.from, Some(slot.to))));
    let lived = Lived {
        now: 6 * SECS_PER_DAY,
        steps: done.collect(),
        ..Lived::default()
    };
    let schedule = Schedule::at(&plan, Crew::AS_SAID, &lived).unwrap();
    let (was, is) = (&first.steps[4], &schedule.steps[4]);
    let asked = Asked {
        since: was.from,
        at: lived.now,
    };
    assert_eq!((is.asked, is.from), (Some(asked), lived.now));
}

#[test]
fn the_days_kept_free_before_a_date_belong_to_the_plan() {
    let schedule = Schedule::of(&plan("shop")).unwrap();
    let free = schedule.free.unwrap();
    assert_eq!((free.until - free.from) / SECS_PER_DAY, 6);
    assert_eq!(free.before.as_str(), "stock");
    // The building work and the oven set the date, with those six days after them.
    assert_eq!(
        told("shop", SECS_PER_DAY),
        [
            "check-place 0.0-6.0 1.0",
            "keys 7.0-8.0 end",
            "permit 8.0-53.0 1.0",
            "building 14.0-49.0 end",
            "oven 8.0-49.0 end",
            "hire 28.0-53.0 1.0",
            "inspection 49.0-54.0 end",
            "stock 63.0-68.0 end",
            "open 68.0-69.0 end"
        ]
    );
}

#[test]
fn only_a_question_with_a_day_keeps_days_free() {
    let free = |change: fn(&mut Value)| {
        let mut shop = written("shop");
        change(&mut shop);
        let schedule = Schedule::of(&read(shop)).unwrap();
        schedule
            .free
            .map(|free| (free.until - free.from) / SECS_PER_DAY)
    };
    assert_eq!(free(|_| ()), Some(6));
    // A day something outside sets is a wait: nothing of it is there to be used.
    let outside = |plan: &mut Value| {
        let step = plan["steps"][7].as_object_mut().unwrap();
        let day = step["ask_first"].as_object_mut().unwrap().remove("on");
        step.insert("not_before".to_owned(), day.unwrap());
    };
    assert_eq!(free(outside), None);
    // One that ends weeks before the last step holds no end.
    let early = |plan: &mut Value| plan["steps"][3]["takes"] = json!("90d");
    assert_eq!(free(early), None);
}

/// A trip happens weeks after its plan is done, so nothing in the plan is close to its date.
#[test]
fn a_date_the_steps_do_not_reach_leaves_them_their_own_room() {
    let schedule = Schedule::of(&plan("trip")).unwrap();
    assert_eq!(schedule.free, None);
    assert_eq!(
        told("trip", SECS_PER_DAY),
        [
            "hold 0.0-4.0 71.0",
            "ask 0.0-10.0 54.0",
            "book 10.0-21.0 54.0",
            "pay 75.0-79.0 end"
        ]
    );
}

#[test]
fn steps_that_wait_for_each_other_in_a_circle_have_no_schedule() {
    let mut fix = written("fix");
    fix["steps"][0]["depends_on"] = json!(["attempt"]);
    assert_eq!(Schedule::of(&read(fix)), None);
}

/// Changes one thing of a plan and tells what is wrong with it: the rule and the field.
fn wrong(name: &str, change: impl FnOnce(&mut Value)) -> Vec<(PlanRule, String)> {
    let mut plan = written(name);
    change(&mut plan);
    let faults = faults(&read(plan)).into_iter();
    faults.map(|fault| (fault.rule, fault.at)).collect()
}

fn one(rule: PlanRule, at: &str) -> Vec<(PlanRule, String)> {
    vec![(rule, at.to_owned())]
}

#[test]
fn a_plan_says_what_a_person_needs_to_answer() {
    let says = |at: &str| one(PlanRule::Says, at);
    assert_eq!(wrong("fix", |p| p["claim"] = json!(" ")), says("/claim"));
    assert_eq!(
        wrong("fix", |p| p["claim"] = json!("a".repeat(141))),
        says("/claim")
    );
    assert_eq!(
        wrong("fix", |p| p["why"]["reason"] = json!("")),
        says("/why/reason")
    );
    assert_eq!(
        wrong("fix", |p| p["why"]["from"] = json!([])),
        says("/why/from")
    );
    assert_eq!(
        wrong("fix", |p| p["limits"]["same"] = json!([])),
        says("/limits/same")
    );
    assert_eq!(
        wrong("fix", |p| p["risks"][0]["shows"] = json!("")),
        says("/risks/0/shows")
    );
    assert_eq!(
        wrong("fix", |p| p["choices"][0]["others"] = json!([])),
        says("/choices/0/others")
    );
    let look = json!({ "what": "Something", "why": "To weigh" });
    assert_eq!(
        wrong("fix", |p| p["look_first"] = json!([look, look, look, look])),
        says("/look_first")
    );
    // What stays true meanwhile is one sentence as well, for the plan that has one.
    for meanwhile in [" ".to_owned(), "a".repeat(141), "One.\nTwo.".to_owned()] {
        assert_eq!(
            wrong("move", |p| p["meanwhile"] = json!(meanwhile)),
            says("/meanwhile")
        );
    }
    assert_eq!(
        wrong("move", |p| p["outcomes"][0]["checked"]["how"] = json!("")),
        says("/outcomes/0/checked/how")
    );
}

#[test]
fn everything_wrong_is_told_at_once() {
    let faults = wrong("fix", |plan| {
        plan["why"]["reason"] = json!("");
        plan["steps"][2]["depends_on"] = json!(["cup"]);
        plan["risks"][1]["then"] = json!("");
    });
    assert_eq!(
        faults,
        [
            (PlanRule::Says, "/why/reason".to_owned()),
            (PlanRule::Names, "/steps/2/depends_on/0".to_owned()),
            (PlanRule::Says, "/risks/1/then".to_owned()),
        ]
    );
}

#[test]
fn a_plan_names_only_what_it_has() {
    let names = |at: &str| one(PlanRule::Names, at);
    assert_eq!(
        wrong("fix", |p| p["outcomes"][0]["checked"]["step"] =
            json!("cup")),
        names("/outcomes/0/checked/step")
    );
    assert_eq!(
        wrong("fix", |p| p["look_first"][0]["about"] =
            json!("choice:other")),
        names("/look_first/0/about")
    );
    assert_eq!(
        wrong("study", |p| p["look_first"][1]["about"] = json!("3@risks")),
        names("/look_first/1/about")
    );
    assert_eq!(
        wrong("trip", |p| p["picture"]["draw"]["days"][0]["path"][0] =
            json!("Sea")),
        names("/picture/draw/days/0/path/0")
    );
    assert_eq!(
        wrong("move", |p| p["picture"]["draw"]["stages"][1]["flows"][0]
            ["to"] = json!("Other")),
        names("/picture/draw/stages/1/flows/0/to")
    );
}

/// A day of a route and an arrow of a move say where they go by a name, so it is of one place.
#[test]
fn two_places_of_a_drawing_never_have_the_same_name() {
    let names = |at: &str| one(PlanRule::Names, at);
    assert_eq!(
        wrong("trip", |p| {
            let places = p["picture"]["draw"]["places"].as_array_mut().unwrap();
            places.push(json!({ "name": "City", "lat": -33.0, "lon": -68.0 }));
        }),
        names("/picture/draw/places/4/name")
    );
    assert_eq!(
        wrong("move", |p| p["picture"]["draw"]["places"] =
            json!(["Main", "New", "Main"])),
        names("/picture/draw/places/2")
    );
    assert_eq!(
        wrong("move", |p| p["picture"]["draw"]["places"] =
            json!(["Main", "New", "Your site"])),
        names("/picture/draw/places/2")
    );
}

#[test]
fn the_money_adds_up_and_stays_under_its_limit() {
    assert_eq!(
        wrong("shop", |p| p["money"]["rows"][0]["amount"] = json!(17000)),
        one(PlanRule::Sums, "/money/total")
    );
    assert_eq!(
        wrong("shop", |p| p["money"]["at_most"] = json!(48000)),
        one(PlanRule::Sums, "/money/at_most")
    );
    // Nine people at $412 each cost $3,708, and the limit is for all of them.
    assert_eq!(
        wrong("trip", |p| p["money"]["at_most"] = json!(3700)),
        one(PlanRule::Sums, "/money/at_most")
    );
}

#[test]
fn nothing_costs_less_than_nothing() {
    let rows = |amounts: &[i64]| {
        let rows = amounts
            .iter()
            .map(|amount| json!({ "what": format!("Row of {amount}"), "amount": amount }));
        rows.collect::<Value>()
    };
    assert_eq!(
        wrong("shop", |p| {
            p["money"]["rows"] = rows(&[-100]);
            p["money"]["total"] = json!(-100);
        }),
        one(PlanRule::Sums, "/money/total")
    );
    assert_eq!(
        wrong("shop", |p| {
            p["money"]["rows"] = rows(&[0]);
            p["money"]["total"] = json!(0);
            p["money"]["at_most"] = json!(-50);
        }),
        one(PlanRule::Sums, "/money/at_most")
    );
    assert_eq!(
        wrong("fix", |p| p["work_cost"] = json!(-3)),
        one(PlanRule::Sums, "/work_cost")
    );
    // Something that comes back is one of the amounts.
    assert_eq!(
        wrong("shop", |p| {
            p["money"]["rows"] = rows(&[500, -100]);
            p["money"]["total"] = json!(400);
        }),
        []
    );
}

#[test]
fn a_question_is_not_asked_before_what_it_waits_for() {
    assert_eq!(
        wrong("shop", |p| p["steps"][6]["takes"] = json!("20d")),
        one(PlanRule::Order, "/steps/7/ask_first/on")
    );
    assert_eq!(
        wrong("trip", |p| {
            p.as_object_mut().unwrap().remove("starts");
            p["picture"]["draw"] = json!({ "kind": "words", "was": "a", "now": "b" });
        }),
        [
            (PlanRule::Order, "/date".to_owned()),
            (PlanRule::Order, "/steps/3".to_owned())
        ]
    );
}

#[test]
fn every_day_of_a_plan_is_after_it_starts() {
    let early = |at: &str| one(PlanRule::Order, at);
    assert_eq!(
        wrong("shop", |p| p["steps"][1]["ask_first"]["on"] =
            json!("2027-01-01")),
        early("/steps/1/ask_first/on")
    );
    assert_eq!(
        wrong("trip", |p| p["date"]["on"] = json!("2026-04-14")),
        early("/date/on")
    );
    assert_eq!(
        wrong("shop", |p| p["steps"][3]["not_before"] =
            json!("2027-01-03")),
        early("/steps/3/not_before")
    );
}

/// The author moves the question to the day this says.
#[test]
fn a_question_too_early_is_told_the_day_it_could_be() {
    let day = |takes: &str| {
        let mut fix = written("fix");
        fix["starts"] = json!("2027-01-04");
        fix["steps"][0]["takes"] = json!(takes);
        fix["steps"][1]["ask_first"] = json!({ "what": "Try again", "on": "2027-01-04" });
        let faults = faults(&read(fix)).into_iter();
        faults.map(|fault| fault.says).collect::<Vec<_>>()
    };
    let told = |ready: &str| {
        [format!(
            "step `attempt` is asked on 2027-01-04, and what it waits for is done on {ready}"
        )]
    };
    assert_eq!(day("9m"), [""; 0]);
    assert_eq!(day("24h"), told("2027-01-05"));
    assert_eq!(day("25h"), told("2027-01-05"));
    assert_eq!(day("49h"), told("2027-01-06"));
}

#[test]
fn a_plan_with_dates_ends_on_a_day_there_is() {
    assert_eq!(
        wrong("shop", |p| p["steps"][3]["takes"] = json!("15000000d")),
        one(PlanRule::Order, "/steps/3/takes")
    );
    // Some works take centuries.
    assert_eq!(
        wrong("study", |p| p["steps"][3]["takes"] = json!("300000d")),
        []
    );
}

#[test]
fn a_part_that_is_there_says_something() {
    let says = |at: &str| one(PlanRule::Says, at);
    assert_eq!(wrong("fix", |p| p["how"] = json!({})), says("/how"));
    assert_eq!(
        wrong("fix", |p| p["how"]["text"] = json!(" ")),
        says("/how/text")
    );
    assert_eq!(
        wrong("fix", |p| p["how"]["parts"] =
            json!({ "title": "Its parts", "parts": [] })),
        says("/how/parts/parts")
    );
    assert_eq!(
        wrong("fix", |p| p["how"]["follow"] =
            json!({ "title": "One invoice", "rows": [] })),
        says("/how/follow/rows")
    );
    assert_eq!(
        wrong("study", |p| p["steps"][1]["wording"]["text"] = json!("")),
        says("/steps/1/wording/text")
    );
    // Nobody shares a cost among none.
    assert_eq!(
        wrong("trip", |p| p["money"]["people"] = json!(0)),
        one(PlanRule::Sums, "/money/people")
    );
}

#[test]
fn a_person_decides_before_what_nothing_takes_back() {
    // Step 8 of the move has no way back either, and the yes before step 7 covers it.
    assert_eq!(
        wrong("move", |p| {
            p["steps"][6].as_object_mut().unwrap().remove("ask_first");
        }),
        [
            (PlanRule::WayBack, "/steps/6/ask_first".to_owned()),
            (PlanRule::WayBack, "/steps/7/ask_first".to_owned())
        ]
    );
}

#[test]
fn a_step_of_a_person_leaves_something_and_runs_nothing() {
    assert_eq!(
        wrong("shop", |p| p["steps"][0]["leaves"] = json!("")),
        one(PlanRule::Says, "/steps/0/leaves")
    );
    assert_eq!(
        wrong("shop", |p| p["steps"][0]["scope"] = json!(["src/**"])),
        one(PlanRule::Says, "/steps/0")
    );
    // Nobody can tell that a step with no proof and nothing to leave is done.
    assert_eq!(
        wrong("fix", |p| p["steps"][0]["criteria"] = json!([])),
        one(PlanRule::Says, "/steps/0/criteria")
    );
}

#[test]
fn a_drawing_can_be_drawn() {
    let picture = |at: &str| one(PlanRule::Picture, at);
    assert_eq!(
        wrong("fix", |p| p["picture"]["draw"]["lanes"][0]["at"] =
            json!([3, 1])),
        picture("/picture/draw/lanes/0/at")
    );
    assert_eq!(
        wrong("fix", |p| {
            let marks = (0..8).map(|at| json!({ "at": at * 100, "label": format!("{at}00 s") }));
            p["picture"]["draw"]["ticks"] = marks.collect();
        }),
        picture("/picture/draw/ticks")
    );
    assert_eq!(
        wrong("fix", |p| p["picture"]["draw"]["end"] = json!(900)),
        [
            (PlanRule::Picture, "/picture/draw/lanes/0/at".to_owned()),
            (PlanRule::Picture, "/picture/draw/lanes/0/gap".to_owned()),
            (PlanRule::Picture, "/picture/draw/lanes/1/at".to_owned())
        ]
    );
    assert_eq!(
        wrong("fix", |p| p["picture"]["draw"] =
            json!({ "kind": "calendar" })),
        picture("/picture/draw")
    );
    assert_eq!(
        wrong("trip", |p| p["picture"]["draw"]["places"][0]["lat"] =
            json!(-90.5)),
        picture("/picture/draw/places/0/lat")
    );
    // A screen that draws no map would never say it.
    assert_eq!(
        wrong("trip", |p| {
            let places = p["picture"]["draw"]["places"].as_array_mut().unwrap();
            places.push(json!({ "name": "Maipú", "lat": -32.98, "lon": -68.78 }));
        }),
        picture("/picture/draw/places/4")
    );
}

/// What is wrong with a plan whose drawing is this image.
fn drawn(svg: &str) -> Vec<(PlanRule, String)> {
    let image = json!({ "kind": "image", "svg": svg, "says": "A square" });
    wrong("fix", |p| p["picture"]["draw"] = image)
}

/// An image with `inside` in it.
fn image_of(inside: &str) -> String {
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:s="http://www.w3.org/2000/svg" xmlns:l="http://www.w3.org/1999/xlink" viewBox="0 0 9 9">{inside}</svg>"#
    )
}

#[test]
fn an_image_runs_nothing_and_asks_for_nothing_outside() {
    for inside in [
        r##"<g fill="url(#a)"><rect width="9"/></g>"##,
        r##"<use href="#b"/><s:rect style="fill: url( '#a' )"/>"##,
        // What a text or a comment says points nowhere.
        "<!-- a < b --><text>set href=a, call url(b)</text><text><![CDATA[<image/>]]></text>",
    ] {
        assert_eq!(drawn(&image_of(inside)), [], "{inside}");
    }
    for inside in [
        "<script>alert(1)</script>",
        "<foreignObject/>",
        "<style>@import 'https://example.com/a.css';</style>",
        r#"<rect onclick="a()"/>"#,
        r#"<image href="https://example.com/a.png"/>"#,
        r#"<s:image href="/etc/hosts"/>"#,
        r#"<use href="https://example.com/a.svg#b"/>"#,
        r#"<use l:href="&#47;etc/hosts"/>"#,
        r#"<rect style="fill:url(https://example.com/a)"/>"#,
        r##"<rect style="fill:url(#a);mask:url(https://example.com/a)"/>"##,
        r#"<rect fill="url&#40;https://example.com/a&#41;"/>"#,
    ] {
        let refused = one(PlanRule::Picture, "/picture/draw/svg");
        assert_eq!(drawn(&image_of(inside)), refused, "{inside}");
    }
}

/// A browser shows a broken image, and a library draws none, for an SVG that is not whole.
#[test]
fn an_image_that_no_screen_can_draw_is_refused() {
    let whole = image_of("<rect/>");
    assert_eq!(drawn(&format!(r#"<?xml version="1.0"?>{whole}"#)), []);
    let open = whole.replace("</svg>", "");
    let twice = format!("{whole}{whole}");
    let with_a_type = format!(r#"<!DOCTYPE svg [<!ENTITY a "b">]>{whole}"#);
    let with_a_sheet = format!(r#"<?xml-stylesheet href="https://example.com/a.css"?>{whole}"#);
    for svg in [
        "",
        "a plan of the garden",
        "<p>hello</p>",
        r#"<html xmlns="http://www.w3.org/1999/xhtml"/>"#,
        // Without its namespace it is no SVG.
        "<svg><rect/></svg>",
        "<svg><rect",
        &open,
        &twice,
        &with_a_type,
        &with_a_sheet,
        &image_of("<text>Ana & Beto</text>"),
        &image_of("<text>1&nbsp;000</text>"),
        &image_of(r#"<text aria-label="a < b"/>"#),
        &image_of("<g><rect></g>"),
    ] {
        assert_eq!(
            drawn(svg),
            one(PlanRule::Picture, "/picture/draw/svg"),
            "{svg}"
        );
    }
}

#[test]
fn a_text_of_a_plan_hides_nothing_from_who_reads_it() {
    // What a person would read is not what the plan says: the first turns around what follows it,
    // and the second paints over what a terminal shows.
    for hidden in ['\u{202e}', '\u{2066}', '\u{1b}', '\u{8}', '\u{85}', '\r'] {
        assert_eq!(
            wrong("fix", |p| p["steps"][0]["does"] =
                json!(format!("Caps {hidden}it."))),
            one(PlanRule::Says, "/steps/0/does"),
            "{hidden:?}"
        );
    }
    assert_eq!(
        wrong("fix", |p| p["steps"][0]["does"] =
            json!("Caps it.\r\n\t\u{200f}שלום 👩‍🔧")),
        []
    );
}

fn cents(count: u64) -> Usd {
    Usd::from_micros(count * Usd::CENT.micros())
}

/// A run whose plan said 1,000 seconds from start to end and 2,000 of work.
fn built(took: u64, after: u64, (steps, review): (u64, u64)) -> Built {
    Built {
        said: Said {
            length: 1_000,
            work: 2_000,
        },
        took,
        after,
        cost: Some(WorkCost {
            steps: cents(steps),
            after: cents(review),
        }),
    }
}

#[test]
fn earlier_runs_correct_what_the_author_says() {
    let two = [built(2_000, 300, (200, 40)), built(1_800, 320, (220, 40))];
    assert_eq!(Forecast::of(&two), None);

    // Every plan took about twice what it said, and one run went badly.
    let runs = [
        built(2_000, 300, (200, 40)),
        built(1_800, 320, (220, 50)),
        built(2_200, 280, (180, 30)),
        built(2_000, 300, (200, 40)),
        built(9_000, 4_000, (900, 400)),
    ];
    let forecast = Forecast::of(&runs).unwrap();
    assert_eq!(forecast.runs, 5);
    let pace = forecast.pace.map(|pace| pace.on(500));
    assert_eq!((pace.low, pace.middle, pace.high), (1_000, 1_000, 1_100));
    let after = forecast.after;
    assert_eq!((after.low, after.middle, after.high), (300, 300, 320));

    // Half the work costs half as much, and what comes after it the same.
    let half = Said {
        length: 500,
        work: 1_000,
    };
    let cost = forecast.cost(half).unwrap();
    assert_eq!(cost.steps, cents(100));
    assert_eq!(cost.after, cents(40));
}

#[test]
fn what_a_person_does_is_no_work_of_the_agents() {
    let mut fix = written("fix");
    let step = fix["steps"][2].as_object_mut().unwrap();
    for field in ["scope", "criteria", "changes"] {
        step.remove(field);
    }
    step.insert("who".to_owned(), json!("Ana"));
    step.insert("leaves".to_owned(), json!("The guide, on the site"));
    step.insert("takes".to_owned(), json!("30m"));
    let fix = read(fix);
    // 9 minutes and then 8 are the agents', and the 30 of Ana cost nothing and say nothing of
    // how fast an agent goes.
    let agents = Said {
        length: 17 * 60,
        work: 17 * 60,
    };
    assert_eq!(Said::by(&fix, None), agents);
    let twice = Forecast::of(&[built(2_000, 0, (0, 0)); 3]).unwrap();
    let crew = Crew {
        pace: twice.pace.middle,
        at_once: None,
    };
    let schedule = Schedule::at(&fix, crew, &Lived::default()).unwrap();
    let minutes = |nth: usize| (schedule.steps[nth].to - schedule.steps[nth].from) / 60;
    assert_eq!([0, 1, 2].map(minutes), [18, 16, 30]);
}

/// Steps that wait for nobody and take these minutes, with so many agents: when each one starts
/// and ends, whose agent it takes over and how long it can be late.
fn with_agents(minutes: &[u64], at_once: usize) -> Vec<String> {
    let mut plan = written("word");
    let step = plan["steps"][0].clone();
    let steps = minutes.iter().enumerate().map(|(nth, takes)| {
        let mut step = step.clone();
        step["id"] = json!(format!("step-{}", nth + 1));
        step["takes"] = json!(format!("{takes}m"));
        step
    });
    plan["steps"] = steps.collect();
    plan["picture"] = Value::Null;
    let crew = Crew {
        at_once: NonZeroUsize::new(at_once),
        ..Crew::AS_SAID
    };
    let plan = read(plan);
    let schedule = Schedule::at(&plan, crew, &Lived::default()).unwrap();
    let steps = schedule.steps.iter().map(|slot| {
        let after = slot.takes_over.as_ref();
        let after = after.map_or(String::new(), |step| format!(", after {step}"));
        let (from, to) = (slot.from / 60, slot.to / 60);
        let spare = schedule.spare(&plan, crew, &slot.step) / 60;
        format!("{from} to {to}{after}, {spare} spare")
    });
    steps.collect()
}

#[test]
fn there_are_no_more_steps_at_once_than_agents_to_build_them() {
    // Two agents: the third step takes the agent of the second, the first to be free, and the
    // fourth waits for either. Both get free at the same moment, so none of them holds it.
    assert_eq!(
        with_agents(&[10, 4, 6, 5], 2),
        [
            "0 to 10, 5 spare",
            "0 to 4, 5 spare",
            "4 to 10, after step-2, 5 spare",
            "10 to 15, after step-1, 0 spare",
        ]
    );
    // An agent that plans for itself does one after the other.
    assert_eq!(
        with_agents(&[3, 2], 1),
        ["0 to 3, 0 spare", "3 to 5, after step-1, 0 spare"]
    );
    // An agent each.
    assert_eq!(
        with_agents(&[3, 2], 2),
        ["0 to 3, 0 spare", "0 to 2, 1 spare"]
    );
    // What a person does takes no agent.
    let one = Crew {
        at_once: NonZeroUsize::new(1),
        ..Crew::AS_SAID
    };
    let trip = plan("trip");
    assert_eq!(
        Schedule::at(&trip, one, &Lived::default()),
        Schedule::of(&trip)
    );
}

#[test]
fn a_step_waits_for_an_agent_that_another_one_still_has() {
    let fix = plan("fix");
    let began = Began::first;
    let [first, second, third] = [0, 1, 2].map(|nth: usize| fix.steps[nth].id.clone());
    let lived = Lived {
        now: 6 * 60,
        steps: [
            (first.clone(), began(0, None)),
            (second, began(60, Some(300))),
        ]
        .into(),
        ..Lived::default()
    };
    let one = Crew {
        at_once: NonZeroUsize::new(1),
        ..Crew::AS_SAID
    };
    let schedule = Schedule::at(&fix, one, &lived).unwrap();
    let (at_work, waits) = (
        schedule.slot(&first).unwrap(),
        schedule.slot(&third).unwrap(),
    );
    assert_eq!(waits.from, at_work.to);
}

#[test]
fn the_pace_of_the_work_leaves_waits_and_dates_where_they_are() {
    let runs = [built(2_000, 0, (0, 0)); 3];
    let twice = Forecast::of(&runs).unwrap().pace.middle;
    let end = |plan: &PlanDocument, pace| {
        let crew = Crew {
            pace,
            at_once: None,
        };
        let schedule = Schedule::at(plan, crew, &Lived::default());
        schedule.unwrap().end
    };
    let fix = plan("fix");
    assert_eq!(end(&fix, twice), 2 * end(&fix, Pace::AS_SAID));
    // Five of its ten days are the time that passes before two questions.
    let (move_, waits) = (plan("move"), 5 * SECS_PER_DAY);
    let said = end(&move_, Pace::AS_SAID);
    assert_eq!(end(&move_, twice) - waits, 2 * (said - waits));
    // With a first day, its lengths were agreed with somebody.
    let mut dated = written("move");
    dated["starts"] = json!("2027-01-04");
    assert_eq!(end(&read(dated), twice), said);
}

#[test]
fn the_round_after_a_note_says_only_what_it_moved() {
    let moved = Moved::between(&plan("fix"), &plan("fix-round-2"));
    assert_eq!(
        moved.claim.as_deref(),
        Some("No webhook retry waits more than 30 seconds")
    );
    let id = |id: &str| TaskId::parse(id).unwrap();
    assert_eq!(moved.choices, [id("dead-address")]);
    let steps: Vec<_> = moved.steps.into_iter().collect();
    assert_eq!(
        steps,
        [
            (
                id("cap"),
                StepMoved::Changed {
                    title: Some("Cap the wait at 30 seconds".to_owned())
                }
            ),
            (id("guide"), StepMoved::Changed { title: None }),
        ]
    );
    let outcomes: Vec<_> = moved.outcomes.into_iter().collect();
    assert_eq!(
        outcomes,
        [
            (0, OutcomeMoved::After("30 seconds".to_owned())),
            (2, OutcomeMoved::After("about 8,600".to_owned())),
        ]
    );
    let mut another = written("fix");
    another["outcomes"][1]["checked"] = json!("You look at it");
    let moved = Moved::between(&plan("fix"), &read(another));
    assert_eq!(moved.outcomes, [(1, OutcomeMoved::Detail)].into());
    assert!(moved.dropped.is_empty());
    assert_eq!(Moved::between(&plan("fix"), &plan("fix")), Moved::default());
}

#[test]
fn an_amount_reads_as_people_write_it() {
    for (hundredths, text, number) in [
        (4_830_000, "48,300", json!(48300)),
        (140, "1.40", json!(1.4)),
        (-1_200, "-12", json!(-12)),
        (123_456_789, "1,234,567.89", json!(1234567.89)),
    ] {
        let amount = Amount::from_hundredths(hundredths);
        assert_eq!(amount.to_string(), text);
        assert_eq!(serde_json::to_value(amount).unwrap(), number);
        assert_eq!(serde_json::from_value::<Amount>(number).unwrap(), amount);
    }
    assert!(serde_json::from_value::<Amount>(json!(1.234)).is_err());
}
