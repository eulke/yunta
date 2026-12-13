//! Offline seeded preview data used strictly when `yunta-desktop --preview` is passed.
//!
//! Supplies realistic protocol views (`RunView`, `DecisionView`, voice entries,
//! projects, and sample worktree files) so the workstation renders every dock,
//! tab, switcher preview, and confirmation flow without a live daemon.

use std::collections::BTreeMap;

use yunta_domain::document::{
    FindingSeverity, Part, Passage, PlanChoice, QuestionItem, QuestionType, QuestionsDocument,
    TaskChange, TaskCriterion, TaskItem, TasksDocument, TokenTotals,
};
use yunta_domain::event::{DecisionKind, RunStatus};
use yunta_domain::id::{DecisionId, NodePath, OptionId, RunId, SessionId, TaskId};
use yunta_protocol::views::{
    BaseCriterionView, DecisionMenuEntry, DecisionSummaryView, DecisionView, DocumentDelivererView,
    FindingView, NodeRouteView, NoteDestination, NoteState, NoteView, PartDiffState,
    RecommendationView, RoundComparisonView, RouteView, RunView, SessionView, TaskView, TreeView,
    UsageView, WorkflowPlace, WorkflowSummaryView,
};

use crate::workspace::{ProjectEntry, VoiceEntry, WorktreeFileEntry, WorktreeFileStatus};

/// Complete offline preview bundle populated when `--preview` is active.
pub struct PreviewDataset {
    pub projects: Vec<ProjectEntry>,
    pub runs: Vec<RunView>,
    pub workflows: Vec<WorkflowSummaryView>,
    pub decisions: BTreeMap<DecisionId, DecisionView>,
    pub voice: BTreeMap<RunId, Vec<VoiceEntry>>,
    pub files: BTreeMap<String, Vec<WorktreeFileEntry>>,
    pub file_contents: BTreeMap<String, String>,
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
    let sess_impl =
        SessionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FE5").unwrap_or_else(|_| SessionId::example());

    let node_plan = NodePath::parse("plan").unwrap_or_else(|_| NodePath::example());
    let node_gate = NodePath::parse("plan-gate").unwrap_or_else(|_| NodePath::example());
    let node_impl = NodePath::parse("implement").unwrap_or_else(|_| NodePath::example());
    let node_verify = NodePath::parse("verify").unwrap_or_else(|_| NodePath::example());
    let opt_approve = OptionId::parse("approve").unwrap_or_else(|_| OptionId::example());
    let opt_adjust = OptionId::parse("adjust").unwrap_or_else(|_| OptionId::example());
    let task_retry = TaskId::parse("retry-backoff").unwrap_or_else(|_| TaskId::example());
    let task_webhook = TaskId::parse("webhook-dedupe").unwrap_or_else(|_| TaskId::example());

    let waiting_run = RunView {
        id: run_pay.clone(),
        revision: 4,
        workflow: "fragua".to_string(),
        status: RunStatus::Waiting,
        stop_reason: None,
        outcome: None,
        request: Some("PAY-142: Idempotent payment retry and webhook deduplication".to_string()),
        base_sha: "4a91c8e".to_string(),
        head_commit: "8c41d0f".to_string(),
        branch: Some("feature/pay-142-idempotent-retry".to_string()),
        route: RouteView {
            nodes: vec![
                NodeRouteView {
                    path: node_plan.clone(),
                    kind: "agent".to_string(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "done".to_string(),
                    visits: 2,
                    parked_by: None,
                },
                NodeRouteView {
                    path: node_gate.clone(),
                    kind: "gate".to_string(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "waiting".to_string(),
                    visits: 2,
                    parked_by: Some(dec_plan.clone()),
                },
                NodeRouteView {
                    path: node_impl.clone(),
                    kind: "tasks".to_string(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "pending".to_string(),
                    visits: 0,
                    parked_by: None,
                },
                NodeRouteView {
                    path: node_verify.clone(),
                    kind: "check".to_string(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "pending".to_string(),
                    visits: 0,
                    parked_by: None,
                },
            ],
        },
        tasks: vec![
            TaskView {
                id: task_retry.as_str().to_string(),
                title: "Clamp exponential retry backoff with saturating_pow".to_string(),
                status: "planned".to_string(),
                commit: None,
                carried_notes: Vec::new(),
            },
            TaskView {
                id: task_webhook.as_str().to_string(),
                title: "Deduplicate Stripe webhooks by stripe_event_id".to_string(),
                status: "planned".to_string(),
                commit: None,
                carried_notes: Vec::new(),
            },
        ],
        decisions: vec![DecisionSummaryView {
            id: dec_plan.clone(),
            kind: DecisionKind::Gate,
            node: node_gate.clone(),
            open: true,
            note_count: 1,
            resolved_option: None,
            expires_at: None,
        }],
        findings: vec![FindingView {
            id: "F-1".to_string(),
            severity: FindingSeverity::Blocking,
            summary: "Duplicate webhooks must preserve idempotency key ordering".to_string(),
            location: Some("src/webhooks.rs:42".to_string()),
            settled: true,
            proposed_criterion: Some("cargo test -p payments webhook_dedupe".to_string()),
            answer: Some("Added unique constraint on stripe_event_id".to_string()),
        }],
        sessions: vec![SessionView {
            id: sess_plan.clone(),
            node: node_plan.clone(),
            visit: 2,
            runner: "claude".to_string(),
            provider: "claude".to_string(),
            model: "opus".to_string(),
            active: false,
            parked: true,
            backend: "seatbelt".to_string(),
        }],
        usage: UsageView {
            tokens: TokenTotals {
                uncached_input: 9_300,
                output: 4_120,
                cache_read: 29_100,
                cache_write: 3_200,
                weighted_tokens: 41_200,
            },
            weighted_tokens: 41_200,
            cap: 200_000,
            cache_hit_rate: 0.76,
        },
        trees: vec![TreeView {
            path: "/tmp/yunta-preview/payments-api".to_string(),
            holder: "plan".to_string(),
            mode: "worktree".to_string(),
        }],
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        worker_recovery: None,
    };

    let running_run = RunView {
        id: run_api.clone(),
        revision: 2,
        workflow: "fragua".to_string(),
        status: RunStatus::Running,
        stop_reason: None,
        outcome: None,
        request: Some("API-311: Rate-limit middleware metrics export".to_string()),
        base_sha: "91d0c1a".to_string(),
        head_commit: "b341e77".to_string(),
        branch: Some("feature/api-311-rate-limit".to_string()),
        route: RouteView {
            nodes: vec![
                NodeRouteView {
                    path: node_plan.clone(),
                    kind: "agent".to_string(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "done".to_string(),
                    visits: 1,
                    parked_by: None,
                },
                NodeRouteView {
                    path: node_impl.clone(),
                    kind: "tasks".to_string(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "running".to_string(),
                    visits: 1,
                    parked_by: None,
                },
            ],
        },
        tasks: vec![TaskView {
            id: "rate-limit-metrics".to_string(),
            title: "Emit histogram buckets per tenant quota".to_string(),
            status: "running".to_string(),
            commit: None,
            carried_notes: Vec::new(),
        }],
        decisions: Vec::new(),
        findings: Vec::new(),
        sessions: vec![SessionView {
            id: sess_impl.clone(),
            node: node_impl.clone(),
            visit: 1,
            runner: "claude".to_string(),
            provider: "claude".to_string(),
            model: "sonnet".to_string(),
            active: true,
            parked: false,
            backend: "seatbelt".to_string(),
        }],
        usage: UsageView {
            tokens: TokenTotals {
                uncached_input: 4_400,
                output: 2_310,
                cache_read: 11_800,
                cache_write: 1_900,
                weighted_tokens: 18_500,
            },
            weighted_tokens: 18_500,
            cap: 200_000,
            cache_hit_rate: 0.72,
        },
        trees: vec![TreeView {
            path: "/tmp/yunta-preview/auth-svc".to_string(),
            holder: "implement".to_string(),
            mode: "worktree".to_string(),
        }],
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        worker_recovery: None,
    };

    let choice_id = TaskId::parse("backoff-ceiling").unwrap_or_else(|_| TaskId::example());
    let plan_doc = TasksDocument {
        summary: "Prevent duplicate payment charges under timeout retries and repeated webhook deliveries.".to_string(),
        description: Some("Replaces unchecked exponentiation with saturating backoff capped at 30s and deduplicates inbound webhook events by stripe_event_id.".to_string()),
        design: Some("Backoff math stays pure in src/retry.rs; webhook idempotency uses an atomic upsert guard before dispatching ledger mutations.".to_string()),
        choices: vec![PlanChoice {
            id: choice_id,
            question: "What maximum retry backoff ceiling should apply?".to_string(),
            choice: "30 seconds".to_string(),
            alternatives: vec!["15 seconds".to_string(), "60 seconds".to_string()],
            why: "Balances upstream Stripe recovery against checkout latency SLO.".to_string(),
            answers: Vec::new(),
        }],
        shapes: Vec::new(),
        out_of_scope: vec!["Async dead-letter replay UI".to_string()],
        risks: vec!["Older clients retrying without Idempotency-Key header remain pass-through.".to_string()],
        tasks: vec![
            TaskItem {
                id: task_retry.clone(),
                title: "Clamp exponential retry backoff".to_string(),
                scope: vec!["src/retry.rs".to_string(), "tests/retry_backoff.rs".to_string()],
                depends_on: Vec::new(),
                changes: vec![TaskChange {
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
                uses: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: None,
            },
            TaskItem {
                id: task_webhook.clone(),
                title: "Deduplicate Stripe webhooks".to_string(),
                scope: vec!["src/webhooks.rs".to_string(), "tests/retry_backoff.rs".to_string()],
                depends_on: vec![task_retry.clone()],
                changes: vec![TaskChange {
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
                uses: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: None,
            },
        ],
    };

    let q_backoff = TaskId::parse("backoff-cap").unwrap_or_else(|_| TaskId::example());
    let q_metric = TaskId::parse("emit-504-metric").unwrap_or_else(|_| TaskId::example());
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
        ],
    };

    let mut deliverers = BTreeMap::new();
    deliverers.insert(
        "tasks".to_string(),
        DocumentDelivererView {
            node: node_plan.clone(),
            visit: 2,
            session_id: Some(sess_plan),
            runner: Some("claude".to_string()),
            model: Some("opus".to_string()),
        },
    );

    let mut proof_files = BTreeMap::new();
    proof_files.insert(
        "tests/retry_backoff.rs".to_string(),
        "#[test]\nfn backoff_clamps_without_overflow() {\n    assert_eq!(next_backoff(0).as_secs(), 1);\n    assert_eq!(next_backoff(64).as_secs(), 30);\n}\n".to_string(),
    );

    let mut part_changes = BTreeMap::new();
    part_changes.insert("task:webhook-dedupe".to_string(), PartDiffState::Changed);
    part_changes.insert("summary".to_string(), PartDiffState::Stands);

    let decision_view = DecisionView {
        id: dec_plan.clone(),
        run: run_pay.clone(),
        kind: DecisionKind::Gate,
        node: node_gate,
        open: true,
        question: "Build idempotent payment retries without duplicate charges?".to_string(),
        menu: vec![
            DecisionMenuEntry {
                option: opt_approve.clone(),
                offered: true,
                not_offered_reason: None,
                to_node: Some(node_impl.clone()),
                next_round: None,
                max_rounds: None,
                next_nodes: vec![node_impl.clone(), node_verify],
                next_task_count: Some(2),
                settles_findings: BTreeMap::new(),
                note_routing: vec![NoteDestination {
                    part: Part::Task { task: task_retry },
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
        questions: Some(questions_doc),
        document_deliverers: deliverers,
        base_criteria: vec![BaseCriterionView {
            task_id: "retry-backoff".to_string(),
            criterion_id: "c1".to_string(),
            proves: "Backoff never overflows u64 and caps at 30s".to_string(),
            command: "cargo test -p payments retry_backoff".to_string(),
            is_guard: false,
            base_status: "failed_as_expected".to_string(),
            proof_files: vec!["tests/retry_backoff.rs".to_string()],
        }],
        proof_files,
        diff_files: BTreeMap::new(),
        findings: Vec::new(),
        notes: vec![NoteView {
            index: 1,
            author: "operator".to_string(),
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
        previous_round: Some(RoundComparisonView {
            option_taken: opt_adjust,
            answer_text: Some("Ensure duplicate Stripe webhooks deduplicate cleanly.".to_string()),
            notes: Vec::new(),
            part_changes,
        }),
        resolved_option: None,
        resolved_text: None,
    };

    let mut decisions = BTreeMap::new();
    decisions.insert(dec_plan, decision_view);

    let mut voice = BTreeMap::new();
    voice.insert(
        run_pay.clone(),
        vec![
            VoiceEntry::agent(
                1,
                "Read src/retry.rs and the payment timeout suite to verify overflow behavior.",
            ),
            VoiceEntry::tool(2, "Read", "src/retry.rs", "done 120ms", "pub fn next_backoff(attempt: u32) -> Duration {\n    let raw = 2u64.saturating_pow(attempt);\n    Duration::from_secs(raw.min(MAX_BACKOFF_SECS))\n}"),
            VoiceEntry::tool(3, "Edit", "src/webhooks.rs +38 -4", "done 85ms", "Added atomic stripe_event_id deduplication guard before settlement."),
            VoiceEntry::tool(4, "Bash", "cargo test -p payments", "ok 4.1s", "running 4 tests\ntest idempotency::dup_webhook ... ok\ntest retry::backoff_cap ... ok\ntest result: ok. 4 passed; 0 failed"),
            VoiceEntry::agent(
                5,
                "Plan round 2 is ready for review. Waiting on plan-gate confirmation before implementing tasks.",
            ),
        ],
    );
    voice.insert(
        run_api.clone(),
        vec![
            VoiceEntry::agent(
                1,
                "Inspecting middleware/rate_limit.rs and Prometheus registry bindings.",
            ),
            VoiceEntry::tool(
                2,
                "Grep",
                "tenant_quota src/",
                "done 45ms",
                "src/middleware/rate_limit.rs:88: pub fn record_quota_hit(...)",
            ),
            VoiceEntry::agent(
                3,
                "Implementing per-tenant bucket histogram and running integration checks.",
            ),
        ],
    );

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
        runs: vec![waiting_run, running_run],
        workflows: vec![WorkflowSummaryView {
            name: "fragua".to_string(),
            place: WorkflowPlace::Project,
            description: "Plan, gate review, task implementation, and independent verification."
                .to_string(),
            node_count: 4,
        }],
        decisions,
        voice,
        files,
        file_contents,
    }
}
