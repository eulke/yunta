//! `Stories` catalog exercising every rendered Yunta page in terminal cells
//! and Markdown with identical 1-based line and item numbering.

use std::collections::BTreeMap;

use surco_core::Document;
use yunta_domain::config::ConfigScope;
use yunta_domain::document::{FindingSeverity, Part, Passage, TaskCriterion, TokenTotals};
use yunta_domain::event::{DecisionKind, RunStatus};
use yunta_domain::id::{
    CommandName, DecisionId, NodePath, OptionId, RunId, RunnerName, TaskId, Timestamp,
};
use yunta_domain::plan::{
    How, LeftOut, Limits, PlanChoice, PlanDocument, PlanOption, PlanSources, PlanStep,
    PlannedChange, Risk, Why,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::views::{
    BaseCriterionView, ConfigDriftView, DaemonStatusView, DecisionMenuEntry, DecisionView,
    DocumentDelivererView, FindingView, GraphEdgeView, GraphNodeView, NodeRouteView,
    NoteDestination, NoteState, NoteView, RouteView, RunView, RunnerChangeView, StatsView,
    UsageView, WorkflowCheckView, WorkflowDiagnosticView, WorkflowGraphView,
};

use crate::plan::card::Reading;
use crate::plan::render_decision;
use crate::views::{
    render_daemon_status, render_error, render_run_list, render_run_status, render_stats,
    render_workflow_check, render_workflow_graph,
};

fn risk(what: &str) -> Risk {
    Risk {
        what: what.into(),
        shows: "`yunta pack add` says so and exits with an error.".into(),
        then: "Run it again once that is mended.".into(),
        steps: Vec::new(),
    }
}

fn left_out(what: &str) -> LeftOut {
    LeftOut {
        what: what.into(),
        why: "Nobody asked for it.".into(),
        unprotected: false,
    }
}

/// A failure decision whose runner's account refused the session after the person changed the
/// runner in the project file: the drift and the three options a screen paints.
#[must_use]
pub fn sample_rebind_decision() -> DecisionView {
    let entry = |id: &str, label: &str| DecisionMenuEntry {
        option: OptionId::parse(id).unwrap_or_else(|_| OptionId::example()),
        offered: true,
        not_offered_reason: None,
        to_node: None,
        next_round: None,
        max_rounds: None,
        next_nodes: Vec::new(),
        next_task_count: None,
        settles_findings: BTreeMap::new(),
        note_routing: Vec::new(),
        recommended: false,
        label: label.to_string(),
        grant: None,
    };
    let mut view = sample_plan_review_decision();
    view.kind = DecisionKind::Failure;
    view.node = NodePath::parse("builder").unwrap_or_else(|_| NodePath::example());
    view.question =
        "Claude Code ran out of quota\nThe builder step was using Opus 5.6, and builder \
                     has no fallback. Wait and retry, or go on with another model."
            .into();
    view.menu = vec![
        entry("retry", yunta_domain::drift::RETRY_AS_IT_WAS_LABEL),
        entry("rebind", yunta_domain::drift::REBIND_LABEL),
        entry("stop", "Stop run"),
    ];
    view.recommendation = None;
    view.plan = None;
    view.document_deliverers = BTreeMap::new();
    view.base_criteria = Vec::new();
    view.proof_files = BTreeMap::new();
    view.findings = Vec::new();
    view.notes = Vec::new();
    view.config_drift = Some(ConfigDriftView {
        heading: yunta_domain::drift::heading(Some(ConfigScope::Project)),
        runners: vec![RunnerChangeView {
            runner: RunnerName::parse("builder").unwrap_or_else(|_| RunnerName::example()),
            from: Some("Latest Opus on Claude Code".into()),
            to: "Gemini Neon on Antigravity".into(),
        }],
        kept: yunta_domain::drift::kept(&["commands".into(), "guards".into()], true),
    });
    view
}

/// One named visual story holding a complete Surco [`Document`].
#[derive(Debug, Clone)]
pub struct Story {
    pub name: &'static str,
    pub doc: Document,
}

/// Builds a rich plan-review [`DecisionView`] fixture covering tasks, choices,
/// out-of-scope items, risks, proof files with a foldable helper, long code,
/// findings, and notes.
#[must_use]
pub fn sample_plan_review_decision() -> DecisionView {
    let mut long_code_lines = Vec::new();
    for i in 1..=30 {
        long_code_lines.push(format!("let step_{i} = {i};"));
    }
    let long_code = long_code_lines.join("\n");

    let proof_source = "\
fn make_fixture() -> i32 {
    let a = 1;
    let b = 2;
    let c = a + b;
    c
}

#[test]
fn verifies_total() {
    assert_eq!(make_fixture(), 3);
}
";

    let plan = PlanDocument {
        claim: "Support global pack flag".into(),
        why: Why {
            reason: "A person keeps the same packs in every project.".into(),
            from: vec!["The request".into()],
        },
        picture: None,
        look_first: Vec::new(),
        outcomes: Vec::new(),
        how: Some(How {
            text: Some(
                "Build numbered code and folded proof files directly on Surco documents.".into(),
            ),
            ..How::default()
        }),
        starts: None,
        date: None,
        money: None,
        work_cost: None,
        way_back: Some("one revert".into()),
        meanwhile: None,
        outside: Vec::new(),
        steps: vec![PlanStep {
            id: TaskId::parse("global-flag").unwrap_or_else(|_| TaskId::example()),
            title: "Support global pack flag".into(),
            does: "Reads `--global` and writes to the store of the person.".into(),
            depends_on: Vec::new(),
            criteria: vec![TaskCriterion::Run {
                run: CommandName::parse("test").unwrap_or_else(|_| CommandName::example()),
                proves: "Flag parses cleanly and routes to person store".into(),
                proof: vec!["tests/pack_proof.rs".into()],
                guard: false,
                environment: None,
            }],
            unproven: None,
            uses: vec!["crates/cli".into()],
            changes: vec![PlannedChange {
                at: "crates/cli/src/pack.rs".into(),
                what: "Add --global option".into(),
                code: Some(long_code),
            }],
            notes: Some("Keep local and person stores strictly separated.".into()),
            invariants: vec!["Person store never touches project lockfile.".into()],
            scope: vec!["crates/cli/src/pack.rs".into()],
            ..PlanStep::example()
        }],
        shapes: Vec::new(),
        choices: vec![PlanChoice {
            id: TaskId::parse("person-store").unwrap_or_else(|_| TaskId::example()),
            question: "Where should person packs live?".into(),
            picked: PlanOption {
                name: "~/.yunta/packs".into(),
                says: "Matches ~/.yunta/workflows person layer.".into(),
                values: Vec::new(),
            },
            others: vec![PlanOption {
                name: "XDG cache dir".into(),
                says: "A cache may be emptied, and nobody expects that of a pack.".into(),
                values: Vec::new(),
            }],
            compared_on: Vec::new(),
            steps: Vec::new(),
            answers: vec!["Deterministic cross-platform person store.".into()],
        }],
        limits: Limits {
            same: vec!["Packs of a project stay in the project.".into()],
            left_out: vec![
                left_out("Remote registry mirrors"),
                left_out("Signed third-party bundles"),
            ],
            unchecked: Vec::new(),
        },
        risks: vec![
            risk("Stale lockfile entries when switching branches"),
            risk("Permission denied on read-only home directory"),
        ],
        sources: PlanSources {
            read: vec!["crates/cli/src/pack.rs".into()],
            missed: Vec::new(),
        },
    };

    let mut proof_files = BTreeMap::new();
    proof_files.insert("tests/pack_proof.rs".into(), proof_source.into());

    let mut deliverers = BTreeMap::new();
    deliverers.insert(
        "tasks".into(),
        DocumentDelivererView {
            node: NodePath::parse("plan").unwrap_or_else(|_| NodePath::example()),
            visit: 1,
            session_id: None,
            runner: Some("builder".into()),
            model: Some("GPT 6.2 Sol".into()),
        },
    );

    let task_id = TaskId::parse("global-flag").unwrap_or_else(|_| TaskId::example());
    let approve_opt = OptionId::parse("approve").unwrap_or_else(|_| OptionId::example());
    let adjust_opt = OptionId::parse("adjust").unwrap_or_else(|_| OptionId::example());

    DecisionView {
        id: DecisionId::parse("D-001").unwrap_or_else(|_| DecisionId::example()),
        run: RunId::parse("R-001").unwrap_or_else(|_| RunId::example()),
        revision: 1,
        kind: DecisionKind::Gate,
        node: NodePath::parse("approve-plan").unwrap_or_else(|_| NodePath::example()),
        open: true,
        question: "Approve the plan before implementation starts?".into(),
        menu: vec![
            DecisionMenuEntry {
                option: approve_opt.clone(),
                offered: true,
                not_offered_reason: None,
                to_node: None,
                next_round: None,
                max_rounds: None,
                next_nodes: vec![
                    NodePath::parse("implement").unwrap_or_else(|_| NodePath::example())
                ],
                next_task_count: Some(1),
                settles_findings: BTreeMap::new(),
                note_routing: vec![NoteDestination {
                    part: Part::Change {
                        step: task_id.clone(),
                        path: "crates/cli/src/pack.rs".into(),
                    },
                    passage: Passage::new(25, 25).ok(),
                    target_kind: "task".into(),
                    target_name: Some("global-flag".into()),
                    builder_cannot_edit_proof: false,
                }],
                recommended: true,
                label: "Approve plan".into(),
                grant: None,
            },
            DecisionMenuEntry {
                option: adjust_opt,
                offered: true,
                not_offered_reason: None,
                to_node: Some(NodePath::parse("plan").unwrap_or_else(|_| NodePath::example())),
                next_round: Some(2),
                max_rounds: Some(3),
                next_nodes: Vec::new(),
                next_task_count: None,
                settles_findings: BTreeMap::new(),
                note_routing: Vec::new(),
                recommended: false,
                label: "Adjust plan".into(),
                grant: None,
            },
        ],
        recommendation: Some(yunta_protocol::views::RecommendationView {
            by: "review-plan".into(),
            option: approve_opt,
            reason: "All criteria fail red on base and scope is bounded.".into(),
        }),
        plan: Some(plan),
        card: None,
        questions: None,
        document_deliverers: deliverers,
        base_criteria: vec![BaseCriterionView {
            task_id: "global-flag".into(),
            criterion_id: "c1".into(),
            proves: "Flag parses cleanly and routes to person store".into(),
            command: "test".into(),
            is_guard: false,
            base_status: yunta_domain::outline::BaseStatus::Red,
            proof_files: vec!["tests/pack_proof.rs".into()],
        }],
        proof_files,
        diff_files: BTreeMap::new(),
        findings: vec![FindingView {
            id: "F-1".into(),
            severity: FindingSeverity::Major,
            summary: "Document fallback when HOME is unset".into(),
            detail: None,
            location: Some("step:global-flag".into()),
            settled: false,
            proposed_criterion: None,
            answer: None,
        }],
        notes: vec![
            NoteView {
                index: 1,
                author: "person".into(),
                mine: true,
                part: Part::Change {
                    step: task_id.clone(),
                    path: "crates/cli/src/pack.rs".into(),
                },
                passage: Passage::new(25, 25).ok(),
                quoted_lines: vec![(25, "let step_25 = 25;".into())],
                text: "Use a named constant here.".into(),
                state: NoteState::Pending,
                answers: Vec::new(),
                passage_status: None,
            },
            NoteView {
                index: 2,
                author: "person".into(),
                mine: true,
                part: Part::ProofFile {
                    step: task_id,
                    path: "tests/pack_proof.rs".into(),
                },
                passage: Passage::new(10, 10).ok(),
                quoted_lines: vec![(10, "    assert_eq!(make_fixture(), 3);".into())],
                text: "Also assert zero side effects.".into(),
                state: NoteState::Pending,
                answers: Vec::new(),
                passage_status: None,
            },
        ],
        opened_places: Vec::new(),
        previous_round: None,
        resolved_option: None,
        resolved_text: None,
        operation_inputs: BTreeMap::new(),
        about_the_checks: false,
        launch_issues: Vec::new(),
        config_drift: None,
        stopped_on: None,
    }
}

/// Returns the catalog of Yunta page stories rendered via `surco-core`.
#[must_use]
pub fn all_stories() -> Vec<Story> {
    let run = RunView {
        target: None,
        id: RunId::parse("R-001").unwrap_or_else(|_| RunId::example()),
        revision: 4,
        workflow: "fragua".into(),
        project: None,
        stopped_on: None,
        status: RunStatus::Waiting,
        stop_reason: None,
        outcome: None,
        request: Some("Add global flag for packs".into()),
        base_sha: "abc1234".into(),
        head_commit: "def5678".into(),
        branch: Some("feature/packs-global-flag".into()),
        route: RouteView {
            stops: Vec::new(),
            nodes: vec![
                NodeRouteView {
                    review_roles: Default::default(),
                    seats: Vec::new(),
                    path: NodePath::parse("plan").unwrap_or_else(|_| NodePath::example()),
                    kind: "agent".into(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "done".into(),
                    visits: 1,
                    parked_by: None,
                },
                NodeRouteView {
                    review_roles: Default::default(),
                    seats: Vec::new(),
                    path: NodePath::parse("approve-plan").unwrap_or_else(|_| NodePath::example()),
                    kind: "gate".into(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "waiting".into(),
                    visits: 1,
                    parked_by: Some(
                        DecisionId::parse("D-001").unwrap_or_else(|_| DecisionId::example()),
                    ),
                },
            ],
        },
        tasks: Vec::new(),
        decisions: Vec::new(),
        findings: Vec::new(),
        sessions: Vec::new(),
        usage: UsageView {
            tokens: TokenTotals {
                uncached_input: 1200,
                cache_write: 400,
                cache_read: 8000,
                output: 350,
                weighted_tokens: 4100,
            },
            weighted_tokens: 4100,
            cap: 2_000_000,
            cache_hit_rate: 0.87,
        },
        trees: Vec::new(),
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        failures: Vec::new(),
        follows: None,
        worker_recovery: None,
        external_refs: Vec::new(),
    };

    let graph = WorkflowGraphView {
        workflow: "fragua".into(),
        nodes: vec![
            GraphNodeView {
                id: "plan".into(),
                kind: "agent".into(),
                standby: false,
                status: Some("done".into()),
            },
            GraphNodeView {
                id: "approve-plan".into(),
                kind: "gate".into(),
                standby: false,
                status: Some("waiting".into()),
            },
        ],
        edges: vec![GraphEdgeView {
            from: "plan".into(),
            to: "approve-plan".into(),
            kind: "flow".into(),
            label: "tasks".into(),
        }],
    };

    vec![
        Story {
            name: "page/run-status",
            doc: render_run_status(&run),
        },
        Story {
            name: "page/run-list",
            doc: render_run_list(&[run]),
        },
        Story {
            name: "page/plan-review-decision",
            doc: render_decision(
                &sample_plan_review_decision(),
                Reading::at(Timestamp::example()),
            ),
        },
        Story {
            name: "page/rebind-decision",
            doc: render_decision(&sample_rebind_decision(), Reading::at(Timestamp::example())),
        },
        Story {
            name: "page/workflow-check",
            doc: render_workflow_check(&WorkflowCheckView {
                ok: false,
                diagnostics: vec![WorkflowDiagnosticView {
                    rule: "known-names".into(),
                    message: "unknown runner `ghost`".into(),
                    fix: "define `ghost` under `runners:` in config".into(),
                    line: Some(12),
                    column: Some(5),
                    length: Some(5),
                }],
            }),
        },
        Story {
            name: "page/workflow-graph",
            doc: render_workflow_graph(&graph),
        },
        Story {
            name: "page/stats",
            doc: render_stats(&StatsView {
                runs: 2,
                sessions: 4,
                tokens: TokenTotals {
                    uncached_input: 1000,
                    cache_write: 500,
                    cache_read: 9000,
                    output: 600,
                    weighted_tokens: 4925,
                },
                weighted_tokens: 4925,
                cache_hit_rate: 0.9,
                wall_ms: 1200,
            }),
        },
        Story {
            name: "page/daemon-status",
            doc: render_daemon_status(&DaemonStatusView {
                version: "0.1.0".into(),
                uptime_secs: 42,
                sandbox_backend: "seatbelt".into(),
                live_runs: 1,
                waiting_runs: 1,
                socket_path: "/tmp/yunta.sock".into(),
                build_id: None,
                exe_path: None,
                exe_fingerprint: None,
                instance_id: None,
                active_clients: 1,
                failed_deliveries: 0,
                maintenance_reason: None,
                warnings: Vec::new(),
                trust: Default::default(),
                notices: Vec::new(),
            }),
        },
        Story {
            name: "page/error",
            doc: render_error(&ProtocolError::new(
                ErrorCode::Conflict,
                Some("workflow_save"),
                "reload the latest revision before saving",
            )),
        },
    ]
}
