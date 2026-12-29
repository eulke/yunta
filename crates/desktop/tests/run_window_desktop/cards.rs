//! The card of the plan of the script, which leaves it out of its thread, and the cards the daemon
//! recorded of real plans, for a test to put in its place.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde_json::{json, Value};
use yunta_domain::id::{SessionId, TaskId};
use yunta_domain::plan::card::{PlanCard, PlanPanes, PlanStanding, PlanStepState};
use yunta_domain::plan::PlanDocument;
use yunta_protocol::thread::{RunThread, ThreadEntryBody};
use yunta_testkit::plans;

/// What the engine answered for real plans, and the drawings no recorded plan has.
const RECORDED: &str = include_str!("../../../testkit/data/plan_cards.json");

static CARDS: LazyLock<BTreeMap<String, Recorded>> = LazyLock::new(recorded);

/// A card the daemon recorded, with what opens beside it. The ones of a drawing open what the plan
/// of the script does.
#[derive(Clone)]
pub struct Recorded {
    /// As it came, for a test that reads every field it has.
    pub json: Value,
    pub card: PlanCard,
    pub panes: Option<PlanPanes>,
    plan: Option<PlanDocument>,
}

impl Recorded {
    /// What `run.plan` answers for it.
    pub fn beside(&self) -> Value {
        let mut whole = plan_of_the_script();
        whole["card"] = self.json.clone();
        if let (Some(plan), Some(panes)) = (&self.plan, &self.panes) {
            whole["plan"] = json!(plan);
            whole["panes"] = json!(panes);
        }
        whole
    }
}

/// Every recorded card by its plan and its moment, `fix/proposed`, and one for each drawing,
/// `drawing/tree`.
pub fn cards() -> &'static BTreeMap<String, Recorded> {
    &CARDS
}

pub fn card(name: &str) -> &'static Recorded {
    let held = cards().get(name);
    held.unwrap_or_else(|| panic!("no card is recorded as `{name}`"))
}

fn recorded() -> BTreeMap<String, Recorded> {
    let whole: Value = serde_json::from_str(RECORDED).expect("the recorded cards read");
    let of = |field: &str| {
        whole[field]
            .as_object()
            .expect("a field of the cards")
            .iter()
    };
    let read = |json: &Value| serde_json::from_value(json.clone()).expect("a recorded card reads");
    let panes_of = |plan: &Value| {
        let mut cards = of("cards").filter(|(_, held)| held["plan"] == *plan);
        let panes = cards.find_map(|(_, held)| held.get("panes"));
        panes.map(|panes| serde_json::from_value(panes.clone()).expect("the panes of a card read"))
    };
    let cards = of("cards").map(|(name, held)| {
        let recorded = Recorded {
            json: held["card"].clone(),
            card: read(&held["card"]),
            panes: panes_of(&held["plan"]),
            plan: Some(plans::named(held["plan"].as_str().unwrap_or_default())),
        };
        (name.clone(), recorded)
    });
    let drawings = of("drawings").map(|(kind, painted)| {
        let json = json!({
            "title": "Plan",
            "standing": PlanStanding::Proposed,
            "blocks": [{
                "id": "picture",
                "heading": "The drawing",
                "body": {
                    "kind": "picture",
                    "painted": painted,
                    "place": { "part": { "kind": "picture" } },
                },
            }],
        });
        let recorded = Recorded {
            card: read(&json),
            json,
            panes: None,
            plan: None,
        };
        (format!("drawing/{kind}"), recorded)
    });
    cards.chain(drawings).collect()
}

/// The steps of the plan of the script: its id, its title and the file it changes.
const STEPS: [(&str, &str, &str); 2] = [
    ("cap", "Cap the delay at one minute", "src/retry.rs"),
    (
        "overflow",
        "Stop the overflow at attempt 64",
        "src/attempt.rs",
    ),
];
/// What each of them leaves in its file.
const CODE: &str = "const CAP: u64 = 60;";
const CLAIM: &str = "Caps the delay and stops the overflow.";
const WHERE: &str = "Where does the cap live?";

/// What the plan took for that, and the one it did not.
const PICKED: (&str, &str) = ("In a constant", "Every caller goes through one function.");
const OTHER: (&str, &str) = ("In a setting", "Each customer has their own.");

fn the_card(standing: PlanStanding, state: PlanStepState) -> Value {
    let rows = STEPS.iter().zip(1..).map(|((id, title, _), number)| {
        json!({
            "kind": "step",
            "step": { "id": id, "number": number },
            "title": { "text": title },
            "place": { "part": { "kind": "step", "step": id } },
            "state": state,
            "files": [],
            "says": [],
            "also": [],
            "bars": [],
        })
    });
    let where_it_lives = json!({ "part": { "kind": "choice", "id": "where" } });
    let choice = json!({
        "question": WHERE,
        "steps": [{ "id": "cap", "number": 1 }],
        "compared_on": [],
        "place": where_it_lives,
        "options": [
            { "name": PICKED.0, "says": PICKED.1, "picked": true, "values": [] },
            {
                "name": OTHER.0,
                "says": OTHER.1,
                "values": [],
                "link": {
                    "label": "Prefer this",
                    "to": { "kind": "note", "place": where_it_lives, "text": OTHER.0 },
                },
            },
        ],
    });
    json!({
        "title": "Plan",
        "standing": standing,
        "blocks": [
            {
                "id": "claim",
                "body": { "kind": "claim", "text": CLAIM, "place": { "part": { "kind": "claim" } } },
            },
            {
                "id": "steps",
                "index": "Steps",
                "heading": "Steps",
                "body": {
                    "kind": "steps",
                    "key": [],
                    "ticks": [],
                    "rows": rows.collect::<Vec<_>>(),
                },
            },
            {
                "id": "choices",
                "index": "Choices",
                "heading": "Choices",
                "body": { "kind": "choices", "rows": [choice] },
            },
        ],
    })
}

/// The card of the script with every step in `state`.
pub fn card_of_the_script(standing: PlanStanding, state: PlanStepState) -> PlanCard {
    serde_json::from_value(the_card(standing, state)).expect("the card of the script reads")
}

/// `thread` as the daemon has it: each plan with its card and with who works on its steps.
pub fn with_cards(mut thread: RunThread) -> RunThread {
    let mut works: BTreeMap<TaskId, Vec<SessionId>> = BTreeMap::new();
    for entry in &thread.entries {
        if let ThreadEntryBody::Step {
            label, sessions, ..
        } = &entry.body
        {
            if STEPS.iter().any(|(id, ..)| id == label) {
                let step = label.parse().expect("a step of the script has an id");
                let on_it = works.entry(step).or_default();
                on_it.extend(sessions.iter().cloned());
            }
        }
    }
    for entry in &mut thread.entries {
        let ThreadEntryBody::Plan {
            round,
            decision,
            sessions,
            card,
            ..
        } = &mut entry.body
        else {
            continue;
        };
        if !card.blocks.is_empty() {
            continue;
        }
        sessions.clone_from(&works);
        *card = match (*round, decision) {
            (2, _) => PlanCard {
                title: "Plan in progress".into(),
                ..card_of_the_script(PlanStanding::Building, PlanStepState::Running)
            },
            (3, _) => PlanCard {
                title: "Plan done".into(),
                ..card_of_the_script(PlanStanding::Built, PlanStepState::Done)
            },
            (_, Some(_)) => card_of_the_script(PlanStanding::Proposed, PlanStepState::Proposed),
            (_, None) => PlanCard {
                title: "Plan, round 1".into(),
                says: Some("replaced by round 2".into()),
                ..card_of_the_script(PlanStanding::Replaced, PlanStepState::Proposed)
            },
        };
    }
    thread
}

/// What the daemon answers about the plan of the script.
pub fn plan_of_the_script() -> Value {
    let steps = STEPS.map(|(id, title, path)| {
        json!({
            "id": id,
            "title": title,
            "does": title,
            "takes": "9m",
            "scope": [path],
            "criteria": [{ "proves": title, "cmd": "cargo test cap", "proof": ["tests/retry.rs"] }],
            "changes": [{ "at": path, "what": title, "code": CODE }],
        })
    });
    let panes = STEPS.iter().zip(1..).map(|((id, title, path), number)| {
        let piece = json!({ "kind": "code", "from": 1, "code": CODE });
        json!({
            "step": { "id": id, "number": number },
            "title": title,
            "does": title,
            "says": ["about 9 min"],
            "undo": { "undo": "free", "says": "Can be undone" },
            "changes": [{ "path": path, "pieces": [piece] }],
            "also": [],
            "risks": [],
            "choices": [],
        })
    });
    json!({
        "card": the_card(PlanStanding::Proposed, PlanStepState::Proposed),
        "panes": {
            "steps": panes.collect::<Vec<_>>(),
            "touches": { "rows": [], "outside": [] },
            "cost": { "title": "Cost", "rows": [], "notes": [] },
            "sources": { "read": ["src/retry.rs"], "missed": [] },
        },
        "plan": {
            "claim": CLAIM,
            "why": { "reason": "Each delay doubles with no limit.", "from": ["The request"] },
            "how": { "text": "The wait is the smaller of the two." },
            "risks": [plans::risk("A customer who relies on longer waits.")],
            "limits": plans::leaving_out(&["How many times it retries."]),
            "sources": { "read": ["src/retry.rs"] },
            "choices": [{
                "id": "where",
                "question": WHERE,
                "picked": { "name": PICKED.0, "says": PICKED.1 },
                "others": [{ "name": OTHER.0, "says": OTHER.1 }],
            }],
            "steps": steps,
        },
        "base_criteria": [],
        "proof_files": { "tests/retry.rs": "#[test]\nfn caps() {\n    assert!(true);\n}" },
    })
}
