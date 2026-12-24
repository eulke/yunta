//! Two sample runs that wait for a person to say with which model they go on: one asks after its
//! account ran out of quota, and one somebody stopped.

use std::collections::BTreeMap;

use yunta_domain::document::TokenTotals;
use yunta_domain::event::{DecisionKind, FailureKind, RunStatus, StopReason};
use yunta_domain::id::{DecisionId, NodePath, OptionId, RunId, RunnerName, Timestamp};
use yunta_domain::outline::{RouteStop, RouteStopKind as Kind, RouteStopMark as Mark};
use yunta_protocol::views::{
    DecisionMenuEntry, DecisionSummaryView, DecisionView, NodeFailureView, NodeRouteView,
    RouteView, RunView, StoppedSessionView, UsageView,
};

use super::models;

const ASKS: &str = "01ARZ3NDEKTSV4RRFFQ69G5FR1";
const STOPPED: &str = "01ARZ3NDEKTSV4RRFFQ69G5FR2";
const QUESTION: &str = "01ARZ3NDEKTSV4RRFFQ69G5FD5";
/// The step both runs stopped at, and the runner it asks for.
const STEP: &str = "sort";
const RUNNER: &str = "triage";

/// The run that asks, then the one somebody stopped.
pub(crate) fn runs() -> Vec<RunView> {
    let asks = RunView {
        status: RunStatus::Waiting,
        stop_reason: None,
        stopped_on: None,
        decisions: vec![DecisionSummaryView {
            can_resolve: None,
            id: question_id(),
            kind: DecisionKind::Failure,
            node: step(),
            open: true,
            note_count: 0,
            resolved_option: None,
            expires_at: None,
        }],
        ..run(
            ASKS,
            "Let customers pause a subscription for up to three months and resume it on their own.",
        )
    };
    let stopped = run(STOPPED, "Show the tax of each line on the invoice.");
    vec![asks, stopped]
}

/// What the run that asks wants to know.
pub(crate) fn question() -> DecisionView {
    let option = |id: &str| DecisionMenuEntry {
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
        label: None,
        grant: None,
    };
    DecisionView {
        id: question_id(),
        run: run_id(ASKS),
        kind: DecisionKind::Failure,
        node: step(),
        open: true,
        question: format!(
            "Claude Code ran out of quota\nThe {STEP} step was using Haiku 5.5, and {RUNNER} has \
             no fallback. Wait and retry, or go on with another model."
        ),
        menu: vec![option("retry"), option("stop")],
        recommendation: None,
        plan: None,
        questions: None,
        document_deliverers: BTreeMap::new(),
        base_criteria: Vec::new(),
        proof_files: BTreeMap::new(),
        diff_files: BTreeMap::new(),
        findings: Vec::new(),
        notes: Vec::new(),
        previous_round: None,
        resolved_option: None,
        resolved_text: None,
        operation_inputs: BTreeMap::new(),
        launch_issues: Vec::new(),
        config_drift: None,
        stopped_on: Some(session()),
    }
}

fn session() -> StoppedSessionView {
    let runner = RunnerName::parse(RUNNER).unwrap_or_else(|_| RunnerName::example());
    let model = models::runners().get(&runner).and_then(models::today);
    StoppedSessionView {
        step: step(),
        provider: models::id("claude"),
        runner,
        role: None,
        model,
        refused: Vec::new(),
        distinct: None,
    }
}

fn run(id: &str, request: &str) -> RunView {
    let stop = |kind, label: &str, mark| RouteStop {
        kind,
        label: label.to_owned(),
        mark,
        runners: Vec::new(),
    };
    let node = |path: &str, kind: &str, seats: &[&str], ran: bool| NodeRouteView {
        review_roles: BTreeMap::new(),
        seats: seats.iter().map(|runner| models::seat(runner)).collect(),
        path: NodePath::parse(path).unwrap_or_else(|_| NodePath::example()),
        kind: kind.to_owned(),
        in_walk: true,
        excluded_reason: None,
        status: if ran { "failed" } else { "pending" }.to_owned(),
        visits: u32::from(ran),
        parked_by: None,
    };
    RunView {
        id: run_id(id),
        target: None,
        revision: 3,
        workflow: "yunta/fragua".to_owned(),
        project: Some(super::new_run::PROJECT.to_owned()),
        status: RunStatus::Stopped,
        stop_reason: Some(StopReason::Person),
        stopped_on: Some(session()),
        outcome: None,
        request: Some(request.to_owned()),
        base_sha: "4a91c8e".to_owned(),
        head_commit: "4a91c8e".to_owned(),
        branch: None,
        route: RouteView {
            stops: vec![
                stop(Kind::Agent, STEP, Mark::Failed),
                stop(Kind::Gate, "kind", Mark::Ahead),
                stop(Kind::Gate, "depth", Mark::Ahead),
                stop(Kind::Undecided, "steps depend on depth", Mark::Ahead),
                stop(Kind::Gate, "ship", Mark::Ahead),
                stop(Kind::PullRequest, "pr", Mark::Ahead),
            ],
            nodes: vec![
                node(STEP, "agent", &[RUNNER], true),
                node("plan", "agent", &["builder"], false),
                node("implement", "tasks", &["builder"], false),
                node(
                    "review-thorough",
                    "agent",
                    &["reviewer", "reviewer-alt"],
                    false,
                ),
            ],
        },
        tasks: Vec::new(),
        decisions: Vec::new(),
        failures: vec![NodeFailureView {
            node: step(),
            visit: 1,
            at: Timestamp(1_734_000_000_000),
            kind: FailureKind::Session,
            exit_code: None,
            retry_at: None,
        }],
        corrects: None,
        findings: Vec::new(),
        sessions: Vec::new(),
        usage: UsageView {
            tokens: TokenTotals::default(),
            weighted_tokens: 0,
            cap: 1_000_000,
            cache_hit_rate: 0.,
        },
        trees: Vec::new(),
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        worker_recovery: None,
        work_item_fingerprint: None,
    }
}

fn step() -> NodePath {
    NodePath::parse(STEP).unwrap_or_else(|_| NodePath::example())
}

fn question_id() -> DecisionId {
    DecisionId::parse(QUESTION).unwrap_or_else(|_| DecisionId::example())
}

fn run_id(id: &str) -> RunId {
    RunId::parse(id).unwrap_or_else(|_| RunId::example())
}
