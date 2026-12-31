//! Offline seeded preview data used strictly when `yunta-desktop --preview` is passed.
//!
//! Supplies realistic protocol views (`RunView`, `DecisionView`, projects,
//! and sample worktree files) so the workstation renders every dock,
//! tab, switcher preview, and confirmation flow without a live daemon. The palette has a run in
//! each state its window can be in: see [`run_window`].

pub(crate) mod leeway;
pub(crate) mod models;
pub(crate) mod new_run;
mod plans;
mod relays;
pub(crate) mod run_window;
mod stopped;
pub(crate) mod usage;

use std::collections::BTreeMap;

use serde_json::json;
use yunta_domain::bridges::{AccountLink, KnownBridge};
use yunta_domain::config::KnownCli;
use yunta_domain::document::{
    FindingSeverity, PackManifest, Part, Passage, QuestionItem, QuestionType, QuestionsDocument,
    TaskCriterion,
};
use yunta_domain::event::{DecisionKind, RunStatus};
use yunta_domain::id::{DecisionId, Digest, NodePath, OptionId, RunId, SessionId, TaskId};
use yunta_domain::initiative::{
    InitiativeStageRuntime, InitiativeStageStatus, InitiativeState, InitiativeView,
};
use yunta_domain::knowledge::{KnowledgeMode, KnowledgeSourceKind, KnowledgeSourceSpec};
use yunta_domain::learning::{LearningProposal, LearningProposalStatus};
use yunta_domain::mark::Mark;
use yunta_domain::merge_queue::{MergeQueueItem, MergeQueueItemState, MergeQueueMode};
use yunta_domain::metrics::{
    EconomicsMetrics, FlowMetrics, HarnessHealthMetrics, MetricsSummaryView, QualityReworkMetrics,
};
use yunta_domain::outline::{BaseStatus, RouteStop, RouteStopKind, SessionStanding, StepStanding};
use yunta_domain::plan::card::PlanStepState;
use yunta_domain::plan::{
    How, LeftOut, Limits, PlanChoice, PlanDocument, PlanOption, PlanStep, PlannedChange, Risk,
};
use yunta_domain::routing::{AutomationRule, WorkspaceWorkflowEntry};
use yunta_domain::session_model::RelayCause;
use yunta_domain::spend::Usd;
use yunta_domain::visits::{visited, RepeatVisits, VisitPart, VisitsSign};
use yunta_domain::workspaces::{
    Access, Member, Operation, OperationContract, Organization, Team, WorkHistoryEntry, WorkItem,
    WorkRunSummary, WorkStatus, Workspace,
};
use yunta_protocol::methods::MergeQueueStatusView;
use yunta_protocol::usage::{PlanFitView, UsageView};
use yunta_protocol::views::{
    BaseCriterionView, ConfigSourceView, DecisionMenuEntry, DecisionSummaryView, DecisionView,
    DocumentDelivererView, FindingView, MigrationPlanView, NodeRouteView, NoteDestination,
    NoteState, NoteView, PackSummary, PartDiffState, ProviderStatusView, RecommendationView,
    RoundComparisonView, RouteView, RunView, SessionView, TaskView, TreeView, WorkflowPlace,
    WorkflowSourceView, WorkflowSummaryView,
};

use crate::workspace::{ConfigScope, ProjectEntry, WorktreeFileEntry, WorktreeFileStatus};

/// Complete offline preview bundle populated when `--preview` is active.
pub struct PreviewDataset {
    pub projects: Vec<ProjectEntry>,
    pub organizations: Vec<Organization>,
    pub teams: Vec<Team>,
    pub workspaces: Vec<Workspace>,
    pub workspace_workflows: BTreeMap<String, Vec<WorkspaceWorkflowEntry>>,
    pub bridges: Vec<KnownBridge>,
    pub account_links: Vec<AccountLink>,
    pub work_items: Vec<WorkItem>,
    pub runs: Vec<RunView>,
    pub workflows: Vec<WorkflowSummaryView>,
    pub workflow_sources: Vec<WorkflowSourceView>,
    pub config_sources: BTreeMap<ConfigScope, ConfigSourceView>,
    pub decisions: BTreeMap<DecisionId, DecisionView>,
    pub files: BTreeMap<String, Vec<WorktreeFileEntry>>,
    pub file_contents: BTreeMap<String, String>,
    pub metrics_summary: MetricsSummaryView,
    pub knowledge_sources: Vec<KnowledgeSourceSpec>,
    pub learning_proposals: Vec<LearningProposal>,
    pub merge_queue: MergeQueueStatusView,
    pub initiatives: Vec<InitiativeView>,
    pub packs: Vec<PackSummary>,
    pub providers: Vec<ProviderStatusView>,
    pub migration_plan: MigrationPlanView,
}

/// Two bridges nobody ships. What each one says of itself is all the screens have to go by.
fn bridges() -> Vec<KnownBridge> {
    serde_json::from_value(json!([
        {
            "name": "chat",
            "title": "Acme Chat",
            "version": "2.1.0",
            "facts": {
                "room": {
                    "title": "Room",
                    "example": "payments",
                    "hint": "The name after the # of the room",
                },
            },
            "account": {
                "title": "Member ID",
                "example": "M-204",
                "hint": "It is in the profile of the person, under their name",
            },
        },
        {
            "name": "tracker",
            "title": "Acme Tracker",
            "version": "1.4.0",
            "facts": {
                "board": {
                    "title": "Board",
                    "example": "PAY",
                    "hint": "The letters before the dash of a key",
                },
                "kind": {"title": "Kind", "example": "Bug"},
            },
            "account": {"title": "Badge", "example": "A-420"},
        },
    ]))
    .unwrap_or_default()
}

fn account_links() -> Vec<AccountLink> {
    serde_json::from_value(json!([
        {"bridge": "chat", "account": "M-204", "subject": "alice"},
        {"bridge": "tracker", "account": "A-420", "subject": "bob"},
    ]))
    .unwrap_or_default()
}

fn engineering_rules() -> Vec<AutomationRule> {
    serde_json::from_value(json!([
        {
            "id": "retry-bugs",
            "source": "tracker",
            "pattern": "*",
            "project": "payments-api",
            "workflow": "fragua",
            "conditions": {"labels": ["retry"], "facts": {"board": "PAY", "kind": "Bug"}},
        },
        {
            "id": "payments-room",
            "source": "chat",
            "pattern": "*",
            "project": "payments-api",
            "conditions": {"facts": {"room": "payments"}},
        },
    ]))
    .unwrap_or_default()
}

/// Builds the deterministic offline preview dataset.
#[must_use]
pub fn build_preview_dataset() -> PreviewDataset {
    let run_pay = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap_or_else(|_| RunId::example());
    let run_api = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FB2").unwrap_or_else(|_| RunId::example());
    let dec_plan =
        DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FC3").unwrap_or_else(|_| DecisionId::example());
    let sess_plan =
        SessionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FD4").unwrap_or_else(|_| SessionId::example());

    let node_plan = NodePath::parse("plan").unwrap_or_else(|_| NodePath::example());
    let node_gate = NodePath::parse("plan-gate").unwrap_or_else(|_| NodePath::example());
    let node_impl = NodePath::parse("implement").unwrap_or_else(|_| NodePath::example());
    let node_verify = NodePath::parse("verify").unwrap_or_else(|_| NodePath::example());
    let opt_approve = OptionId::parse("approve").unwrap_or_else(|_| OptionId::example());
    let opt_adjust = OptionId::parse("adjust").unwrap_or_else(|_| OptionId::example());
    let task_retry = TaskId::parse("retry-backoff").unwrap_or_else(|_| TaskId::example());
    let task_webhook = TaskId::parse("webhook-dedupe").unwrap_or_else(|_| TaskId::example());

    let planned_twice = VisitsSign {
        total: 2,
        title: visited(2, false),
        parts: vec![
            VisitPart {
                mark: Mark::SentBack,
                count: 1,
                said: "sent back once".to_string(),
            },
            VisitPart {
                mark: Mark::Done,
                count: 1,
                said: "then done".to_string(),
            },
        ],
    };
    let mut waiting_run = RunView {
        repeat_visits: RepeatVisits {
            after_failure: 0,
            sent_back: 1,
        },
        target: None,
        id: run_pay.clone(),
        revision: 4,
        workflow: "fragua".to_string(),
        project: Some(new_run::PROJECT.to_string()),
        stopped_on: None,
        resumes_at: None,
        status: RunStatus::Waiting,
        stop_reason: None,
        limit_reached: None,
        outcome: None,
        request: Some("PAY-142: Idempotent payment retry and webhook deduplication".to_string()),
        base_sha: "4a91c8e".to_string(),
        head_commit: "8c41d0f".to_string(),
        branch: Some("feature/pay-142-idempotent-retry".to_string()),
        route: RouteView {
            stops: vec![
                RouteStop {
                    sign: Some(planned_twice.clone()),
                    ..stop(RouteStopKind::Agent, "plan", StepStanding::Done)
                },
                stop(
                    RouteStopKind::Gate,
                    "plan-gate",
                    StepStanding::Waiting {
                        on: DecisionKind::Gate,
                    },
                ),
                stop(RouteStopKind::Agent, "implement", StepStanding::Ahead),
                stop(RouteStopKind::Command, "verify", StepStanding::Ahead),
            ],
            nodes: vec![
                NodeRouteView {
                    review_roles: Default::default(),
                    seats: vec![models::seat("builder")],
                    path: node_plan.clone(),
                    kind: "agent".to_string(),
                    in_walk: true,
                    excluded_reason: None,
                    standing: StepStanding::Done,
                    visits: 2,
                    sign: Some(planned_twice.clone()),
                    parked_by: None,
                },
                NodeRouteView {
                    review_roles: Default::default(),
                    seats: Vec::new(),
                    path: node_gate.clone(),
                    kind: "gate".to_string(),
                    in_walk: true,
                    excluded_reason: None,
                    standing: StepStanding::Waiting {
                        on: DecisionKind::Gate,
                    },
                    visits: 2,
                    sign: None,
                    parked_by: Some(dec_plan.clone()),
                },
                NodeRouteView {
                    review_roles: Default::default(),
                    seats: vec![models::seat("builder")],
                    path: node_impl.clone(),
                    kind: "tasks".to_string(),
                    in_walk: true,
                    excluded_reason: None,
                    standing: StepStanding::Ahead,
                    visits: 0,
                    sign: None,
                    parked_by: None,
                },
                NodeRouteView {
                    review_roles: Default::default(),
                    seats: Vec::new(),
                    path: node_verify.clone(),
                    kind: "check".to_string(),
                    in_walk: true,
                    excluded_reason: None,
                    standing: StepStanding::Ahead,
                    visits: 0,
                    sign: None,
                    parked_by: None,
                },
            ],
        },
        tasks: vec![
            TaskView {
                id: task_retry.as_str().to_string(),
                title: "Clamp exponential retry backoff with saturating_pow".to_string(),
                state: PlanStepState::Proposed,
                commit: None,
            },
            TaskView {
                id: task_webhook.as_str().to_string(),
                title: "Deduplicate Stripe webhooks by stripe_event_id".to_string(),
                state: PlanStepState::Proposed,
                commit: None,
            },
        ],
        decisions: vec![DecisionSummaryView {
            can_resolve: None,
            id: dec_plan.clone(),
            kind: DecisionKind::Gate,
            node: node_gate.clone(),
            open: true,
            pull_request_wait: None,
            about_the_checks: false,
            limit_reached: None,
            note_count: 1,
            resolved_option: None,
            expires_at: None,
        }],
        findings: vec![FindingView {
            id: "F-1".to_string(),
            severity: FindingSeverity::Blocking,
            summary: "Duplicate webhooks must preserve idempotency key ordering".to_string(),
            detail: None,
            location: Some("src/webhooks.rs:42".to_string()),
            settled: true,
            proposed_criterion: Some("cargo test -p payments webhook_dedupe".to_string()),
            answer: Some("Added unique constraint on stripe_event_id".to_string()),
        }],
        sessions: vec![SessionView {
            accounting: None,
            id: sess_plan.clone(),
            node: node_plan.clone(),
            visit: 2,
            agent_profile: "builder".to_string(),
            icon: models::icon("builder"),
            provider: "claude".to_string(),
            cli: Some(KnownCli::Claude),
            model: "claude-opus-5-6".to_string(),
            model_name: "Opus 5.6".to_string(),
            effort: Some("high".to_string()),
            distinct: None,
            goes_on_from: None,
            took_over: None,
            stand_in: None,
            earlier_stand_ins: Vec::new(),
            active: false,
            standing: SessionStanding::Waiting,
            backend: yunta_domain::launch::SandboxBackend::Seatbelt,
        }],
        usage: UsageView::default(),
        trees: vec![TreeView {
            path: "/tmp/yunta-preview/payments-api".to_string(),
            holder: "plan".to_string(),
            mode: "worktree".to_string(),
        }],
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        failures: Vec::new(),
        follows: None,
        worker_recovery: None,
        external_refs: Vec::new(),
    };

    usage::of_sessions(&mut waiting_run, &[1_560], usage::dollars(25));

    // The account of the builder ran out, its list names the reviewer, and the CLI of that one went
    // on with a smaller model.
    let mut first_impl = relays::session(
        "01ARZ3NDEKTSV4RRFFQ69G5FE4",
        node_impl.as_str(),
        "builder",
        KnownCli::Claude,
        "Opus 5.6",
    );
    let sess_impl = relays::session(
        "01ARZ3NDEKTSV4RRFFQ69G5FE5",
        node_impl.as_str(),
        "reviewer",
        KnownCli::Codex,
        "GPT 6.3 Astra",
    );
    let mut sess_impl = relays::takes_over(&mut first_impl, RelayCause::OutOfQuota, sess_impl);
    let sol = relays::stand_in(&sess_impl, "GPT 6.2 Sol", RelayCause::Flagged);
    sess_impl.stand_in = Some(sol.clone());

    let mut running_run = RunView {
        repeat_visits: RepeatVisits::default(),
        target: None,
        id: run_api.clone(),
        revision: 2,
        workflow: "fragua".to_string(),
        project: Some(new_run::PROJECT.to_string()),
        stopped_on: None,
        resumes_at: None,
        status: RunStatus::Running,
        stop_reason: None,
        limit_reached: None,
        outcome: None,
        request: Some("API-311: Rate-limit middleware metrics export".to_string()),
        base_sha: "91d0c1a".to_string(),
        head_commit: "b341e77".to_string(),
        branch: Some("feature/api-311-rate-limit".to_string()),
        route: RouteView {
            stops: vec![
                stop(RouteStopKind::Agent, "plan", StepStanding::Done),
                stop(RouteStopKind::Agent, "implement", StepStanding::Running),
            ],
            nodes: vec![
                NodeRouteView {
                    review_roles: Default::default(),
                    seats: vec![models::seat("builder")],
                    path: node_plan.clone(),
                    kind: "agent".to_string(),
                    in_walk: true,
                    excluded_reason: None,
                    standing: StepStanding::Done,
                    visits: 1,
                    sign: None,
                    parked_by: None,
                },
                NodeRouteView {
                    review_roles: Default::default(),
                    seats: vec![models::seat("builder")],
                    path: node_impl.clone(),
                    kind: "tasks".to_string(),
                    in_walk: true,
                    excluded_reason: None,
                    standing: StepStanding::Running,
                    visits: 1,
                    sign: None,
                    parked_by: None,
                },
            ],
        },
        tasks: vec![TaskView {
            id: "rate-limit-metrics".to_string(),
            title: "Emit histogram buckets per tenant quota".to_string(),
            state: PlanStepState::Running,
            commit: None,
        }],
        decisions: Vec::new(),
        findings: Vec::new(),
        sessions: vec![first_impl.clone(), sess_impl.clone()],
        usage: UsageView::default(),
        trees: vec![TreeView {
            path: "/tmp/yunta-preview/auth-svc".to_string(),
            holder: "implement".to_string(),
            mode: "worktree".to_string(),
        }],
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        failures: Vec::new(),
        follows: None,
        worker_recovery: None,
        external_refs: Vec::new(),
    };

    usage::of_sessions(&mut running_run, &[1_675, 556], usage::dollars(25));

    let choice_id = TaskId::parse("backoff-ceiling").unwrap_or_else(|_| TaskId::example());
    let plan_doc = PlanDocument {
        claim: "Prevent duplicate payment charges under timeout retries and repeated webhook deliveries.".to_string(),
        how: Some(How {
            text: Some("Replaces unchecked exponentiation with saturating backoff capped at 30s and deduplicates inbound webhook events by stripe_event_id. Backoff math stays pure in src/retry.rs; webhook idempotency uses an atomic upsert guard before dispatching ledger mutations.".to_string()),
            ..How::default()
        }),
        choices: vec![PlanChoice {
            id: choice_id,
            question: "What maximum retry backoff ceiling should apply?".to_string(),
            picked: option(
                "30 seconds",
                "Balances upstream Stripe recovery against checkout latency SLO.",
            ),
            others: vec![
                option("15 seconds", "Stripe takes longer than that to come back."),
                option("60 seconds", "A checkout does not wait that long."),
            ],
            compared_on: Vec::new(),
            steps: vec![task_retry.clone()],
            answers: Vec::new(),
        }],
        limits: Limits {
            same: vec!["The first retries.".to_string()],
            left_out: vec![LeftOut {
                what: "Async dead-letter replay UI".to_string(),
                why: "Nobody asked for it.".to_string(),
                unprotected: false,
            }],
            unchecked: Vec::new(),
        },
        risks: vec![Risk {
            what: "Older clients retrying without Idempotency-Key header remain pass-through."
                .to_string(),
            shows: "A charge appears twice in the ledger.".to_string(),
            then: "Refund it and ask the client for the header.".to_string(),
            steps: vec![task_webhook.clone()],
        }],
        steps: vec![
            PlanStep {
                id: task_retry.clone(),
                title: "Clamp exponential retry backoff".to_string(),
                does: "Takes the smaller of the doubled wait and one constant.".to_string(),
                scope: vec!["src/retry.rs".to_string(), "tests/retry_backoff.rs".to_string()],
                changes: vec![PlannedChange {
                    at: "src/retry.rs".to_string(),
                    what: "Replace 2u64.pow(attempt) with saturating_pow capped at MAX_BACKOFF_SECS".to_string(),
                    code: None,
                }],
                criteria: vec![TaskCriterion::Cmd {
                    cmd: "cargo test -p payments retry_backoff".to_string(),
                    proves: "Backoff never overflows u64 and caps at 30s".to_string(),
                    proof: vec!["tests/retry_backoff.rs".to_string()],
                    guard: false,
                    environment: None,
                }],
                ..PlanStep::example()
            },
            PlanStep {
                id: task_webhook.clone(),
                title: "Deduplicate Stripe webhooks".to_string(),
                does: "Settles each Stripe event once.".to_string(),
                scope: vec!["src/webhooks.rs".to_string(), "tests/retry_backoff.rs".to_string()],
                depends_on: vec![task_retry.clone()],
                changes: vec![PlannedChange {
                    at: "src/webhooks.rs".to_string(),
                    what: "Insert stripe_event_id deduplication check inside transaction".to_string(),
                    code: None,
                }],
                criteria: vec![TaskCriterion::Cmd {
                    cmd: "cargo test -p payments webhook_dedupe".to_string(),
                    proves: "Duplicate webhook delivery executes charge settlement once".to_string(),
                    proof: vec!["tests/retry_backoff.rs".to_string()],
                    guard: false,
                    environment: None,
                }],
                ..PlanStep::example()
            },
        ],
        picture: None,
        look_first: Vec::new(),
        outcomes: Vec::new(),
        ..PlanDocument::example()
    };

    let q_backoff = TaskId::parse("backoff-cap").unwrap_or_else(|_| TaskId::example());
    let q_metric = TaskId::parse("emit-504-metric").unwrap_or_else(|_| TaskId::example());
    let q_header = TaskId::parse("retry-after-note").unwrap_or_else(|_| TaskId::example());
    let questions_doc = QuestionsDocument {
        questions: vec![
            QuestionItem {
                id: q_backoff,
                text: "Maximum retry backoff ceiling?".to_string(),
                kind: QuestionType::Choice,
                values: vec!["15s".to_string(), "30s".to_string(), "60s".to_string()],
                required: true,
                assumes: Some("30s".to_string()),
            },
            QuestionItem {
                id: q_metric,
                text: "Emit dedicated counter for upstream 504 retries?".to_string(),
                kind: QuestionType::Bool,
                values: Vec::new(),
                required: false,
                assumes: Some("true".to_string()),
            },
            QuestionItem {
                id: q_header,
                text: "Optional HTTP Retry-After header handling guidance:".to_string(),
                kind: QuestionType::Text,
                values: Vec::new(),
                required: false,
                assumes: None,
            },
        ],
    };

    let mut deliverers = BTreeMap::new();
    deliverers.insert(
        "tasks".to_string(),
        DocumentDelivererView {
            node: node_plan.clone(),
            visit: 2,
            session_id: Some(sess_plan.clone()),
            agent_profile: Some("builder".to_string()),
            model: Some("Opus 5.6".to_string()),
        },
    );

    let mut proof_files = BTreeMap::new();
    proof_files.insert(
        "tests/retry_backoff.rs".to_string(),
        "#[test]\nfn backoff_clamps_without_overflow() {\n    assert_eq!(next_backoff(0).as_secs(), 1);\n    assert_eq!(next_backoff(64).as_secs(), 30);\n}\n".to_string(),
    );

    let mut part_changes = BTreeMap::new();
    part_changes.insert("step:webhook-dedupe".to_string(), PartDiffState::Changed);
    part_changes.insert("claim".to_string(), PartDiffState::Stands);

    let mut diff_files = BTreeMap::new();
    diff_files.insert(
        "src/retry.rs".to_string(),
        vec![
            (0, "@@ -1,7 +1,9 @@".to_string()),
            (1, " use std::time::Duration;".to_string()),
            (2, "".to_string()),
            (3, "-pub const MAX_BACKOFF_SECS: u64 = 120;".to_string()),
            (
                3,
                "+/// Upper retry backoff bound (30s) aligned with checkout SLA.".to_string(),
            ),
            (4, "+pub const MAX_BACKOFF_SECS: u64 = 30;".to_string()),
            (5, "".to_string()),
            (
                6,
                " pub fn next_backoff(attempt: u32) -> Duration {".to_string(),
            ),
            (7, "-    let raw = 1u64 << attempt;".to_string()),
            (
                7,
                "+    let raw = 2u64.saturating_pow(attempt);".to_string(),
            ),
            (
                8,
                "     Duration::from_secs(raw.min(MAX_BACKOFF_SECS))".to_string(),
            ),
            (9, " }".to_string()),
        ],
    );
    diff_files.insert(
        "src/webhooks.rs".to_string(),
        vec![
            (0, "@@ -1,3 +1,6 @@".to_string()),
            (1, " pub fn record_event_once(store: &mut EventStore, stripe_event_id: &str) -> bool {".to_string()),
            (
                2,
                "+    if stripe_event_id.trim().is_empty() { return false; }".to_string(),
            ),
            (3, "     store.insert_unique_event(stripe_event_id)".to_string()),
            (4, " }".to_string()),
        ],
    );

    let decision_view = DecisionView {
        id: dec_plan.clone(),
        run: run_pay.clone(),
        revision: 4,
        kind: DecisionKind::Gate,
        node: node_gate,
        open: true,
        question: "Build idempotent payment retries without duplicate charges?".to_string(),
        detail: None,
        menu: vec![
            DecisionMenuEntry {
                option: opt_approve.clone(),
                offered: true,
                not_offered_reason: None,
                label: "Approve plan".to_string(),
                grant: None,
                leaves_undone: None,
                to_node: Some(node_impl.clone()),
                next_round: None,
                max_rounds: None,
                next_nodes: vec![node_impl.clone(), node_verify],
                next_task_count: Some(2),
                settles_findings: BTreeMap::new(),
                note_routing: vec![NoteDestination {
                    part: Part::Step { step: task_retry },
                    passage: Some(Passage { start: 42, end: 43 }),
                    target_kind: "task_session".to_string(),
                    target_name: Some("implement".to_string()),
                    builder_cannot_edit_proof: false,
                }],
                recommended: true,
            },
            DecisionMenuEntry {
                option: opt_adjust.clone(),
                offered: true,
                not_offered_reason: None,
                label: "Adjust plan".to_string(),
                grant: None,
                leaves_undone: None,
                to_node: Some(node_plan),
                next_round: Some(3),
                max_rounds: Some(3),
                next_nodes: Vec::new(),
                next_task_count: None,
                settles_findings: BTreeMap::new(),
                note_routing: Vec::new(),
                recommended: false,
            },
        ],
        recommendation: Some(RecommendationView {
            by: "reviewer".to_string(),
            option: opt_approve,
            reason:
                "Round 1 webhook deduplication note is addressed and zero blocking findings remain."
                    .to_string(),
        }),
        plan: Some(plan_doc),
        card: None,
        approval: None,
        questions: Some(questions_doc),
        document_deliverers: deliverers,
        base_criteria: vec![BaseCriterionView {
            task_id: "retry-backoff".to_string(),
            criterion_id: "c1".to_string(),
            proves: "Backoff never overflows u64 and caps at 30s".to_string(),
            command: "cargo test -p payments retry_backoff".to_string(),
            is_guard: false,
            base_status: BaseStatus::Red,
            proof_files: vec!["tests/retry_backoff.rs".to_string()],
        }],
        proof_files,
        diff_files,
        findings: vec![FindingView {
            id: "finding-retry-429".to_string(),
            severity: FindingSeverity::Major,
            location: Some("src/retry.rs:7".to_string()),
            summary: "Verify HTTP 429 Retry-After header respects the 30s ceiling.".to_string(),
            detail: None,
            settled: false,
            proposed_criterion: Some("cargo test -p payments retry_429_cap".to_string()),
            answer: None,
        }],
        notes: vec![NoteView {
            index: 1,
            author: "operator".to_string(),
            mine: true,
            part: Part::Plan,
            passage: Some(Passage { start: 42, end: 43 }),
            quoted_lines: vec![
                (42, "let raw = 2u64.saturating_pow(attempt);".to_string()),
                (
                    43,
                    "Duration::from_secs(raw.min(MAX_BACKOFF_SECS))".to_string(),
                ),
            ],
            text: "Confirm whether the 30s cap also applies to HTTP 429 Retry-After headers."
                .to_string(),
            state: NoteState::Pending,
            answers: Vec::new(),
            passage_status: Some(PartDiffState::Stands),
        }],
        opened_places: Vec::new(),
        previous_round: Some(RoundComparisonView {
            option_taken: opt_adjust,
            answer_text: Some("Ensure duplicate Stripe webhooks deduplicate cleanly.".to_string()),
            notes: Vec::new(),
            part_changes,
        }),
        resolved_option: None,
        resolved_text: None,
        operation_inputs: BTreeMap::new(),
        about_the_checks: false,
        launch_issues: Vec::new(),
        config_drift: None,
        stopped_on: None,
        may_not_fit: waiting_run.usage.meter.clone().map(|meter| PlanFitView {
            line: "$9.40 left. At the average so far, the 2 steps that did not start may use \
                   about $11.20."
                .to_string(),
            meter,
            expected: 11_200_000,
            steps: 2,
        }),
    };

    let mut decisions = BTreeMap::new();
    decisions.insert(dec_plan, decision_view);
    let question = stopped::question();
    decisions.insert(question.id.clone(), question);
    let at_a_limit = || {
        let recorded = run_window::runs().iter();
        recorded.filter(|held| usage::AT_A_LIMIT.contains(&held.state.as_str()))
    };
    let of_a_limit = at_a_limit().filter_map(|held| held.decision.clone());
    decisions.extend(of_a_limit.map(|decision| (decision.id.clone(), decision)));
    let repaired = run_window::repaired();
    if let Some(held) = repaired.and_then(|recorded| recorded.decision.clone()) {
        decisions.insert(held.id.clone(), held);
    }

    let mut files = BTreeMap::new();
    files.insert(
        run_pay.as_str().to_string(),
        vec![
            WorktreeFileEntry {
                path: "src/retry.rs".to_string(),
                status: WorktreeFileStatus::Modified,
                additions: 12,
                deletions: 3,
            },
            WorktreeFileEntry {
                path: "src/webhooks.rs".to_string(),
                status: WorktreeFileStatus::Added,
                additions: 38,
                deletions: 0,
            },
            WorktreeFileEntry {
                path: "tests/retry_backoff.rs".to_string(),
                status: WorktreeFileStatus::Added,
                additions: 24,
                deletions: 0,
            },
        ],
    );
    files.insert(
        run_api.as_str().to_string(),
        vec![WorktreeFileEntry {
            path: "src/middleware/rate_limit.rs".to_string(),
            status: WorktreeFileStatus::Modified,
            additions: 19,
            deletions: 4,
        }],
    );

    let mut file_contents = BTreeMap::new();
    file_contents.insert(
        "src/retry.rs".to_string(),
        "use std::time::Duration;\n\npub const MAX_BACKOFF_SECS: u64 = 30;\n\npub fn next_backoff(attempt: u32) -> Duration {\n    let raw = 2u64.saturating_pow(attempt);\n    Duration::from_secs(raw.min(MAX_BACKOFF_SECS))\n}\n".to_string(),
    );
    file_contents.insert(
        "src/webhooks.rs".to_string(),
        "pub fn record_event_once(store: &mut EventStore, stripe_event_id: &str) -> bool {\n    store.insert_unique_event(stripe_event_id)\n}\n".to_string(),
    );
    file_contents.insert(
        "tests/retry_backoff.rs".to_string(),
        "#[test]\nfn backoff_clamps_without_overflow() {\n    assert_eq!(next_backoff(0).as_secs(), 1);\n    assert_eq!(next_backoff(64).as_secs(), 30);\n}\n".to_string(),
    );

    let sample_workflow_yaml = "\
# Fragua engineering workflow with human plan gate
version: 1
description: Plan, gate review, implementation, and independent verification.
defaults:
  role: builder
  on_failure: { \"*\": ask }
nodes:
  # Draft implementation plan and criteria
  plan:
    kind: agent
    prompt: Read the request and draft a concrete implementation plan with criteria.
    outputs: { tasks: tasks }
  # Human review gate before code changes
  plan-gate:
    kind: gate
    after: [plan]
    message: Approve the implementation plan before writing code?
    shows: [nodes.plan.tasks]
    options:
      - { id: approve, label: Approve & Proceed, to: implement }
      - { id: adjust, label: Request Adjustment, to: plan, max: 3 }
  # Builds the approved steps with pre-written proofs
  implement:
    kind: tasks
    after: [plan-gate]
    plan: nodes.plan.tasks
    prompt: Build each approved step with its proofs.
  # Independent verification suite
  verify:
    kind: command
    after: [implement]
    run: test
    invariant: true
";

    let mut config_sources = BTreeMap::new();
    config_sources.insert(
        ConfigScope::Person,
        ConfigSourceView {
            scope: "person".to_string(),
            source: "# Personal workstation defaults\nversion: 1\ndefaults:\n  ask: when_needed\n"
                .to_string(),
            revision: Some("rev-person-preview".to_string()),
        },
    );
    config_sources.insert(
        ConfigScope::Project,
        ConfigSourceView {
            scope: "project".to_string(),
            source: models::PROJECT_CONFIG.to_string(),
            revision: Some("rev-project-preview".to_string()),
        },
    );
    config_sources.insert(
        ConfigScope::Organization,
        ConfigSourceView {
            scope: "org".to_string(),
            source: usage::policy_status(),
            revision: Some("rev-org-preview".to_string()),
        },
    );

    let metrics_summary = MetricsSummaryView {
        window: None,
        flow: Some(FlowMetrics {
            total_runs: 42,
            running_runs: 2,
            waiting_runs: 1,
            finished_runs: 39,
            delivered_runs: 36,
            median_duration_ms: 485_000,
        }),
        quality_rework: Some(QualityReworkMetrics {
            repeat_visits: yunta_domain::visits::RepeatVisits {
                after_failure: 5,
                sent_back: 1,
            },
            open_findings: 2,
            quarantined_flaky_tests: 1,
            clean_delivery_rate_bps: 8_570,
        }),
        harness_health: Some(HarnessHealthMetrics {
            confined_runs: 42,
            untrusted_gated_runs: 5,
            policy_refusals: 1,
            engine_faults: 0,
        }),
        economics: Some(EconomicsMetrics {
            cost: Usd::from_micros(318_400_000),
            tokens: 214_600_000,
            unpriced_tokens: 4_100_000,
            input_tokens: 206_100_000,
            cache_read_tokens: 171_100_000,
            avg_cost_per_run: Usd::from_micros(7_580_000),
        }),
    };

    let knowledge_sources = vec![
        KnowledgeSourceSpec {
            source_id: "org-security-handbook".to_string(),
            kind: KnowledgeSourceKind::Git,
            location: "https://github.com/acme/security-standards.git".to_string(),
            git_ref: Some("main".to_string()),
            precedence: 950,
            mode: KnowledgeMode::Inject,
            required: true,
            allowed_projects: vec!["*".to_string()],
            allowed_groups: Vec::new(),
            pinned_sha: Some("9f82c1a".to_string()),
        },
        KnowledgeSourceSpec {
            source_id: "payments-runbooks".to_string(),
            kind: KnowledgeSourceKind::Local,
            location: "docs/runbooks".to_string(),
            git_ref: None,
            precedence: 300,
            mode: KnowledgeMode::OnDemand,
            required: false,
            allowed_projects: vec!["payments-api".to_string()],
            allowed_groups: Vec::new(),
            pinned_sha: None,
        },
    ];

    let learning_proposals = vec![LearningProposal {
        proposal_id: "prop-retry-cap".to_string(),
        cluster_key: "retry-backoff-ceiling".to_string(),
        target_source_id: "payments-runbooks".to_string(),
        target_path: "docs/runbooks/retries.md".to_string(),
        title: "Document 30s payment retry backoff ceiling".to_string(),
        summary: "Three plan reviews flagged retry overflow and 30s checkout SLA ceiling."
            .to_string(),
        status: LearningProposalStatus::DraftPrOpen,
        pr_number: Some(418),
        pr_url: Some("https://github.com/acme/payments-api/pull/418".to_string()),
        cooldown_until_ms: None,
        requires_human_judge_review: false,
        created_at_ms: 1_734_000_000_000,
    }];

    let merge_queue = MergeQueueStatusView {
        mode: MergeQueueMode::PrApiStrict,
        paused: false,
        items: vec![MergeQueueItem {
            item_id: "mq-412".to_string(),
            project_id: "payments-api".to_string(),
            pr_number: 412,
            run_id: run_api.as_str().to_string(),
            branch_name: "yunta/rate-limit-metrics".to_string(),
            target_branch: "main".to_string(),
            pr_head_sha: "7c41d0e89a12".to_string(),
            parent_receipt: Digest::of_bytes(b"preview-receipt"),
            rejudgment_receipt: None,
            state: MergeQueueItemState::Rejudging,
            repair_count: 0,
            requires_human_reapproval: false,
            human_approved_sha: None,
            merge_sha: None,
            eviction_reason: None,
            repair_run_id: None,
            repair_expected_sha: None,
            updated_at_ms: 1_734_000_000_000,
        }],
    };

    let initiatives = vec![
        InitiativeView {
            id: "q4-payment-resilience".to_string(),
            description:
                "Roll out bounded retry policies and webhook deduplication across services."
                    .to_string(),
            state: InitiativeState::Running,
            stages: vec![
                InitiativeStageRuntime {
                    id: "payments-core".to_string(),
                    project_id: "payments-api".to_string(),
                    workflow: "fragua".to_string(),
                    operation: None,
                    status: InitiativeStageStatus::Running,
                    visit: 1,
                    run_id: Some(run_pay.as_str().to_string()),
                    work_item_id: None,
                    operation_status: None,
                    pr_url: None,
                    head_sha: None,
                    merge_sha: None,
                    outputs: BTreeMap::new(),
                    failure_reason: None,
                },
                InitiativeStageRuntime {
                    id: "edge-gateway".to_string(),
                    project_id: "auth-svc".to_string(),
                    workflow: "fragua".to_string(),
                    operation: None,
                    status: InitiativeStageStatus::Pending,
                    visit: 1,
                    run_id: None,
                    work_item_id: None,
                    operation_status: None,
                    pr_url: None,
                    head_sha: None,
                    merge_sha: None,
                    outputs: BTreeMap::new(),
                    failure_reason: None,
                },
            ],
            updated_at_ms: 1_734_000_000_000,
        },
        InitiativeView {
            id: "checkout-audit-rollout".to_string(),
            description: "Request security-audit from Engineering, then roll out checkout changes."
                .to_string(),
            state: InitiativeState::Defined,
            stages: vec![
                InitiativeStageRuntime {
                    id: "audit".to_string(),
                    project_id: "payments-api".to_string(),
                    workflow: String::new(),
                    operation: Some("security-audit".to_string()),
                    status: InitiativeStageStatus::Pending,
                    visit: 1,
                    run_id: None,
                    work_item_id: None,
                    operation_status: None,
                    pr_url: None,
                    head_sha: None,
                    merge_sha: None,
                    outputs: BTreeMap::new(),
                    failure_reason: None,
                },
                InitiativeStageRuntime {
                    id: "rollout".to_string(),
                    project_id: "payments-api".to_string(),
                    workflow: "fragua".to_string(),
                    operation: None,
                    status: InitiativeStageStatus::Pending,
                    visit: 1,
                    run_id: None,
                    work_item_id: None,
                    operation_status: None,
                    pr_url: None,
                    head_sha: None,
                    merge_sha: None,
                    outputs: BTreeMap::new(),
                    failure_reason: None,
                },
            ],
            updated_at_ms: 1_734_000_000_000,
        },
    ];

    let packs = vec![PackSummary {
        name: "fragua".to_string(),
        publisher: "yunta".to_string(),
        version: "1.0.0".to_string(),
        source: "bundled".to_string(),
        manifest: PackManifest::example(),
    }];

    let migration_plan = MigrationPlanView {
        ready: true,
        maintenance_mode: false,
        schema_version: 7,
        supported_schema_version: 7,
        projection_version: 1,
        supported_projection_version: 1,
        items: Vec::new(),
    };

    let organizations = vec![Organization {
        id: "acme-eng".to_string(),
        name: "Acme Engineering".to_string(),
        revision: 2,
        owners: vec!["alice".to_string()],
        projects: vec!["payments-api".to_string(), "auth-svc".to_string()],
    }];

    let teams = vec![
        Team {
            id: "payments-core".to_string(),
            name: "Payments Core".to_string(),
            revision: 1,
            organization: "acme-eng".to_string(),
            members: vec!["alice".to_string(), "bob".to_string()],
            projects: vec!["payments-api".to_string()],
        },
        Team {
            id: "platform-sec".to_string(),
            name: "Platform Security".to_string(),
            revision: 1,
            organization: "acme-eng".to_string(),
            members: vec!["carol".to_string()],
            projects: vec!["auth-svc".to_string()],
        },
    ];

    let workspaces = vec![
        Workspace {
            id: "engineering".to_string(),
            name: "Engineering".to_string(),
            revision: 3,
            organization: Some("acme-eng".to_string()),
            administrators: vec!["alice".to_string()],
            can_manage: Some(true),
            can_configure: Some(true),
            project_access: Some(BTreeMap::from([
                ("payments-api".to_string(), Access::Approve),
                ("auth-svc".to_string(), Access::Approve),
            ])),
            projects: vec!["payments-api".to_string(), "auth-svc".to_string()],
            members: vec![
                Member {
                    subject: "alice".to_string(),
                    project: "payments-api".to_string(),
                    access: Access::Approve,
                },
                Member {
                    subject: "group:platform".to_string(),
                    project: "auth-svc".to_string(),
                    access: Access::Run,
                },
                Member {
                    subject: "team:payments-core".to_string(),
                    project: "payments-api".to_string(),
                    access: Access::Run,
                },
            ],
            knowledge: vec![
                "org-security-handbook".to_string(),
                "payments-runbooks".to_string(),
            ],
            operations: vec![Operation {
                name: "security-audit".to_string(),
                project: "auth-svc".to_string(),
                workflow: "fragua".to_string(),
                consumers: vec!["checkout".to_string()],
                inputs: vec!["service".to_string()],
                outputs: vec!["audit-report".to_string()],
            }],
            automations: engineering_rules(),
            available_operations: Vec::new(),
            available_contracts: Vec::new(),
        },
        Workspace {
            id: "checkout".to_string(),
            name: "Checkout".to_string(),
            revision: 1,
            organization: Some("acme-eng".to_string()),
            administrators: vec!["bob".to_string()],
            can_manage: Some(true),
            can_configure: Some(true),
            project_access: Some(BTreeMap::from([("payments-api".to_string(), Access::Run)])),
            projects: vec!["payments-api".to_string()],
            members: vec![Member {
                subject: "team:payments-core".to_string(),
                project: "payments-api".to_string(),
                access: Access::Run,
            }],
            knowledge: vec!["payments-runbooks".to_string()],
            operations: Vec::new(),
            automations: Vec::new(),
            available_operations: vec!["security-audit".to_string()],
            available_contracts: vec![OperationContract {
                name: "security-audit".to_string(),
                inputs: vec!["service".to_string()],
                outputs: vec!["audit-report".to_string()],
            }],
        },
    ];

    let mut workspace_workflows = BTreeMap::new();
    workspace_workflows.insert(
        "engineering".to_string(),
        vec![
            WorkspaceWorkflowEntry {
                project: "payments-api".to_string(),
                workflow: "fragua".to_string(),
                description: "Plan, gate review, implementation, and verification.".to_string(),
                access: Access::Approve,
                can_run: true,
            },
            WorkspaceWorkflowEntry {
                project: "auth-svc".to_string(),
                workflow: "fragua".to_string(),
                description: "Security and middleware workflow for auth-svc.".to_string(),
                access: Access::Run,
                can_run: true,
            },
        ],
    );
    workspace_workflows.insert(
        "checkout".to_string(),
        vec![WorkspaceWorkflowEntry {
            project: "payments-api".to_string(),
            workflow: "fragua".to_string(),
            description: "Checkout retry and settlement workflow.".to_string(),
            access: Access::Run,
            can_run: true,
        }],
    );

    let work_items = vec![
        WorkItem {
            id: "wi-101".to_string(),
            suggested_project: Some("payments-api".to_string()),
            preview: None,
            initiative_id: Some("q4-payment-resilience".to_string()),
            source: "chat".parse().ok(),
            external_ref: Some("payments/1842".to_string()),
            workspace: "engineering".to_string(),
            request: "Harden payments-api retry backoff ceiling and verify webhook deduplication"
                .to_string(),
            workflow: "fragua".to_string(),
            project: None,
            operation: None,
            choices: vec!["payments-api".to_string(), "auth-svc".to_string()],
            actor: "alice".to_string(),
            status: WorkStatus::NeedsSelection,
            run_id: None,
            can_respond: true,
            operation_inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            history: vec![WorkHistoryEntry {
                revision: 1,
                status: WorkStatus::NeedsSelection,
                kind: "submit".to_string(),
                at_ms: None,
                actor: Some("alice".to_string()),
                summary: Some("Multiple eligible projects matched; select one target.".to_string()),
                project: None,
                workflow: Some("fragua".to_string()),
                operation: None,
                stage_id: None,
                run_id: None,
                initiative_id: None,
                catalog_revision: Some(3),
            }],
            runs: Vec::new(),
            explanation: None,
        },
        WorkItem {
            id: "wi-102".to_string(),
            suggested_project: None,
            preview: None,
            initiative_id: None,
            source: None,
            external_ref: None,
            workspace: "checkout".to_string(),
            request: "Review Stripe webhook idempotency index before rollout".to_string(),
            workflow: "fragua".to_string(),
            project: Some("payments-api".to_string()),
            operation: None,
            choices: vec!["payments-api".to_string()],
            actor: "alice".to_string(),
            status: WorkStatus::Ready,
            run_id: None,
            can_respond: true,
            operation_inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            history: vec![
                WorkHistoryEntry {
                    revision: 1,
                    status: WorkStatus::NeedsSelection,
                    kind: "submit".to_string(),
                    at_ms: None,
                    actor: Some("alice".to_string()),
                    summary: None,
                    project: None,
                    workflow: Some("fragua".to_string()),
                    operation: None,
                    stage_id: None,
                    run_id: None,
                    initiative_id: None,
                    catalog_revision: Some(1),
                },
                WorkHistoryEntry {
                    revision: 2,
                    status: WorkStatus::Ready,
                    kind: "select".to_string(),
                    at_ms: None,
                    actor: Some("alice".to_string()),
                    project: Some("payments-api".to_string()),
                    workflow: Some("fragua".to_string()),
                    operation: None,
                    stage_id: None,
                    run_id: None,
                    initiative_id: None,
                    catalog_revision: Some(1),
                    summary: Some("Target project confirmed as payments-api.".to_string()),
                },
            ],
            runs: Vec::new(),
            explanation: None,
        },
        WorkItem {
            id: "wi-103".to_string(),
            suggested_project: None,
            preview: None,
            initiative_id: None,
            source: None,
            external_ref: None,
            workspace: "engineering".to_string(),
            request: "Run security-audit on auth-svc token refresh headers for Checkout"
                .to_string(),
            workflow: "fragua".to_string(),
            project: Some("auth-svc".to_string()),
            operation: Some("security-audit".to_string()),
            choices: Vec::new(),
            actor: "bob".to_string(),
            status: WorkStatus::Requested,
            run_id: None,
            can_respond: true,
            operation_inputs: BTreeMap::from([("service".to_string(), "payments-api".to_string())]),
            outputs: BTreeMap::new(),
            history: vec![WorkHistoryEntry {
                revision: 1,
                status: WorkStatus::Requested,
                kind: "operation_requested".to_string(),
                at_ms: None,
                actor: Some("bob".to_string()),
                project: Some("auth-svc".to_string()),
                workflow: Some("fragua".to_string()),
                operation: Some("security-audit".to_string()),
                stage_id: None,
                run_id: None,
                initiative_id: None,
                catalog_revision: Some(3),
                summary: Some("Requested operation `security-audit` from checkout.".to_string()),
            }],
            runs: Vec::new(),
            explanation: None,
        },
        WorkItem {
            id: "wi-104".to_string(),
            suggested_project: None,
            preview: None,
            initiative_id: Some("q4-payment-resilience".to_string()),
            source: "tracker".parse().ok(),
            external_ref: Some("PAY-142".to_string()),
            workspace: "engineering".to_string(),
            request: "PAY-142: Idempotent payment retry and webhook deduplication".to_string(),
            workflow: "fragua".to_string(),
            project: Some("payments-api".to_string()),
            operation: None,
            choices: Vec::new(),
            actor: "alice".to_string(),
            status: WorkStatus::Running,
            run_id: Some(run_pay.clone()),
            can_respond: false,
            operation_inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            history: vec![
                WorkHistoryEntry {
                    revision: 1,
                    status: WorkStatus::Ready,
                    kind: "submit".to_string(),
                    at_ms: None,
                    actor: Some("alice".to_string()),
                    project: Some("payments-api".to_string()),
                    workflow: Some("fragua".to_string()),
                    operation: None,
                    stage_id: None,
                    run_id: None,
                    initiative_id: Some("q4-payment-resilience".to_string()),
                    catalog_revision: Some(3),
                    summary: None,
                },
                WorkHistoryEntry {
                    revision: 2,
                    status: WorkStatus::Running,
                    kind: "start".to_string(),
                    at_ms: None,
                    actor: Some("alice".to_string()),
                    project: Some("payments-api".to_string()),
                    workflow: Some("fragua".to_string()),
                    operation: None,
                    stage_id: None,
                    run_id: Some(run_pay.clone()),
                    initiative_id: Some("q4-payment-resilience".to_string()),
                    catalog_revision: Some(3),
                    summary: Some(format!("Started run {}", run_pay.short_id())),
                },
            ],
            runs: vec![WorkRunSummary {
                run_id: run_pay.clone(),
                project: "payments-api".to_string(),
                workflow: "fragua".to_string(),
                status: RunStatus::Waiting,
                outcome: None,
                relation: Some("primary".to_string()),
                stage_id: None,
                visit: Some(1),
                pr_url: None,
                pr_number: None,
                merge_sha: None,
                receipt: None,
                verified: None,
            }],
            explanation: None,
        },
    ];

    PreviewDataset {
        projects: vec![
            ProjectEntry {
                name: "payments-api".to_string(),
                path: "/tmp/yunta-preview/payments-api".to_string(),
            },
            ProjectEntry {
                name: "auth-svc".to_string(),
                path: "/tmp/yunta-preview/auth-svc".to_string(),
            },
        ],
        bridges: bridges(),
        account_links: account_links(),
        organizations,
        teams,
        workspaces,
        workspace_workflows,
        work_items,
        runs: [waiting_run, running_run]
            .into_iter()
            .chain(stopped::runs())
            .chain(at_a_limit().map(|held| held.run.clone()))
            .chain(repaired.map(|recorded| recorded.run.clone()))
            .collect(),
        workflows: new_run::workflows(),
        workflow_sources: vec![WorkflowSourceView {
            name: "fragua".to_string(),
            place: WorkflowPlace::Project,
            source: sample_workflow_yaml.to_string(),
            revision: "rev-fragua-preview".to_string(),
            inputs: Vec::new(),
            gates: BTreeMap::from([(
                "plan-gate".to_string(),
                vec!["approve".to_string(), "adjust".to_string()],
            )]),
        }],
        config_sources,
        decisions,
        files,
        file_contents,
        metrics_summary,
        knowledge_sources,
        learning_proposals,
        merge_queue,
        initiatives,
        packs,
        providers: models::statuses(),
        migration_plan,
    }
}

fn option(name: &str, says: &str) -> PlanOption {
    PlanOption {
        name: name.to_string(),
        says: says.to_string(),
        values: Vec::new(),
    }
}

fn stop(kind: RouteStopKind, label: &str, standing: StepStanding) -> RouteStop {
    RouteStop {
        kind,
        label: label.to_string(),
        node: NodePath::parse(label).ok(),
        standing,
        sign: None,
        roles: Vec::new(),
    }
}
