//! The runs that show each recorded card of a plan, and each drawing that no recorded plan has.
//!
//! A card goes in the place of the one of a recorded run at the same moment. When it is of another
//! plan, that run keeps only what is true of any plan, and asks for what the plan says it does.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::json;
use yunta_domain::event::{RunStatus, StopReason};
use yunta_domain::id::Timestamp;
use yunta_domain::plan::card::{PlanBlockBody, PlanCard, PlanPanes, StepRow};
use yunta_domain::plan::PlanDocument;

use yunta_protocol::thread::ThreadEntryBody;

use super::run_window::RecordedRun;

const RECORDED: &str = include_str!("../../../testkit/data/plan_cards.json");

/// The plans, by the name each card gives its own.
const PLANS: [(&str, &str); 8] = [
    ("fix", include_str!("../../../testkit/data/plans/fix.json")),
    (
        "fix-round-2",
        include_str!("../../../testkit/data/plans/fix-round-2.json"),
    ),
    (
        "move",
        include_str!("../../../testkit/data/plans/move.json"),
    ),
    (
        "page",
        include_str!("../../../testkit/data/plans/page.json"),
    ),
    (
        "shop",
        include_str!("../../../testkit/data/plans/shop.json"),
    ),
    (
        "study",
        include_str!("../../../testkit/data/plans/study.json"),
    ),
    (
        "trip",
        include_str!("../../../testkit/data/plans/trip.json"),
    ),
    (
        "word",
        include_str!("../../../testkit/data/plans/word.json"),
    ),
];

/// The recorded moment of each moment of a card, but the ones where a person decides: [`PROPOSED`].
const MOMENTS: [(&str, &str); 5] = [
    ("round-2", "plan_gate_round_2"),
    ("building", "building"),
    ("waits", "building"),
    ("built", "ship"),
    (STOPPED, "building"),
];

/// The moment of a card whose run a person stopped. No recorded one stopped with a plan in it, so
/// the one that builds it is stopped here.
const STOPPED: &str = "stopped";

/// The recorded moment where a person decides on a plan.
const PROPOSED: &str = "plan_gate";

/// The plan the recorded runs build.
const OF_THE_RUNS: &str = "fix";

/// How long is left for what a plan waits for, so the preview has something to count down: four
/// days and some hours, which read as four days for as long as anybody looks at it.
const LEFT_MS: i64 = (4 * 24 + 6) * 60 * 60 * 1_000;

#[derive(Deserialize)]
struct Recorded {
    cards: BTreeMap<String, RecordedCard>,
    drawings: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct RecordedCard {
    card: PlanCard,
    /// One moment of each plan holds them.
    panes: Option<PlanPanes>,
    /// The name of its plan in [`PLANS`].
    plan: String,
}

/// A card to show, and the run that shows it.
pub(super) struct Shown {
    /// `plan_move_waits`, `drawing_tree`.
    pub(super) state: String,
    /// The recorded state its run is in.
    pub(super) base: &'static str,
    pub(super) card: PlanCard,
    /// The plan and its panes. A drawing on its own has none.
    beside: Option<(PlanDocument, PlanPanes)>,
}

/// Every card and every drawing, in the order of their names.
pub(super) fn cards(now: i64) -> serde_json::Result<Vec<Shown>> {
    let Recorded { cards, drawings } = serde_json::from_str(RECORDED)?;
    let panes: BTreeMap<_, _> = (cards.values())
        .filter_map(|it| Some((it.plan.clone(), it.panes.clone()?)))
        .collect();
    let of_plans = cards.into_iter().map(|(name, recorded)| {
        let (plan, moment) = name.split_once('/').unwrap_or((&name, ""));
        let base = MOMENTS.iter().find(|(held, _)| *held == moment);
        let file = PLANS.iter().find(|(held, _)| *held == recorded.plan);
        let document = file
            .map(|(_, file)| serde_json::from_str(file))
            .transpose()?;
        let mut card = recorded.card;
        counts_down(&mut card, Timestamp::from_millis(now + LEFT_MS));
        Ok(Shown {
            state: format!("plan_{plan}_{}", moment.replace('-', "_")),
            base: base.map_or(PROPOSED, |(_, base)| base),
            card,
            beside: document.zip(panes.get(&recorded.plan).cloned()),
        })
    });
    let drawings = drawings.into_iter().map(|(kind, painted)| {
        let card = serde_json::from_value(json!({
            "title": "Plan",
            "standing": "proposed",
            "blocks": [{
                "id": "picture",
                "heading": "The drawing",
                "body": {
                    "kind": "picture",
                    "painted": painted,
                    "place": { "part": { "kind": "picture" } },
                },
            }],
        }))?;
        Ok(Shown {
            state: format!("drawing_{kind}"),
            base: PROPOSED,
            card,
            beside: None,
        })
    });
    of_plans.chain(drawings).collect()
}

/// What `card` waits for is always ahead: at `until`.
fn counts_down(card: &mut PlanCard, until: Timestamp) {
    for block in &mut card.blocks {
        let PlanBlockBody::Steps(steps) = &mut block.body else {
            continue;
        };
        for row in &mut steps.rows {
            if let StepRow::Person {
                until: Some(held), ..
            } = row
            {
                *held = until;
            }
        }
    }
}

/// A person stopped `run`: nobody works in it and nobody is written to.
fn stops(run: &mut RecordedRun) {
    run.run.status = RunStatus::Stopped;
    run.run.stop_reason = Some(StopReason::Person);
    run.run.sessions.clear();
    run.thread.moment = "Stopped".to_string();
    run.thread.outlook.text = "It goes on when you resume it".to_string();
    run.thread.addressees.clear();
}

/// `run`, with the card of `shown` in the place of its own.
pub(super) fn shows(mut run: RecordedRun, shown: Shown) -> RecordedRun {
    let of_the_run = shown.state.starts_with(&format!("plan_{OF_THE_RUNS}_"));
    run.state = shown.state;
    if run.state.ends_with(STOPPED) {
        stops(&mut run);
    }
    let entries = &mut run.thread.entries;
    let last = (entries.iter_mut().rev()).find_map(|entry| match &mut entry.body {
        ThreadEntryBody::Plan { card, .. } => Some((entry.id.clone(), card)),
        _ => None,
    });
    let Some((of_the_plan, card)) = last else {
        return run;
    };
    card.clone_from(&shown.card);
    if let Some(decision) = run.decision.as_mut().filter(|held| held.card.is_some()) {
        decision.card = Some(shown.card.clone());
    }
    let Some(plan) = run.plan.as_mut() else {
        return run;
    };
    plan.card = shown.card;
    let Some((document, panes)) = shown.beside else {
        return run;
    };
    plan.panes = panes;
    if !of_the_run {
        let asks = document.claim.clone();
        // The steps of the recorded run are of its own plan, and so are the earlier rounds.
        entries.retain(|entry| match &entry.body {
            ThreadEntryBody::Request { .. } => true,
            ThreadEntryBody::Decision { decision, .. } => {
                (run.decision.as_ref()).is_some_and(|held| held.id == *decision)
            }
            _ => entry.id == of_the_plan,
        });
        for entry in entries {
            match &mut entry.body {
                ThreadEntryBody::Request { text, .. } => text.clone_from(&asks),
                // It counts what the plan of the recorded run has.
                ThreadEntryBody::Decision { detail, .. } => detail.clear(),
                _ => {}
            }
        }
        run.run.request = Some(asks);
    }
    if let Some(decision) = run.decision.as_mut().filter(|held| held.plan.is_some()) {
        decision.plan = Some(document.clone());
    }
    plan.plan = document;
    run
}
