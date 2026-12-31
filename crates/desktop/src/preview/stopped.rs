//! Two sample runs that wait for a person to go on: one asks after the account of its model ran out
//! of quota, so it goes on with another one, and one somebody stopped, whose model still runs.

use std::collections::BTreeMap;

use yunta_domain::event::{DecisionKind, FailureKind, RunStatus, StopReason};
use yunta_domain::id::{AgentName, DecisionId, NodePath, OptionId, ProviderId, RunId, Timestamp};
use yunta_domain::outline::{RouteStop, RouteStopKind as Kind, StepStanding};
use yunta_domain::visits::RepeatVisits;
use yunta_protocol::usage::UsageView;
use yunta_protocol::views::{
    DecisionMenuEntry, DecisionSummaryView, DecisionView, NodeFailureView, NodeRouteView,
    RouteView, RunView, StoppedSessionView,
};

use super::models;

const ASKS: &str = "01ARZ3NDEKTSV4RRFFQ69G5FR1";
const STOPPED: &str = "01ARZ3NDEKTSV4RRFFQ69G5FR2";
const QUESTION: &str = "01ARZ3NDEKTSV4RRFFQ69G5FD5";

/// A step that stopped, with the role it asks for.
#[derive(Clone, Copy)]
struct Step {
    path: &'static str,
    role: &'static str,
}

const SORT: Step = Step {
    path: "sort",
    role: "triage",
};

const REVIEW: Step = Step {
    path: "review",
    role: "reviewer",
};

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
            node: SORT.node(),
            open: true,
            pull_request_wait: None,
            about_the_checks: false,
            limit_reached: None,
            note_count: 0,
            resolved_option: None,
            expires_at: None,
        }],
        failures: vec![NodeFailureView {
            node: SORT.node(),
            visit: 1,
            at: Timestamp(1_734_000_000_000),
            kind: FailureKind::Session,
            exit_code: None,
            sign: None,
        }],
        ..run(
            ASKS,
            "yunta/fragua",
            "Let customers pause a subscription for up to three months and resume it on their own.",
            (
                SORT,
                StepStanding::Waiting {
                    on: DecisionKind::Failure,
                },
            ),
        )
    };
    let stopped = run(
        STOPPED,
        "yunta/review",
        "Check the invoice totals before the release.",
        (REVIEW, StepStanding::Stopped),
    );
    vec![asks, stopped]
}

/// What the run that asks wants to know.
pub(crate) fn question() -> DecisionView {
    let option = |id: &str, label: &str| DecisionMenuEntry {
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
        leaves_undone: None,
    };
    DecisionView {
        id: question_id(),
        run: run_id(ASKS),
        revision: 1,
        kind: DecisionKind::Failure,
        node: SORT.node(),
        open: true,
        question: format!(
            "Claude Code ran out of quota\nThe {} step was using Haiku 5.5, and {} has \
             no fallback. Wait and retry, or go on with another model.",
            SORT.path, SORT.role
        ),
        detail: None,
        menu: vec![option("retry", "Retry step"), option("stop", "Stop run")],
        recommendation: None,
        plan: None,
        card: None,
        approval: None,
        questions: None,
        document_deliverers: BTreeMap::new(),
        base_criteria: Vec::new(),
        proof_files: BTreeMap::new(),
        diff_files: BTreeMap::new(),
        findings: Vec::new(),
        notes: Vec::new(),
        opened_places: Vec::new(),
        previous_round: None,
        resolved_option: None,
        resolved_text: None,
        operation_inputs: BTreeMap::new(),
        about_the_checks: false,
        launch_issues: Vec::new(),
        config_drift: None,
        stopped_on: Some(session(SORT)),
        may_not_fit: None,
    }
}

fn session(at: Step) -> StoppedSessionView {
    let role = AgentName::parse(at.role).unwrap_or_else(|_| AgentName::example());
    let asks_for = models::agent_profiles().remove(&role);
    StoppedSessionView {
        step: at.node(),
        provider: (asks_for.as_ref()).map_or_else(ProviderId::example, |it| it.provider.clone()),
        model: asks_for.as_ref().and_then(models::today),
        role,
        icon: asks_for.and_then(|agent_profile| agent_profile.icon),
        review_role: None,
        refused: Vec::new(),
        distinct: None,
    }
}

/// A run that stands at a step, which its route marks as it ended.
fn run(id: &str, workflow: &str, request: &str, (at, stands): (Step, StepStanding)) -> RunView {
    let seats: &[&str] = &["reviewer", "reviewer-alt"];
    let steps = [
        (at.path, "agent", &[at.role][..], Kind::Agent, stands),
        (
            "fix",
            "agent",
            &["builder"],
            Kind::Agent,
            StepStanding::Ahead,
        ),
        ("check", "agent", seats, Kind::Agent, StepStanding::Ahead),
        (
            "pr",
            "pull-request",
            &[],
            Kind::PullRequest,
            StepStanding::Ahead,
        ),
    ];
    let role = |name: &&str| AgentName::parse(*name).unwrap_or_else(|_| AgentName::example());
    let stops = steps.map(|(path, _, roles, kind, standing)| RouteStop {
        kind,
        node: Some(node_path(path)),
        label: path.to_owned(),
        standing,
        sign: None,
        roles: roles.iter().map(role).collect(),
    });
    let nodes = steps.map(|(path, kind, roles, _, standing)| NodeRouteView {
        review_roles: BTreeMap::new(),
        seats: roles.iter().map(|role| models::seat(role)).collect(),
        path: node_path(path),
        kind: kind.to_owned(),
        in_walk: true,
        excluded_reason: None,
        standing,
        visits: u32::from(standing != StepStanding::Ahead),
        sign: None,
        parked_by: None,
    });
    RunView {
        id: run_id(id),
        target: None,
        revision: 3,
        workflow: workflow.to_owned(),
        project: Some(super::new_run::PROJECT.to_owned()),
        status: RunStatus::Stopped,
        stop_reason: Some(StopReason::Person),
        limit_reached: None,
        stopped_on: Some(session(at)),
        resumes_at: None,
        outcome: None,
        request: Some(request.to_owned()),
        base_sha: "4a91c8e".to_owned(),
        head_commit: "4a91c8e".to_owned(),
        branch: None,
        route: RouteView {
            stops: stops.to_vec(),
            nodes: nodes.to_vec(),
        },
        repeat_visits: RepeatVisits::default(),
        tasks: Vec::new(),
        decisions: Vec::new(),
        failures: Vec::new(),
        follows: None,
        findings: Vec::new(),
        sessions: Vec::new(),
        usage: UsageView::default(),
        trees: Vec::new(),
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        worker_recovery: None,
        external_refs: Vec::new(),
    }
}

impl Step {
    fn node(self) -> NodePath {
        node_path(self.path)
    }
}

fn node_path(path: &str) -> NodePath {
    NodePath::parse(path).unwrap_or_else(|_| NodePath::example())
}

fn question_id() -> DecisionId {
    DecisionId::parse(QUESTION).unwrap_or_else(|_| DecisionId::example())
}

fn run_id(id: &str) -> RunId {
    RunId::parse(id).unwrap_or_else(|_| RunId::example())
}
