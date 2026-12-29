//! The plan an agent is shown before it writes its own: a small one that says everything.

use super::picture::{Drawing, Lane, LaneGap, LaneTick, Lanes, Picture};
use super::{
    Amount, Checked, How, LeftOut, Limits, Outcome, PlanChoice, PlanDocument, PlanOption,
    PlanPlace, PlanSources, PlanStep, PlannedChange, Risk, Unchecked, Undo, Warning, Why,
};
use crate::document::{Part, TaskCriterion};
use crate::id::{DurationSpec, TaskId};

impl PlanDocument {
    /// A deterministic example, for the contract of a session, the schemas and the tests.
    #[must_use]
    pub fn example() -> Self {
        let step = named("cap-wait");
        let dead_address = named("dead-address");
        Self {
            claim: "No webhook retry waits more than 30 seconds".to_owned(),
            why: Why {
                reason: "Each wait doubles with no limit, so the tenth try comes 8 and a half \
                         minutes after the ninth. Three customers reported it this month."
                    .to_owned(),
                from: texts(["src/retry.rs:18", "PAY-418"]),
            },
            picture: Some(tries()),
            look_first: vec![Warning {
                what: "An address that never answers gets about 8,600 tries in 3 days. Today it \
                       gets 17."
                    .to_owned(),
                why: "The plan accepts it. Only you know if your customers’ servers can take that."
                    .to_owned(),
                about: Some(PlanPlace::from(Part::Choice {
                    id: dead_address.clone(),
                })),
                add: None,
            }],
            outcomes: vec![
                Outcome {
                    what: "Longest wait between two tries".to_owned(),
                    today: Some("no limit".to_owned()),
                    after: "30 seconds".to_owned(),
                    checked: Checked::By {
                        step: step.clone(),
                        how: None,
                    },
                    worse: false,
                },
                Outcome {
                    what: "Tries in 3 days, if nobody answers".to_owned(),
                    today: Some("17".to_owned()),
                    after: "about 8,600".to_owned(),
                    checked: Checked::Said("Worked out, not tested".to_owned()),
                    worse: true,
                },
            ],
            how: Some(How {
                text: Some(
                    "Every wait goes through one function, `retry_delay_ms`. It now takes the \
                     smaller of two numbers: the doubled wait, or 30 seconds."
                        .to_owned(),
                ),
                parts: None,
                follow: None,
            }),
            steps: vec![PlanStep::example()],
            starts: None,
            date: None,
            money: None,
            work_cost: Some(Amount::from_hundredths(60)),
            way_back: Some("one revert".to_owned()),
            meanwhile: Some("Nothing reaches customers until you ship.".to_owned()),
            outside: Vec::new(),
            shapes: Vec::new(),
            choices: vec![PlanChoice {
                id: dead_address,
                question: "What happens to an address that never answers?".to_owned(),
                picked: PlanOption {
                    name: "It keeps trying every 30 seconds".to_owned(),
                    says: "The queue already gives up after 3 days.".to_owned(),
                    values: Vec::new(),
                },
                others: vec![PlanOption {
                    name: "Every 10 minutes after the first hour".to_owned(),
                    says: "About 550 tries in 3 days. One more rule to explain.".to_owned(),
                    values: Vec::new(),
                }],
                compared_on: Vec::new(),
                steps: vec![step.clone()],
                answers: Vec::new(),
            }],
            risks: vec![Risk {
                what: "A server that is coming back gets hit too often".to_owned(),
                shows: "The dashboard shows an address that answers and then fails again."
                    .to_owned(),
                then: "Raise the constant. It is one line.".to_owned(),
                steps: vec![step],
            }],
            limits: Limits {
                same: texts(["The first five tries, and the 3 days before giving up."]),
                left_out: vec![LeftOut {
                    what: "An alert when an address never answers".to_owned(),
                    why: "It adds about 10 minutes and one more file. Nobody is told today."
                        .to_owned(),
                    unprotected: true,
                }],
                unchecked: vec![Unchecked {
                    what: "That no customer counts on the longer waits".to_owned(),
                    why: "The code does not say. Support may know.".to_owned(),
                    step: None,
                }],
            },
            sources: PlanSources {
                read: texts(["src/retry.rs", "config/queue.toml", "PAY-418"]),
                missed: texts(["The webhooks dashboard: it asks for a sign-in"]),
            },
        }
    }
}

impl PlanStep {
    /// The one step of [`PlanDocument::example`].
    #[must_use]
    pub fn example() -> Self {
        /// Nine minutes, in seconds: a change of one function and its test.
        const TAKES: u64 = 540;
        Self {
            id: named("cap-wait"),
            title: "Cap the wait at 30 seconds".to_owned(),
            does: "Takes the smaller of the doubled wait and one constant.".to_owned(),
            takes: DurationSpec(TAKES),
            scope: texts(["src/retry.rs", "tests/retry.rs"]),
            criteria: vec![TaskCriterion::Cmd {
                cmd: "cargo test tenth_try_waits_30_seconds".to_owned(),
                proves: "The tenth try waits 30 seconds".to_owned(),
                proof: texts(["tests/retry.rs"]),
                guard: false,
                environment: None,
            }],
            changes: vec![PlannedChange {
                at: "src/retry.rs".to_owned(),
                what: "The smaller of the doubled wait and the limit".to_owned(),
                code: Some(
                    "1_000u64.saturating_mul(attempt.factor()).min(MAX_RETRY_DELAY_MS)".to_owned(),
                ),
            }],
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
}

fn tries() -> Picture {
    Picture {
        title: "In the first 17 minutes: 10 tries today, 38 after".to_owned(),
        note: Some("The first five tries land at the same moment as today.".to_owned()),
        draw: Drawing::Lanes(Lanes {
            end: 1023,
            ticks: vec![
                tick(0, "0"),
                tick(300, "5 min"),
                tick(600, "10 min"),
                tick(900, "15 min"),
            ],
            lanes: vec![
                Lane {
                    name: "Today".to_owned(),
                    says: "10 tries".to_owned(),
                    at: vec![1, 3, 7, 15, 31, 63, 127, 255, 511, 1023],
                    gap: Some(LaneGap {
                        from: 511,
                        to: 1023,
                        says: "8 min 32 s".to_owned(),
                    }),
                    after: false,
                    steps: Vec::new(),
                },
                Lane {
                    name: "After".to_owned(),
                    says: "38 tries".to_owned(),
                    at: [1, 3, 7, 15]
                        .into_iter()
                        .chain((31..=1021).step_by(30))
                        .collect(),
                    gap: None,
                    after: true,
                    steps: vec![named("cap-wait")],
                },
            ],
        }),
    }
}

fn named(id: &str) -> TaskId {
    TaskId::parse(id).unwrap_or_else(|_| TaskId::example())
}

fn tick(at: u64, label: &str) -> LaneTick {
    LaneTick {
        at,
        label: label.to_owned(),
    }
}

fn texts<const N: usize>(texts: [&str; N]) -> Vec<String> {
    texts.map(str::to_owned).to_vec()
}
