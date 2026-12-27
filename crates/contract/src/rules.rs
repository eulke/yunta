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
    ObjectSize,
    NotesOwed,
    ProtectedPaths,
    SilencersForbidden,
    ToolNotOffered,
    /// The session ended before its CLI heard of it. Not a rule of [`RULES`]: no session can keep
    /// it, so no contract says it.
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
            Self::ObjectSize => "object-size",
            Self::NotesOwed => "notes-owed",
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
    SpecWriters,
    Reviewers,
    Recommenders,
    CarryingNotes,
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

/// Canonical table of all session contract rules.
pub const RULES: &[RuleRow] = &[
    RuleRow {
        id: RuleId::Shape,
        scope: RuleScope::All,
        sentence: "Submitted documents must match their declared schema with no unknown fields.",
        refusal_why: "Submitted document violates its required schema.",
        remedy: "Fix every listed field error or use `patch_submission` on the failing field.",
    },
    RuleRow {
        id: RuleId::CriteriaPresent,
        scope: RuleScope::Planners,
        sentence: "Every task in a `tasks` plan must declare at least one criterion.",
        refusal_why: "Task declares no criteria.",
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
        sentence: "A task whose criteria are all guards must explain why with `unproven: <reason>`.",
        refusal_why: "Task has only guard criteria and omits `unproven`.",
        remedy: "Add a red-to-green proof criterion or declare `unproven` explaining the refactor/docs change.",
    },
    RuleRow {
        id: RuleId::ScopeAllowed,
        scope: RuleScope::Writers,
        sentence: "Edit only paths inside your declared `scope`; request extra paths via `request_scope`.",
        refusal_why: "Path falls outside declared scope or touches a protected path.",
        remedy: "Revert out-of-scope edits or call `request_scope` before editing.",
    },
    RuleRow {
        id: RuleId::JudgeChangeDeclared,
        scope: RuleScope::Planners,
        sentence: "Naming a configured `judges` file in task scope opens a person decision before the task runs.",
        refusal_why: "Task scope modifies a protected judge file without person approval.",
        remedy: "Remove the judge file from scope or wait for person approval.",
    },
    RuleRow {
        id: RuleId::SpecCoversPlan,
        scope: RuleScope::SpecWriters,
        sentence: "A `spec` must reference only tasks declared in the plan and write only inside each task's scope.",
        refusal_why: "Spec targets an unknown task or a path outside that task's scope.",
        remedy: "Align `spec` task ids and file paths with the accepted plan.",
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
        sentence: "Task `depends_on` and shape `uses` dependencies must reference declared tasks with no cycles.",
        refusal_why: "Plan task dependency graph contains an unknown task or cycle.",
        remedy: "Remove the cyclic or dangling task dependency.",
    },
    RuleRow {
        id: RuleId::ShapesOwned,
        scope: RuleScope::Planners,
        sentence: "Every `shape` must be owned by a task in the plan, every `uses` must name a declared shape, and only the owner may edit its file.",
        refusal_why: "Shape owner is missing, `uses` names an unknown shape, or a non-owner edits the shape file.",
        remedy: "Assign each shape to a task in the plan and keep its file inside that owner's scope.",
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
