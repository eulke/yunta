//! Pure projection builders folding run events and blobs into [`RunView`],
//! [`DecisionView`] and [`VerifyReport`].

use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::breakdown::counted;
use yunta_domain::document::{
    DocumentKind, QuestionsDocument, Receipt, RecommendationDocument, SpecDocument,
};
use yunta_domain::event::{
    CriterionJudgment, CriterionPhase, CriterionVerdict, DecisionKind, Event, EventBody, Failure,
    NoteKey, RunOutcome,
};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::grant::GrantProposal;
use yunta_domain::id::{
    DecisionId, Digest, FindingId, GateId, NodePath, OptionId, RunId, Seq, SessionId, TaskId,
};
use yunta_domain::meter::Meter;
use yunta_domain::outline::{standing_by_log, SessionStanding};
use yunta_domain::plan::card::{PlanCard, PlanPanes};
use yunta_domain::plan::telling::StepQuestion;
use yunta_domain::plan::work::PlanWork;
use yunta_domain::plan::{PlanDocument, PlanStep};
use yunta_domain::spend::SpendLimit;
use yunta_domain::visits::VisitTarget;
use yunta_domain::workflow::{Node, NodeKind, TaskPlanSource, Workflow};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::thread::RunPlan;
use yunta_protocol::usage::{session_metered, UsageView};
use yunta_protocol::views::{
    BaseCriterionView, BaseStatus, DecisionMenuEntry, DecisionSummaryView, DecisionView,
    DeliveryView, DocumentDelivererView, FindingView, GrantProposalView, NodeRouteView,
    NoteAnswerView, NoteView, PartDiffState, PullRequestView, RecommendationView,
    RoundComparisonView, RouteView, RunView, SessionView, TaskView, TreeView, VerifyReport,
};
use yunta_store::traits::BlobStore;

use crate::exec_loop::budget::LiveSpends;
use crate::exec_loop::steps::LEAVE_OUT;
use crate::left_out::steps_left_out;
use crate::limit_stops::{LimitStops, Now};
use crate::model_views::{
    agent_profile_icon, models_run, nobody_left, reviews_done, seat_views, sessions_that_went_on,
};
use crate::next_steps::NextSteps;
use crate::notes::{
    compare_passage_across_rounds, derive_note_state, parse_unified_diff_lines,
    route_note_for_option, AnswerDraft,
};
use crate::outside;
use crate::reach::distinct;
use crate::tasks_at_work::{self, is_built_in_one_go, TasksAtWork};
use crate::thread::words::{checks_label, failure_asks, option_name};
use crate::thread::RunReader;
use crate::tools::validate::validate_spec_against_plan;
use crate::workflows::sha256_hex;

/// `None` when what the digest names is gone.
pub type ReadBlob<'a> = &'a dyn Fn(&Digest) -> Option<Vec<u8>>;

/// The findings of a run, in the order their reviewers posted them.
#[derive(Default)]
pub(crate) struct Findings(Vec<FindingView>);

impl Findings {
    pub(crate) fn known_so_far(&self) -> &[FindingView] {
        &self.0
    }

    pub(crate) fn hear(&mut self, body: &EventBody, read: ReadBlob<'_>) {
        match body {
            EventBody::FindingPosted {
                id,
                severity,
                title,
                location,
                ..
            } => {
                self.0.retain(|known| known.id != id.as_str());
                self.0.push(FindingView {
                    id: id.to_string(),
                    severity: *severity,
                    summary: title.clone(),
                    detail: None,
                    location: Some(location.to_string()),
                    settled: false,
                    proposed_criterion: None,
                    answer: None,
                });
            }
            EventBody::FindingUpdated { id, detail } => {
                if let Some(finding) = self.known(id) {
                    finding.detail = Some(detail.clone());
                }
            }
            EventBody::FindingAnswered { id, answer, .. } => {
                if let Some(finding) = self.known(id) {
                    finding.answer = read(answer).and_then(|text| String::from_utf8(text).ok());
                }
            }
            EventBody::FindingSettled { id, .. } | EventBody::FindingWithdrawn { id, .. } => {
                if let Some(finding) = self.known(id) {
                    finding.settled = true;
                }
            }
            _ => {}
        }
    }

    /// As a run and a decision list them, by their summaries.
    fn listed(self) -> Vec<FindingView> {
        let summary = |finding| FindingView {
            detail: None,
            ..finding
        };
        self.0.into_iter().map(summary).collect()
    }

    fn known(&mut self, id: &FindingId) -> Option<&mut FindingView> {
        self.0.iter_mut().find(|known| known.id == id.as_str())
    }
}

/// The plans that the agents of a run handed in, and which of them each step builds.
#[derive(Default)]
struct TaskPlans<'a> {
    /// Each one by the event that accepted it, with the step that wrote it.
    accepted: BTreeMap<Seq, (&'a NodePath, &'a Digest)>,
    by_step: BTreeMap<NodePath, Seq>,
}

impl<'a> TaskPlans<'a> {
    fn hear(&mut self, event: &'a Event) {
        match &event.body {
            // The step that accepts it also builds it when it plans its own tasks.
            EventBody::DocumentAccepted {
                node,
                doc_kind: DocumentKind::Tasks,
                digest,
                ..
            } => {
                self.accepted.insert(event.seq, (node, digest));
                self.is_built_by(node, event.seq);
            }
            EventBody::TaskClosed {
                node,
                plan_origin,
                plan_digest,
                ..
            } => {
                let plan = plan_origin.and_then(|seq| Seq::new(seq).ok());
                let named = plan_digest.as_ref();
                if let Some(plan) = plan.or_else(|| self.last_with(named?)) {
                    self.is_built_by(node, plan);
                }
            }
            EventBody::TaskHeld { task, .. }
            | EventBody::TaskLeftOut { task, .. }
            | EventBody::DecisionOpened {
                about: Some(task), ..
            } => self.is_built_by(&task.node, task.plan),
            _ => {}
        }
    }

    fn is_built_by(&mut self, step: &NodePath, plan: Seq) {
        self.by_step.insert(step.clone(), plan);
    }

    fn last_with(&self, document: &Digest) -> Option<Seq> {
        let mut plans = self.accepted.iter().rev();
        plans.find_map(|(seq, (_, digest))| (*digest == document).then_some(*seq))
    }

    /// Every task of the steps that build a plan, with its title there. The log says which plan a
    /// step inside a called workflow builds only once it closes a task or asks about one: until then
    /// the last plan that knows the task names it.
    fn views(
        &self,
        at_work: &BTreeMap<NodePath, TasksAtWork>,
        events: &[Event],
        run: &RunState,
        read: ReadBlob<'_>,
    ) -> BTreeMap<(String, NodePath), TaskView> {
        let document = |digest: &Digest| -> Option<PlanDocument> {
            serde_json::from_slice(&read(digest)?).ok()
        };
        let every_plan = std::cell::OnceCell::new();
        let named_by_any = |task: &TaskId| {
            let plans = every_plan.get_or_init(|| {
                let plans = self.accepted.values().rev();
                let plans = plans.filter_map(|(_, digest)| document(digest));
                plans.collect::<Vec<PlanDocument>>()
            });
            let mut plans = plans.iter();
            plans.find_map(|plan| Some(plan.step(task)?.title.clone()))
        };
        let mut views = BTreeMap::new();
        for (step, of_step) in at_work {
            let built = self.by_step.get(step).and_then(|seq| {
                let (author, digest) = self.accepted.get(seq)?;
                Some((*seq, *author, document(digest)?))
            });
            let mut tasks: BTreeSet<&TaskId> = of_step.iter().map(|(task, _)| task).collect();
            let mut stands = BTreeMap::new();
            if let (Some((accepted, author, plan)), Some(last)) = (&built, events.last()) {
                // A step that only wrote the plan builds none of it.
                let builds = *author != step || !tasks.is_empty();
                if builds && !is_built_in_one_go(plan, author, step) {
                    let work = PlanWork::logged(plan, step, *accepted, events);
                    let steps = plan.steps.iter().map(|it| &it.id);
                    tasks.extend(steps.clone());
                    stands.extend(steps.filter_map(|it| Some((it, work.standing(it, last.at)?))));
                }
            }
            for task in tasks {
                let title = built.as_ref().and_then(|(_, _, plan)| plan.step(task));
                let title = title.map(|it| it.title.clone());
                let view = TaskView {
                    id: task.to_string(),
                    title: title
                        .or_else(|| named_by_any(task))
                        .unwrap_or_else(|| task.to_string()),
                    state: of_step.state(task, step, run, stands.get(task)),
                    commit: of_step.get(task).and_then(|work| work.commit.clone()),
                };
                views.insert((task.to_string(), step.clone()), view);
            }
        }
        views
    }
}

/// A check that was not meant to run counts on neither side.
pub(crate) fn delivery_of(commit: &str, results: &[CriterionJudgment]) -> DeliveryView {
    let passed_checks = results
        .iter()
        .filter(|r| matches!(r.verdict, CriterionVerdict::Green))
        .count();
    let failed_checks = results.iter().filter(|r| !r.verdict.passed()).count();
    DeliveryView {
        commit: commit.to_owned(),
        passed: failed_checks == 0,
        passed_checks,
        failed_checks,
        clone_ms: 0,
        command_ms: results.iter().map(|r| r.duration_ms).sum(),
    }
}

/// The plan that came in the `DocumentAccepted` at `seq`.
fn plan_accepted_at(events: &[Event], seq: Seq, blobs: &impl BlobStore) -> Option<PlanDocument> {
    let at = events.iter().find(|event| event.seq == seq)?;
    let EventBody::DocumentAccepted { digest, .. } = &at.body else {
        return None;
    };
    serde_json::from_slice(&blobs.get(digest).ok()?).ok()
}

pub(crate) const CONTEST_WAIVES: &str =
    "Waiving the base proof keeps candidate and delivery checks. Full approval waives all three.";

pub(crate) fn contest_asks(criterion: &str, who: &str) -> String {
    format!("Accept {criterion} without proof for {who}?")
}

fn plans_for_itself(workflow: Option<&Workflow>, step: &NodePath) -> bool {
    let mut nodes = workflow.into_iter().flat_map(|workflow| &workflow.nodes);
    nodes.any(|(id, node)| {
        matches!(&node.kind, NodeKind::Tasks(tasks) if tasks.plan == TaskPlanSource::SelfPlan)
            && NodePath::from_node(id) == *step
    })
}

/// Whether `body` hands in a plan that nobody builds: its step plans for itself, and that visit of it
/// ended and published nothing. What an earlier visit built stays.
fn is_dropped_plan(events: &[Event], workflow: Option<&Workflow>, body: &EventBody) -> bool {
    let EventBody::DocumentAccepted {
        node: step,
        visit: number,
        doc_kind: DocumentKind::Tasks,
        ..
    } = body
    else {
        return false;
    };
    let ended_with_nothing = |event: &Event| {
        matches!(&event.body, EventBody::NodeFinished { node, visit, outputs }
            if node == step && visit == number && outputs.is_empty())
    };
    plans_for_itself(workflow, step) && events.iter().any(ended_with_nothing)
}

/// What the log of a run does not say of its spending.
pub(crate) struct Spending<'a> {
    /// What each turn under way used so far.
    pub(crate) live: &'a LiveSpends,
    /// What the organization lets any run use.
    pub(crate) organization: SpendLimit,
    /// What each session of a step may use, by the workflow alone.
    pub(crate) session_limit: &'a dyn Fn(&NodePath) -> SpendLimit,
}

/// Folds `events` into a [`RunView`] snapshot using optional `workflow` metadata, with what the
/// log says of its spending.
pub fn project_run_view(
    run_id: &RunId,
    events: &[Event],
    workflow: Option<&Workflow>,
    request_text: Option<String>,
    read: ReadBlob<'_>,
) -> RunView {
    let session_limit = |node: &NodePath| {
        let step = workflow.and_then(|workflow| workflow.nodes.get(&node.leaf()));
        let step = step.filter(|_| node.parent().is_none());
        step.map_or(SpendLimit::NONE, Node::session_limit)
    };
    let spending = Spending {
        live: &LiveSpends::new(),
        organization: SpendLimit::NONE,
        session_limit: &session_limit,
    };
    project_run_view_spending(run_id, events, workflow, request_text, read, &spending)
}

/// [`project_run_view`] of a run whose turns under way, and whose organization, the engine knows.
pub(crate) fn project_run_view_spending(
    run_id: &RunId,
    events: &[Event],
    workflow: Option<&Workflow>,
    request_text: Option<String>,
    read: ReadBlob<'_>,
    spending: &Spending<'_>,
) -> RunView {
    let mut state = RunState::default();
    let mut sessions_map: BTreeMap<SessionId, SessionView> = BTreeMap::new();
    let mut decision_summaries: BTreeMap<DecisionId, DecisionSummaryView> = BTreeMap::new();
    let mut limits = LimitStops::default();
    let mut findings = Findings::default();
    let mut plans = TaskPlans::default();
    let mut tasks_at_work: BTreeMap<NodePath, TasksAtWork> = BTreeMap::new();
    // Only a referenced task document queues work. A self-planned node closes
    // its own assignments before NodeFinished and must not queue them again.
    let mut assignments = BTreeMap::new();
    if let Some(wf) = workflow {
        for (id, n) in &wf.nodes {
            if let NodeKind::Tasks(t) = &n.kind {
                if let yunta_domain::workflow::TaskPlanSource::Ref(source) = &t.plan {
                    assignments
                        .entry(source.trim().trim_end_matches('?'))
                        .or_insert_with(Vec::new)
                        .push(NodePath::from_node(id));
                }
            }
        }
    }
    let mut failures = Vec::new();
    let mut deliveries: Vec<DeliveryView> = Vec::new();
    let mut trees_map: BTreeMap<String, TreeView> = BTreeMap::new();
    let mut pr_view: Option<PullRequestView> = None;
    let mut lost_worker: Option<String> = None;
    let mut resumed_worker: Option<String> = None;
    let mut checkpoint_digest: Option<String> = None;
    let mut interrupted_non_repeatable = false;
    let models_run = models_run(events);
    let went_on = sessions_that_went_on(events);

    for ev in events {
        let duplicate = matches!(&ev.body, EventBody::TurnFinished { session,metrics,.. } if !state.owns_charge(session,metrics.as_ref()));
        state = fold(state, ev);
        if duplicate || is_dropped_plan(events, workflow, &ev.body) {
            continue;
        }
        findings.hear(&ev.body, read);
        plans.hear(ev);
        limits.hear(&ev.body, &state);
        if let Some(step) = tasks_at_work::step_of(&ev.body) {
            let tasks = tasks_at_work.entry(step.clone()).or_default();
            tasks.hear(&ev.body);
        }
        match &ev.body {
            EventBody::NodeStarted { node, .. } => {
                tasks_at_work.entry(node.clone()).or_default().step_starts();
            }
            EventBody::SessionOpened {
                session,
                node,
                visit,
                provider,
                cli,
                agent_profile_name,
                task,
                review_role,
                launch,
                ..
            } => {
                let Some(ran) = models_run.of(session) else {
                    continue;
                };
                let own = ran.own();
                let before = went_on.get(session);
                let (agent_profile, icon) = match agent_profile_name {
                    Some(name) => (
                        state.config.agent_profile_label(name).to_string(),
                        agent_profile_icon(&state, name),
                    ),
                    None => (provider.to_string(), None),
                };
                sessions_map.insert(
                    session.clone(),
                    SessionView {
                        accounting: Some(yunta_protocol::views::SessionAccounting {
                            task: task.as_ref().map(ToString::to_string),
                            review_role: review_role.as_ref().map(ToString::to_string),
                            ..Default::default()
                        }),
                        id: session.clone(),
                        node: node.clone(),
                        visit: *visit,
                        agent_profile,
                        icon,
                        provider: provider.to_string(),
                        cli: *cli,
                        model: own.id.clone(),
                        model_name: own.name.clone(),
                        effort: own.effort.clone(),
                        distinct: None,
                        goes_on_from: before.map(|before| before.from.clone()),
                        took_over: before.and_then(|before| before.took_over.clone()),
                        stand_in: ran.stand_in_view(),
                        earlier_stand_ins: ran.earlier_views(),
                        active: true,
                        standing: SessionStanding::Running,
                        backend: launch.sandbox,
                    },
                );
            }
            EventBody::ReviewCompleted {
                session, candidate, ..
            } => {
                if let Some(accounting) = sessions_map
                    .get_mut(session)
                    .and_then(|s| s.accounting.as_mut())
                {
                    accounting.reviewed_commit = Some(candidate.clone());
                }
            }
            EventBody::TurnFinished {
                session,
                spent,
                metrics,
                ..
            } => {
                if let Some(a) = sessions_map
                    .get_mut(session)
                    .and_then(|s| s.accounting.as_mut())
                {
                    if metrics.as_ref().is_some_and(|m| m.unsettled) {
                        continue;
                    }
                    a.turns = a.turns.saturating_add(1);
                    a.tokens = a.tokens.plus(spent.tokens());
                    if let Some(m) = metrics {
                        a.uncertain |= m.uncertain;
                        for (source, bytes) in &m.prompt_parts {
                            let count = a.prompt_parts.entry(source.clone()).or_default();
                            *count = count.saturating_add(*bytes);
                        }
                        a.prompt_bytes = a.prompt_bytes.saturating_add(m.prompt_bytes);
                        a.tool_calls = a.tool_calls.saturating_add(m.tool_calls);
                        a.tool_errors = a.tool_errors.saturating_add(m.tool_errors);
                        a.repair_turns = a.repair_turns.saturating_add(u64::from(m.repair));
                        a.requested_effort = m.requested_effort.clone();
                        if let Some(n) = m.reasoning {
                            a.reasoning = Some(a.reasoning.unwrap_or_default().saturating_add(n));
                        }
                    }
                }
            }
            EventBody::DecisionOpened {
                decision,
                decision_kind,
                node,
                expires_at,
                ..
            } => {
                decision_summaries.insert(
                    decision.clone(),
                    DecisionSummaryView {
                        can_resolve: None,
                        id: decision.clone(),
                        kind: *decision_kind,
                        node: node.clone(),
                        open: true,
                        pull_request_wait: None,
                        about_the_checks: *decision_kind == DecisionKind::Failure
                            && red_checks(events, node, ev.seq.get()).is_some(),
                        limit_reached: None,
                        note_count: 0,
                        resolved_option: None,
                        expires_at: *expires_at,
                    },
                );
            }
            EventBody::DecisionNoted { decision, text, .. } => {
                if let Some(summary) = decision_summaries.get_mut(decision) {
                    if let Some(od) = state.open_decisions.get(decision) {
                        summary.note_count = od.notes.len();
                    } else if text.is_some() {
                        summary.note_count = summary.note_count.saturating_add(1);
                    }
                }
            }
            EventBody::DecisionResolved {
                decision, option, ..
            } => {
                if let Some(summary) = decision_summaries.get_mut(decision) {
                    summary.open = false;
                    summary.resolved_option = Some(option.clone());
                }
            }
            EventBody::NodeFinished { node, outputs, .. } => {
                for (key, value) in outputs {
                    let source = format!("nodes.{node}.{key}");
                    let Some(owners) = assignments.get(source.as_str()) else {
                        continue;
                    };
                    let Some(ids) = value.get("tasks").and_then(|v| v.as_array()) else {
                        continue;
                    };
                    let plan = value
                        .get("digest")
                        .and_then(|v| v.as_str())
                        .and_then(|digest| Digest::parse(digest).ok());
                    let ids: Vec<TaskId> = ids
                        .iter()
                        .filter_map(|id| TaskId::parse(id.as_str()?).ok())
                        .collect();
                    for owner in owners {
                        if let Some(plan) = plan.as_ref().and_then(|it| plans.last_with(it)) {
                            plans.is_built_by(owner, plan);
                        }
                        let expected = TasksAtWork::expected(ids.iter().cloned());
                        tasks_at_work.insert(owner.clone(), expected);
                    }
                }
            }
            // An agent that plans for itself goes on to build every task, and the log tells each of them
            // only as it ends. A step of a called workflow still does, because it is not in `workflow`.
            // With a stop in the plan, others build it.
            EventBody::DocumentAccepted {
                node,
                doc_kind: DocumentKind::Tasks,
                digest,
                session,
                ..
            } if plans_for_itself(workflow, node) => {
                let plan = read(digest);
                let plan =
                    plan.and_then(|bytes| serde_json::from_slice::<PlanDocument>(&bytes).ok());
                let alone = plan
                    .as_ref()
                    .is_some_and(|plan| is_built_in_one_go(plan, node, node));
                let steps = plan.into_iter().flat_map(|plan| plan.steps);
                let steps: Vec<TaskId> = steps.map(|step| step.id).collect();
                let mut at_work = TasksAtWork::expected(steps.iter().cloned());
                at_work.step_starts();
                if alone {
                    at_work.author_builds(steps, session.as_slice());
                }
                tasks_at_work.insert(node.clone(), at_work);
            }
            EventBody::DeliveryJudged {
                commit, results, ..
            } => {
                deliveries.push(delivery_of(commit, results));
            }
            EventBody::TreeLeased {
                lease_id,
                tree,
                writable,
                ..
            } => {
                trees_map.insert(
                    lease_id.to_string(),
                    TreeView {
                        path: tree.clone(),
                        holder: lease_id.to_string(),
                        mode: if *writable {
                            "exclusive".to_string()
                        } else {
                            "shared".to_string()
                        },
                    },
                );
            }
            EventBody::TreeReleased { lease_id, .. } => {
                trees_map.remove(lease_id.as_str());
            }
            EventBody::PullRequestOpened {
                url,
                number,
                head_branch,
                base_branch,
                ..
            } => {
                pr_view = Some(PullRequestView {
                    number: *number,
                    url: url.clone(),
                    head_branch: head_branch.clone(),
                    base_branch: base_branch.clone(),
                    state: "open".to_string(),
                    merge_commit: None,
                    stale: false,
                });
            }
            EventBody::PullRequestChanged { state: st, .. } => {
                if let Some(pr) = pr_view.as_mut() {
                    pr.state = st.clone();
                }
            }
            EventBody::NodeFailed { node, failure, .. } => {
                interrupted_non_repeatable |= matches!(failure, Failure::Interrupted { .. });
                if let Some(visit) = state.visits.ended_by(node, ev) {
                    failures.push(yunta_protocol::views::NodeFailureView {
                        node: node.clone(),
                        visit: visit.number,
                        sign: state.visits.sign_of_node(node),
                        kind: failure.kind(),
                        at: ev.at,
                        exit_code: match failure {
                            Failure::Command { exit_code, .. } => *exit_code,
                            _ => None,
                        },
                    });
                }
            }
            EventBody::WorkerLost {
                worker_id, cause, ..
            } => {
                lost_worker = Some(worker_id.to_string());
                resumed_worker = None;
                interrupted_non_repeatable =
                    cause.contains("non_repeatable") || cause.contains("external");
            }
            EventBody::WorkerLeased { worker_id, .. } => {
                if lost_worker.is_some() {
                    resumed_worker = Some(worker_id.to_string());
                }
            }
            EventBody::CheckpointSaved { digest, .. } => {
                checkpoint_digest = Some(digest.to_string());
            }
            _ => {}
        }
    }

    for summary in decision_summaries.values_mut() {
        let open = state.open_decisions.get(&summary.id);
        summary.open = open.is_some();
        if let Some(open) = open.filter(|decision| decision.kind == DecisionKind::PullRequest) {
            let child;
            let plan = if let Some(parent) = open.node.parent() {
                child = state
                    .active_calls
                    .get(&parent)
                    .and_then(|call| read(&call.workflow_digest))
                    .and_then(|src| String::from_utf8(src).ok())
                    .and_then(|src| yunta_domain::workflow::parse_workflow(&src).ok());
                child.as_ref()
            } else {
                workflow
            };
            if let Some(NodeKind::Gate(gate)) = plan
                .and_then(|wf| wf.nodes.get(&open.node.leaf()))
                .map(|node| &node.kind)
            {
                summary.pull_request_wait =
                    yunta_domain::outline::pull_request_wait(&state, open, gate);
            }
        }
    }

    for session in sessions_map.values_mut() {
        session.active = state.active_sessions.contains_key(&session.id);
        session.standing = SessionStanding::of(&state, &session.id);
    }
    let mut tasks = plans.views(&tasks_at_work, events, &state, read);
    let mut seen = BTreeSet::new();
    let mut shared = BTreeSet::new();
    for (id, _) in tasks.keys() {
        if !seen.insert(id) {
            shared.insert(id.clone());
        }
    }
    for ((id, owner), task) in &mut tasks {
        if shared.contains(id) || owner.parent().is_some() {
            task.id = format!("{owner}/{id}");
        }
    }
    let mut route_nodes = Vec::new();
    if let Some(wf) = workflow {
        for (nid, node) in &wf.nodes {
            let np = NodePath::parse(nid.as_str()).ok();
            let kind = match &node.kind {
                NodeKind::Agent(_) => "agent",
                NodeKind::Tasks(_) => "tasks",
                NodeKind::Command(_) => "command",
                NodeKind::Gate(_) => "gate",
                NodeKind::PullRequest(_) => "pull_request",
                NodeKind::Call(_) => "call",
            };
            let parked_by = np.as_ref().and_then(|p| {
                state
                    .open_decisions
                    .values()
                    .find(|d| &d.node == p && d.parked_session.is_some())
                    .map(|d| d.decision.clone())
            });
            if let Some(path) = np {
                let mut review_roles = BTreeMap::new();
                if let NodeKind::Agent(agent) = &node.kind {
                    if agent.roles.len() > 1 {
                        review_roles.extend(
                            node.seats(&wf.defaults)
                                .into_iter()
                                .map(|seat| (seat.role.to_string(), None)),
                        );
                        let done = reviews_done(events, &state, &path, distinct(&node.kind));
                        for review in done.counted {
                            if let Some(slot) = review_roles.get_mut(review.role.as_str()) {
                                *slot = Some(review.session.clone());
                            }
                        }
                    }
                }
                let (_, visits) = state.visits.of_node(&path);
                let excluded = node.common.standby && visits.is_empty();
                route_nodes.push(NodeRouteView {
                    review_roles,
                    seats: seat_views(&path, node, &wf.defaults, &state),
                    kind: kind.to_string(),
                    in_walk: !node.common.standby,
                    excluded_reason: excluded.then(|| "standby".to_string()),
                    standing: standing_by_log(&state, &path),
                    visits: u32::try_from(visits.len()).unwrap_or(u32::MAX),
                    sign: state.visits.sign_of_node(&path),
                    parked_by,
                    path,
                });
            }
        }
    }

    for id in state.allocations.keys() {
        if let Some(a) = sessions_map.get_mut(id).and_then(|s| s.accounting.as_mut()) {
            a.uncertain = true;
        }
    }

    for (id, view) in &mut sessions_map {
        if let Some(accounting) = &mut view.accounting {
            let own = (spending.session_limit)(&view.node);
            accounting.meter = Meter::read(session_metered(&state, id, spending.live.get(id), own));
        }
    }
    let usage = UsageView::of(&state, spending.live, spending.organization);
    let sessions: Vec<SessionView> = sessions_map.into_values().collect();
    let now = Now {
        state: &state,
        usage: &usage,
        sessions: &sessions,
    };
    for summary in decision_summaries.values_mut().filter(|it| it.open) {
        summary.limit_reached = limits.asked_by(&summary.id, &now);
    }
    let limit_reached = limits.stopped_the_run(&now);

    RunView {
        resumes_at: state.resumes_at(),
        target: state.run_target(),
        id: run_id.clone(),
        revision: state.last_seq,
        workflow: state
            .workflow
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
        status: state.status,
        stop_reason: state.stop_reason,
        limit_reached,
        outcome: state.outcome,
        request: request_text,
        base_sha: state.base_sha,
        head_commit: state.head_commit,
        branch: state.bound_branch,
        route: RouteView {
            stops: Vec::new(),
            nodes: route_nodes,
        },
        repeat_visits: state.visits.repeats(),
        tasks: tasks.into_values().collect(),
        decisions: decision_summaries.into_values().collect(),
        failures,
        follows: state.follows,
        findings: findings.listed(),
        sessions,
        usage,
        trees: trees_map.into_values().collect(),
        delivery: deliveries,
        pull_request: pr_view,
        receipt: state.receipt,
        // Whoever resumed the run took it on without waiting for another worker.
        worker_recovery: lost_worker
            .filter(|_| {
                resumed_worker.is_some() || yunta_domain::cluster::waits_for_a_worker(events)
            })
            .map(|lost| yunta_protocol::views::WorkerRecoveryView {
                lost_worker: lost,
                resumed_worker: resumed_worker.unwrap_or_else(|| "pending".to_string()),
                checkpoint_digest: checkpoint_digest.unwrap_or_else(|| "none".to_string()),
                interrupted_non_repeatable,
            }),
        external_refs: state.external_refs,
        project: state
            .target
            .map(|target| target.project_id)
            .or(state.spend_project)
            .or_else(|| state.project.map(|p| p.as_str().to_string())),
        stopped_on: None,
    }
}

/// Resolved per-slot documents for a gate decision's 1-based `shows:` list.
#[derive(Clone, Default)]
pub(crate) struct ShownSlotDocs {
    checks: Vec<BaseCriterionView>,
    pub(crate) plan: Option<PlanDocument>,
    pub(crate) proof_files: BTreeMap<String, String>,
    pub(crate) task_proof_files: BTreeMap<(TaskId, String), String>,
    pub(crate) spec_writer_node: Option<NodePath>,
    pub(crate) unstarted_tasks: Option<BTreeSet<TaskId>>,
    pub(crate) shown_output: Option<(NodePath, yunta_domain::id::OutputName)>,
}

impl ShownSlotDocs {
    fn add_proof(&mut self, tid: &TaskId, proof: &yunta_domain::document::TaskSpec) {
        for file in &proof.files {
            self.proof_files
                .insert(file.path.clone(), file.content.clone());
            self.task_proof_files
                .insert((tid.clone(), file.path.clone()), file.content.clone());
        }
        self.checks.extend(
            crate::exec_loop::closing::proof_checks(tid, proof).map(|test| BaseCriterionView {
                task_id: tid.to_string(),
                criterion_id: test.id,
                proves: test.proves,
                command: test.command,
                is_guard: test.is_guard,
                base_status: BaseStatus::Pending,
                proof_files: proof.files.iter().map(|f| f.path.clone()).collect(),
            }),
        );
    }

    fn append_proposals(
        &self,
        slot: usize,
        multiple_plans: bool,
        multiple_specs: bool,
        out: &mut Vec<BaseCriterionView>,
    ) {
        if multiple_plans {
            for task in self.plan.iter().flat_map(|plan| &plan.steps) {
                out.extend(criteria_of(task).map(|criterion| BaseCriterionView {
                    criterion_id: format!("shown:{slot}/{}", criterion.criterion_id),
                    proves: format!("{} · {}", task.title, criterion.proves),
                    ..criterion
                }));
            }
        }
        for mut check in self.checks.iter().cloned() {
            if multiple_specs {
                check.criterion_id = format!("shown:{slot}/{}", check.criterion_id);
            }
            out.push(check);
        }
    }
}

fn criteria_of(task: &PlanStep) -> impl Iterator<Item = BaseCriterionView> + '_ {
    use yunta_domain::document::TaskCriterion;
    task.criteria.iter().enumerate().map(|(index, criterion)| {
        let (command, proves, files, guard) = match criterion {
            TaskCriterion::Cmd {
                cmd,
                proves,
                proof,
                guard,
                ..
            } => (cmd.clone(), proves, proof.clone(), *guard),
            TaskCriterion::Run {
                run,
                proves,
                proof,
                guard,
                ..
            } => (format!("run {run}"), proves, proof.clone(), *guard),
            TaskCriterion::Gone {
                gone,
                in_glob,
                proves,
            } => (
                format!("Remove {gone} from {in_glob}"),
                proves,
                Vec::new(),
                false,
            ),
        };
        BaseCriterionView {
            task_id: task.id.to_string(),
            criterion_id: format!("task:{}:c{}", task.id, index + 1),
            proves: proves.clone(),
            command,
            is_guard: guard,
            base_status: BaseStatus::Pending,
            proof_files: files,
        }
    })
}

pub(crate) fn promised(
    plan: &PlanDocument,
    proof: Option<&SpecDocument>,
) -> Vec<BaseCriterionView> {
    let mut documents = ShownSlotDocs::default();
    for (task, tests) in proof.into_iter().flat_map(|spec| &spec.tasks) {
        documents.add_proof(task, tests);
    }
    let mut checks: Vec<_> = plan.steps.iter().flat_map(criteria_of).collect();
    checks.append(&mut documents.checks);
    checks
}

/// The checks of the delivery judged last for `node` before `opened`, while one of them did not
/// pass: what a failure asked there is about, instead of the step itself. `None` once something else
/// failed there since, as when the checks could not run again.
pub(crate) fn red_checks<'a>(
    events: &'a [Event],
    node: &NodePath,
    opened: u64,
) -> Option<&'a [CriterionJudgment]> {
    let of_node = |point: &str| VisitTarget::checks_at(point).node() == node;
    let mut before = events.iter().rev().filter(|event| event.seq.get() < opened);
    let judged = before.find_map(|event| match &event.body {
        EventBody::DeliveryJudged {
            delivery_point,
            results,
            ..
        } if of_node(delivery_point) => Some(results.as_slice()),
        EventBody::NodeFailed { node: failed, .. } if failed == node => Some(&[]),
        _ => None,
    })?;
    let red = judged.iter().any(|check| !check.verdict.passed());
    red.then_some(judged)
}

/// A plan accepted in the run, every check it promises, and the proofs written for it, whether
/// or not a gate shows it.
///
/// A check is `pending` until the engine judges it on the base commit, which it does when an
/// agent ends the work of its task: the log holds nothing about it before that.
///
/// `as_read` words it for whoever asks.
///
/// # Errors
///
/// When no step of the run handed that plan in, or when another version of Yunta wrote it in a
/// form this one does not read.
pub(crate) fn project_run_plan(
    document: &Digest,
    events: &[Event],
    read: ReadBlob<'_>,
    as_read: impl FnOnce(&PlanDocument) -> (PlanCard, PlanPanes),
) -> Result<RunPlan, ProtocolError> {
    let accepted = events.iter().any(|ev| {
        matches!(&ev.body, EventBody::DocumentAccepted { doc_kind: DocumentKind::Tasks, digest, .. }
            if digest == document)
    });
    let written = accepted.then(|| read(document)).flatten();
    let written = written.ok_or_else(|| ProtocolError::not_found("plan", document.as_str()))?;
    let plan: PlanDocument = serde_json::from_slice(&written).map_err(|_| {
        ProtocolError::refused(
            "plan_does_not_read",
            "another version of Yunta wrote this plan in a form this one does not read; stop its \
             run if it is not over, and start it again",
        )
    })?;
    let spec =
        |digest: &Digest| -> Option<SpecDocument> { serde_json::from_slice(&read(digest)?).ok() };

    // Where the plan comes from, and whether the last plan from there is this one: a proof
    // belongs to the plan its author saw.
    let mut outputs = BTreeSet::new();
    let mut stands = false;
    let mut proof: Option<SpecDocument> = None;
    let mut judged: BTreeMap<(&NodePath, &TaskId), &[CriterionJudgment]> = BTreeMap::new();
    let mut on_base = BTreeMap::new();
    for ev in events {
        match &ev.body {
            EventBody::DocumentAccepted {
                node,
                output,
                doc_kind: DocumentKind::Tasks,
                digest,
                ..
            } => {
                if digest == document {
                    outputs.insert((node, output));
                    stands = true;
                } else if outputs.contains(&(node, output)) {
                    stands = false;
                }
            }
            EventBody::DocumentAccepted {
                doc_kind: DocumentKind::Spec,
                digest,
                ..
            } if stands => {
                proof = spec(digest)
                    .filter(|proof| validate_spec_against_plan(proof, &plan).is_ok())
                    .or(proof);
            }
            EventBody::CriteriaJudged {
                node,
                task: Some(task),
                results,
                ..
            } if results.iter().any(|r| r.phase == CriterionPhase::Proof) => {
                judged.insert((node, task), results);
            }
            EventBody::TaskClosed {
                node,
                task,
                plan_digest: Some(digest),
                spec_digest,
                ..
            } if digest == document => {
                proof = spec_digest.as_ref().and_then(spec).or(proof);
                for result in judged.remove(&(node, task)).into_iter().flatten() {
                    on_base.insert(result.name.as_str(), BaseStatus::from(&result.verdict));
                }
            }
            _ => {}
        }
    }

    let mut documents = ShownSlotDocs::default();
    for (task, tests) in proof.iter().flat_map(|spec| &spec.tasks) {
        documents.add_proof(task, tests);
    }
    let mut base_criteria = promised(&plan, proof.as_ref());
    for check in &mut base_criteria {
        if let Some(status) = on_base.get(check.criterion_id.as_str()) {
            check.base_status = *status;
        }
    }
    let (card, panes) = as_read(&plan);
    Ok(RunPlan {
        card,
        panes,
        plan,
        base_criteria,
        proof_files: documents.proof_files,
    })
}

/// Companion slot context returned alongside [`DecisionView`] so note validation,
/// passage quoting, and note routing share one resolver and preserve `(TaskId, path)`
/// proof-file ownership.
#[derive(Clone, Default)]
pub(crate) struct DecisionSlotContext {
    /// The document the plan of the view was read from.
    pub(crate) plan: Option<Digest>,
    pub(crate) shown_slots: Vec<ShownSlotDocs>,
    pub(crate) default_task_proof_files: BTreeMap<(TaskId, String), String>,
}

/// Resolves the `(plan, proof_files, task_proof_files)` tuple that `part` addresses: for
/// `Part::QualifiedShown`, returns the exact 1-based `shows` slot's documents when `shown_slots`
/// is non-empty; otherwise returns the decision's default documents.
#[allow(clippy::type_complexity)]
pub(crate) fn resolve_part_docs<'a>(
    part: &yunta_domain::document::Part,
    default_plan: Option<&'a PlanDocument>,
    default_proof_files: &'a BTreeMap<String, String>,
    default_task_proof_files: &'a BTreeMap<(TaskId, String), String>,
    shown_slots: &'a [ShownSlotDocs],
) -> (
    Option<&'a PlanDocument>,
    &'a BTreeMap<String, String>,
    &'a BTreeMap<(TaskId, String), String>,
) {
    if let yunta_domain::document::Part::QualifiedShown { index, .. } = part {
        if !shown_slots.is_empty() {
            if let Some(slot) = usize::try_from(*index)
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|i| shown_slots.get(i))
            {
                return (
                    slot.plan.as_ref(),
                    &slot.proof_files,
                    &slot.task_proof_files,
                );
            }
        }
    }
    (default_plan, default_proof_files, default_task_proof_files)
}

/// Hydrates a complete [`DecisionView`] for `decision_id` by folding `events` and
/// reading referenced documents and notes from `blobs`, as who may see prices reads it.
pub fn project_decision_view<B: BlobStore>(
    run_id: &RunId,
    decision_id: &DecisionId,
    events: &[Event],
    workflow: Option<&Workflow>,
    blobs: &B,
) -> Result<DecisionView, ProtocolError> {
    project_decision_view_with_slots(
        run_id,
        decision_id,
        events,
        workflow,
        blobs,
        &AnswerDraft::default(),
        &RunReader::default(),
    )
    .map(|(view, _)| view)
}

/// Projects [`DecisionView`] alongside the per-slot resolved documents for a gate's 1-based
/// `shows:` list so note validation, passage quoting, and note routing share one resolver. The
/// menu says where the notes left so far go, and what `draft` holds with them. The question and
/// the names of the options respect the reader’s access to host details and prices.
pub(crate) fn project_decision_view_with_slots<B: BlobStore>(
    run_id: &RunId,
    decision_id: &DecisionId,
    events: &[Event],
    workflow: Option<&Workflow>,
    blobs: &B,
    draft: &AnswerDraft,
    reader: &RunReader,
) -> Result<(DecisionView, DecisionSlotContext), ProtocolError> {
    let (remote, prices) = (reader.remote, reader.prices);
    let mut request_question = None;
    let mut last_failures = BTreeMap::new();
    let mut launch_issues = Vec::new();
    let mut caps = BTreeMap::new();
    let mut session_tasks = BTreeMap::new();
    let mut outside_asked = BTreeMap::new();
    let mut contests = BTreeMap::new();
    #[allow(clippy::type_complexity)]
    let mut target_contest_bindings: Option<(
        Option<Digest>,
        Option<SessionId>,
        Option<Digest>,
        Option<SessionId>,
    )> = None;
    let mut target_kind: Option<DecisionKind> = None;
    let mut target_node: Option<NodePath> = None;
    let mut target_opened_seq: u64 = u64::MAX;
    let mut raw_menu = Vec::new();
    let mut open = false;
    let mut resolved_option: Option<OptionId> = None;
    let mut resolved_text: Option<String> = None;

    type AcceptedDocHistoryEntry = (
        u64,
        NodePath,
        u32,
        yunta_domain::id::OutputName,
        DocumentKind,
        Digest,
        Option<SessionId>,
    );
    let mut accepted_docs_history: Vec<AcceptedDocHistoryEntry> = Vec::new();
    let mut call_entries: Vec<(
        u64,
        NodePath,
        Digest,
        BTreeMap<String, yunta_domain::event::CallInputDocument>,
    )> = Vec::new();
    let mut document_deliverers: BTreeMap<String, DocumentDelivererView> = BTreeMap::new();
    let mut base_criteria: Vec<BaseCriterionView> = Vec::new();
    let decision_notes = crate::notes::DecisionNotes::read(events);
    let mut note_answers: BTreeMap<NoteKey, Vec<NoteAnswerView>> = BTreeMap::new();
    let mut failed_sessions: BTreeSet<SessionId> = BTreeSet::new();
    let mut session_commits: BTreeMap<SessionId, String> = BTreeMap::new();
    let mut sessions_by_node_visit: BTreeMap<(NodePath, u32), (SessionId, String, String)> =
        BTreeMap::new();
    let mut sessions_by_id: BTreeMap<SessionId, (NodePath, u32, String, String)> = BTreeMap::new();
    let mut started_tasks_history: Vec<(u64, NodePath, TaskId)> = Vec::new();
    let mut opened_decision_meta: BTreeMap<DecisionId, (u64, NodePath, DecisionKind)> =
        BTreeMap::new();
    #[allow(clippy::type_complexity)]
    let mut resolved_decisions_history: Vec<(
        u64,
        u64,
        DecisionId,
        NodePath,
        DecisionKind,
        OptionId,
        Option<String>,
    )> = Vec::new();
    let mut findings = Findings::default();
    let read = |digest: &Digest| blobs.get(digest).ok();
    let mut route_rounds_by_node: BTreeMap<NodePath, u32> = BTreeMap::new();
    let mut run_finished = false;
    let models_run = models_run(events);

    for (at, ev) in events.iter().enumerate() {
        findings.hear(&ev.body, &read);
        match &ev.body {
            EventBody::CallEntered {
                node,
                workflow_digest,
                input_documents,
                ..
            } => {
                call_entries.push((
                    ev.seq.get(),
                    node.clone(),
                    workflow_digest.clone(),
                    input_documents.clone(),
                ));
            }
            EventBody::NodeRouted { to, round, .. } => {
                route_rounds_by_node.insert(to.clone(), *round);
            }
            EventBody::RunFinished { .. } | EventBody::RunClosed => {
                run_finished = true;
                open = false;
            }
            EventBody::SessionOpened {
                session,
                node,
                visit,
                provider,
                task,
                ..
            } => {
                if let Some(id) = task {
                    session_tasks.insert(session.clone(), id);
                }
                let model = models_run.of(session).map(|ran| ran.own().name.clone());
                let model = model.unwrap_or_default();
                sessions_by_node_visit.insert(
                    (node.clone(), *visit),
                    (session.clone(), provider.to_string(), model.clone()),
                );
                sessions_by_id.insert(
                    session.clone(),
                    (node.clone(), *visit, provider.to_string(), model),
                );
            }
            EventBody::NodeFailed {
                node,
                visit,
                failure,
                ..
            } => {
                if let Failure::Cap(stop) = failure {
                    caps.insert(node, stop);
                }
                last_failures.insert(node, failure);
                if let Some((sid, _, _)) = sessions_by_node_visit.get(&(node.clone(), *visit)) {
                    failed_sessions.insert(sid.clone());
                }
            }
            EventBody::CommitRecorded { sha, node, .. } => {
                for ((n, _), (sid, _, _)) in &sessions_by_node_visit {
                    if n == node {
                        session_commits.insert(sid.clone(), sha.clone());
                    }
                }
            }
            EventBody::NodeStarted { node, .. } => {
                last_failures.remove(node);
            }
            EventBody::DocumentAccepted {
                node,
                visit,
                output,
                doc_kind,
                digest,
                session,
                ..
            } => {
                accepted_docs_history.push((
                    ev.seq.get(),
                    node.clone(),
                    *visit,
                    output.clone(),
                    *doc_kind,
                    digest.clone(),
                    session.clone(),
                ));
            }
            EventBody::CriteriaJudged { task, results, .. } => {
                for r in results {
                    if r.phase == CriterionPhase::Base {
                        base_criteria.push(BaseCriterionView {
                            task_id: task.as_ref().map(ToString::to_string).unwrap_or_default(),
                            criterion_id: r.name.clone(),
                            proves: r.name.clone(),
                            command: String::new(),
                            is_guard: !r.red_on_base,
                            base_status: BaseStatus::from(&r.verdict),
                            proof_files: Vec::new(),
                        });
                    }
                }
            }
            EventBody::TaskStarted { node, task, .. } => {
                started_tasks_history.push((ev.seq.get(), node.clone(), task.clone()));
            }
            EventBody::OutsideAsked {
                decision: Some(decision),
                task,
                plan,
                files,
                why,
                for_a_setting,
                ..
            } => {
                outside_asked.insert(decision, (task, plan, files, why, *for_a_setting));
            }
            EventBody::CriterionContested {
                decision,
                task,
                criterion,
                reason,
                node,
                plan_digest,
                plan_session,
                spec_digest,
                spec_session,
                ..
            } => {
                contests.insert((node, decision.as_ref()), (task, criterion, reason));
                if decision.as_ref() == Some(decision_id) {
                    target_contest_bindings = Some((
                        plan_digest.clone(),
                        plan_session.clone(),
                        spec_digest.clone(),
                        spec_session.clone(),
                    ));
                }
            }
            EventBody::DecisionOpened {
                decision,
                decision_kind,
                node,
                menu,
                parked_session,
                ..
            } => {
                opened_decision_meta.insert(
                    decision.clone(),
                    (ev.seq.get(), node.clone(), *decision_kind),
                );
                if decision == decision_id {
                    let task = parked_session
                        .as_ref()
                        .and_then(|s| session_tasks.get(s))
                        .map_or_else(|| node.to_string(), ToString::to_string);
                    match decision_kind {
                        DecisionKind::Cap => {
                            if let Some(stop) = caps.get(node) {
                                let before = events.get(..at).unwrap_or_default();
                                let before = before.iter().fold(RunState::default(), fold);
                                let visits = Some(&before.visits);
                                request_question =
                                    Some(yunta_domain::grant::cap_stop(node, stop, prices, visits));
                            }
                        }
                        DecisionKind::Failure => match last_failures.get(node) {
                            Some(Failure::Infra { cause, .. }) => {
                                request_question = Some(cause.decision_question(node));
                            }
                            Some(Failure::LaunchRefused { issues }) => {
                                request_question = Some(format!("{node} could not launch"));
                                launch_issues = issues
                                    .iter()
                                    .map(|issue| {
                                        yunta_protocol::views::LaunchIssueView::for_reader(
                                            issue, remote,
                                        )
                                    })
                                    .collect();
                            }
                            Some(Failure::Session { cause }) => {
                                let before = events.get(..at).unwrap_or_default();
                                let message = cause.message(remote);
                                request_question = Some(
                                    match (nobody_left(before, node, cause), cause.fix(remote)) {
                                        (Some(left), _) => left.to_string(),
                                        (None, Some(fix)) => {
                                            format!("{node} failed: {message}; {fix}")
                                        }
                                        (None, None) => format!("{node} failed: {message}"),
                                    },
                                );
                            }
                            Some(Failure::Independence { reason }) => {
                                request_question = Some(format!("{node} failed: {reason}"));
                            }
                            _ => {
                                if let [stop] = menu.as_slice() {
                                    if stop.id.as_str() == "stop" {
                                        request_question = Some(stop.label.clone());
                                    }
                                }
                            }
                        },
                        DecisionKind::OutsidePlan => {
                            if let Some((of, plan, files, why, for_a_setting)) =
                                outside_asked.get(decision)
                            {
                                let numbered = plan.zip(of.as_ref()).and_then(|(plan, step)| {
                                    let plan = plan_accepted_at(events, plan, blobs)?;
                                    outside::numbered(&plan, step)
                                });
                                let who = numbered.unwrap_or_else(|| outside::named(&task));
                                let look = outside::look_first(files, *for_a_setting);
                                let question = outside::question(&who, files);
                                let said = [question, why.to_string()].into_iter().chain(look);
                                request_question = Some(said.collect::<Vec<_>>().join("\n"));
                            }
                        }
                        DecisionKind::Contest => {
                            if let Some((owner, criterion, reason)) = contests
                                .get(&(node, Some(decision)))
                                .or_else(|| contests.get(&(node, None)))
                            {
                                let task = owner.as_ref().map_or(task, ToString::to_string);
                                request_question = Some(format!(
                                    "{} {CONTEST_WAIVES}\n{reason}",
                                    contest_asks(criterion, &task)
                                ));
                            }
                        }
                        _ => {}
                    }
                    target_kind = Some(*decision_kind);
                    target_node = Some(node.clone());
                    target_opened_seq = ev.seq.get();
                    raw_menu = menu.clone();
                    open = true;
                }
            }
            EventBody::NoteAnswered {
                note,
                session,
                task,
                followed,
                text,
            } => {
                let text_str = blobs
                    .get(text)
                    .ok()
                    .and_then(|b| String::from_utf8(b).ok())
                    .unwrap_or_default();
                let list = note_answers.entry(note.clone()).or_default();
                list.retain(|a| &a.session_id != session);
                list.push(NoteAnswerView {
                    session_id: session.clone(),
                    task_id: task.as_ref().map(ToString::to_string),
                    followed: *followed,
                    text: text_str,
                    commit: session_commits.get(session).cloned(),
                    work_not_kept: failed_sessions.contains(session),
                });
            }
            EventBody::DecisionResolved {
                decision,
                option,
                text,
                ..
            } => {
                let txt = text
                    .as_ref()
                    .and_then(|d| blobs.get(d).ok().and_then(|b| String::from_utf8(b).ok()));
                if decision == decision_id {
                    open = false;
                    resolved_option = Some(option.clone());
                    resolved_text = txt;
                } else if let Some((opened_seq, dec_node, dec_kind)) =
                    opened_decision_meta.get(decision)
                {
                    resolved_decisions_history.push((
                        ev.seq.get(),
                        *opened_seq,
                        decision.clone(),
                        dec_node.clone(),
                        *dec_kind,
                        option.clone(),
                        txt,
                    ));
                }
            }
            _ => {}
        }
    }

    let kind =
        target_kind.ok_or_else(|| ProtocolError::not_found("decision", decision_id.as_str()))?;
    let node =
        target_node.ok_or_else(|| ProtocolError::not_found("decision", decision_id.as_str()))?;

    let of_a_step = step_question(blobs, events, decision_id, kind);

    let call_parent = node.parent();
    let active_call_entry = call_parent.as_ref().and_then(|cp| {
        call_entries
            .iter()
            .rev()
            .find(|(seq, cn, _, _)| *seq <= target_opened_seq && cn == cp)
    });
    let invocation_start_seq = active_call_entry.map_or(0, |(seq, _, _, _)| *seq);
    let prev_same_node_decision = resolved_decisions_history
        .iter()
        .rev()
        .find(|(resolved_seq, _, dec_id, dec_node, dec_kind, _, _)| {
            *resolved_seq >= invocation_start_seq
                && *resolved_seq < target_opened_seq
                && dec_id != decision_id
                && dec_node == &node
                && *dec_kind == kind
        })
        .map(|(_, opened_seq, dec_id, _, _, opt, txt)| {
            (dec_id.clone(), *opened_seq, opt.clone(), txt.clone())
        });

    let owned_call_workflow: Option<Workflow> = active_call_entry
        .and_then(|(_, _, d, _)| blobs.get(d).ok())
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|src| yunta_domain::workflow::parse_workflow(&src).ok());
    // Never fall back to the root workflow when projecting a child call decision (`call_parent.is_some()`):
    // an unreadable child workflow blob must not silently inherit a colliding root gate's routing or shows.
    let effective_workflow = if call_parent.is_some() {
        owned_call_workflow.as_ref()
    } else {
        workflow
    };

    let gate_node_def = effective_workflow
        .and_then(|w| w.nodes.get(&node.leaf()))
        .and_then(|n| match &n.kind {
            NodeKind::Gate(g) => Some(g),
            _ => None,
        });

    let mut latest_plan_digest: Option<Digest> = None;
    let mut prev_round_plan_digest: Option<Digest> = None;
    let mut latest_spec_digest: Option<Digest> = None;
    let mut spec_writer_node: Option<NodePath> = None;
    let mut latest_recommendation_digest: Option<Digest> = None;
    let mut explicit_plan_digest: Option<Digest> = None;
    let mut explicit_prev_plan_digest: Option<Digest> = None;
    let mut explicit_spec_digest: Option<Digest> = None;
    let mut explicit_spec_writer: Option<NodePath> = None;

    let until_decision = events.partition_point(|e| e.seq.get() < target_opened_seq);
    let history = events.get(..until_decision).unwrap_or_default();
    let sources = match (kind, effective_workflow) {
        (DecisionKind::Failure, _) if gate_node_def.is_some() => {
            Some(yunta_domain::scheduler::GateOutputs::default())
        }
        (DecisionKind::Gate | DecisionKind::PullRequest | DecisionKind::Reopen, Some(wf)) => {
            crate::exec_loop::gate_outputs(blobs, wf, &node, history, None)
                .map_err(|detail| ProtocolError::refused("gate_inputs", &detail))?
        }
        _ => None,
    };
    // Detached decision histories can contain only accepted documents. A
    // full log must tie each draft to a finish before it can be reviewed.
    let published = crate::exec_loop::published_documents(history);
    let detached = !history.iter().any(|ev| {
        matches!(
            ev.body,
            EventBody::RunCreated { .. }
                | EventBody::NodeStarted { .. }
                | EventBody::NodeFinished { .. }
        )
    });
    let visible = |seq: &u64, cutoff: u64| {
        detached
            || published
                .get(seq)
                .and_then(|i| history.get(*i))
                .is_some_and(|ev| ev.seq.get() < cutoff)
    };
    let mut shown_node_outputs: BTreeSet<(NodePath, yunta_domain::id::OutputName)> =
        BTreeSet::new();
    let mut shown_input_names: Vec<String> = Vec::new();
    if let Some(gate) = gate_node_def {
        for (index, r) in gate.shows.iter().enumerate() {
            if sources
                .as_ref()
                .is_some_and(|selected| !selected.includes(index))
            {
                continue;
            }
            match &r.kind {
                yunta_domain::workflow::ReadKind::NodeOutput {
                    node: src_nid,
                    output: src_out,
                    ..
                } => {
                    let full_src = match &call_parent {
                        Some(cp) => cp.join(src_nid),
                        None => NodePath::from_node(src_nid),
                    };
                    shown_node_outputs.insert((full_src, src_out.clone()));
                }
                yunta_domain::workflow::ReadKind::Input { name, .. } => {
                    shown_input_names.push(name.as_str().to_string());
                }
                _ => {}
            }
        }
    }

    let expected_rec_node: Option<NodePath> = gate_node_def.and_then(|g| {
        g.recommended_by
            .as_ref()
            .map(|(_, rec_id)| match &call_parent {
                Some(cp) => cp.join(rec_id),
                None => NodePath::from_node(rec_id),
            })
    });

    let is_evicted_at = |seq: u64, doc_node: &NodePath, at_seq: u64| -> bool {
        call_entries.iter().any(|(reenter_seq, call_node, _, _)| {
            seq < *reenter_seq
                && *reenter_seq <= at_seq
                && (doc_node == call_node || doc_node.strip_prefix(call_node).is_some())
        })
    };
    let is_evicted =
        |seq: u64, doc_node: &NodePath| -> bool { is_evicted_at(seq, doc_node, target_opened_seq) };

    let deliverer_for_session = |sid: &SessionId| -> Option<DocumentDelivererView> {
        sessions_by_id
            .get(sid)
            .map(|(n, v, r, m)| DocumentDelivererView {
                node: n.clone(),
                visit: *v,
                session_id: Some(sid.clone()),
                agent_profile: Some(r.clone()),
                model: Some(m.clone()),
            })
    };

    let build_deliverer = |doc_node: &NodePath,
                           doc_visit: u32,
                           doc_session: Option<&SessionId>|
     -> DocumentDelivererView {
        if let Some(sid) = doc_session {
            if let Some(view) = deliverer_for_session(sid) {
                return view;
            }
        }
        let info = sessions_by_node_visit.get(&(doc_node.clone(), doc_visit));
        DocumentDelivererView {
            node: doc_node.clone(),
            visit: doc_visit,
            session_id: doc_session.cloned().or_else(|| info.map(|x| x.0.clone())),
            agent_profile: info.map(|x| x.1.clone()),
            model: info.map(|x| x.2.clone()),
        }
    };

    let resolve_lineage_deliverer = |seq: u64,
                                     doc_node: &NodePath,
                                     doc_visit: u32,
                                     doc_session: Option<&SessionId>,
                                     digest: &Digest|
     -> DocumentDelivererView {
        if doc_session.is_some()
            || sessions_by_node_visit.contains_key(&(doc_node.clone(), doc_visit))
        {
            return build_deliverer(doc_node, doc_visit, doc_session);
        }
        // Fallback for older re-exports written without propagated `session`: trace inside this
        // call's own subtree rather than any unrelated sibling producer.
        if let Some((_, p, v, _, _, _, ds)) =
            accepted_docs_history
                .iter()
                .rev()
                .find(|(s, p, v, _, _, d, ds)| {
                    *s <= seq
                        && d == digest
                        && !is_evicted(*s, p)
                        && p.strip_prefix(doc_node).is_some()
                        && (ds.is_some() || sessions_by_node_visit.contains_key(&(p.clone(), *v)))
                })
        {
            return build_deliverer(p, *v, ds.as_ref());
        }
        build_deliverer(doc_node, doc_visit, doc_session)
    };

    let resolve_input_deliverer =
        |doc_ref: &yunta_domain::event::CallInputDocument| -> Option<DocumentDelivererView> {
            if let Some(sid) = &doc_ref.source_session {
                if let Some(view) = deliverer_for_session(sid) {
                    return Some(view);
                }
            }
            accepted_docs_history
                .iter()
                .rev()
                .find(|(s, p, v, _, _, d, ds)| {
                    *s < invocation_start_seq
                        && d == &doc_ref.digest
                        && !is_evicted(*s, p)
                        && (ds.is_some() || sessions_by_node_visit.contains_key(&(p.clone(), *v)))
                })
                .map(|(_, p, v, _, _, _, ds)| build_deliverer(p, *v, ds.as_ref()))
        };

    #[derive(Clone, PartialEq, Eq)]
    enum SelectedPlanSource {
        NodeOutput(NodePath, yunta_domain::id::OutputName),
        CallInput(String),
    }
    let mut latest_plan_deliverer: Option<DocumentDelivererView> = None;
    let mut explicit_plan_deliverer: Option<DocumentDelivererView> = None;
    let mut latest_plan_seq: u64 = invocation_start_seq;
    let mut explicit_plan_seq: Option<u64> = None;
    let mut latest_plan_source: Option<SelectedPlanSource> = None;
    let mut explicit_plan_source: Option<SelectedPlanSource> = None;
    let mut latest_spec_deliverer: Option<DocumentDelivererView> = None;
    let mut explicit_spec_deliverer: Option<DocumentDelivererView> = None;
    let mut latest_spec_seq: u64 = invocation_start_seq;
    let mut explicit_spec_seq: Option<u64> = None;
    let mut latest_spec_source: Option<SelectedPlanSource> = None;
    let mut explicit_spec_source: Option<SelectedPlanSource> = None;

    for (seq, doc_node, doc_visit, doc_out, doc_kind, digest, doc_session) in &accepted_docs_history
    {
        if *seq < invocation_start_seq || *seq > target_opened_seq {
            continue;
        }
        if doc_node.parent() != call_parent || is_evicted(*seq, doc_node) {
            continue;
        }
        if sources.is_some()
            && matches!(doc_kind, DocumentKind::Tasks | DocumentKind::Spec)
            && !visible(seq, target_opened_seq)
        {
            continue;
        }
        let deliverer =
            resolve_lineage_deliverer(*seq, doc_node, *doc_visit, doc_session.as_ref(), digest);
        document_deliverers.insert(doc_out.to_string(), deliverer.clone());
        let is_explicit_show = shown_node_outputs.contains(&(doc_node.clone(), doc_out.clone()));
        match doc_kind {
            DocumentKind::Tasks => {
                prev_round_plan_digest = latest_plan_digest.replace(digest.clone());
                latest_plan_deliverer = Some(deliverer.clone());
                latest_plan_seq = *seq;
                latest_plan_source = Some(SelectedPlanSource::NodeOutput(
                    doc_node.clone(),
                    doc_out.clone(),
                ));
                if is_explicit_show {
                    explicit_prev_plan_digest = explicit_plan_digest.replace(digest.clone());
                    explicit_plan_deliverer = Some(deliverer);
                    explicit_plan_seq = Some(*seq);
                    explicit_plan_source = Some(SelectedPlanSource::NodeOutput(
                        doc_node.clone(),
                        doc_out.clone(),
                    ));
                }
            }
            DocumentKind::Spec => {
                latest_spec_digest = Some(digest.clone());
                spec_writer_node = Some(doc_node.clone());
                latest_spec_deliverer = Some(deliverer.clone());
                latest_spec_seq = *seq;
                latest_spec_source = Some(SelectedPlanSource::NodeOutput(
                    doc_node.clone(),
                    doc_out.clone(),
                ));
                if is_explicit_show {
                    explicit_spec_digest = Some(digest.clone());
                    explicit_spec_writer = Some(doc_node.clone());
                    explicit_spec_deliverer = Some(deliverer);
                    explicit_spec_seq = Some(*seq);
                    explicit_spec_source = Some(SelectedPlanSource::NodeOutput(
                        doc_node.clone(),
                        doc_out.clone(),
                    ));
                }
            }
            DocumentKind::Recommendation => {
                let matches_recommender = expected_rec_node
                    .as_ref()
                    .is_none_or(|expected| expected == doc_node);
                if matches_recommender {
                    latest_recommendation_digest = Some(digest.clone());
                }
            }
            _ => {}
        }
    }
    if let Some((_, _, _, input_docs)) = active_call_entry {
        for in_name in &shown_input_names {
            if let Some(doc_ref) = input_docs.get(in_name) {
                match doc_ref.doc_kind {
                    DocumentKind::Tasks if explicit_plan_digest.is_none() => {
                        explicit_plan_digest = Some(doc_ref.digest.clone());
                        explicit_plan_deliverer = resolve_input_deliverer(doc_ref);
                        explicit_plan_seq = Some(invocation_start_seq);
                        explicit_plan_source = Some(SelectedPlanSource::CallInput(in_name.clone()));
                    }
                    DocumentKind::Spec if explicit_spec_digest.is_none() => {
                        explicit_spec_digest = Some(doc_ref.digest.clone());
                        explicit_spec_deliverer = resolve_input_deliverer(doc_ref);
                        explicit_spec_seq = Some(invocation_start_seq);
                        explicit_spec_source = Some(SelectedPlanSource::CallInput(in_name.clone()));
                    }
                    _ => {}
                }
            }
        }
        if explicit_plan_digest.is_none() && latest_plan_digest.is_none() {
            if let Some((in_name, doc_ref)) = input_docs
                .iter()
                .find(|(_, d)| d.doc_kind == DocumentKind::Tasks)
            {
                latest_plan_digest = Some(doc_ref.digest.clone());
                latest_plan_deliverer = resolve_input_deliverer(doc_ref);
                latest_plan_seq = invocation_start_seq;
                latest_plan_source = Some(SelectedPlanSource::CallInput(in_name.clone()));
            }
        }
        if explicit_spec_digest.is_none() && latest_spec_digest.is_none() {
            if let Some((in_name, doc_ref)) = input_docs
                .iter()
                .find(|(_, d)| d.doc_kind == DocumentKind::Spec)
            {
                latest_spec_digest = Some(doc_ref.digest.clone());
                latest_spec_deliverer = resolve_input_deliverer(doc_ref);
                latest_spec_seq = invocation_start_seq;
                latest_spec_source = Some(SelectedPlanSource::CallInput(in_name.clone()));
            }
        }
    }
    if explicit_plan_digest.is_some() || sources.is_some() {
        latest_plan_digest = explicit_plan_digest;
        prev_round_plan_digest = explicit_prev_plan_digest;
        latest_plan_deliverer = explicit_plan_deliverer;
        latest_plan_seq = explicit_plan_seq.unwrap_or(invocation_start_seq);
        latest_plan_source = explicit_plan_source;
    }
    if explicit_spec_digest.is_some() || sources.is_some() {
        latest_spec_digest = explicit_spec_digest;
        spec_writer_node = explicit_spec_writer;
        latest_spec_deliverer = explicit_spec_deliverer;
        latest_spec_seq = explicit_spec_seq.unwrap_or(invocation_start_seq);
        latest_spec_source = explicit_spec_source;
    }
    // Contest decisions bind explicitly to the contested task's recorded plan/spec digests and
    // originating sessions so reviewing a contest never attributes unrelated sibling evidence.
    if kind == DecisionKind::Contest {
        if let Some((contest_plan, contest_plan_session, contest_spec, contest_spec_session)) =
            target_contest_bindings
        {
            let resolve_digest_deliverer = |target_d: &Digest,
                                            target_session: Option<&SessionId>|
             -> Option<DocumentDelivererView> {
                if let Some(sid) = target_session {
                    if let Some(view) = deliverer_for_session(sid) {
                        return Some(view);
                    }
                }
                if let Some((_, _, _, input_docs)) = active_call_entry {
                    if let Some(doc_ref) = input_docs.values().find(|d| &d.digest == target_d) {
                        if let Some(view) = resolve_input_deliverer(doc_ref) {
                            return Some(view);
                        }
                    }
                }
                if let Some((seq, p, v, _, _, _, ds)) =
                    accepted_docs_history
                        .iter()
                        .rev()
                        .find(|(s, p, _, _, _, d, _)| {
                            *s >= invocation_start_seq
                                && *s <= target_opened_seq
                                && p.parent() == call_parent
                                && d == target_d
                                && !is_evicted(*s, p)
                        })
                {
                    return Some(resolve_lineage_deliverer(
                        *seq,
                        p,
                        *v,
                        ds.as_ref(),
                        target_d,
                    ));
                }
                accepted_docs_history
                    .iter()
                    .rev()
                    .find(|(s, p, _, _, _, d, _)| {
                        *s <= target_opened_seq && d == target_d && !is_evicted(*s, p)
                    })
                    .map(|(seq, p, v, _, _, _, ds)| {
                        resolve_lineage_deliverer(*seq, p, *v, ds.as_ref(), target_d)
                    })
            };
            if contest_plan.is_some() || contest_spec.is_some() {
                latest_plan_digest = contest_plan;
                prev_round_plan_digest = None;
                latest_plan_deliverer = latest_plan_digest
                    .as_ref()
                    .and_then(|d| resolve_digest_deliverer(d, contest_plan_session.as_ref()));
                // Synchronize `latest_plan_seq` and `latest_plan_source` with the rebound contest
                // plan so `started_tasks` never compares against an unrelated later sibling plan.
                let mut rebound_plan_meta: Option<(u64, SelectedPlanSource)> = None;
                if let Some(ref cp) = latest_plan_digest {
                    if let Some(NodeKind::Tasks(t)) = effective_workflow
                        .and_then(|wf| wf.nodes.get(&node.leaf()))
                        .map(|n| &n.kind)
                    {
                        match &t.plan {
                            yunta_domain::workflow::TaskPlanSource::SelfPlan => {
                                rebound_plan_meta = accepted_docs_history
                                    .iter()
                                    .rev()
                                    .find(|(s, doc_node, _, _, dk, d, _)| {
                                        *s >= invocation_start_seq
                                            && *s <= target_opened_seq
                                            && doc_node == &node
                                            && *dk == DocumentKind::Tasks
                                            && d == cp
                                            && !is_evicted(*s, doc_node)
                                    })
                                    .map(|(s, doc_node, _, out, _, _, _)| {
                                        (
                                            *s,
                                            SelectedPlanSource::NodeOutput(
                                                doc_node.clone(),
                                                out.clone(),
                                            ),
                                        )
                                    });
                            }
                            yunta_domain::workflow::TaskPlanSource::Ref(plan_ref) => {
                                let trimmed = plan_ref.trim().trim_end_matches('?');
                                if let Some(in_name) = trimmed.strip_prefix("inputs.") {
                                    if active_call_entry
                                        .and_then(|(_, _, _, docs)| docs.get(in_name))
                                        .is_some_and(|d| {
                                            d.doc_kind == DocumentKind::Tasks && &d.digest == cp
                                        })
                                    {
                                        rebound_plan_meta = Some((
                                            invocation_start_seq,
                                            SelectedPlanSource::CallInput(in_name.to_string()),
                                        ));
                                    }
                                } else if let Some((ref_node, ref_out)) = trimmed
                                    .strip_prefix("nodes.")
                                    .and_then(|r| r.split_once('.'))
                                {
                                    if let Ok(nid) = yunta_domain::id::NodeId::parse(ref_node) {
                                        let full_src = match &call_parent {
                                            Some(cp_node) => cp_node.join(&nid),
                                            None => NodePath::from_node(&nid),
                                        };
                                        rebound_plan_meta = accepted_docs_history
                                            .iter()
                                            .rev()
                                            .find(|(s, doc_node, _, out, dk, d, _)| {
                                                *s >= invocation_start_seq
                                                    && *s <= target_opened_seq
                                                    && doc_node == &full_src
                                                    && out.as_str() == ref_out
                                                    && *dk == DocumentKind::Tasks
                                                    && d == cp
                                                    && !is_evicted(*s, doc_node)
                                            })
                                            .map(|(s, doc_node, _, out, _, _, _)| {
                                                (
                                                    *s,
                                                    SelectedPlanSource::NodeOutput(
                                                        doc_node.clone(),
                                                        out.clone(),
                                                    ),
                                                )
                                            });
                                    }
                                }
                            }
                        }
                    }
                    if rebound_plan_meta.is_none() {
                        rebound_plan_meta = accepted_docs_history
                            .iter()
                            .rev()
                            .find(|(s, doc_node, _, _, dk, d, _)| {
                                *s >= invocation_start_seq
                                    && *s <= target_opened_seq
                                    && doc_node.parent() == call_parent
                                    && *dk == DocumentKind::Tasks
                                    && d == cp
                                    && !is_evicted(*s, doc_node)
                            })
                            .map(|(s, doc_node, _, out, _, _, _)| {
                                (
                                    *s,
                                    SelectedPlanSource::NodeOutput(doc_node.clone(), out.clone()),
                                )
                            })
                            .or_else(|| {
                                active_call_entry.and_then(|(_, _, _, docs)| {
                                    docs.iter()
                                        .find(|(_, d)| {
                                            d.doc_kind == DocumentKind::Tasks && &d.digest == cp
                                        })
                                        .map(|(in_name, _)| {
                                            (
                                                invocation_start_seq,
                                                SelectedPlanSource::CallInput(in_name.clone()),
                                            )
                                        })
                                })
                            });
                    }
                }
                match rebound_plan_meta {
                    Some((seq, src)) => {
                        latest_plan_seq = seq;
                        latest_plan_source = Some(src);
                    }
                    None => {
                        latest_plan_seq = invocation_start_seq;
                        latest_plan_source = None;
                    }
                }
                latest_spec_digest = contest_spec;
                latest_spec_deliverer = latest_spec_digest
                    .as_ref()
                    .and_then(|d| resolve_digest_deliverer(d, contest_spec_session.as_ref()));
            }
        }
    }
    // Keep deliverer attribution synchronized with the exact selected plan/spec lineage.
    if let Some(deliv) = latest_plan_deliverer {
        document_deliverers.insert("tasks".to_string(), deliv);
    } else if latest_plan_digest.is_none() {
        document_deliverers.remove("tasks");
    }
    if let Some(deliv) = latest_spec_deliverer {
        document_deliverers.insert("spec".to_string(), deliv);
    } else if latest_spec_digest.is_none() {
        document_deliverers.remove("spec");
    }
    // Resolve which tasks have already started specifically against the selected plan producer
    // and digest so neither an earlier sibling plan with colliding task IDs nor a later sibling
    // exporting byte-identical content can misclassify `started_tasks`.
    let selected_plan_seq: u64 = latest_plan_seq;
    let plan_binding_for_task_start =
        |start_seq: u64, task_node: &NodePath| -> Option<(SelectedPlanSource, Digest)> {
            let wf = effective_workflow?;
            let wf_node = wf.nodes.get(&task_node.leaf())?;
            let NodeKind::Tasks(t) = &wf_node.kind else {
                return None;
            };
            match &t.plan {
                yunta_domain::workflow::TaskPlanSource::SelfPlan => accepted_docs_history
                    .iter()
                    .rev()
                    .find(|(s, doc_node, _, _, dk, _, _)| {
                        *s >= invocation_start_seq
                            && *s <= start_seq
                            && doc_node == task_node
                            && *dk == DocumentKind::Tasks
                            && !is_evicted_at(*s, doc_node, start_seq)
                    })
                    .map(|(_, doc_node, _, out, _, d, _)| {
                        (
                            SelectedPlanSource::NodeOutput(doc_node.clone(), out.clone()),
                            d.clone(),
                        )
                    }),
                yunta_domain::workflow::TaskPlanSource::Ref(plan_ref) => {
                    let trimmed = plan_ref.trim().trim_end_matches('?');
                    if let Some(in_name) = trimmed.strip_prefix("inputs.") {
                        active_call_entry
                            .and_then(|(_, _, _, docs)| docs.get(in_name))
                            .filter(|d| d.doc_kind == DocumentKind::Tasks)
                            .map(|d| {
                                (
                                    SelectedPlanSource::CallInput(in_name.to_string()),
                                    d.digest.clone(),
                                )
                            })
                    } else if let Some((ref_node, ref_out)) = trimmed
                        .strip_prefix("nodes.")
                        .and_then(|r| r.split_once('.'))
                    {
                        let Ok(nid) = yunta_domain::id::NodeId::parse(ref_node) else {
                            return None;
                        };
                        let full_src = match &call_parent {
                            Some(cp) => cp.join(&nid),
                            None => NodePath::from_node(&nid),
                        };
                        accepted_docs_history
                            .iter()
                            .rev()
                            .find(|(s, doc_node, _, out, dk, _, _)| {
                                *s >= invocation_start_seq
                                    && *s <= start_seq
                                    && doc_node == &full_src
                                    && out.as_str() == ref_out
                                    && *dk == DocumentKind::Tasks
                                    && !is_evicted_at(*s, doc_node, start_seq)
                            })
                            .map(|(_, doc_node, _, out, _, d, _)| {
                                (
                                    SelectedPlanSource::NodeOutput(doc_node.clone(), out.clone()),
                                    d.clone(),
                                )
                            })
                    } else {
                        None
                    }
                }
            }
        };
    let started_tasks_for_plan = |cutoff_seq: u64,
                                  plan_seq: u64,
                                  sel_digest: Option<&Digest>,
                                  sel_source: Option<&SelectedPlanSource>|
     -> BTreeSet<TaskId> {
        started_tasks_history
            .iter()
            .filter(|(seq, task_node, _)| {
                if *seq < invocation_start_seq
                    || *seq > cutoff_seq
                    || task_node.parent() != call_parent
                {
                    return false;
                }
                if let Some(sel_digest) = sel_digest {
                    if *seq < plan_seq {
                        return false;
                    }
                    let known_tasks_node = effective_workflow.is_some_and(|wf| {
                        wf.nodes
                            .get(&task_node.leaf())
                            .is_some_and(|n| matches!(n.kind, NodeKind::Tasks(_)))
                    });
                    if known_tasks_node {
                        match plan_binding_for_task_start(*seq, task_node) {
                            Some((started_src, started_digest)) => {
                                &started_digest == sel_digest
                                    && sel_source.is_none_or(|s| &started_src == s)
                            }
                            None => false,
                        }
                    } else {
                        true
                    }
                } else {
                    true
                }
            })
            .map(|(_, _, tid)| tid.clone())
            .collect()
    };
    let started_tasks: BTreeSet<TaskId> = started_tasks_for_plan(
        target_opened_seq,
        selected_plan_seq,
        latest_plan_digest.as_ref(),
        latest_plan_source.as_ref(),
    );

    let spec_binding_for_task_start =
        |start_seq: u64, task_node: &NodePath| -> Option<(SelectedPlanSource, Digest)> {
            let wf = effective_workflow?;
            let wf_node = wf.nodes.get(&task_node.leaf())?;
            let NodeKind::Tasks(t) = &wf_node.kind else {
                return None;
            };
            match t.spec.as_ref().map(|(_, r)| r) {
                Some(yunta_domain::workflow::ReadKind::Input { name, .. }) => active_call_entry
                    .and_then(|(_, _, _, docs)| docs.get(name.as_str()))
                    .filter(|d| d.doc_kind == DocumentKind::Spec)
                    .map(|d| {
                        (
                            SelectedPlanSource::CallInput(name.as_str().to_string()),
                            d.digest.clone(),
                        )
                    }),
                Some(yunta_domain::workflow::ReadKind::NodeOutput {
                    node: src_nid,
                    output: src_out,
                    ..
                }) => {
                    let full_src = match &call_parent {
                        Some(cp) => cp.join(src_nid),
                        None => NodePath::from_node(src_nid),
                    };
                    accepted_docs_history
                        .iter()
                        .rev()
                        .find(|(s, doc_node, _, out, dk, _, _)| {
                            *s >= invocation_start_seq
                                && *s <= start_seq
                                && doc_node == &full_src
                                && out == src_out
                                && *dk == DocumentKind::Spec
                                && !is_evicted_at(*s, doc_node, start_seq)
                        })
                        .map(|(_, doc_node, _, out, _, d, _)| {
                            (
                                SelectedPlanSource::NodeOutput(doc_node.clone(), out.clone()),
                                d.clone(),
                            )
                        })
                }
                None => accepted_docs_history
                    .iter()
                    .rev()
                    .find(|(s, doc_node, _, _, dk, _, _)| {
                        *s >= invocation_start_seq
                            && *s <= start_seq
                            && doc_node.parent() == call_parent
                            && *dk == DocumentKind::Spec
                            && !is_evicted_at(*s, doc_node, start_seq)
                    })
                    .map(|(_, doc_node, _, out, _, d, _)| {
                        (
                            SelectedPlanSource::NodeOutput(doc_node.clone(), out.clone()),
                            d.clone(),
                        )
                    })
                    .or_else(|| {
                        active_call_entry.and_then(|(_, _, _, docs)| {
                            docs.iter()
                                .find(|(_, d)| d.doc_kind == DocumentKind::Spec)
                                .map(|(in_name, d)| {
                                    (
                                        SelectedPlanSource::CallInput(in_name.clone()),
                                        d.digest.clone(),
                                    )
                                })
                        })
                    }),
                _ => None,
            }
        };
    let started_tasks_for_spec = |cutoff_seq: u64,
                                  spec_seq: u64,
                                  sel_digest: &Digest,
                                  sel_source: &SelectedPlanSource|
     -> BTreeSet<TaskId> {
        started_tasks_history
            .iter()
            .filter(|(seq, task_node, _)| {
                if *seq < spec_seq || *seq > cutoff_seq || task_node.parent() != call_parent {
                    return false;
                }
                let known_tasks_node = effective_workflow.is_some_and(|wf| {
                    wf.nodes
                        .get(&task_node.leaf())
                        .is_some_and(|n| matches!(n.kind, NodeKind::Tasks(_)))
                });
                if known_tasks_node {
                    match spec_binding_for_task_start(*seq, task_node) {
                        Some((started_src, started_digest)) => {
                            &started_digest == sel_digest && &started_src == sel_source
                        }
                        None => false,
                    }
                } else {
                    true
                }
            })
            .map(|(_, _, tid)| tid.clone())
            .collect()
    };

    let resolve_shown_slots_at = |cutoff_seq: u64| -> Vec<ShownSlotDocs> {
        let Some(g) = gate_node_def else {
            return Vec::new();
        };
        let mut slots = Vec::with_capacity(g.shows.len());
        let prior;
        let selection = if cutoff_seq == target_opened_seq {
            sources.as_ref()
        } else {
            let before = history.partition_point(|e| e.seq.get() < cutoff_seq);
            prior = effective_workflow.and_then(|wf| {
                crate::exec_loop::gate_outputs(blobs, wf, &node, history.get(..before)?, None)
                    .unwrap_or_else(|_| Some(Default::default()))
            });
            prior.as_ref()
        };
        for (index, read_spec) in g.shows.iter().enumerate() {
            let mut slot = ShownSlotDocs::default();
            if selection.is_some_and(|s| !s.includes(index)) {
                slots.push(slot);
                continue;
            }
            match &read_spec.kind {
                yunta_domain::workflow::ReadKind::NodeOutput {
                    node: src_nid,
                    output: src_out,
                    ..
                } => {
                    let full_src = match &call_parent {
                        Some(cp) => cp.join(src_nid),
                        None => NodePath::from_node(src_nid),
                    };
                    slot.shown_output = Some((full_src.clone(), src_out.clone()));
                    if let Some((doc_seq, _, _, _, doc_kind, digest, _)) = accepted_docs_history
                        .iter()
                        .rev()
                        .find(|(s, doc_node, _, doc_out, _, _, _)| {
                            *s >= invocation_start_seq
                                && *s <= cutoff_seq
                                && doc_node == &full_src
                                && doc_out == src_out
                                && visible(s, cutoff_seq)
                                && !is_evicted_at(*s, doc_node, cutoff_seq)
                        })
                    {
                        match doc_kind {
                            DocumentKind::Tasks => {
                                if let Ok(bytes) = blobs.get(digest) {
                                    if let Ok(doc) = serde_json::from_slice::<PlanDocument>(&bytes)
                                    {
                                        let src = SelectedPlanSource::NodeOutput(
                                            full_src.clone(),
                                            src_out.clone(),
                                        );
                                        let started = started_tasks_for_plan(
                                            cutoff_seq,
                                            *doc_seq,
                                            Some(digest),
                                            Some(&src),
                                        );
                                        let unstarted: BTreeSet<TaskId> = doc
                                            .steps
                                            .iter()
                                            .map(|t| t.id.clone())
                                            .filter(|id| !started.contains(id))
                                            .collect();
                                        slot.plan = Some(doc);
                                        slot.unstarted_tasks = Some(unstarted);
                                    }
                                }
                            }
                            DocumentKind::Spec => {
                                if let Ok(bytes) = blobs.get(digest) {
                                    if let Ok(spec) = serde_json::from_slice::<SpecDocument>(&bytes)
                                    {
                                        let src = SelectedPlanSource::NodeOutput(
                                            full_src.clone(),
                                            src_out.clone(),
                                        );
                                        let started = started_tasks_for_spec(
                                            cutoff_seq, *doc_seq, digest, &src,
                                        );
                                        let unstarted: BTreeSet<TaskId> = spec
                                            .tasks
                                            .keys()
                                            .filter(|id| !started.contains(*id))
                                            .cloned()
                                            .collect();
                                        for (tid, task_spec) in &spec.tasks {
                                            slot.add_proof(tid, task_spec);
                                        }
                                        slot.spec_writer_node = Some(full_src);
                                        slot.unstarted_tasks = Some(unstarted);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                yunta_domain::workflow::ReadKind::Input { name, .. } => {
                    if let Some(doc_ref) =
                        active_call_entry.and_then(|(_, _, _, docs)| docs.get(name.as_str()))
                    {
                        match doc_ref.doc_kind {
                            DocumentKind::Tasks => {
                                if let Ok(bytes) = blobs.get(&doc_ref.digest) {
                                    if let Ok(doc) = serde_json::from_slice::<PlanDocument>(&bytes)
                                    {
                                        let src = SelectedPlanSource::CallInput(
                                            name.as_str().to_string(),
                                        );
                                        let started = started_tasks_for_plan(
                                            cutoff_seq,
                                            invocation_start_seq,
                                            Some(&doc_ref.digest),
                                            Some(&src),
                                        );
                                        let unstarted: BTreeSet<TaskId> = doc
                                            .steps
                                            .iter()
                                            .map(|t| t.id.clone())
                                            .filter(|id| !started.contains(id))
                                            .collect();
                                        slot.plan = Some(doc);
                                        slot.unstarted_tasks = Some(unstarted);
                                    }
                                }
                            }
                            DocumentKind::Spec => {
                                if let Ok(bytes) = blobs.get(&doc_ref.digest) {
                                    if let Ok(spec) = serde_json::from_slice::<SpecDocument>(&bytes)
                                    {
                                        let src = SelectedPlanSource::CallInput(
                                            name.as_str().to_string(),
                                        );
                                        let started = started_tasks_for_spec(
                                            cutoff_seq,
                                            invocation_start_seq,
                                            &doc_ref.digest,
                                            &src,
                                        );
                                        let unstarted: BTreeSet<TaskId> = spec
                                            .tasks
                                            .keys()
                                            .filter(|id| !started.contains(*id))
                                            .cloned()
                                            .collect();
                                        for (tid, task_spec) in &spec.tasks {
                                            slot.add_proof(tid, task_spec);
                                        }
                                        slot.unstarted_tasks = Some(unstarted);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            slots.push(slot);
        }
        slots
    };
    let shown_slots = resolve_shown_slots_at(target_opened_seq);
    if sources.is_some() && matches!(kind, DecisionKind::Gate | DecisionKind::Reopen) {
        let multiple_plans = shown_slots.iter().filter(|s| s.plan.is_some()).count() > 1;
        let multiple_specs = shown_slots.iter().filter(|s| !s.checks.is_empty()).count() > 1;
        for (index, slot) in shown_slots.iter().enumerate() {
            slot.append_proposals(
                index + 1,
                multiple_plans,
                multiple_specs,
                &mut base_criteria,
            );
        }
    }

    let plan: Option<PlanDocument> = latest_plan_digest.as_ref().and_then(|d| {
        blobs
            .get(d)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    });
    let prev_plan: Option<PlanDocument> = prev_round_plan_digest.as_ref().and_then(|d| {
        blobs
            .get(d)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    });

    let mut proof_files: BTreeMap<String, String> = BTreeMap::new();
    let mut task_proof_files: BTreeMap<(TaskId, String), String> = BTreeMap::new();
    let mut unstarted_spec_tasks: Option<BTreeSet<TaskId>> = None;
    if let Some(spec_digest) = &latest_spec_digest {
        if let Ok(bytes) = blobs.get(spec_digest) {
            if let Ok(spec) = serde_json::from_slice::<SpecDocument>(&bytes) {
                let started_for_spec = latest_spec_source
                    .as_ref()
                    .map(|src| {
                        started_tasks_for_spec(target_opened_seq, latest_spec_seq, spec_digest, src)
                    })
                    .unwrap_or_default();
                unstarted_spec_tasks = Some(
                    spec.tasks
                        .keys()
                        .filter(|id| !started_for_spec.contains(*id))
                        .cloned()
                        .collect(),
                );
                for (tid, task_spec) in &spec.tasks {
                    for file in &task_spec.files {
                        proof_files.insert(file.path.clone(), file.content.clone());
                        task_proof_files
                            .insert((tid.clone(), file.path.clone()), file.content.clone());
                    }
                }
            }
        }
    }

    let diff_files = decision_diff_files(decision_id, events, blobs);

    let recommendation_doc: Option<RecommendationDocument> = latest_recommendation_digest
        .as_ref()
        .and_then(|d| blobs.get(d).ok())
        .and_then(|b| serde_json::from_slice(&b).ok());
    let gate_rec = GateId::parse(node.leaf().as_str())
        .ok()
        .and_then(|gid| recommendation_doc.as_ref().and_then(|r| r.gates.get(&gid)));
    let rec_by = effective_workflow
        .and_then(|w| w.nodes.get(&node.leaf()))
        .and_then(|n| match &n.kind {
            NodeKind::Gate(g) => g.recommended_by.as_ref().map(|(_, id)| id.to_string()),
            _ => None,
        })
        .unwrap_or_else(|| "recommender".to_string());
    let recommendation = gate_rec.map(|r| RecommendationView {
        by: rec_by,
        option: r.option.clone(),
        reason: r.why.clone(),
    });

    let unstarted_tasks: BTreeSet<TaskId> = plan
        .as_ref()
        .map(|p| {
            p.steps
                .iter()
                .map(|t| t.id.clone())
                .filter(|id| !started_tasks.contains(id))
                .collect()
        })
        .unwrap_or_default();

    let raw_notes = decision_notes.on(decision_id).cloned().unwrap_or_default();

    let next_steps = workflow
        .filter(|_| matches!(kind, DecisionKind::Gate | DecisionKind::Reopen))
        .and_then(|workflow| NextSteps::at(decision_id, workflow, events, blobs));
    let gate_shows_findings = gate_node_def.is_some_and(|g| {
        g.shows
            .iter()
            .any(|r| matches!(r.kind, yunta_domain::workflow::ReadKind::Findings))
    });
    let open_finding_counts: BTreeMap<String, usize> = if gate_shows_findings {
        let mut counts = BTreeMap::new();
        for f in &findings.0 {
            if !f.settled {
                let sev = match f.severity {
                    yunta_domain::document::FindingSeverity::Blocking => "blocking",
                    yunta_domain::document::FindingSeverity::Major => "major",
                    yunta_domain::document::FindingSeverity::Minor => "minor",
                    yunta_domain::document::FindingSeverity::Note => "note",
                };
                *counts.entry(sev.to_string()).or_insert(0) += 1;
            }
        }
        counts
    } else {
        BTreeMap::new()
    };

    let call_has_session = |target_call: &NodePath| -> bool {
        let mut stack = vec![target_call.clone()];
        let mut visited = BTreeSet::new();
        while let Some(cp) = stack.pop() {
            if !visited.insert(cp.clone()) {
                continue;
            }
            let Some((_, _, wf_digest, _)) = call_entries
                .iter()
                .rev()
                .find(|(seq, cn, _, _)| *seq <= target_opened_seq && cn == &cp)
            else {
                // Unentered call: assume it may host sessions rather than hiding routing prematurely.
                return true;
            };
            let Some(sub_wf) = blobs
                .get(wf_digest)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .and_then(|src| yunta_domain::workflow::parse_workflow(&src).ok())
            else {
                return false;
            };
            for (nid, n) in &sub_wf.nodes {
                match n.kind {
                    NodeKind::Agent(_) | NodeKind::Tasks(_) => return true,
                    NodeKind::Call(_) => stack.push(cp.join(nid)),
                    _ => {}
                }
            }
        }
        false
    };

    let mut spoken_of: Vec<(
        yunta_domain::document::Part,
        Option<yunta_domain::document::Passage>,
    )> = raw_notes
        .keys()
        .map(|k| (k.part.clone(), k.passage))
        .collect();
    for about in draft.parts() {
        if !spoken_of.contains(&about) {
            spoken_of.push(about);
        }
    }
    // What a person says of the whole decision comes first, as the agent reads it.
    spoken_of.sort_by_key(|(part, _)| *part != yunta_domain::document::Part::Decision);

    let mut menu_entries = Vec::new();
    for opt in &raw_menu {
        let sent_back = decision_notes.sent_back(decision_id, &opt.id);
        let routing: Vec<_> = if let Some(wf) = effective_workflow {
            spoken_of
                .iter()
                // The text of an answer that sends no work back stays with the answer.
                .filter(|(part, _)| {
                    sent_back.is_some() || *part != yunta_domain::document::Part::Decision
                })
                .map(|(part, passage)| {
                    let (route_plan, route_spec_writer, route_unstarted) = match part {
                        yunta_domain::document::Part::QualifiedShown { index, .. }
                            if !shown_slots.is_empty() =>
                        {
                            if let Some(slot) = usize::try_from(*index)
                                .ok()
                                .and_then(|n| n.checked_sub(1))
                                .and_then(|i| shown_slots.get(i))
                            {
                                // Preserve `slot.spec_writer_node` as-is (including `None` for
                                // forwarded call-input slots) so an input spec never steals an
                                // unrelated local spec writer node.
                                (
                                    slot.plan.as_ref(),
                                    slot.spec_writer_node.as_ref(),
                                    slot.unstarted_tasks.as_ref().unwrap_or(&unstarted_tasks),
                                )
                            } else {
                                (plan.as_ref(), spec_writer_node.as_ref(), &unstarted_tasks)
                            }
                        }
                        yunta_domain::document::Part::ProofFile { .. } => (
                            plan.as_ref(),
                            spec_writer_node.as_ref(),
                            unstarted_spec_tasks.as_ref().unwrap_or(&unstarted_tasks),
                        ),
                        _ => (plan.as_ref(), spec_writer_node.as_ref(), &unstarted_tasks),
                    };
                    let mut dest = route_note_for_option(
                        part,
                        *passage,
                        sent_back,
                        wf,
                        route_plan,
                        route_spec_writer,
                        route_unstarted,
                    );
                    if dest.target_kind == "node" {
                        if let Some(ref target_str) = dest.target_name {
                            if let Ok(target_path) = NodePath::parse(target_str) {
                                if wf
                                    .nodes
                                    .get(&target_path.leaf())
                                    .is_some_and(|n| matches!(n.kind, NodeKind::Call(_)))
                                {
                                    // Mirror `prompt.rs`'s exact decision-time export producer
                                    // tracing so notes targeting external/unresolved call exports
                                    // report `no_session` (`ReachedNoSession`) rather than falsely
                                    // advertising delivery to unrelated sessions inside the call.
                                    let note_export: Option<(&NodePath, &yunta_domain::id::OutputName)> =
                                        match part {
                                            yunta_domain::document::Part::QualifiedShown {
                                                index,
                                                ..
                                            }
                                            | yunta_domain::document::Part::Shown { index } => {
                                                usize::try_from(*index)
                                                    .ok()
                                                    .and_then(|n| n.checked_sub(1))
                                                    .and_then(|i| shown_slots.get(i))
                                                    .and_then(|s| s.shown_output.as_ref())
                                                    .map(|(n, o)| (n, o))
                                            }
                                            yunta_domain::document::Part::ProofFile { .. } => {
                                                match latest_spec_source.as_ref() {
                                                    Some(SelectedPlanSource::NodeOutput(n, o)) => {
                                                        Some((n, o))
                                                    }
                                                    _ => None,
                                                }
                                            }
                                            p if crate::notes::is_plan_part(p) => {
                                                match latest_plan_source.as_ref() {
                                                    Some(SelectedPlanSource::NodeOutput(n, o)) => {
                                                        Some((n, o))
                                                    }
                                                    _ => None,
                                                }
                                            }
                                            _ => None,
                                        };
                                    let unreachable = match note_export {
                                        Some((src_node, src_out)) if src_node == &target_path => {
                                            matches!(
                                                crate::notes::trace_exported_output_producer(
                                                    blobs,
                                                    events,
                                                    target_opened_seq,
                                                    &target_path,
                                                    src_out,
                                                ),
                                                crate::notes::ExportProducerTrace::ExternalOrUnresolved
                                            )
                                        }
                                        _ => !call_has_session(&target_path),
                                    };
                                    if unreachable {
                                        dest.target_kind = "no_session".to_string();
                                        dest.target_name = None;
                                    }
                                }
                            }
                        }
                    }
                    dest
                })
                .collect()
        } else {
            Vec::new()
        };

        let next_round = opt.to.as_ref().map(|target| {
            route_rounds_by_node
                .get(target)
                .copied()
                .unwrap_or(0)
                .saturating_add(1)
        });
        let max_rounds = gate_node_def.and_then(|g| {
            g.options
                .iter()
                .find(|go| go.id == opt.id)
                .and_then(|go| go.max)
        });
        // A recovery option acts on the failed visit before any downstream dependency can run.
        let recovery = kind == DecisionKind::Failure;
        let next_nodes = match (kind, opt.id.as_str()) {
            (DecisionKind::Gate | DecisionKind::PullRequest | DecisionKind::Reopen, _) => {
                next_steps
                    .as_ref()
                    .map_or_else(Vec::new, |steps| steps.after(&opt.id))
            }
            (DecisionKind::Failure | DecisionKind::Cap, "stop" | "treat_done") => Vec::new(),
            // It is about a step of the plan, and the step that builds the plan goes on anyhow.
            (DecisionKind::StartStep | DecisionKind::StepDone, _) => Vec::new(),
            // The option names the step it sends the work to.
            _ if opt.to.is_some() => Vec::new(),
            // The end of the run is no step.
            _ if node == NodePath::delivery() => Vec::new(),
            // The step that waits for the answer goes on with it.
            _ => vec![node.clone()],
        };
        // A step may build another plan than the one the gate shows, or write its own.
        let builds_the_plan = next_nodes.iter().any(|next| {
            let builds = plan_binding_for_task_start(target_opened_seq, next);
            kind == DecisionKind::Gate
                && next.parent() == call_parent
                && builds.is_some_and(|(source, plan)| {
                    latest_plan_source.as_ref() == Some(&source)
                        && latest_plan_digest.as_ref() == Some(&plan)
                })
        });
        let settles_findings = if !recovery && opt.to.is_none() {
            open_finding_counts.clone()
        } else {
            BTreeMap::new()
        };

        // The grant a cap decision proposes is read from the failure that opened it, the same
        // way `decision.resolve` reads it when no amount is given.
        let grant = (opt.id.as_str() == "grant")
            .then(|| caps.get(&node))
            .flatten()
            .map(|stop| GrantProposal::for_cap(stop, &node));
        let label = grant.as_ref().map(|grant| grant.label(prices));
        let label = option_name(kind, label.as_deref().unwrap_or(&opt.label));
        menu_entries.push(DecisionMenuEntry {
            option: opt.id.clone(),
            offered: opt.offered,
            not_offered_reason: opt.withheld_reason.clone(),
            to_node: opt.to.clone(),
            next_round,
            max_rounds,
            next_nodes,
            next_task_count: plan
                .as_ref()
                .filter(|_| builds_the_plan)
                .map(|p| p.steps.len()),
            settles_findings,
            note_routing: routing,
            recommended: gate_rec.is_some_and(|r| r.option == opt.id),
            label,
            grant: grant
                .as_ref()
                .map(|grant| GrantProposalView::of(grant, None, None)),
            leaves_undone: of_a_step
                .as_ref()
                .filter(|_| opt.id.as_str() == LEAVE_OUT)
                .map(|asks| asks.without_it.clone()),
        });
    }

    let chosen_entry = resolved_option
        .as_ref()
        .and_then(|opt| menu_entries.iter().find(|e| &e.option == opt));

    let notes: Vec<NoteView> = raw_notes
        .iter()
        .enumerate()
        .map(|(idx, (k, digest))| {
            let text = blobs
                .get(digest)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .unwrap_or_default();
            let (part_plan, part_proofs, part_task_proofs) = resolve_part_docs(
                &k.part,
                plan.as_ref(),
                &proof_files,
                &task_proof_files,
                &shown_slots,
            );
            let quoted_lines = crate::notes::extract_passage_with_task_proofs(
                &k.part,
                k.passage,
                part_plan,
                part_proofs,
                Some(part_task_proofs),
                &diff_files,
            )
            .unwrap_or_default();
            let answers = note_answers.get(k).cloned().unwrap_or_default();
            let dest = chosen_entry.and_then(|e| {
                e.note_routing
                    .iter()
                    .find(|r| r.part == k.part && r.passage == k.passage)
            });
            let state = derive_note_state(dest, &answers, run_finished);
            NoteView {
                index: idx + 1,
                author: k.author.clone(),
                mine: false,
                part: k.part.clone(),
                passage: k.passage,
                quoted_lines,
                text,
                state,
                answers,
                passage_status: None,
            }
        })
        .collect();

    let previous_round =
        prev_same_node_decision.map(|(prev_id, prev_opened_seq, opt_taken, ans_text)| {
            // Reconstruct historical plan, proof files, and diff snapshot as of `prev_opened_seq`
            // so routing back to a child planner/spec-writer preserves the previous round's
            // exact quoted passages even after the next visit evicts prior call exports.
            let is_evicted_at_prev = |seq: u64, doc_node: &NodePath| -> bool {
                call_entries.iter().any(|(reenter_seq, call_node, _, _)| {
                    seq < *reenter_seq
                        && *reenter_seq <= prev_opened_seq
                        && (doc_node == call_node || doc_node.strip_prefix(call_node).is_some())
                })
            };
            let mut prev_hist_plan_digest: Option<Digest> = None;
            let mut prev_hist_explicit_plan: Option<Digest> = None;
            let mut prev_hist_spec_digest: Option<Digest> = None;
            let mut prev_hist_explicit_spec: Option<Digest> = None;
            for (seq, doc_node, _, doc_out, doc_kind, digest, _) in &accepted_docs_history {
                if *seq < invocation_start_seq || *seq > prev_opened_seq {
                    continue;
                }
                if doc_node.parent() != call_parent || is_evicted_at_prev(*seq, doc_node) {
                    continue;
                }
                let is_explicit = shown_node_outputs.contains(&(doc_node.clone(), doc_out.clone()));
                match doc_kind {
                    DocumentKind::Tasks => {
                        prev_hist_plan_digest = Some(digest.clone());
                        if is_explicit {
                            prev_hist_explicit_plan = Some(digest.clone());
                        }
                    }
                    DocumentKind::Spec => {
                        prev_hist_spec_digest = Some(digest.clone());
                        if is_explicit {
                            prev_hist_explicit_spec = Some(digest.clone());
                        }
                    }
                    _ => {}
                }
            }
            if let Some((_, _, _, input_docs)) = active_call_entry {
                for in_name in &shown_input_names {
                    if let Some(doc_ref) = input_docs.get(in_name) {
                        match doc_ref.doc_kind {
                            DocumentKind::Tasks if prev_hist_explicit_plan.is_none() => {
                                prev_hist_explicit_plan = Some(doc_ref.digest.clone());
                            }
                            DocumentKind::Spec if prev_hist_explicit_spec.is_none() => {
                                prev_hist_explicit_spec = Some(doc_ref.digest.clone());
                            }
                            _ => {}
                        }
                    }
                }
                if prev_hist_explicit_plan.is_none() && prev_hist_plan_digest.is_none() {
                    prev_hist_plan_digest = input_docs
                        .values()
                        .find(|d| d.doc_kind == DocumentKind::Tasks)
                        .map(|d| d.digest.clone());
                }
                if prev_hist_explicit_spec.is_none() && prev_hist_spec_digest.is_none() {
                    prev_hist_spec_digest = input_docs
                        .values()
                        .find(|d| d.doc_kind == DocumentKind::Spec)
                        .map(|d| d.digest.clone());
                }
            }
            let effective_prev_plan_digest = prev_hist_explicit_plan
                .or(prev_hist_plan_digest)
                .or_else(|| prev_round_plan_digest.clone());
            let effective_prev_plan: Option<PlanDocument> = effective_prev_plan_digest
                .as_ref()
                .and_then(|d| {
                    blobs
                        .get(d)
                        .ok()
                        .and_then(|b| serde_json::from_slice(&b).ok())
                })
                .or_else(|| prev_plan.clone());
            let effective_prev_spec_digest = prev_hist_explicit_spec.or(prev_hist_spec_digest);
            let mut prev_proof_files: BTreeMap<String, String> = BTreeMap::new();
            let mut prev_task_proof_files: BTreeMap<(TaskId, String), String> = BTreeMap::new();
            if let Some(sd) = &effective_prev_spec_digest {
                if let Ok(bytes) = blobs.get(sd) {
                    if let Ok(spec) = serde_json::from_slice::<SpecDocument>(&bytes) {
                        for (tid, task_spec) in &spec.tasks {
                            for f in &task_spec.files {
                                prev_proof_files.insert(f.path.clone(), f.content.clone());
                                prev_task_proof_files
                                    .insert((tid.clone(), f.path.clone()), f.content.clone());
                            }
                        }
                    }
                }
            }
            let prev_shown_slots = resolve_shown_slots_at(prev_opened_seq);
            let prev_diff_files = decision_diff_files(&prev_id, events, blobs);
            let prev_raw = decision_notes.on(&prev_id).cloned().unwrap_or_default();
            let text_is_a_note = prev_raw
                .keys()
                .any(|k| k.part == yunta_domain::document::Part::Decision);
            let prev_notes: Vec<NoteView> = prev_raw
                .iter()
                .enumerate()
                .map(|(idx, (k, digest))| {
                    let text = blobs
                        .get(digest)
                        .ok()
                        .and_then(|b| String::from_utf8(b).ok())
                        .unwrap_or_default();
                    let (old_plan, old_proofs, old_task_proofs) = resolve_part_docs(
                        &k.part,
                        effective_prev_plan.as_ref(),
                        &prev_proof_files,
                        &prev_task_proof_files,
                        &prev_shown_slots,
                    );
                    let old_lines = crate::notes::extract_passage_with_task_proofs(
                        &k.part,
                        k.passage,
                        old_plan,
                        old_proofs,
                        Some(old_task_proofs),
                        &prev_diff_files,
                    )
                    .unwrap_or_default();
                    let (new_plan, new_proofs, new_task_proofs) = resolve_part_docs(
                        &k.part,
                        plan.as_ref(),
                        &proof_files,
                        &task_proof_files,
                        &shown_slots,
                    );
                    let part_res = crate::notes::part_lines_with_task_proofs(
                        &k.part,
                        new_plan,
                        new_proofs,
                        Some(new_task_proofs),
                        &diff_files,
                    );
                    let new_part_lines = part_res.ok();
                    let pstatus = Some(compare_passage_across_rounds(
                        &old_lines,
                        new_part_lines.as_deref(),
                    ));
                    let answers = note_answers.get(k).cloned().unwrap_or_default();
                    NoteView {
                        index: idx + 1,
                        author: k.author.clone(),
                        mine: false,
                        part: k.part.clone(),
                        passage: k.passage,
                        quoted_lines: old_lines,
                        text,
                        state: derive_note_state(None, &answers, run_finished),
                        answers,
                        passage_status: pstatus,
                    }
                })
                .collect();
            RoundComparisonView {
                option_taken: opt_taken,
                answer_text: ans_text.filter(|_| !text_is_a_note),
                notes: prev_notes,
                part_changes: match (&effective_prev_plan, &plan) {
                    (Some(before), Some(after)) => {
                        let changed = after.changed_steps(before);
                        let mut diffs: BTreeMap<_, _> = before
                            .steps
                            .iter()
                            .map(|t| (format!("step:{}", t.id), PartDiffState::Gone))
                            .collect();
                        for t in &after.steps {
                            let key = format!("step:{}", t.id);
                            let diff = if !diffs.contains_key(&key) {
                                PartDiffState::New
                            } else if changed.contains(&t.id) {
                                PartDiffState::Changed
                            } else {
                                PartDiffState::Stands
                            };
                            diffs.insert(key, diff);
                        }
                        diffs
                    }
                    _ => BTreeMap::new(),
                },
            }
        });

    let questions: Option<QuestionsDocument> = if kind == DecisionKind::Questions {
        load_questions_document_for_decision(blobs, events, decision_id)
    } else {
        None
    };

    let red_checks = (kind == DecisionKind::Failure)
        .then(|| red_checks(events, &node, target_opened_seq))
        .flatten();

    let mut question = if let Some(request) = request_question {
        request
    } else if let Some(qdoc) = &questions {
        if qdoc.questions.len() == 1 {
            qdoc.questions
                .first()
                .map(|q| q.text.clone())
                .unwrap_or_else(|| format!("Questions on {node}"))
        } else {
            let asked = counted(qdoc.questions.len(), "question", "questions");
            format!("{asked} on {node}")
        }
    } else if let Some(asks) = &of_a_step {
        asks.asks.clone()
    } else if kind == DecisionKind::Failure {
        failure_asks(
            &red_checks.map_or_else(|| yunta_domain::outline::step_name(&node), checks_label),
        )
    } else {
        yunta_domain::outline::gate_question(gate_node_def, &node, plan.is_some())
    };

    let shows_changes = gate_node_def.is_some_and(yunta_domain::outline::shows_changes);
    let before = events.partition_point(|event| event.seq.get() < target_opened_seq);
    let before = events.get(..before).filter(|_| shows_changes);
    let left_out =
        before.and_then(|before| steps_left_out(before, &|digest| blobs.get(digest).ok()));

    if !diff_files.is_empty() {
        if let Some(includes) = yunta_domain::event::included_change(events) {
            question.push_str(&format!(" {includes}."));
        }
    }
    Ok((
        DecisionView {
            id: decision_id.clone(),
            run: run_id.clone(),
            revision: events.last().map_or(0, |event| event.seq.get()),
            kind,
            node: node.clone(),
            open,
            may_not_fit: None,
            question,
            detail: of_a_step.and_then(|asks| asks.detail).or(left_out),
            menu: menu_entries,
            recommendation,
            plan,
            card: None,
            approval: None,
            questions,
            document_deliverers,
            base_criteria,
            proof_files,
            diff_files,
            findings: findings.listed(),
            notes,
            opened_places: Vec::new(),
            previous_round,
            resolved_option,
            resolved_text,
            operation_inputs: BTreeMap::new(),
            about_the_checks: red_checks.is_some(),
            launch_issues,
            config_drift: None,
            stopped_on: None,
        },
        DecisionSlotContext {
            plan: latest_plan_digest,
            shown_slots,
            default_task_proof_files: task_proof_files,
        },
    ))
}

/// What the run asks about one step of a plan, in the words of that plan. `None` for a decision
/// about anything else.
fn step_question<B: BlobStore>(
    blobs: &B,
    events: &[Event],
    decision: &DecisionId,
    kind: DecisionKind,
) -> Option<StepQuestion> {
    let step = events.iter().find_map(|event| match &event.body {
        EventBody::DecisionOpened {
            decision: opened,
            about,
            ..
        } if opened == decision => about.as_ref(),
        _ => None,
    })?;
    let plan = plan_accepted_at(events, step.plan, blobs)?;
    let work = PlanWork::logged(&plan, &step.node, step.plan, events);
    StepQuestion::of(&work, &step.task, kind)
}

/// Loads the [`QuestionsDocument`] associated with `decision_id`, preferring the document
/// submitted by the same parked session, then the same node, then the latest accepted questions
/// document prior to opening the decision.
pub(crate) fn load_questions_document_for_decision<B: BlobStore>(
    blobs: &B,
    events: &[Event],
    decision_id: &DecisionId,
) -> Option<QuestionsDocument> {
    let mut by_session: BTreeMap<SessionId, Digest> = BTreeMap::new();
    let mut by_node: BTreeMap<NodePath, Digest> = BTreeMap::new();
    let mut latest: Option<Digest> = None;
    let mut target: Option<Digest> = None;

    for ev in events {
        match &ev.body {
            EventBody::DocumentAccepted {
                node,
                doc_kind: DocumentKind::Questions,
                digest,
                session,
                ..
            } => {
                if let Some(sess) = session {
                    by_session.insert(sess.clone(), digest.clone());
                }
                by_node.insert(node.clone(), digest.clone());
                latest = Some(digest.clone());
            }
            EventBody::DecisionOpened {
                decision,
                decision_kind: DecisionKind::Questions,
                node,
                parked_session,
                ..
            } if decision == decision_id => {
                target = parked_session
                    .as_ref()
                    .and_then(|s| by_session.get(s).cloned())
                    .or_else(|| by_node.get(node).cloned())
                    .or_else(|| latest.clone());
                break;
            }
            _ => {}
        }
    }

    let digest = target.or(latest)?;
    let bytes = blobs.get(&digest).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// What a gate stored when it opened: the diff between the run's base and `commit`, its head then.
pub(crate) struct GateDiff<'a> {
    decision: &'a DecisionId,
    pub(crate) commit: Option<&'a str>,
    pub(crate) diff: &'a Digest,
}

pub(crate) fn gate_diffs(events: &[Event]) -> Vec<GateDiff<'_>> {
    let mut opening: BTreeMap<&NodePath, &Digest> = BTreeMap::new();
    let mut stored = Vec::new();
    for ev in events {
        match &ev.body {
            EventBody::CallEntered { node, .. } => {
                opening.retain(|path, _| *path != node && path.strip_prefix(node).is_none());
            }
            EventBody::NodeStarted {
                node,
                run_changed_digest,
                ..
            } => {
                opening.remove(node);
                if let Some(diff) = run_changed_digest {
                    opening.insert(node, diff);
                }
            }
            EventBody::DecisionOpened {
                decision,
                node,
                commit,
                ..
            } => {
                if let Some(diff) = opening.get(node) {
                    stored.push(GateDiff {
                        decision,
                        commit: commit.as_deref(),
                        diff,
                    });
                }
            }
            _ => {}
        }
    }
    stored
}

pub fn decision_diff_files<B: BlobStore>(
    decision_id: &DecisionId,
    events: &[Event],
    blobs: &B,
) -> BTreeMap<String, Vec<(usize, String)>> {
    gate_diffs(events)
        .iter()
        .find(|gate| gate.decision == decision_id)
        .and_then(|gate| blobs.get(gate.diff).ok())
        .map(|unified| parse_unified_diff_lines(&String::from_utf8_lossy(&unified)))
        .unwrap_or_default()
}

/// Verifies a run's receipt digest, recomputed `log_digest` through `receipt.through`,
/// cited object digests in [`BlobStore`], and delivery judgment verdicts.
pub fn verify_run_receipt<B: BlobStore>(
    run_id: &RunId,
    events: &[Event],
    blobs: &B,
) -> VerifyReport {
    let mut finished_info: Option<(u64, RunOutcome, Digest)> = None;
    for ev in events {
        if let EventBody::RunFinished { outcome, receipt } = &ev.body {
            finished_info = Some((ev.seq.get(), *outcome, receipt.clone()));
        }
    }
    let Some((finished_seq, outcome, digest)) = finished_info else {
        return VerifyReport {
            run_id: run_id.clone(),
            ok: false,
            receipt_digest: None,
            reasons: vec!["run has not produced a receipt yet".to_string()],
            receipt: None,
        };
    };

    let Ok(bytes) = blobs.get(&digest) else {
        return VerifyReport {
            run_id: run_id.clone(),
            ok: false,
            receipt_digest: Some(digest),
            reasons: vec!["receipt blob is missing or failed SHA-256 verification".to_string()],
            receipt: None,
        };
    };
    let Ok(receipt) = serde_json::from_slice::<Receipt>(&bytes) else {
        return VerifyReport {
            run_id: run_id.clone(),
            ok: false,
            receipt_digest: Some(digest),
            reasons: vec!["receipt JSON failed schema deserialization".to_string()],
            receipt: None,
        };
    };

    let mut reasons = Vec::new();
    if receipt.run != *run_id {
        reasons.push("receipt run id does not match queried run".to_string());
    }
    if receipt.through.get() >= finished_seq {
        reasons.push(format!(
            "receipt `through` seq ({}) must precede `run_finished` seq ({finished_seq})",
            receipt.through.get()
        ));
    }

    // Recompute canonical SHA-256 over events `1..=receipt.through` and verify exact match.
    let prefix: Vec<&Event> = events
        .iter()
        .filter(|e| e.seq.get() <= receipt.through.get())
        .collect();
    if prefix.is_empty() {
        reasons.push("receipt covers zero events".to_string());
    } else {
        let observed = prefix.iter().copied().fold(RunState::default(), fold);
        if receipt.target != observed.run_target() {
            reasons.push("receipt target differs from the run history".to_string());
        }
        let log_json = serde_json::to_vec(&prefix).unwrap_or_default();
        let expected_digest = format!("sha256:{}", sha256_hex(&log_json));
        if receipt.log_digest.as_str() != expected_digest {
            reasons.push(format!(
                "receipt `log_digest` mismatch: recorded `{}`, recomputed `{expected_digest}`",
                receipt.log_digest
            ));
        }
    }

    // Verify every cited object digest exists in BlobStore and matches its SHA-256 hash.
    let cited_set: BTreeSet<&Digest> = receipt.cited_objects.iter().collect();
    for cited in &receipt.cited_objects {
        if let Err(err) = blobs.get(cited) {
            reasons.push(format!("cited object `{cited}` failed verification: {err}"));
        }
    }
    for ev in &prefix {
        if let EventBody::CallEntered {
            workflow_digest,
            prompt_files,
            ..
        } = &ev.body
        {
            if !cited_set.contains(workflow_digest) {
                reasons.push(format!(
                    "call workflow `{workflow_digest}` is missing from receipt `cited_objects`"
                ));
            }
            for (path, digest) in prompt_files {
                if !cited_set.contains(digest) {
                    reasons.push(format!(
                        "call prompt `{path}` (`{digest}`) is missing from receipt `cited_objects`"
                    ));
                }
            }
        }
    }

    // Verify the latest delivery judgment recorded for `delivered_commit` passed on delivery.
    if outcome == RunOutcome::Delivered {
        match &receipt.delivered_commit {
            None => {
                reasons.push("delivered run receipt is missing `delivered_commit`".to_string());
            }
            Some(delivered) => {
                let latest_delivery = prefix.iter().rev().find_map(|ev| match &ev.body {
                    EventBody::DeliveryJudged {
                        commit,
                        delivery_point,
                        results,
                        includes_enclosing_invariants,
                        ..
                    } if commit == delivered
                        && (!delivery_point.contains('/') || *includes_enclosing_invariants) =>
                    {
                        Some(results)
                    }
                    _ => None,
                });
                if let Some(results) = latest_delivery {
                    for r in results {
                        if !r.verdict.passed() {
                            reasons.push(format!(
                                "delivery judgment `{}` for commit `{delivered}` was not green",
                                r.name
                            ));
                        }
                        if let Some(out_digest) = &r.output {
                            if let Err(err) = blobs.get(out_digest) {
                                reasons.push(format!(
                                    "delivery evidence blob `{out_digest}` failed verification: {err}"
                                ));
                            }
                        }
                    }
                } else {
                    let base_sha = prefix.iter().find_map(|e| match &e.body {
                        EventBody::RunCreated { base_sha, .. } => Some(base_sha.as_str()),
                        _ => None,
                    });
                    if base_sha.is_some_and(|b| b != delivered.as_str()) {
                        reasons.push(format!(
                            "delivered commit `{delivered}` lacks a `delivery_judged` event"
                        ));
                    }
                }
            }
        }
    }

    VerifyReport {
        run_id: run_id.clone(),
        ok: reasons.is_empty(),
        receipt_digest: Some(digest),
        reasons,
        receipt: Some(receipt),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::document::{FindingLocation, TaskCriterion};
    use yunta_domain::event::{Actor, DecisionOption};
    use yunta_domain::id::{OptionId, OutputName, Seq, Timestamp};
    use yunta_domain::plan::card::PlanStepState;
    use yunta_domain::workflow::parse_workflow;
    use yunta_protocol::error::ErrorCode;
    use yunta_store::blobs::LocalBlobStore;
    use yunta_testkit::plans;

    /// Two agent profiles on the same model keep their own icons. A rebind changes only sessions that
    /// open after it, and an old session with only a provider has no agent profile icon.
    ///
    /// Reached by: `crates/domain/src/fold.rs`, `crates/engine/src/model_views.rs`, `crates/protocol/src/views.rs`
    #[test]
    fn a_session_keeps_its_agent_profiles_icon_as_it_opens() {
        use serde_json::json;
        use yunta_domain::config::AgentProfileIcon::{Fox, Helmet, Owl};

        let bind = |agent_profile: &str, icon: &str| {
            json!({
                "kind": "agent_profile_rebound", "agent_profile": agent_profile,
                "config": { "provider": "claude", "icon": icon, "personality": "Private style." }
            })
        };
        let opens = |id, agent_profile: Option<&str>| {
            json!({
                "kind": "session_opened", "session": SessionId::from_parts(1, id),
                "node": "build", "visit": 1, "provider": "claude", "model": "opus",
                "agent_profile_name": agent_profile, "review_role": "builder",
                "launch": yunta_domain::launch::SessionLaunch::example()
            })
        };
        let events = log_of(vec![
            bind("builder", "helmet"),
            bind("claude", "owl"),
            opens(1, Some("builder")),
            opens(2, Some("claude")),
            bind("builder", "fox"),
            opens(3, Some("builder")),
            opens(4, None),
            opens(5, Some("other")),
        ]);
        let run = project_run_view(&RunId::example(), &events, None, None, &|_| None);
        let identities = run
            .sessions
            .iter()
            .map(|it| (it.agent_profile.as_str(), it.icon));
        assert_eq!(
            identities.collect::<Vec<_>>(),
            [
                ("builder", Some(Helmet)),
                ("claude", Some(Owl)),
                ("builder", Some(Fox)),
                ("claude", None),
                ("other", None),
            ]
        );
        let view = serde_json::to_value(&run).unwrap();
        let sessions = &view["sessions"];
        assert_eq!(sessions[0]["icon"], "helmet");
        assert!(sessions[3].get("icon").is_none());
        assert!(!view.to_string().contains("Private style."));
    }

    /// A read of a run has each visit that failed, and its command's status without what it
    /// printed. The limit of visits that the run reaches next is no failure of the step it did not
    /// start.
    ///
    /// Reached by: `crates/domain/src/visits.rs`
    #[test]
    fn a_run_has_each_visit_that_failed_without_what_its_command_printed() {
        let printed = Digest::of_bytes(b"private test detail");
        let fails = |visit: u32| {
            serde_json::json!({
                "kind": "node_failed", "node": "check", "visit": visit,
                "failure": { "kind": "command", "exit_code": 7, "output": printed },
            })
        };
        let at_the_limit = serde_json::json!({
            "kind": "node_failed", "node": "check", "visit": 2,
            "failure": { "kind": "cap", "cap": "visits", "used": 2, "allowed": 2 },
        });
        let enters = |visit| enters("check", visit);
        let events = log_of(vec![enters(1), fails(1), enters(2), fails(2), at_the_limit]);
        let run = project_run_view(&RunId::example(), &events, None, None, &|_| None);
        let read = serde_json::to_value(&run).unwrap();
        let twice = serde_json::json!({
            "total": 2, "title": "Visited 2 times",
            "parts": [{ "mark": "failed", "count": 2, "said": "failed both times" }],
        });
        assert_eq!(
            read["failures"],
            serde_json::json!([
                { "node": "check", "visit": 1, "at": 0, "kind": "command", "exit_code": 7 },
                { "node": "check", "visit": 2, "at": 0, "kind": "command", "exit_code": 7,
                  "sign": twice },
            ])
        );
        assert!(!read.to_string().contains(&printed.to_string()));
    }

    fn enters(step: &str, visit: u32) -> serde_json::Value {
        serde_json::json!({
            "kind": "node_started", "node": step, "visit": visit, "base_commit": "abc1234",
        })
    }

    fn log_of(bodies: Vec<serde_json::Value>) -> Vec<Event> {
        bodies
            .into_iter()
            .zip(1..)
            .map(|(body, seq)| Event {
                run: RunId::example(),
                seq: Seq::new(seq).unwrap(),
                at: Timestamp::from_millis(0),
                actor: Actor::engine(),
                body: serde_json::from_value(body).unwrap(),
            })
            .collect()
    }

    #[derive(Default)]
    struct Documents(BTreeMap<Digest, Vec<u8>>);

    impl Documents {
        fn keep(&mut self, document: serde_json::Value) -> Digest {
            let bytes = serde_json::to_vec(&document).unwrap();
            let digest = Digest::of_bytes(&bytes);
            self.0.insert(digest.clone(), bytes);
            digest
        }

        fn plan(&mut self, summary: &str) -> Digest {
            self.keep(plans::filled(serde_json::json!({
                "claim": summary,
                "steps": [{
                    "id": "cap", "title": "Cap the wait", "scope": ["src/**", "tests/**"],
                    "criteria": [{ "cmd": "test cap", "proves": "the wait has a cap" }],
                }],
            })))
        }

        fn proof(&mut self) -> Digest {
            self.keep(serde_json::json!({ "tasks": { "cap": {
                "files": [{ "path": "tests/cap.rs", "content": "assert!(cap() < 60);" }],
                "tests": [{ "cmd": "test overflow", "proves": "it never overflows" }],
            }}}))
        }

        fn read(&self) -> impl Fn(&Digest) -> Option<Vec<u8>> + '_ {
            |digest| self.0.get(digest).cloned()
        }
    }

    fn accepted(node: &str, kind: &str, digest: &Digest) -> serde_json::Value {
        serde_json::json!({
            "kind": "document_accepted", "node": node, "visit": 1, "output": kind,
            "doc_kind": kind, "digest": digest,
        })
    }

    #[test]
    fn a_plan_says_what_each_check_said_of_the_base_once_its_task_ends() {
        let mut documents = Documents::default();
        let (plan, proof) = (documents.plan("Cap it"), documents.proof());
        let judged = |name: &str, verdict: serde_json::Value| {
            serde_json::json!({
                "name": name, "verdict": verdict, "duration_ms": 1, "reused": false,
                "phase": "proof",
            })
        };
        let proof_check = crate::exec_loop::closing::proof_checks(
            &TaskId::parse("cap").unwrap(),
            &serde_json::from_slice::<SpecDocument>(&documents.0[&proof])
                .unwrap()
                .tasks[&TaskId::parse("cap").unwrap()],
        )
        .next()
        .unwrap()
        .id;
        let events = log_of(vec![
            accepted("plan", "tasks", &plan),
            accepted("spec", "spec", &proof),
            serde_json::json!({
                "kind": "criteria_judged", "step": "01J00000000000000000000021", "node": "build", "task": "cap",
                "results": [
                    judged("task:cap:c1", serde_json::json!({ "status": "red", "exit_code": 1 })),
                    judged(&proof_check, serde_json::json!({ "status": "green" })),
                ],
            }),
            serde_json::json!({
                "kind": "task_closed", "node": "build", "task": "cap", "passed": true,
                "plan_digest": plan, "spec_digest": proof,
            }),
        ]);
        let read = documents.read();
        let said = |events: &[Event]| -> Vec<(String, BaseStatus)> {
            let shown = project_run_plan(&plan, events, &read, alone).unwrap();
            assert_eq!(
                shown.proof_files.keys().collect::<Vec<_>>(),
                ["tests/cap.rs"]
            );
            let checks = shown.base_criteria.into_iter();
            checks
                .map(|check| (check.proves, check.base_status))
                .collect()
        };
        let rows = |cap: BaseStatus, overflow: BaseStatus| {
            [
                ("the wait has a cap".to_string(), cap),
                ("it never overflows".to_string(), overflow),
            ]
        };
        assert_eq!(
            said(&events[..3]),
            rows(BaseStatus::Pending, BaseStatus::Pending)
        );
        assert_eq!(said(&events), rows(BaseStatus::Red, BaseStatus::Green));
    }

    fn alone(plan: &PlanDocument) -> (PlanCard, PlanPanes) {
        let around = yunta_domain::plan::telling::Around {
            in_base: &|_| true,
            planned_by: None,
        };
        let telling = yunta_domain::plan::telling::Telling::alone(plan);
        (telling.card(), telling.panes(around))
    }

    #[test]
    fn a_plan_keeps_the_proofs_its_author_wrote_for_it_and_no_later_ones() {
        let mut documents = Documents::default();
        let (first, second) = (documents.plan("Cap it"), documents.plan("Cap it at 60 s"));
        let proof = documents.proof();
        let other = documents.keep(serde_json::json!({ "summary": "No plan of this run" }));
        let events = log_of(vec![
            accepted("plan", "tasks", &first),
            accepted("plan", "tasks", &second),
            accepted("spec", "spec", &proof),
        ]);
        let read = documents.read();
        let shown = |digest: &Digest| project_run_plan(digest, &events, &read, alone);
        let replaced = shown(&first).unwrap();
        assert_eq!(replaced.plan.claim, "Cap it");
        assert!(replaced.proof_files.is_empty());
        assert_eq!(shown(&second).unwrap().proof_files.len(), 1);
        for (nothing, why) in [
            (proof, "is not a plan"),
            (other, "no step of the run wrote it"),
        ] {
            assert_eq!(
                shown(&nothing).unwrap_err().code,
                ErrorCode::NotFound,
                "{why}"
            );
        }
    }

    /// The log of a run outlives the version that wrote it.
    #[test]
    fn a_plan_that_does_not_read_is_not_told_as_one_nobody_wrote() {
        let mut documents = Documents::default();
        let earlier = documents.keep(serde_json::json!({ "summary": "Cap it", "tasks": [] }));
        let events = log_of(vec![accepted("plan", "tasks", &earlier)]);
        let refused = project_run_plan(&earlier, &events, &documents.read(), alone).unwrap_err();
        assert_eq!(refused.code, ErrorCode::Refused);
    }

    const PLANNED_AND_BUILT: &str = "version: 1
nodes:
  plan: { kind: agent, role: coder, permissions: read, prompt: Plan it., outputs: { tasks: tasks } }
  build: { kind: tasks, role: coder, after: [plan], plan: nodes.plan.tasks, prompt: Build it. }
";

    /// The two tasks of a step after each event: who asks, what becomes of one when the other is
    /// what failed, and what waits for its turn again when the step starts another visit. It is the
    /// same for whoever can read the plan and for whoever has the log alone.
    ///
    /// Reached by: `crates/engine/src/tasks_at_work.rs`, `crates/domain/src/fold.rs`,
    /// `crates/domain/src/visits.rs`, `crates/domain/src/plan/work.rs`
    #[test]
    fn a_task_goes_as_its_step_and_its_run_leave_it() {
        let workflow = parse_workflow(PLANNED_AND_BUILT).unwrap();
        let mut documents = Documents::default();
        let plan = documents.keep(plans::filled(serde_json::json!({
            "steps": [{ "id": "cap" }, { "id": "docs" }],
        })));
        let [on_cap, on_docs] = ["01J00000000000000000000001", "01J00000000000000000000002"];
        let [question, failure] = ["01J00000000000000000000003", "01J00000000000000000000004"];
        let takes = |task: &str, visit: u32| {
            serde_json::json!({
                "kind": "task_started", "node": "build", "task": task, "visit": visit,
                "base_commit": "abc1234",
            })
        };
        let opens = |session: &str, task: &str| {
            serde_json::json!({
                "kind": "session_opened", "session": session, "task": task, "node": "build",
                "visit": 1, "provider": "claude", "model": "opus",
                "launch": yunta_domain::launch::SessionLaunch::example(),
            })
        };
        let asks = |decision: &str, kind: &str, session: Option<&str>| {
            serde_json::json!({
                "kind": "decision_opened", "decision": decision, "decision_kind": kind,
                "node": "build", "menu": [], "parked_session": session,
            })
        };
        let answers = |decision: &str| {
            serde_json::json!({
                "kind": "decision_resolved", "decision": decision, "option": "retry",
                "how": "person",
            })
        };
        let waits = |on: DecisionKind| PlanStepState::Waiting { on };
        use PlanStepState::{Done, Failed, Pending, Proposed, Running, Stopped};
        let told = [accepted("plan", "tasks", &plan)];
        let steps = [
            (
                serde_json::json!({
                    "kind": "node_finished", "node": "plan", "visit": 1,
                    "outputs": { "tasks": { "digest": plan, "tasks": ["cap", "docs"] } },
                }),
                [Proposed, Proposed],
            ),
            (enters("build", 1), [Pending, Pending]),
            (takes("cap", 1), [Running, Pending]),
            (opens(on_cap, "cap"), [Running, Pending]),
            (takes("docs", 1), [Running, Running]),
            (opens(on_docs, "docs"), [Running, Running]),
            (
                asks(question, "questions", Some(on_docs)),
                [Running, waits(DecisionKind::Questions)],
            ),
            (answers(question), [Running, Pending]),
            (enters("build", 2), [Pending, Pending]),
            (takes("cap", 2), [Running, Pending]),
            (takes("docs", 2), [Running, Running]),
            (
                serde_json::json!({
                    "kind": "task_closed", "node": "build", "task": "cap", "passed": true,
                    "plan_digest": plan, "plan_origin": 1,
                }),
                [Done, Running],
            ),
            (
                serde_json::json!({
                    "kind": "node_failed", "node": "build", "visit": 2,
                    "failure": { "kind": "criteria", "red": ["task:docs:c1"] },
                }),
                [Done, Failed],
            ),
            (
                asks(failure, "failure", None),
                [Done, waits(DecisionKind::Failure)],
            ),
            (answers(failure), [Done, Failed]),
            (enters("build", 3), [Done, Pending]),
            (takes("docs", 3), [Done, Running]),
            (
                serde_json::json!({ "kind": "run_stopped", "reason": { "kind": "person" } }),
                [Done, Stopped],
            ),
            (
                serde_json::json!({ "kind": "run_resumed" }),
                [Done, Pending],
            ),
        ];
        let before = told.len();
        let told = told.into_iter();
        let told = log_of(
            told.chain(steps.iter().map(|(event, _)| event.clone()))
                .collect(),
        );
        for (at, (event, expected)) in steps.iter().enumerate() {
            let log = &told[..=before + at];
            let as_read = |read: ReadBlob<'_>| {
                let run = project_run_view(&RunId::example(), log, Some(&workflow), None, read);
                Vec::from_iter(run.tasks.iter().map(|task| task.state))
            };
            assert_eq!(as_read(&documents.read()), expected, "after {event}");
            assert_eq!(
                as_read(&|_| None),
                expected,
                "from the log alone, after {event}"
            );
        }
    }

    /// What a plan leaves to a person or to a day is in the plan and not in its step: a task waits
    /// for its own question while another one goes on, a day is no work, one left out takes with it
    /// what waits for it, and one that passed older proofs is judged again.
    ///
    /// Reached by: `crates/engine/src/tasks_at_work.rs`, `crates/domain/src/plan/work.rs`
    #[test]
    fn a_task_waits_for_its_person_and_its_day_as_the_plan_says() {
        let workflow = parse_workflow(PLANNED_AND_BUILT).unwrap();
        let mut documents = Documents::default();
        let plan = documents.keep(plans::filled(serde_json::json!({
            "steps": [
                { "id": "cap" },
                { "id": "read", "who": "The support team" },
                { "id": "stop", "depends_on": ["cap"],
                  "ask_first": { "what": "Let go of the old log", "wait": "1d" } },
                { "id": "delete", "depends_on": ["stop"] },
            ],
        })));
        let proofs = documents.proof();
        let [read, stop] = ["01J00000000000000000000001", "01J00000000000000000000002"];
        let of = |task: &str| serde_json::json!({ "node": "build", "task": task, "plan": 1 });
        let asks = |decision: &str, kind: &str, task: &str| {
            serde_json::json!({
                "kind": "decision_opened", "decision": decision, "decision_kind": kind,
                "node": "build", "menu": [], "about": of(task),
            })
        };
        let answers = |decision: &str, option: &str| {
            serde_json::json!({
                "kind": "decision_resolved", "decision": decision, "option": option,
                "how": "person",
            })
        };
        let takes = |task: &str| {
            serde_json::json!({
                "kind": "task_started", "node": "build", "task": task, "visit": 1,
                "base_commit": "abc1234",
            })
        };
        let closes = |task: &str, proofs: Option<u64>| {
            serde_json::json!({
                "kind": "task_closed", "node": "build", "task": task, "passed": true,
                "plan_digest": plan, "plan_origin": 1, "spec_origin": proofs,
            })
        };
        let waits = |on: DecisionKind| PlanStepState::Waiting { on };
        use PlanStepState::{Done, LeftOut, Pending, Running};
        let steps = [
            (enters("build", 1), [Pending; 4]),
            (takes("cap"), [Running, Pending, Pending, Pending]),
            (
                asks(read, "step_done", "read"),
                [Running, waits(DecisionKind::StepDone), Pending, Pending],
            ),
            (
                closes("cap", None),
                [Done, waits(DecisionKind::StepDone), Pending, Pending],
            ),
            (
                serde_json::json!({
                    "kind": "task_held", "task": of("stop"), "until": 0,
                    "because": "after_steps",
                }),
                [Done, waits(DecisionKind::StepDone), Pending, Pending],
            ),
            (
                answers(read, "it_is_done"),
                [Done, Pending, Pending, Pending],
            ),
            (
                serde_json::json!({
                    "kind": "task_closed", "node": "build", "task": "read", "passed": true,
                    "plan_digest": plan, "plan_origin": 1,
                    "closed_by": { "by": "person", "decision": read },
                }),
                [Done, Done, Pending, Pending],
            ),
            (
                asks(stop, "start_step", "stop"),
                [Done, Done, waits(DecisionKind::StartStep), Pending],
            ),
            (answers(stop, "leave_out"), [Done, Done, Pending, Pending]),
            (
                serde_json::json!({
                    "kind": "task_left_out", "task": of("stop"), "decision": stop,
                }),
                [Done, Done, LeftOut, LeftOut],
            ),
            (
                accepted("spec", "spec", &proofs),
                [Done, Done, LeftOut, LeftOut],
            ),
            (closes("delete", Some(13)), [Pending, Done, LeftOut, Done]),
        ];
        let ready = serde_json::json!({
            "kind": "node_finished", "node": "plan", "visit": 1,
            "outputs": { "tasks": { "digest": plan, "tasks": ["cap", "read", "stop", "delete"] } },
        });
        let told = [accepted("plan", "tasks", &plan), ready].into_iter();
        let told = log_of(
            told.chain(steps.iter().map(|(event, _)| event.clone()))
                .collect(),
        );
        let read = documents.read();
        for (at, (event, expected)) in steps.iter().enumerate() {
            let log = &told[..at + 3];
            let run = project_run_view(&RunId::example(), log, Some(&workflow), None, &read);
            let tasks: Vec<_> = run
                .tasks
                .iter()
                .map(|task| (&*task.id, task.state))
                .collect();
            let [cap, read, stop, delete] = *expected;
            let by_id = [
                ("cap", cap),
                ("delete", delete),
                ("read", read),
                ("stop", stop),
            ];
            assert_eq!(tasks, by_id, "after {event}");
        }
    }

    /// The agent goes on to build what it planned, and starts no task of it that the log tells. What
    /// an earlier visit built stays when the last one ends without publishing its plan.
    ///
    /// Reached by: `crates/engine/src/tasks_at_work.rs`
    #[test]
    fn a_step_that_plans_for_itself_shows_its_tasks_from_its_plan_on() {
        let workflow = parse_workflow(
            "version: 1
nodes:
  build: { kind: tasks, role: coder, plan: self, prompt: Build it. }
",
        )
        .unwrap();
        let mut documents = Documents::default();
        let plan = documents.plan("Cap it");
        let another_plan = documents.keep(plans::filled(serde_json::json!({
            "steps": [{ "id": "cap", "title": "Say the cap" }],
        })));
        let plans = |visit: u32, plan: &Digest| {
            let mut event = accepted("build", "tasks", plan);
            event["visit"] = visit.into();
            event
        };
        let fails = |visit: u32, failure: serde_json::Value| {
            serde_json::json!({
                "kind": "node_failed", "node": "build", "visit": visit, "failure": failure,
            })
        };
        let ends = |visit: u32, outputs: serde_json::Value| {
            serde_json::json!({
                "kind": "node_finished", "node": "build", "visit": visit, "outputs": outputs,
            })
        };
        let command = serde_json::json!({ "kind": "command", "exit_code": 1 });
        let scope = serde_json::json!({ "kind": "scope", "paths": ["Cargo.lock"] });
        let steps = [
            (enters("build", 1), None),
            (
                plans(1, &plan),
                Some(("Cap the wait", PlanStepState::Running)),
            ),
            (
                fails(1, command),
                Some(("Cap the wait", PlanStepState::Failed)),
            ),
            (
                enters("build", 2),
                Some(("Cap the wait", PlanStepState::Pending)),
            ),
            (
                plans(2, &plan),
                Some(("Cap the wait", PlanStepState::Running)),
            ),
            (
                serde_json::json!({
                    "kind": "task_closed", "node": "build", "task": "cap", "passed": true,
                }),
                Some(("Cap the wait", PlanStepState::Done)),
            ),
            (
                ends(2, serde_json::json!({ "tasks": { "digest": plan } })),
                Some(("Cap the wait", PlanStepState::Done)),
            ),
            (
                enters("build", 3),
                Some(("Cap the wait", PlanStepState::Done)),
            ),
            (
                plans(3, &another_plan),
                Some(("Say the cap", PlanStepState::Running)),
            ),
            (
                fails(3, scope),
                Some(("Say the cap", PlanStepState::Failed)),
            ),
            (
                ends(3, serde_json::json!({})),
                Some(("Cap the wait", PlanStepState::Done)),
            ),
        ];
        let told = log_of(steps.iter().map(|(event, _)| event.clone()).collect());
        let read = documents.read();
        for (at, (event, expected)) in steps.iter().enumerate() {
            let log = &told[..=at];
            let run = project_run_view(&RunId::example(), log, Some(&workflow), None, &read);
            let tasks = run.tasks.iter();
            let tasks: Vec<_> = tasks
                .map(|task| (task.title.as_str(), task.state))
                .collect();
            assert_eq!(tasks, Vec::from_iter(*expected), "after {event}");
        }
    }

    /// An answer and a hand over go on with what the session before left half done, and a retry
    /// begins with a plan of its own.
    ///
    /// Reached by: `crates/engine/src/tasks_at_work.rs`, `crates/engine/src/exec_loop/cut.rs`
    #[test]
    fn who_goes_on_with_the_work_of_an_agent_has_the_tasks_it_planned() {
        let workflow = parse_workflow(
            "version: 1
nodes:
  build: { kind: tasks, role: coder, plan: self, prompt: Build it. }
",
        )
        .unwrap();
        let mut documents = Documents::default();
        let plan = documents.plan("Cap it");
        let plans = |visit: u32, session: &str| {
            let mut event = accepted("build", "tasks", &plan);
            event["visit"] = visit.into();
            event["session"] = session.into();
            event
        };
        let [asks_first, takes_over, asks_again, answered, begins] = [
            "01J00000000000000000000001",
            "01J00000000000000000000002",
            "01J00000000000000000000003",
            "01J00000000000000000000004",
            "01J00000000000000000000005",
        ];
        let [question, a_file, failure] = [
            "01J00000000000000000000006",
            "01J00000000000000000000007",
            "01J00000000000000000000008",
        ];
        let opens = |session: &str, visit: u32, before: Option<&str>| {
            serde_json::json!({
                "kind": "session_opened", "session": session, "node": "build", "visit": visit,
                "provider": "claude", "model": "opus", "goes_on_from": before,
                "launch": yunta_domain::launch::SessionLaunch::example(),
            })
        };
        let asks = |decision: &str, kind: &str, session: Option<&str>| {
            serde_json::json!({
                "kind": "decision_opened", "decision": decision, "decision_kind": kind,
                "node": "build", "menu": [], "parked_session": session,
            })
        };
        let answers = |decision: &str| {
            serde_json::json!({
                "kind": "decision_resolved", "decision": decision, "option": "retry",
                "how": "person",
            })
        };
        let waits = |on: DecisionKind| Some(PlanStepState::Waiting { on });
        use PlanStepState::{Failed, Pending, Running};
        let steps = [
            (enters("build", 1), None),
            (opens(asks_first, 1, None), None),
            (plans(1, asks_first), Some(Running)),
            (
                asks(question, "questions", Some(asks_first)),
                waits(DecisionKind::Questions),
            ),
            (answers(question), Some(Pending)),
            (enters("build", 2), Some(Pending)),
            (opens(takes_over, 2, Some(asks_first)), Some(Running)),
            (
                serde_json::json!({
                    "kind": "session_lost", "session": takes_over, "cause": "out of quota",
                }),
                Some(Running),
            ),
            (opens(asks_again, 2, Some(takes_over)), Some(Running)),
            (
                asks(a_file, "outside_plan", Some(asks_again)),
                waits(DecisionKind::OutsidePlan),
            ),
            (answers(a_file), Some(Pending)),
            (enters("build", 3), Some(Pending)),
            (opens(answered, 3, Some(asks_again)), Some(Running)),
            (
                serde_json::json!({
                    "kind": "node_failed", "node": "build", "visit": 3,
                    "failure": { "kind": "command", "exit_code": 1 },
                }),
                Some(Failed),
            ),
            (asks(failure, "failure", None), waits(DecisionKind::Failure)),
            (answers(failure), Some(Failed)),
            (enters("build", 4), Some(Pending)),
            (opens(begins, 4, None), Some(Pending)),
            (plans(4, begins), Some(Running)),
        ];
        let told = log_of(steps.iter().map(|(event, _)| event.clone()).collect());
        let read = documents.read();
        for (at, (event, expected)) in steps.iter().enumerate() {
            let log = &told[..=at];
            let run = project_run_view(&RunId::example(), log, Some(&workflow), None, &read);
            let tasks: Vec<_> = run.tasks.iter().map(|task| task.state).collect();
            assert_eq!(tasks, Vec::from_iter(*expected), "after {event}");
        }
    }

    #[test]
    fn checks_that_cannot_run_again_are_not_what_the_next_question_is_about() {
        let [red, refused] = ["01J00000000000000000000001", "01J00000000000000000000002"];
        let asks = |decision: &str| {
            serde_json::json!({
                "kind": "decision_opened", "decision": decision, "decision_kind": "failure",
                "node": "delivery", "menu": [],
            })
        };
        let events = log_of(vec![
            serde_json::json!({
                "kind": "delivery_judged", "step": "end:1", "commit": "abc1234",
                "delivery_point": "end", "results": [{
                    "name": "invariant:tests", "verdict": { "status": "red", "exit_code": 1 },
                    "duration_ms": 1, "reused": false, "phase": "delivered",
                }],
            }),
            asks(red),
            serde_json::json!({
                "kind": "decision_resolved", "decision": red, "option": "retry", "how": "person",
            }),
            serde_json::json!({
                "kind": "node_failed", "node": "delivery", "visit": 1,
                "failure": { "kind": "launch_refused", "issues": [] },
            }),
            asks(refused),
        ]);
        let run = project_run_view(&RunId::example(), &events, None, None, &|_| None);
        let asked: Vec<_> = run
            .decisions
            .iter()
            .map(|asked| (asked.id.as_str(), asked.about_the_checks))
            .collect();
        assert_eq!(asked, [(red, true), (refused, false)]);
    }

    #[test]
    fn a_run_names_its_tasks_and_where_each_finding_is() {
        let mut documents = Documents::default();
        let plan = documents.plan("Cap it");
        let answer = Digest::of_bytes(b"Capped at a minute.");
        documents
            .0
            .insert(answer.clone(), b"Capped at a minute.".to_vec());
        let events = log_of(vec![
            accepted("plan", "tasks", &plan),
            serde_json::json!({
                "kind": "task_started", "node": "build", "task": "cap", "visit": 1,
                "base_commit": "abc1234",
            }),
            serde_json::json!({
                "kind": "finding_posted", "id": FindingId::example(), "node": "review", "severity": "major",
                "title": "The wait has no cap",
                "location": FindingLocation::Tree { path: "src/retry.rs".into(), line: Some(8) },
            }),
            serde_json::json!({
                "kind": "finding_answered", "id": FindingId::example(), "session": SessionId::example(),
                "answer": answer,
            }),
        ]);
        let view = project_run_view(&RunId::example(), &events, None, None, &documents.read());
        let titles: Vec<_> = view.tasks.iter().map(|task| task.title.as_str()).collect();
        assert_eq!(titles, ["Cap the wait"]);
        let [finding] = view.findings.as_slice() else {
            panic!("{:?}", view.findings);
        };
        assert_eq!(finding.location.as_deref(), Some("src/retry.rs:8"));
        assert_eq!(finding.answer.as_deref(), Some("Capped at a minute."));
    }

    #[test]
    fn decision_projection_isolates_started_tasks_across_sibling_plans_with_colliding_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let blobs = LocalBlobStore::open(tmp.path()).unwrap();
        let wf = parse_workflow(
            r#"version: 1
description: Two sibling plans with colliding task id
defaults:
  on_failure: { "*": ask }
nodes:
  plan-a:
    kind: agent
    role: coder
    permissions: read
    prompt: "Plan A"
    outputs:
      tasks: tasks
  exec-a:
    kind: tasks
    role: coder
    plan: nodes.plan-a.tasks
  plan-b:
    kind: agent
    role: coder
    permissions: read
    prompt: "Plan B"
    outputs:
      tasks: tasks
  review-b:
    kind: gate
    ask: always
    shows: [nodes.plan-b.tasks]
    after: [exec-a, plan-b]
    options:
      - { id: approve, label: Approve }
  exec-b:
    kind: tasks
    role: coder
    plan: nodes.plan-b.tasks
    after: [review-b]
"#,
        )
        .unwrap();

        let make_plan = |summary: &str| {
            let doc = plans::plan(
                summary,
                vec![yunta_domain::plan::PlanStep {
                    scope: vec!["src/**".into()],
                    criteria: vec![TaskCriterion::Cmd {
                        cmd: "true".into(),
                        proves: "ok".into(),
                        proof: Vec::new(),
                        guard: false,
                        environment: None,
                    }],
                    ..plans::step("edit", summary)
                }],
            );
            blobs
                .put(&serde_json::to_vec(&doc).unwrap(), 65_536)
                .unwrap()
        };

        let digest_a = make_plan("Plan A");
        let digest_b = make_plan("Plan B");
        let run_id = RunId::example();
        let dec_id = DecisionId::from_parts(1_750_000_000_000, 1);
        let note_digest = blobs.put(b"Handle edge case in Plan B", 65_536).unwrap();
        let ev = |seq, body| Event {
            run: run_id.clone(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(i64::try_from(seq).unwrap_or(1)),
            actor: Actor::engine(),
            body,
        };
        let events = vec![
            ev(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-a").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: digest_a.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            ev(
                2,
                EventBody::TaskStarted {
                    node: NodePath::parse("exec-a").unwrap(),
                    task: TaskId::parse("edit").unwrap(),
                    visit: 1,
                    base_commit: "abc1234".into(),
                    isolated: false,
                    repair: None,
                    binding_seq: Some(1),
                },
            ),
            ev(
                3,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-b").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: digest_b.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            ev(
                4,
                EventBody::DecisionOpened {
                    decision: dec_id.clone(),
                    decision_kind: DecisionKind::Gate,
                    node: NodePath::parse("review-b").unwrap(),
                    menu: vec![DecisionOption {
                        id: OptionId::parse("approve").unwrap(),
                        label: "Approve".into(),
                        offered: true,
                        withheld_reason: None,
                        to: None,
                    }],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            ev(
                5,
                EventBody::DecisionNoted {
                    decision: dec_id.clone(),
                    part: yunta_domain::document::Part::Step {
                        step: TaskId::parse("edit").unwrap(),
                    },
                    passage: None,
                    text: Some(note_digest),
                },
            ),
        ];

        let view = project_decision_view(&run_id, &dec_id, &events, Some(&wf), &blobs).unwrap();
        let approve = view
            .menu
            .iter()
            .find(|o| o.option.as_str() == "approve")
            .expect("approve option");
        assert!(!approve.note_routing.is_empty());
        assert!(
            approve
                .note_routing
                .iter()
                .all(|r| r.target_kind != "no_session"),
            "Plan B's unstarted task `edit` must not be marked `no_session` just because Plan A started `edit`: {:?}",
            approve.note_routing
        );
    }

    #[test]
    fn decision_projection_handles_evicted_sibling_call_and_identical_reexport() {
        let tmp = tempfile::tempdir().unwrap();
        let blobs = LocalBlobStore::open(tmp.path()).unwrap();
        let wf = parse_workflow(
            r#"version: 1
description: Evicted sibling call and re-exported plan with colliding task id
defaults:
  on_failure: { "*": ask }
nodes:
  plan-b:
    kind: call
    workflow: child-plan
  call-a:
    kind: call
    workflow: child-plan
  exec-a:
    kind: tasks
    role: coder
    plan: nodes.call-a.tasks
  review-b:
    kind: gate
    ask: always
    shows: [nodes.plan-b.tasks]
    after: [exec-a, plan-b]
    options:
      - { id: approve, label: Approve }
  exec-b:
    kind: tasks
    role: coder
    plan: nodes.plan-b.tasks
    after: [review-b]
"#,
        )
        .unwrap();
        let doc = plans::plan(
            "Shared plan",
            vec![yunta_domain::plan::PlanStep {
                scope: vec!["src/**".into()],
                criteria: vec![TaskCriterion::Cmd {
                    cmd: "true".into(),
                    proves: "ok".into(),
                    proof: Vec::new(),
                    guard: false,
                    environment: None,
                }],
                ..plans::step("edit", "Edit")
            }],
        );
        let digest_b = blobs
            .put(&serde_json::to_vec(&doc).unwrap(), 65_536)
            .unwrap();
        let mut doc_a = doc;
        doc_a.claim = "Sibling call A".into();
        let digest_a = blobs
            .put(&serde_json::to_vec(&doc_a).unwrap(), 65_536)
            .unwrap();
        let run_id = RunId::example();
        let dec_id = DecisionId::from_parts(1_750_000_000_000, 2);
        let note_digest = blobs.put(b"Note for Plan B", 65_536).unwrap();
        let ev = |seq, body| Event {
            run: run_id.clone(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(i64::try_from(seq).unwrap_or(1)),
            actor: Actor::engine(),
            body,
        };
        // Plan B accepted at seq 1 (and re-exported identically at seq 5 after visit 1 exec-b at seq 2);
        // sibling call-a exports at seq 3, exec-a starts at seq 4, call-a re-enters at seq 6.
        let events = vec![
            ev(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-b").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: digest_b.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            ev(
                2,
                EventBody::TaskStarted {
                    node: NodePath::parse("exec-b").unwrap(),
                    task: TaskId::parse("edit").unwrap(),
                    visit: 1,
                    base_commit: "abc1234".into(),
                    isolated: false,
                    repair: None,
                    binding_seq: Some(1),
                },
            ),
            ev(
                3,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-a").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: digest_a.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            ev(
                4,
                EventBody::TaskStarted {
                    node: NodePath::parse("exec-a").unwrap(),
                    task: TaskId::parse("edit").unwrap(),
                    visit: 1,
                    base_commit: "abc1234".into(),
                    isolated: false,
                    repair: None,
                    binding_seq: Some(3),
                },
            ),
            ev(
                5,
                EventBody::CallEntered {
                    node: NodePath::parse("plan-b").unwrap(),
                    visit: 2,
                    workflow: yunta_domain::id::WorkflowName::parse("child-plan").unwrap(),
                    workflow_digest: Digest::of_bytes(b"child-plan"),
                    call_depth: 1,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    input_documents: BTreeMap::new(),
                    prompt_files: BTreeMap::new(),
                },
            ),
            ev(
                6,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-b").unwrap(),
                    visit: 2,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: digest_b.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            ev(
                7,
                EventBody::CallEntered {
                    node: NodePath::parse("call-a").unwrap(),
                    visit: 2,
                    workflow: yunta_domain::id::WorkflowName::parse("child-plan").unwrap(),
                    workflow_digest: Digest::of_bytes(b"child-plan"),
                    call_depth: 1,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    input_documents: BTreeMap::new(),
                    prompt_files: BTreeMap::new(),
                },
            ),
            ev(
                8,
                EventBody::DecisionOpened {
                    decision: dec_id.clone(),
                    decision_kind: DecisionKind::Gate,
                    node: NodePath::parse("review-b").unwrap(),
                    menu: vec![DecisionOption {
                        id: OptionId::parse("approve").unwrap(),
                        label: "Approve".into(),
                        offered: true,
                        withheld_reason: None,
                        to: None,
                    }],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            ev(
                9,
                EventBody::DecisionNoted {
                    decision: dec_id.clone(),
                    part: yunta_domain::document::Part::Step {
                        step: TaskId::parse("edit").unwrap(),
                    },
                    passage: None,
                    text: Some(note_digest.clone()),
                },
            ),
        ];

        let view = project_decision_view(&run_id, &dec_id, &events, Some(&wf), &blobs).unwrap();
        let approve = view
            .menu
            .iter()
            .find(|o| o.option.as_str() == "approve")
            .expect("approve option");
        assert!(!approve.note_routing.is_empty());
        assert!(
            approve
                .note_routing
                .iter()
                .all(|r| r.target_kind != "no_session"),
            "neither evicted sibling call-a nor visit-1 exec-b may mark visit-2 Plan B as `no_session`: {:?}",
            approve.note_routing
        );

        // Case 2: Plan B is accepted FIRST (seq 1), sibling call-a exports byte-identical plan
        // (seq 2), exec-a starts `edit` (seq 3 > 1!), call-a re-enters (seq 4), review-b opens
        // (seq 5). Historical producer resolution must keep Plan B's `edit` unstarted even though
        // `3 > 1` and digests are byte-identical!
        let dec_id_2 = DecisionId::from_parts(1_750_000_000_000, 3);
        let events_identical_unstarted = vec![
            ev(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-b").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: digest_b.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            ev(
                2,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-a").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: digest_b.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            ev(
                3,
                EventBody::TaskStarted {
                    node: NodePath::parse("exec-a").unwrap(),
                    task: TaskId::parse("edit").unwrap(),
                    visit: 1,
                    base_commit: "abc1234".into(),
                    isolated: false,
                    repair: None,
                    binding_seq: Some(2),
                },
            ),
            ev(
                4,
                EventBody::CallEntered {
                    node: NodePath::parse("call-a").unwrap(),
                    visit: 2,
                    workflow: yunta_domain::id::WorkflowName::parse("child-plan").unwrap(),
                    workflow_digest: Digest::of_bytes(b"child-plan"),
                    call_depth: 1,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    input_documents: BTreeMap::new(),
                    prompt_files: BTreeMap::new(),
                },
            ),
            ev(
                5,
                EventBody::DecisionOpened {
                    decision: dec_id_2.clone(),
                    decision_kind: DecisionKind::Gate,
                    node: NodePath::parse("review-b").unwrap(),
                    menu: vec![DecisionOption {
                        id: OptionId::parse("approve").unwrap(),
                        label: "Approve".into(),
                        offered: true,
                        withheld_reason: None,
                        to: None,
                    }],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            ev(
                6,
                EventBody::DecisionNoted {
                    decision: dec_id_2.clone(),
                    part: yunta_domain::document::Part::Step {
                        step: TaskId::parse("edit").unwrap(),
                    },
                    passage: None,
                    text: Some(note_digest.clone()),
                },
            ),
        ];
        let view_2 = project_decision_view(
            &run_id,
            &dec_id_2,
            &events_identical_unstarted,
            Some(&wf),
            &blobs,
        )
        .unwrap();
        let approve_2 = view_2
            .menu
            .iter()
            .find(|o| o.option.as_str() == "approve")
            .expect("approve option 2");
        assert!(!approve_2.note_routing.is_empty());
        assert!(
            approve_2
                .note_routing
                .iter()
                .all(|r| r.target_kind != "no_session"),
            "sibling exec-a running a byte-identical plan after plan-b must not mark plan-b as started: {:?}",
            approve_2.note_routing
        );

        // Case 3: Plan B is accepted (seq 1), exec-b starts `edit` (seq 2), sibling call-a later
        // exports byte-identical plan (seq 3), review-b explicitly shows `plan-b` (seq 4).
        // `selected_plan_seq` must remain 1 (Plan B's acceptance) so `edit` is correctly started.
        let dec_id_3 = DecisionId::from_parts(1_750_000_000_000, 4);
        let events_identical_started = vec![
            ev(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-b").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: digest_b.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            ev(
                2,
                EventBody::TaskStarted {
                    node: NodePath::parse("exec-b").unwrap(),
                    task: TaskId::parse("edit").unwrap(),
                    visit: 1,
                    base_commit: "abc1234".into(),
                    isolated: false,
                    repair: None,
                    binding_seq: Some(1),
                },
            ),
            ev(
                3,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-a").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: digest_b.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            ev(
                4,
                EventBody::DecisionOpened {
                    decision: dec_id_3.clone(),
                    decision_kind: DecisionKind::Gate,
                    node: NodePath::parse("review-b").unwrap(),
                    menu: vec![DecisionOption {
                        id: OptionId::parse("approve").unwrap(),
                        label: "Approve".into(),
                        offered: true,
                        withheld_reason: None,
                        to: None,
                    }],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            ev(
                5,
                EventBody::DecisionNoted {
                    decision: dec_id_3.clone(),
                    part: yunta_domain::document::Part::Step {
                        step: TaskId::parse("edit").unwrap(),
                    },
                    passage: None,
                    text: Some(note_digest.clone()),
                },
            ),
        ];
        let view_3 = project_decision_view(
            &run_id,
            &dec_id_3,
            &events_identical_started,
            Some(&wf),
            &blobs,
        )
        .unwrap();
        let approve_3 = view_3
            .menu
            .iter()
            .find(|o| o.option.as_str() == "approve")
            .expect("approve option 3");
        assert!(
            approve_3
                .note_routing
                .iter()
                .any(|r| r.target_kind == "no_session"),
            "exec-b starting Plan B's `edit` must still be recognized as started after sibling call-a exports identical bytes: {:?}",
            approve_3.note_routing
        );

        // Case 4 (Contest rebinding): Plan A accepted at seq 1, exec-a starts `edit` at seq 2,
        // Plan B accepted at seq 3, exec-a opens a Contest decision on Plan A at seq 4.
        // Rebinding `latest_plan_digest` to Plan A must also sync `latest_plan_seq` and
        // `latest_plan_source` so `edit` remains in `started_tasks` (`no_session`).
        let dec_contest = DecisionId::from_parts(1_750_000_000_000, 5);
        let events_contest = vec![
            ev(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-a").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: digest_a.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            ev(
                2,
                EventBody::TaskStarted {
                    node: NodePath::parse("exec-a").unwrap(),
                    task: TaskId::parse("edit").unwrap(),
                    visit: 1,
                    base_commit: "abc1234".into(),
                    isolated: false,
                    repair: None,
                    binding_seq: Some(1),
                },
            ),
            ev(
                3,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-b").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: digest_b.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            ev(
                4,
                EventBody::CriterionContested {
                    decision: Some(dec_contest.clone()),
                    node: NodePath::parse("exec-a").unwrap(),
                    task: Some(TaskId::parse("edit").unwrap()),
                    criterion: "task:edit:c1".into(),
                    reason: "contest".into(),
                    plan_digest: Some(digest_a),
                    plan_origin: None,
                    plan_session: None,
                    spec_digest: None,
                    spec_origin: None,
                    spec_session: None,
                },
            ),
            ev(
                5,
                EventBody::DecisionOpened {
                    decision: dec_contest.clone(),
                    decision_kind: DecisionKind::Contest,
                    node: NodePath::parse("exec-a").unwrap(),
                    menu: vec![DecisionOption {
                        id: OptionId::parse("accept").unwrap(),
                        label: "Accept".into(),
                        offered: true,
                        withheld_reason: None,
                        to: None,
                    }],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            ev(
                6,
                EventBody::DecisionNoted {
                    decision: dec_contest.clone(),
                    part: yunta_domain::document::Part::Step {
                        step: TaskId::parse("edit").unwrap(),
                    },
                    passage: None,
                    text: Some(note_digest),
                },
            ),
        ];
        let view_contest =
            project_decision_view(&run_id, &dec_contest, &events_contest, Some(&wf), &blobs)
                .unwrap();
        let accept_opt = view_contest
            .menu
            .iter()
            .find(|o| o.option.as_str() == "accept")
            .expect("accept option");
        assert!(
            accept_opt
                .note_routing
                .iter()
                .any(|r| r.target_kind == "no_session"),
            "contested task `edit` on Plan A must remain started even after a later sibling Plan B was accepted: {:?}",
            accept_opt.note_routing
        );
    }

    #[test]
    fn receipt_verification_fails_when_cited_call_prompt_blob_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let blobs = LocalBlobStore::open(tmp.path()).unwrap();
        let wf_digest = blobs.put(b"version: 1\n", 65_536).unwrap();
        let prompt_digest = blobs.put(b"Child prompt content", 65_536).unwrap();
        let run_id = RunId::example();
        let mut prompt_files = BTreeMap::new();
        prompt_files.insert("prompts/child.md".to_string(), prompt_digest.clone());
        let call_ev = Event {
            run: run_id.clone(),
            seq: Seq::new(1).unwrap(),
            at: Timestamp::from_millis(5),
            actor: Actor::engine(),
            body: EventBody::CallEntered {
                node: NodePath::parse("sub").unwrap(),
                visit: 1,
                workflow: yunta_domain::id::WorkflowName::parse("child").unwrap(),
                workflow_digest: wf_digest.clone(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                call_depth: 1,
                workflow_pack: None,
                workflow_pack_digest: None,
                input_documents: BTreeMap::new(),
                prompt_files,
            },
        };
        let log_json = serde_json::to_vec(&vec![&call_ev]).unwrap();
        let log_digest = Digest::parse(format!("sha256:{}", sha256_hex(&log_json))).unwrap();
        let receipt = Receipt {
            target: None,
            pending_usage: Default::default(),
            at_least: false,
            run: run_id.clone(),
            through: Seq::new(1).unwrap(),
            log_digest: log_digest.clone(),
            delivered_commit: None,
            accepted_without_evidence: Vec::new(),
            sessions: Vec::new(),
            spent: yunta_domain::spend::Spend::default(),
            cited_objects: vec![wf_digest.clone(), prompt_digest.clone()],
            knowledge_pins: Vec::new(),
            workflow_outputs: BTreeMap::new(),
            created_at: Timestamp::from_millis(10),
        };
        let receipt_digest = blobs
            .put(&serde_json::to_vec(&receipt).unwrap(), 65_536)
            .unwrap();
        let events = vec![
            call_ev.clone(),
            Event {
                run: run_id.clone(),
                seq: Seq::new(2).unwrap(),
                at: Timestamp::from_millis(10),
                actor: Actor::engine(),
                body: EventBody::RunFinished {
                    outcome: RunOutcome::NoChanges,
                    receipt: receipt_digest,
                },
            },
        ];

        // With prompt blob present and cited, receipt verification succeeds.
        assert!(verify_run_receipt(&run_id, &events, &blobs).ok);

        // Omitting the call prompt digest from `cited_objects` also fails verification.
        let omitted_receipt = Receipt {
            cited_objects: vec![wf_digest],
            ..receipt
        };
        let omitted_digest = blobs
            .put(&serde_json::to_vec(&omitted_receipt).unwrap(), 65_536)
            .unwrap();
        let omitted_events = vec![
            call_ev,
            Event {
                run: run_id.clone(),
                seq: Seq::new(2).unwrap(),
                at: Timestamp::from_millis(10),
                actor: Actor::engine(),
                body: EventBody::RunFinished {
                    outcome: RunOutcome::NoChanges,
                    receipt: omitted_digest,
                },
            },
        ];
        assert!(
            !verify_run_receipt(&run_id, &omitted_events, &blobs).ok,
            "omitting `CallEntered.prompt_files` from `cited_objects` must fail verification"
        );

        // Removing the cited `CallEntered.prompt_files` blob causes verification to fail.
        let hex = prompt_digest
            .as_str()
            .strip_prefix("sha256:")
            .unwrap_or(prompt_digest.as_str());
        let blob_path = tmp.path().join(&hex[..2]).join(hex);
        std::fs::remove_file(&blob_path).expect("remove prompt blob");
        let report = verify_run_receipt(&run_id, &events, &blobs);
        assert!(
            !report.ok,
            "missing cited call prompt blob must fail receipt verification"
        );
    }

    #[test]
    fn spec_slot_enforces_task_proof_ownership_and_routes_disjoint_plan_proof_notes() {
        let tmp = tempfile::tempdir().unwrap();
        let blobs = LocalBlobStore::open(tmp.path()).unwrap();

        let make_plan = |tid: &str| {
            plans::plan(
                &format!("Plan {tid}"),
                vec![yunta_domain::plan::PlanStep {
                    scope: vec!["**".into()],
                    criteria: vec![yunta_domain::document::TaskCriterion::Cmd {
                        cmd: "true".into(),
                        proves: "ok".into(),
                        proof: Vec::new(),
                        guard: true,
                        environment: None,
                    }],
                    unproven: Some("test".into()),
                    ..plans::step(tid, &format!("Task {tid}"))
                }],
            )
        };
        let plan_a_digest = blobs
            .put(&serde_json::to_vec(&make_plan("alpha")).unwrap(), 65_536)
            .unwrap();
        let plan_b_digest = blobs
            .put(&serde_json::to_vec(&make_plan("beta")).unwrap(), 65_536)
            .unwrap();

        // Spec A has `alpha` owning `tests/shared.rs` ("alpha-proof-1\nalpha-proof-2") AND
        // `gamma` owning `tests/shared.rs` ("gamma-proof-1\ngamma-proof-2") — same path, two tasks!
        let mut spec_a_tasks = BTreeMap::new();
        spec_a_tasks.insert(
            TaskId::parse("alpha").unwrap(),
            yunta_domain::document::TaskSpec {
                files: vec![yunta_domain::document::SpecFile {
                    path: "tests/shared.rs".into(),
                    content: "alpha-proof-1\nalpha-proof-2\n".into(),
                }],
                tests: vec![yunta_domain::document::SpecTest {
                    cmd: "false".into(),
                    proves: "alpha".into(),
                }],
            },
        );
        spec_a_tasks.insert(
            TaskId::parse("gamma").unwrap(),
            yunta_domain::document::TaskSpec {
                files: vec![yunta_domain::document::SpecFile {
                    path: "tests/shared.rs".into(),
                    content: "gamma-proof-1\ngamma-proof-2\n".into(),
                }],
                tests: vec![yunta_domain::document::SpecTest {
                    cmd: "false".into(),
                    proves: "gamma".into(),
                }],
            },
        );
        let spec_a_digest = blobs
            .put(
                &serde_json::to_vec(&SpecDocument {
                    tasks: spec_a_tasks,
                })
                .unwrap(),
                65_536,
            )
            .unwrap();

        let mut spec_b_tasks = BTreeMap::new();
        spec_b_tasks.insert(
            TaskId::parse("beta").unwrap(),
            yunta_domain::document::TaskSpec {
                files: vec![yunta_domain::document::SpecFile {
                    path: "tests/b.rs".into(),
                    content: "beta-proof-1\n".into(),
                }],
                tests: vec![yunta_domain::document::SpecTest {
                    cmd: "false".into(),
                    proves: "beta".into(),
                }],
            },
        );
        let spec_b_digest = blobs
            .put(
                &serde_json::to_vec(&SpecDocument {
                    tasks: spec_b_tasks,
                })
                .unwrap(),
                65_536,
            )
            .unwrap();

        let wf_yaml = r#"version: 1
description: Spec-only gate with disjoint plans
defaults:
  on_failure: { "*": ask }
nodes:
  plan-a:
    kind: agent
    prompt: p
    outputs:
      tasks: tasks
  plan-b:
    kind: agent
    after: [plan-a]
    prompt: p
    outputs:
      tasks: tasks
  spec-a:
    kind: agent
    after: [plan-a]
    prompt: s
    outputs:
      spec: spec
  spec-b:
    kind: agent
    after: [plan-b]
    prompt: s
    outputs:
      spec: spec
  review-specs:
    kind: gate
    ask: always
    after: [spec-a, spec-b]
    shows: [nodes.spec-a.spec, nodes.spec-b.spec]
    options:
      - { id: approve, label: Approve }
"#;
        let wf = yunta_domain::workflow::parse_workflow(wf_yaml).unwrap();
        let run_id = RunId::example();
        let dec_id = DecisionId::from_parts(1_750_000_000_000, 1);
        let note_digest = blobs.put(b"check proof", 65_536).unwrap();
        let ev = |seq: u64, body: EventBody| Event {
            run: run_id.clone(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(i64::try_from(seq).unwrap_or(1) * 10),
            actor: Actor::engine(),
            body,
        };
        let alpha_part = yunta_domain::document::Part::QualifiedShown {
            index: 1,
            inner: Box::new(yunta_domain::document::Part::ProofFile {
                step: TaskId::parse("alpha").unwrap(),
                path: "tests/shared.rs".into(),
            }),
        };
        let gamma_part = yunta_domain::document::Part::QualifiedShown {
            index: 1,
            inner: Box::new(yunta_domain::document::Part::ProofFile {
                step: TaskId::parse("gamma").unwrap(),
                path: "tests/shared.rs".into(),
            }),
        };
        let mismatched_part = yunta_domain::document::Part::QualifiedShown {
            index: 1,
            inner: Box::new(yunta_domain::document::Part::ProofFile {
                step: TaskId::parse("beta").unwrap(),
                path: "tests/shared.rs".into(),
            }),
        };
        let events = vec![
            ev(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-a").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_a_digest,
                    session: None,
                    origin_seq: Some(1),
                },
            ),
            ev(
                2,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-b").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_b_digest,
                    session: None,
                    origin_seq: Some(2),
                },
            ),
            ev(
                3,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("spec-a").unwrap(),
                    visit: 1,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec_a_digest,
                    session: None,
                    origin_seq: Some(3),
                },
            ),
            ev(
                4,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("spec-b").unwrap(),
                    visit: 1,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec_b_digest,
                    session: None,
                    origin_seq: Some(4),
                },
            ),
            ev(
                5,
                EventBody::DecisionOpened {
                    decision: dec_id.clone(),
                    decision_kind: DecisionKind::Gate,
                    node: NodePath::parse("review-specs").unwrap(),
                    menu: vec![DecisionOption {
                        id: OptionId::parse("approve").unwrap(),
                        label: "Approve".into(),
                        offered: true,
                        withheld_reason: None,
                        to: None,
                    }],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            ev(
                6,
                EventBody::DecisionNoted {
                    decision: dec_id.clone(),
                    part: alpha_part.clone(),
                    passage: Some(yunta_domain::document::Passage { start: 1, end: 1 }),
                    text: Some(note_digest.clone()),
                },
            ),
            ev(
                7,
                EventBody::DecisionNoted {
                    decision: dec_id.clone(),
                    part: gamma_part.clone(),
                    passage: Some(yunta_domain::document::Passage { start: 2, end: 2 }),
                    text: Some(note_digest),
                },
            ),
        ];

        let (view, slot_ctx) = project_decision_view_with_slots(
            &run_id,
            &dec_id,
            &events,
            Some(&wf),
            &blobs,
            &AnswerDraft::default(),
            &RunReader::default(),
        )
        .unwrap();

        // 1. Mismatched `(beta, tests/shared.rs)` on slot 1 must be rejected with NotFound.
        let (part_plan, part_proofs, part_task_proofs) = resolve_part_docs(
            &mismatched_part,
            view.plan.as_ref(),
            &view.proof_files,
            &slot_ctx.default_task_proof_files,
            &slot_ctx.shown_slots,
        );
        let err = crate::notes::validate_part_exists_with_task_proofs(
            &mismatched_part,
            part_plan,
            part_proofs,
            Some(part_task_proofs),
            &BTreeMap::new(),
            None,
            Some(2),
        )
        .expect_err("mismatched (task, path) proof file must be rejected");
        assert_eq!(err.code, yunta_protocol::error::ErrorCode::NotFound);

        // 1b. Qualified plan-section anchors (`shown:2#plan`, `#risks`, `#choices`, `#out-of-scope`)
        //     must be rejected against a spec-only slot (`plan == None`).
        for inner in [
            yunta_domain::document::Part::Plan,
            yunta_domain::document::Part::Risks,
            yunta_domain::document::Part::Choices,
            yunta_domain::document::Part::LeftOut,
        ] {
            let qualified_plan_on_spec = yunta_domain::document::Part::QualifiedShown {
                index: 2,
                inner: Box::new(inner),
            };
            let (slot_plan, slot_proofs, slot_task_proofs) = resolve_part_docs(
                &qualified_plan_on_spec,
                view.plan.as_ref(),
                &view.proof_files,
                &slot_ctx.default_task_proof_files,
                &slot_ctx.shown_slots,
            );
            assert!(slot_plan.is_none());
            let err = crate::notes::validate_part_exists_with_task_proofs(
                &qualified_plan_on_spec,
                slot_plan,
                slot_proofs,
                Some(slot_task_proofs),
                &BTreeMap::new(),
                None,
                Some(2),
            )
            .expect_err("qualified plan anchor on spec-only slot must fail");
            assert_eq!(err.code, yunta_protocol::error::ErrorCode::NotFound);
        }

        // 2. Duplicate path `tests/shared.rs` across `alpha` and `gamma` must quote each task's
        //    own lines without overwriting.
        let alpha_note = view
            .notes
            .iter()
            .find(|n| n.part == alpha_part)
            .expect("alpha note");
        let gamma_note = view
            .notes
            .iter()
            .find(|n| n.part == gamma_part)
            .expect("gamma note");
        assert_eq!(
            alpha_note.quoted_lines,
            vec![(1usize, "alpha-proof-1".to_string())]
        );
        assert_eq!(
            gamma_note.quoted_lines,
            vec![(2usize, "gamma-proof-2".to_string())]
        );

        // 3. Even though `plan-b` (`beta`) is the latest plan, slot 1's `shown:1#proof-file:alpha:...`
        //    must route to `task: alpha` (`builder_cannot_edit_proof: true`) under continuing `approve`.
        let approve = view
            .menu
            .iter()
            .find(|m| m.option.as_str() == "approve")
            .expect("approve option");
        let alpha_dest = approve
            .note_routing
            .iter()
            .find(|r| r.part == alpha_part)
            .expect("alpha route");
        assert_eq!(alpha_dest.target_kind, "task");
        assert_eq!(alpha_dest.target_name.as_deref(), Some("alpha"));
        assert!(alpha_dest.builder_cannot_edit_proof);
    }

    #[test]
    fn unqualified_spec_only_gate_routes_by_spec_tasks_and_input_spec_slot_preserves_none_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let blobs = LocalBlobStore::open(tmp.path().join("objects")).unwrap();
        let run_id = RunId::from_parts(100, 1);
        let dec_unqual = DecisionId::from_parts(100, 2);
        let dec_sub = DecisionId::from_parts(100, 3);

        let make_plan = |tid: &str| {
            let doc = plans::plan(
                &format!("plan {tid}"),
                vec![yunta_domain::plan::PlanStep {
                    scope: vec!["src/**".into()],
                    criteria: vec![yunta_domain::document::TaskCriterion::Cmd {
                        cmd: "true".into(),
                        proves: "ok".into(),
                        proof: Vec::new(),
                        guard: true,
                        environment: None,
                    }],
                    unproven: Some("test".into()),
                    ..plans::step(tid, &format!("Task {tid}"))
                }],
            );
            blobs
                .put(&serde_json::to_vec(&doc).unwrap(), 65_536)
                .unwrap()
        };
        let make_spec = |tid: &str, path: &str, content: &str| {
            let mut tasks = BTreeMap::new();
            tasks.insert(
                TaskId::parse(tid).unwrap(),
                yunta_domain::document::TaskSpec {
                    files: vec![yunta_domain::document::SpecFile {
                        path: path.into(),
                        content: content.into(),
                    }],
                    tests: vec![],
                },
            );
            let doc = SpecDocument { tasks };
            blobs
                .put(&serde_json::to_vec(&doc).unwrap(), 65_536)
                .unwrap()
        };

        let plan_b_digest = make_plan("beta");
        let spec_a_digest = make_spec("alpha", "tests/a.rs", "line1\nline2");
        let spec_local_digest = make_spec("local", "tests/local.rs", "loc1\nloc2");
        let note_digest = blobs.put(b"check proof", 65_536).unwrap();

        let root_wf = yunta_domain::workflow::parse_workflow(
            r#"version: 1
description: Root workflow with spec-only gate after disjoint plan
defaults:
  on_failure: { "*": ask }
nodes:
  plan-b:
    kind: agent
    permissions: read
    prompt: "plan b"
    outputs:
      tasks: tasks
  spec-a:
    kind: agent
    permissions: read
    prompt: "spec a"
    outputs:
      spec: spec
  review-spec-a:
    kind: gate
    ask: always
    after: [plan-b, spec-a]
    shows: [nodes.spec-a.spec]
    options:
      - { id: approve, label: Approve }
"#,
        )
        .unwrap();

        let sub_wf_src = r#"version: 1
description: Child workflow showing forwarded input spec alongside local spec
defaults:
  on_failure: { "*": ask }
inputs:
  parent-spec:
    type: spec
nodes:
  local-plan:
    kind: agent
    permissions: read
    prompt: "local plan"
    outputs:
      tasks: tasks
  local-spec:
    kind: agent
    permissions: read
    after: [local-plan]
    prompt: "local spec"
    outputs:
      spec: spec
  review-mixed:
    kind: gate
    ask: always
    after: [local-spec]
    shows: [inputs.parent-spec, nodes.local-spec.spec]
    options:
      - { id: revise, label: Revise, to: local-plan }
"#;
        let _ = yunta_domain::workflow::parse_workflow(sub_wf_src).unwrap();
        let sub_wf_digest = blobs.put(sub_wf_src.as_bytes(), 65_536).unwrap();

        let ev = |seq: u64, body: EventBody| Event {
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::example(),
            run: run_id.clone(),
            actor: Actor::engine(),
            body,
        };

        // 1. Unqualified continuing `Part::ProofFile` on a single-spec gate (`shows: [nodes.spec-a.spec]`)
        //    when disjoint `plan-b` (`beta`) is the latest plan must route to `task: alpha`.
        let unqual_part = yunta_domain::document::Part::ProofFile {
            step: TaskId::parse("alpha").unwrap(),
            path: "tests/a.rs".into(),
        };
        let events_unqual = vec![
            ev(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-b").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_b_digest,
                    session: None,
                    origin_seq: Some(1),
                },
            ),
            ev(
                2,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("spec-a").unwrap(),
                    visit: 1,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec_a_digest.clone(),
                    session: None,
                    origin_seq: Some(2),
                },
            ),
            ev(
                3,
                EventBody::DecisionOpened {
                    decision: dec_unqual.clone(),
                    decision_kind: DecisionKind::Gate,
                    node: NodePath::parse("review-spec-a").unwrap(),
                    menu: vec![DecisionOption {
                        id: OptionId::parse("approve").unwrap(),
                        label: "Approve".into(),
                        offered: true,
                        withheld_reason: None,
                        to: None,
                    }],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            ev(
                4,
                EventBody::DecisionNoted {
                    decision: dec_unqual.clone(),
                    part: unqual_part.clone(),
                    passage: None,
                    text: Some(note_digest.clone()),
                },
            ),
        ];
        let (view_unqual, _) = project_decision_view_with_slots(
            &run_id,
            &dec_unqual,
            &events_unqual,
            Some(&root_wf),
            &blobs,
            &AnswerDraft::default(),
            &RunReader::default(),
        )
        .unwrap();
        let approve = view_unqual
            .menu
            .iter()
            .find(|m| m.option.as_str() == "approve")
            .expect("approve option");
        let dest = approve
            .note_routing
            .iter()
            .find(|r| r.part == unqual_part)
            .expect("unqualified proof-file route");
        assert_eq!(dest.target_kind, "task");
        assert_eq!(dest.target_name.as_deref(), Some("alpha"));
        assert!(dest.builder_cannot_edit_proof);

        // 2. Qualified `CallInput` spec slot in a child workflow alongside a local spec must NOT
        //    inherit `local-spec` as its writer under `revise: { to: local-plan }`.
        let mut input_docs = BTreeMap::new();
        input_docs.insert(
            "parent-spec".to_string(),
            yunta_domain::event::CallInputDocument {
                doc_kind: DocumentKind::Spec,
                digest: spec_a_digest,
                source_session: None,
                origin_seq: Some(2),
            },
        );
        let slot1_input_part = yunta_domain::document::Part::QualifiedShown {
            index: 1,
            inner: Box::new(yunta_domain::document::Part::ProofFile {
                step: TaskId::parse("alpha").unwrap(),
                path: "tests/a.rs".into(),
            }),
        };
        let slot2_local_part = yunta_domain::document::Part::QualifiedShown {
            index: 2,
            inner: Box::new(yunta_domain::document::Part::ProofFile {
                step: TaskId::parse("local").unwrap(),
                path: "tests/local.rs".into(),
            }),
        };
        let events_sub = vec![
            ev(
                1,
                EventBody::CallEntered {
                    node: NodePath::parse("sub").unwrap(),
                    visit: 1,
                    workflow: yunta_domain::id::WorkflowName::parse("sub-wf").unwrap(),
                    workflow_digest: sub_wf_digest,
                    call_depth: 1,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    input_documents: input_docs,
                    prompt_files: BTreeMap::new(),
                },
            ),
            ev(
                2,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("sub/local-spec").unwrap(),
                    visit: 1,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec_local_digest,
                    session: None,
                    origin_seq: Some(2),
                },
            ),
            ev(
                3,
                EventBody::DecisionOpened {
                    decision: dec_sub.clone(),
                    decision_kind: DecisionKind::Gate,
                    node: NodePath::parse("sub/review-mixed").unwrap(),
                    menu: vec![DecisionOption {
                        id: OptionId::parse("revise").unwrap(),
                        label: "Revise".into(),
                        offered: true,
                        withheld_reason: None,
                        to: Some(NodePath::parse("sub/local-plan").unwrap()),
                    }],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            ev(
                4,
                EventBody::DecisionNoted {
                    decision: dec_sub.clone(),
                    part: slot1_input_part.clone(),
                    passage: None,
                    text: Some(note_digest.clone()),
                },
            ),
            ev(
                5,
                EventBody::DecisionNoted {
                    decision: dec_sub.clone(),
                    part: slot2_local_part.clone(),
                    passage: None,
                    text: Some(note_digest),
                },
            ),
        ];
        let (view_sub, _) = project_decision_view_with_slots(
            &run_id,
            &dec_sub,
            &events_sub,
            Some(&root_wf),
            &blobs,
            &AnswerDraft::default(),
            &RunReader::default(),
        )
        .unwrap();
        let revise = view_sub
            .menu
            .iter()
            .find(|m| m.option.as_str() == "revise")
            .expect("revise option");
        let slot1_route = revise
            .note_routing
            .iter()
            .find(|r| r.part == slot1_input_part)
            .expect("slot 1 input spec route");
        let slot2_route = revise
            .note_routing
            .iter()
            .find(|r| r.part == slot2_local_part)
            .expect("slot 2 local spec route");
        assert_eq!(slot1_route.target_kind, "node");
        assert_eq!(
            slot1_route.target_name.as_deref(),
            Some("sub/local-plan"),
            "forwarded input spec slot must route to option `to`, not steal unrelated `sub/local-spec`"
        );
        assert_eq!(slot2_route.target_kind, "node");
        assert_eq!(slot2_route.target_name.as_deref(), Some("sub/local-spec"));
    }

    #[test]
    fn child_decision_with_unreadable_call_workflow_never_falls_back_to_colliding_root_gate() {
        let tmp = tempfile::tempdir().unwrap();
        let blobs = LocalBlobStore::open(tmp.path().join("objects")).unwrap();
        let run_id = RunId::from_parts(301, 1);
        let dec_id = DecisionId::from_parts(301, 2);

        // Root workflow has a colliding gate named `review` that shows a root plan and routes
        // `revise` to `root-plan`.
        let root_wf = yunta_domain::workflow::parse_workflow(
            r#"version: 1
description: Root workflow with colliding gate name
defaults:
  on_failure: { "*": ask }
nodes:
  root-plan:
    kind: agent
    prompt: "p"
    outputs:
      tasks: tasks
  review:
    kind: gate
    ask: always
    after: [root-plan]
    shows: [nodes.root-plan.tasks]
    options:
      - { id: revise, label: Revise, to: root-plan }
"#,
        )
        .unwrap();

        let note_digest = blobs.put(b"child note", 65_536).unwrap();
        let ev = |seq: u64, body: EventBody| Event {
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::example(),
            run: run_id.clone(),
            actor: Actor::engine(),
            body,
        };
        // Child call `sub` records a missing workflow blob digest, then opens colliding `sub/review`.
        let events = vec![
            ev(
                1,
                EventBody::CallEntered {
                    node: NodePath::parse("sub").unwrap(),
                    visit: 1,
                    workflow: yunta_domain::id::WorkflowName::parse("sub-wf").unwrap(),
                    workflow_digest: Digest::of_bytes(b"missing-child-workflow-blob"),
                    call_depth: 1,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    input_documents: BTreeMap::new(),
                    prompt_files: BTreeMap::new(),
                },
            ),
            ev(
                2,
                EventBody::DecisionOpened {
                    decision: dec_id.clone(),
                    decision_kind: DecisionKind::Gate,
                    node: NodePath::parse("sub/review").unwrap(),
                    menu: vec![DecisionOption {
                        id: OptionId::parse("revise").unwrap(),
                        label: "Revise".into(),
                        offered: true,
                        withheld_reason: None,
                        to: Some(NodePath::parse("sub/work").unwrap()),
                    }],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            ev(
                3,
                EventBody::DecisionNoted {
                    decision: dec_id.clone(),
                    part: yunta_domain::document::Part::Plan,
                    passage: None,
                    text: Some(note_digest),
                },
            ),
        ];

        let (view, slot_ctx) = project_decision_view_with_slots(
            &run_id,
            &dec_id,
            &events,
            Some(&root_wf),
            &blobs,
            &AnswerDraft::default(),
            &RunReader::default(),
        )
        .unwrap();
        assert!(
            slot_ctx.shown_slots.is_empty(),
            "missing child workflow blob must NOT inherit colliding root gate's `shows:` slots"
        );
        let revise = view
            .menu
            .iter()
            .find(|m| m.option.as_str() == "revise")
            .expect("revise option");
        assert!(
            revise.note_routing.is_empty(),
            "missing child workflow blob must NOT fall back to colliding root gate's note routing"
        );
    }
}
