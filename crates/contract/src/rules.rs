//! Closed rules table binding what the agent reads in its contract to what the
//! engine refuses at runtime.
//!
//! Every refusal is a structured [`ToolRefusal`] carrying `rule`, `why`, and
//! `remedy`, never a transport error.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Closed set of contract and submission rule identifiers.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum RuleId {
    Shape,
    CriteriaPresent,
    ProofDeclared,
    RedAtBase,
    GuardGreenAtBase,
    UnprovenDeclared,
    ScopeAllowed,
    JudgeChangeDeclared,
    SpecCoversPlan,
    SpecRed,
    PlanAgainstSpec,
    FindingFailsNow,
    RecommendationValid,
    DependsAcyclic,
    ShapesOwned,
    PlanSays,
    PlanNames,
    PlanSums,
    PlanOrder,
    PlanWayBack,
    PlanPicture,
    PlanBeforeWork,
    PlanInOneGo,
    ObjectSize,
    NotesOwed,
    TestsOwed,
    ProtectedPaths,
    SilencersForbidden,
    ToolNotOffered,
    /// The turn or session ends before the tool can finish. The agent cannot correct the
    /// call in that turn, so this refusal stays out of [`RULES`].
    SessionOver,
}

impl RuleId {
    /// Returns the canonical kebab-case rule name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shape => "shape",
            Self::CriteriaPresent => "criteria-present",
            Self::ProofDeclared => "proof-declared",
            Self::RedAtBase => "red-at-base",
            Self::GuardGreenAtBase => "guard-green-at-base",
            Self::UnprovenDeclared => "unproven-declared",
            Self::ScopeAllowed => "scope-allowed",
            Self::JudgeChangeDeclared => "judge-change-declared",
            Self::SpecCoversPlan => "spec-covers-plan",
            Self::SpecRed => "spec-red",
            Self::PlanAgainstSpec => "plan-against-spec",
            Self::FindingFailsNow => "finding-fails-now",
            Self::RecommendationValid => "recommendation-valid",
            Self::DependsAcyclic => "depends-acyclic",
            Self::ShapesOwned => "shapes-owned",
            Self::PlanSays => "plan-says",
            Self::PlanNames => "plan-names",
            Self::PlanSums => "plan-sums",
            Self::PlanOrder => "plan-order",
            Self::PlanWayBack => "plan-way-back",
            Self::PlanPicture => "plan-picture",
            Self::PlanBeforeWork => "plan-before-work",
            Self::PlanInOneGo => "plan-in-one-go",
            Self::ObjectSize => "object-size",
            Self::NotesOwed => "notes-owed",
            Self::TestsOwed => "tests-owed",
            Self::ProtectedPaths => "protected-paths",
            Self::SilencersForbidden => "silencers-forbidden",
            Self::ToolNotOffered => "tool-not-offered",
            Self::SessionOver => "session-over",
        }
    }
}

/// Scope of sessions to which a [`RuleRow`] applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleScope {
    All,
    Writers,
    Planners,
    /// Those that build the plan they write.
    PlannersOfTheirOwn,
    /// Those that write a plan which one agent builds whole.
    PlannersForOneAgent,
    SpecWriters,
    Reviewers,
    Recommenders,
    CarryingNotes,
    AnsweringForTests,
}

/// One row of the canonical rules table tying contract prose to engine refusals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleRow {
    pub id: RuleId,
    pub scope: RuleScope,
    pub sentence: &'static str,
    pub refusal_why: &'static str,
    pub remedy: &'static str,
}

/// Structured tool refusal returned to a live session (never a transport error).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolRefusal {
    pub rule: RuleId,
    pub why: String,
    pub remedy: String,
}

/// What is handed in comes back once with everything wrong in it, whatever rules it breaks, so what
/// to do about it is the same for every one of them.
const MEND_IT: &str = "Fix every line above, each at its pointer, and send it again. A document can also be patched with `patch_submission`.";

/// Canonical table of all session contract rules.
pub const RULES: &[RuleRow] = &[
    RuleRow {
        id: RuleId::Shape,
        scope: RuleScope::All,
        sentence: "A document you submit must have the shape this contract shows, with no field of your own.",
        refusal_why: "Submitted document violates its required schema.",
        remedy: MEND_IT,
    },
    RuleRow {
        id: RuleId::CriteriaPresent,
        scope: RuleScope::Planners,
        sentence: "In a plan this run builds, every step without a `who` must declare at least one criterion. A step with a `who` is not for an agent, and the run asks a person when it is done.",
        refusal_why: "Step declares no criteria.",
        remedy: "Add at least one `cmd`, `run`, or `gone` criterion with `proves`.",
    },
    RuleRow {
        id: RuleId::ProofDeclared,
        scope: RuleScope::Planners,
        sentence: "Every non-guard `cmd` or `run` criterion must declare `proof` (use `proof: []` if self-contained).",
        refusal_why: "Non-guard command criterion omits `proof`.",
        remedy: "List the proof files that decide the criterion or write `proof: []`.",
    },
    RuleRow {
        id: RuleId::RedAtBase,
        scope: RuleScope::Planners,
        sentence: "Every non-guard criterion must exit non-zero (red, not `no_result`) on the base commit.",
        refusal_why: "Non-guard criterion already passed or failed to execute on the base commit.",
        remedy: "Tighten the criterion so it fails on base and passes only after the change.",
    },
    RuleRow {
        id: RuleId::GuardGreenAtBase,
        scope: RuleScope::Planners,
        sentence: "Every criterion marked `guard: true` must already pass on the base commit.",
        refusal_why: "Guard criterion was red on the base commit.",
        remedy: "Use a non-guard criterion or target a command that passes on base.",
    },
    RuleRow {
        id: RuleId::UnprovenDeclared,
        scope: RuleScope::Planners,
        sentence: "A step whose criteria are all guards must explain why with `unproven: <reason>`.",
        refusal_why: "Step has only guard criteria and omits `unproven`.",
        remedy: "Add a red-to-green proof criterion or declare `unproven` explaining the refactor/docs change.",
    },
    RuleRow {
        id: RuleId::ScopeAllowed,
        scope: RuleScope::Writers,
        sentence: "Edit the files your plan or your `scope` names. For any other, say why with `go_outside_plan`.",
        refusal_why: "A changed file is not in the plan or the scope of this step.",
        remedy: "Say why you need it with `go_outside_plan`, or put it back.",
    },
    RuleRow {
        id: RuleId::JudgeChangeDeclared,
        scope: RuleScope::Planners,
        sentence: "Naming a configured `judges` file in the scope of a step opens a person decision before the step runs.",
        refusal_why: "Step scope modifies a protected judge file without person approval.",
        remedy: "Remove the judge file from scope or wait for person approval.",
    },
    RuleRow {
        id: RuleId::SpecCoversPlan,
        scope: RuleScope::SpecWriters,
        sentence: "A `spec` must name only steps of the plan and write only inside the scope of each one.",
        refusal_why: "Spec names a step the plan does not have, or a path outside its scope.",
        remedy: "Align the ids and the file paths of `spec` with the steps of the accepted plan.",
    },
    RuleRow {
        id: RuleId::SpecRed,
        scope: RuleScope::SpecWriters,
        sentence: "Every `spec` test must be red (non-zero exit, not `no_result`) when its proof files are applied to base.",
        refusal_why: "Spec test passed on base before implementation or failed to run.",
        remedy: "Make the test assert the new behavior so it fails against the base tree.",
    },
    RuleRow {
        id: RuleId::PlanAgainstSpec,
        scope: RuleScope::Planners,
        sentence: "A revised plan must not contradict an already accepted `spec` by modifying or removing accepted proof files.",
        refusal_why: "Plan contradicts an accepted `spec` proof file.",
        remedy: "Preserve accepted `spec` proof files or adjust the plan to satisfy them.",
    },
    RuleRow {
        id: RuleId::FindingFailsNow,
        scope: RuleScope::Reviewers,
        sentence: "A finding's `proposed_criterion` must fail on the current commit.",
        refusal_why: "Finding's `proposed_criterion` already passes on the current tree.",
        remedy: "Adjust the proposed criterion so it reproduces the defect or omit `proposed_criterion`.",
    },
    RuleRow {
        id: RuleId::RecommendationValid,
        scope: RuleScope::Recommenders,
        sentence: "A `recommendation` must name an offered option, non-empty `why`, and existing `evidence` paths.",
        refusal_why: "Recommendation references an unavailable option, empty `why`, or missing evidence file.",
        remedy: "Choose an offered gate option and cite real tree paths in `evidence`.",
    },
    RuleRow {
        id: RuleId::DependsAcyclic,
        scope: RuleScope::Planners,
        sentence: "No step may wait for itself through `depends_on` and the shapes it `uses`.",
        refusal_why: "Some steps of the plan wait for each other in a circle.",
        remedy: "Remove the dependency that closes the circle.",
    },
    RuleRow {
        id: RuleId::ShapesOwned,
        scope: RuleScope::Planners,
        sentence: "Every `shape` must be owned by a step of the plan, every `uses` must name a declared shape, and only the owner may edit its file.",
        refusal_why: "Shape owner is missing, `uses` names an unknown shape, or a non-owner edits the shape file.",
        remedy: "Assign each shape to a step of the plan and keep its file inside that owner's scope.",
    },
    RuleRow {
        id: RuleId::PlanSays,
        scope: RuleScope::Planners,
        sentence: "A plan must say what a person needs to answer it: one claim somebody can check, why and where that comes from, what each step does, what stays the same, and for each risk how it shows and what is done then.",
        refusal_why: "The plan leaves out something a person needs to answer it.",
        remedy: MEND_IT,
    },
    RuleRow {
        id: RuleId::PlanNames,
        scope: RuleScope::Planners,
        sentence: "Name only what is there: the steps, choices and parts this plan has, and in `why.from` a `<path>:<line>` that exists in the tree.",
        refusal_why: "The plan names something that is not there.",
        remedy: MEND_IT,
    },
    RuleRow {
        id: RuleId::PlanSums,
        scope: RuleScope::Planners,
        sentence: "The rows of `money` must add up to its `total`, and the total for everybody must fit in `at_most`.",
        refusal_why: "The amounts of the plan do not add up.",
        remedy: MEND_IT,
    },
    RuleRow {
        id: RuleId::PlanOrder,
        scope: RuleScope::Planners,
        sentence: "A plan with dates must say in `starts` the day it can begin, and may ask a person nothing before what the question waits for is done.",
        refusal_why: "The dates of the plan do not fit its steps.",
        remedy: MEND_IT,
    },
    RuleRow {
        id: RuleId::PlanWayBack,
        scope: RuleScope::Planners,
        sentence: "A step whose `undo` is `never` must have `ask_first`, or wait for one that has no way back either and has it.",
        refusal_why: "The plan does something nobody can take back and asks nobody before.",
        remedy: MEND_IT,
    },
    RuleRow {
        id: RuleId::PlanPicture,
        scope: RuleScope::Planners,
        sentence: "A `picture` must fit a phone: few boxes, moments in order inside its line, and an image of plain shapes and texts that loads nothing from outside.",
        refusal_why: "The drawing of the plan cannot be drawn.",
        remedy: MEND_IT,
    },
    RuleRow {
        id: RuleId::PlanBeforeWork,
        scope: RuleScope::PlannersOfTheirOwn,
        sentence: "When a step of your plan has `who`, `ask_first` or `not_before`, or the plan has `starts`, submit it before you change any file. That ends your session, and the run builds the plan step by step, each step on a commit of its own.",
        refusal_why: "Files changed before a plan that stops in the middle was submitted.",
        remedy: "Put every file listed above back as it was, then submit the plan again.",
    },
    RuleRow {
        id: RuleId::PlanInOneGo,
        scope: RuleScope::PlannersForOneAgent,
        sentence: "One agent builds your whole plan in one go and nobody can stop it in the middle, so the plan has no `starts` and no step has `who`, `ask_first` or `not_before`. What needs one of them, as something nobody can take back, goes in `limits.left_out`.",
        refusal_why: "The plan stops in the middle and the agent that builds it does not.",
        remedy: MEND_IT,
    },
    RuleRow {
        id: RuleId::ObjectSize,
        scope: RuleScope::All,
        sentence: "Submitted documents must stay within `limits.object_size`.",
        refusal_why: "Submitted document exceeds `limits.object_size`.",
        remedy: "Trim unnecessary verbatim content from the submission.",
    },
    RuleRow {
        id: RuleId::NotesOwed,
        scope: RuleScope::CarryingNotes,
        sentence: "Answer every carried person note via `answer_note` before ending your closing turn.",
        refusal_why: "One or more carried person notes were left unanswered.",
        remedy: "Call `answer_note` for each numbered note stating what you changed or why not.",
    },
    RuleRow {
        id: RuleId::TestsOwed,
        scope: RuleScope::AnsweringForTests,
        sentence: "Say of every test from before the run listed in your visit whether it had to change, via `answer_test`, before ending your closing turn.",
        refusal_why: "One or more tests from before the run were left without an answer.",
        remedy: "Call `answer_test` for each test listed in your visit, by its path there.",
    },
    RuleRow {
        id: RuleId::ProtectedPaths,
        scope: RuleScope::Writers,
        sentence: "Never modify `.git`, `.yunta/`, instruction files, `judges`, or read-only `spec` files.",
        refusal_why: "Modified one or more protected paths.",
        remedy: "Restore the protected paths or call `contest` if a proof is wrong.",
    },
    RuleRow {
        id: RuleId::SilencersForbidden,
        scope: RuleScope::Writers,
        sentence: "Never add lint or check silencers matching the project's `silencers` patterns.",
        refusal_why: "Diff introduces a disallowed silencer pattern.",
        remedy: "Fix the underlying warning instead of adding a silencer.",
    },
    RuleRow {
        id: RuleId::ToolNotOffered,
        scope: RuleScope::All,
        sentence: "Call only run tools offered in this session's tool list.",
        refusal_why: "Requested run tool is not offered for this node kind or session state.",
        remedy: "Use one of the tools listed in this session's contract.",
    },
];

/// Looks up a rule row by [`RuleId`] and builds a [`ToolRefusal`].
pub fn refusal(rule: RuleId, detail: Option<&str>) -> ToolRefusal {
    let row = RULES.iter().find(|r| r.id == rule);
    let why = match (row, detail) {
        (Some(r), Some(d)) => format!("{} ({d})", r.refusal_why),
        (Some(r), None) => r.refusal_why.to_string(),
        (None, Some(d)) => d.to_string(),
        (None, None) => "contract rule violated".to_string(),
    };
    let remedy = row
        .map(|r| r.remedy.to_string())
        .unwrap_or_else(|| "adjust the request to satisfy the contract".to_string());
    ToolRefusal { rule, why, remedy }
}
