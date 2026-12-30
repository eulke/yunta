//! Pure deterministic scheduler (`next(&RunState, &CheckedWorkflow) -> Vec<Step>`)
//! and in-memory pure driver for exhaustive log-cut replay and route testing.
//!
//! `next` never reads the clock, disk, or environment. Calling `next` twice on
//! identical state returns the exact same [`Step`] sequence with identical [`StepId`]s.

use std::collections::{BTreeMap, BTreeSet};

use crate::check::CheckedWorkflow;
use crate::document::{DocumentKind, FindingSeverity};
use crate::event::{
    Actor, CapKind, DecisionKind, DecisionOption, DecisionResolutionHow, Event, EventBody, Failure,
    LimitStop, RouteRule, RoutingDecision, RunOutcome, RunStatus, TaskRef,
};
use crate::expr::{
    eval_expr, eval_fits, ExprError, ExprValue, FitsOutcome, MapValueEnv, RefPath, ValueEnv,
};
use crate::fold::{RunState, Work};
use crate::grant::GrantProposal;
use crate::id::{
    DecisionId, Digest, GateId, InputName, NodeId, NodePath, OptionId, OutputName, RunId, Seq,
    StepId, StepKind, Timestamp,
};
use crate::ingestion::facts_in;
use crate::spend::Prices;
use crate::visits::Visits;
use crate::workflow::{FailureRoute, InputType, NodeKind, OutputType, ReadKind, WorkflowInput};

/// Closed set of pure steps returned by [`next`] for the engine to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    LeaseTree {
        step: StepId,
        node: NodePath,
        writable: bool,
    },
    ReleaseTree {
        step: StepId,
    },
    ProvisionEnv {
        step: StepId,
        node: NodePath,
        env_name: crate::id::EnvName,
    },
    ReleaseEnv {
        step: StepId,
        env_name: crate::id::EnvName,
    },
    CheckpointToBlob {
        step: StepId,
        node: NodePath,
    },
    RunAgent {
        step: StepId,
        node: NodePath,
        visit: u32,
    },
    RunCommand {
        step: StepId,
        node: NodePath,
        visit: u32,
    },
    RunCall {
        step: StepId,
        node: NodePath,
        visit: u32,
    },
    RunTasks {
        step: StepId,
        node: NodePath,
        visit: u32,
    },
    OpenGate {
        step: StepId,
        node: NodePath,
        visit: u32,
        menu: Vec<DecisionOption>,
        auto_answer: Option<(OptionId, DecisionResolutionHow)>,
        discarded_auto: Option<String>,
    },
    ReopenGate {
        step: StepId,
        gate: GateId,
        from: OptionId,
        to: OptionId,
        menu: Vec<DecisionOption>,
        auto_by_fit: bool,
    },
    RouteFailure {
        step: StepId,
        from: NodePath,
        to: NodePath,
        round: u32,
        rule: RouteRule,
    },
    OpenFailureDecision {
        step: StepId,
        node: NodePath,
        failure: Failure,
        menu: Vec<DecisionOption>,
    },
    ResolveExpiredDecision {
        step: StepId,
        decision: DecisionId,
        option: OptionId,
    },
    DeliveryJudge {
        step: StepId,
        commit: String,
        delivery_point: String,
        /// Whether the work answers to the checks of every workflow of the run and not only of the
        /// one it is in: at the end of the run, and before any pull request, which takes it out.
        includes_enclosing_invariants: bool,
    },
    OpenPullRequest {
        step: StepId,
        node: NodePath,
        visit: u32,
    },
    Finish {
        step: StepId,
        outcome: RunOutcome,
    },
}

/// Expiry can select only an offered option on a gate with no outstanding notes.
#[must_use]
pub fn expiry_option<'a>(
    open: &crate::fold::OpenDecision,
    plan: &'a CheckedWorkflow,
) -> Option<&'a OptionId> {
    if !open.notes.is_empty()
        || !matches!(open.kind, DecisionKind::Gate | DecisionKind::PullRequest)
    {
        return None;
    }
    let id = open.node.leaf();
    let NodeKind::Gate(gate) = &plan.workflow.nodes.get(&id)?.kind else {
        return None;
    };
    let (_, option) = gate.on_expiry.as_ref()?;
    open.menu
        .iter()
        .any(|m| m.id == *option && m.offered)
        .then_some(option)
}

/// A diff on the path to a writer is a preview of work so far. It must
/// still pass project guards and invariants, but it cannot certify delivery.
pub fn precedes_edits(gate: &NodeId, plan: &CheckedWorkflow, state: &RunState) -> bool {
    let walk = resolve_walk(state, plan);
    plan.workflow.nodes.iter().any(|(id, node)| {
        plan.can_edit(id, node)
            && (walk.active.contains(id) || walk.unresolved.contains(id))
            && plan.ancestors(id).contains(gate)
    })
}

/// Publishing a document or approving it can add checks to an unchanged tree.
/// A final gate showing only the diff can reuse its preceding judgment.
/// A check before a new implementation cannot certify the finished work.
fn needs_delivery_judgment(state: &RunState, plan: &CheckedWorkflow, publishing: bool) -> bool {
    if !state.has_changes() {
        return false;
    }
    let Some(at) = state.delivery_judgments.get(&state.head_commit) else {
        return true;
    };
    if publishing && !at.includes_enclosing_invariants {
        return true;
    }
    let obligation = |kind: &OutputType| {
        matches!(
            kind,
            OutputType::Document(DocumentKind::Tasks | DocumentKind::Spec)
        )
    };
    let newer = |id: &NodeId| {
        state
            .nodes
            .get(&NodePath::from_node(id))
            .and_then(|visit| visit.last_finished_seq)
            .is_some_and(|seq| seq > at.at.get())
    };
    plan.workflow.nodes.iter().any(|(id, node)| {
        match &node.kind {
            NodeKind::Gate(gate) => {
                let approves = gate.shows.iter().any(|read| {
                    let ReadKind::NodeOutput { node, output, .. } = &read.kind else {
                        return matches!(read.kind, ReadKind::Input { .. });
                    };
                    plan.declared_outputs_for(node).get(output).is_some_and(obligation)
                });
                // A predicate producer can put an earlier approval back
                // in the walk without a new answer at the gate itself.
                (approves && (newer(id) || plan.ancestors(id).iter().any(newer)))
                    || (newer(id)
                        && gate.shows.iter().any(|r| r.kind == ReadKind::Changes)
                        // The answer can exclude a previously possible writer.
                        // Invalidate every possible preview, including that case.
                        && plan.workflow.nodes.iter().any(|(writer, node)| {
                            plan.can_edit(writer, node) && !node.common.standby && plan.ancestors(writer).contains(id)
                        }))
            }
            NodeKind::Agent(agent) => newer(id) && agent.outputs.values().any(obligation),
            NodeKind::Tasks(_) | NodeKind::Call(_) => newer(id),
            _ => false,
        }
    })
}

/// Every entry to a delivery point checks the same obligations, including
/// a route directly from an intermediate diff to a standby publisher.
fn judgment_before(
    id: &NodeId,
    kind: &NodeKind,
    state: &RunState,
    plan: &CheckedWorkflow,
    is_subworkflow: bool,
) -> Option<Step> {
    let publishing = matches!(kind, NodeKind::PullRequest(pr) if pr.publishes());
    let delivery = publishing
        || matches!(kind, NodeKind::Gate(g) if g.shows.iter().any(|r| r.kind == ReadKind::Changes));
    if !delivery || !needs_delivery_judgment(state, plan, publishing) {
        return None;
    }
    let path = NodePath::from_node(id);
    Some(Step::DeliveryJudge {
        step: StepId::derive(
            &path,
            state.nodes.get(&path).map_or(1, |s| s.visits + 1),
            None,
            StepKind::DeliveryJudge,
            1,
        ),
        commit: state.head_commit.clone(),
        delivery_point: id.as_str().to_string(),
        includes_enclosing_invariants: publishing || !is_subworkflow,
    })
}

/// Pure scheduler computing the exact next [`Step`]s from `state` and `plan`.
pub fn next(state: &RunState, plan: &CheckedWorkflow) -> Vec<Step> {
    next_inner(state, plan, false)
}

/// Pure scheduler for an active `kind: call` sub-workflow frame.
///
/// Defers releasing run-wide ephemeral environments to the enclosing root workflow and runs
/// end-of-call delivery judgment only when the called workflow declares its own invariants.
pub fn next_for_call(state: &RunState, plan: &CheckedWorkflow) -> Vec<Step> {
    next_inner(state, plan, true)
}

/// The steps of `plan` a run goes on with as soon as nobody holds it: their conditions hold and
/// what they wait for is settled. Not [`next`], which starts nothing while a decision is open.
#[must_use]
pub fn ready_steps(state: &RunState, plan: &CheckedWorkflow) -> Vec<NodeId> {
    let walk = resolve_walk(state, plan);
    let progress = walk_progress(state, plan, &walk.active);
    let steps = plan.topo_order.iter();
    steps
        .filter(|id| is_ready(id, state, &progress))
        .cloned()
        .collect()
}

/// Whether every step of `plan` that runs has run, so that only its last checks are left. Not
/// [`next`], which says nothing while a decision is open.
#[must_use]
pub fn is_walked(state: &RunState, plan: &CheckedWorkflow) -> bool {
    let walk = resolve_walk(state, plan);
    let progress = walk_progress(state, plan, &walk.active);
    let mut visits = state.nodes.values();
    walk.unresolved.is_empty()
        && !progress
            .values()
            .any(|visit| matches!(visit, Visit::Ready | Visit::AtRest))
        && !visits
            .any(|visit| visit.work.is_open() || visit.owed_by_route || visit.last_failed.is_some())
}

fn is_ready(id: &NodeId, state: &RunState, progress: &BTreeMap<NodeId, Visit>) -> bool {
    let visit = state.nodes.get(&NodePath::from_node(id));
    // One that rests and is ready worked from what was written again since, and begins anew.
    matches!(progress.get(id), Some(Visit::Ready))
        && !visit.is_some_and(|visit| visit.in_flight() || visit.last_failed.is_some())
}

/// Projects a parent [`RunState`] into the child-relative view for an active `call` frame
/// at `call_path` so the same deterministic scheduler can drive nested sub-workflows.
pub fn project_call_state(
    root_state: &RunState,
    call_path: &NodePath,
    frame: &crate::fold::ActiveCallFrame,
) -> RunState {
    let mut nodes = BTreeMap::new();
    for (path, ns) in &root_state.nodes {
        if let Some(rel) = path.strip_prefix(call_path) {
            if rel.depth() == 1 {
                nodes.insert(rel, ns.clone());
            }
        }
    }

    // The path this call knows a node by. The node of another call keeps its own.
    let known_as = |node: &NodePath| node.strip_prefix(call_path).unwrap_or_else(|| node.clone());
    let within = |task: &TaskRef| TaskRef {
        node: known_as(&task.node),
        ..task.clone()
    };
    let mut open_decisions = BTreeMap::new();
    let mut expired_decisions = BTreeSet::new();
    for (did, od) in &root_state.open_decisions {
        if let Some(rel) = od.node.strip_prefix(call_path) {
            if rel.depth() == 1 {
                let mut child_od = od.clone();
                child_od.node = rel;
                child_od.about = od.about.as_ref().map(within);
                open_decisions.insert(did.clone(), child_od);
                if root_state.expired_decisions.contains(did) {
                    expired_decisions.insert(did.clone());
                }
                continue;
            }
        }
        // Keep non-local open decisions visible so the child scheduler waits instead of advancing
        // when one asks about the run.
        open_decisions.insert(did.clone(), od.clone());
    }

    let mut active_sessions = BTreeMap::new();
    for (sid, path) in &root_state.active_sessions {
        if let Some(rel) = path.strip_prefix(call_path) {
            active_sessions.insert(sid.clone(), rel);
        }
    }

    let mut held_tasks = root_state.held_tasks.clone();
    for held in held_tasks.values_mut() {
        held.task = within(&held.task);
    }

    let writer_lease_held_by = root_state
        .writer_lease_held_by
        .as_ref()
        .and_then(|p| p.strip_prefix(call_path));
    let step_in_the_tree = root_state.tree_kept_by().map(known_as);

    // A grant to the whole run stays the run's; a grant to a node of this call reads under the
    // path the call knows the node by; a grant to any other node is not this call's.
    let grants = root_state
        .grants
        .iter()
        .filter_map(|(scope, amount)| {
            let node = match &scope.node {
                None => None,
                Some(path) => Some(
                    path.strip_prefix(call_path)
                        .filter(|rel| rel.depth() == 1)?,
                ),
            };
            Some((
                crate::grant::GrantScope {
                    cap: scope.cap,
                    node,
                },
                *amount,
            ))
        })
        .collect();

    RunState {
        run_id: root_state.run_id.clone(),
        follows: root_state.follows.clone(),
        project: root_state.project.clone(),
        target: root_state.target.clone(),
        workflow: Some(frame.workflow.clone()),
        workflow_digest: Some(frame.workflow_digest.clone()),
        project_config_blob: root_state.project_config_blob.clone(),
        remote_caller: root_state.remote_caller,
        config: root_state.config.clone(),
        status: root_state.status,
        stop_reason: root_state.stop_reason.clone(),
        outcome: root_state.outcome,
        receipt: root_state.receipt.clone(),
        base_sha: root_state.base_sha.clone(),
        head_commit: root_state.head_commit.clone(),
        pull_request: root_state.pull_request.clone(),
        last_seq: root_state.last_seq,
        last_at: root_state.last_at,
        has_unknown_event: root_state.has_unknown_event,
        inputs: frame.inputs.clone(),
        given_gates: frame.given_gates.clone(),
        gates: frame.gates.clone(),
        nodes,
        open_decisions,
        parked_sessions: root_state.parked_sessions.clone(),
        active_sessions,
        active_leases: root_state.active_leases.clone(),
        deadlines: root_state.deadlines.clone(),
        held_tasks,
        outside_plan: root_state.outside_plan.clone(),
        grants,
        open_findings: root_state.open_findings.clone(),
        delivery_judgments: frame.delivery_judgments.clone(),
        // The run answers for them, and says so before it asks the walk inside a call.
        red_checks: None,
        allocations: root_state.allocations.clone(),
        partial_usage: root_state.partial_usage.clone(),
        // The whole run's, which is what its limit counts.
        sessions: root_state.sessions.clone(),
        expired_decisions,
        total_node_visits: root_state.total_node_visits,
        // Their paths are the ones of the run, and the walk inside a call asks for none of them.
        visits: Visits::default(),
        writer_lease_held_by,
        step_in_the_tree,
        bound_branch: root_state.bound_branch.clone(),
        knowledge_pins: root_state.knowledge_pins.clone(),
        external_refs: root_state.external_refs.clone(),
        effective_level: root_state.effective_level,
        active_environments: root_state.active_environments.clone(),
        spend_project: root_state.spend_project.clone(),
        changed_paths: root_state.changed_paths.clone(),
        ask_always: root_state.ask_always,
        agent_profile_overrides: root_state.agent_profile_overrides.clone(),
        models: root_state.models.clone(),
        taken_seats: root_state.taken_seats.clone(),
        merge_repair_item_id: root_state.merge_repair_item_id.clone(),
        worker_interruptions: root_state.worker_interruptions.clone(),
        active_calls: BTreeMap::new(),
    }
}

/// Qualifies every child-relative [`NodePath`] and [`StepId`] inside `step` beneath `call_path`,
/// preserving monotonically increasing visit numbers across repeated call invocations.
pub fn prefix_step(call_path: &NodePath, call_visit: u32, step: Step) -> Step {
    let prefix_menu = |menu: Vec<DecisionOption>| -> Vec<DecisionOption> {
        menu.into_iter()
            .map(|mut opt| {
                if let Some(target) = opt.to {
                    opt.to = Some(call_path.join_path(&target));
                }
                opt
            })
            .collect()
    };
    match step {
        Step::LeaseTree {
            step,
            node,
            writable,
        } => {
            let full = call_path.join_path(&node);
            Step::LeaseTree {
                step: step.with_call_prefix(call_path),
                node: full,
                writable,
            }
        }
        Step::ReleaseTree { step } => Step::ReleaseTree { step },
        Step::ProvisionEnv {
            step,
            node,
            env_name,
        } => {
            let full = call_path.join_path(&node);
            Step::ProvisionEnv {
                step: step.with_call_prefix(call_path),
                node: full,
                env_name,
            }
        }
        Step::ReleaseEnv { step, env_name } => Step::ReleaseEnv { step, env_name },
        Step::CheckpointToBlob { step, node } => {
            let full = call_path.join_path(&node);
            Step::CheckpointToBlob {
                step: step.with_call_prefix(call_path),
                node: full,
            }
        }
        Step::RunAgent { node, visit, .. } => {
            let full = call_path.join_path(&node);
            Step::RunAgent {
                step: StepId::derive(&full, visit, None, StepKind::Turn, 1),
                node: full,
                visit,
            }
        }
        Step::RunCommand { node, visit, .. } => {
            let full = call_path.join_path(&node);
            Step::RunCommand {
                step: StepId::derive(&full, visit, None, StepKind::Command, 1),
                node: full,
                visit,
            }
        }
        Step::RunCall { node, visit, .. } => {
            let full = call_path.join_path(&node);
            Step::RunCall {
                step: StepId::derive(&full, visit, None, StepKind::Call, 1),
                node: full,
                visit,
            }
        }
        Step::RunTasks { node, visit, .. } => {
            let full = call_path.join_path(&node);
            Step::RunTasks {
                step: StepId::derive(&full, visit, None, StepKind::Turn, 1),
                node: full,
                visit,
            }
        }
        Step::OpenGate {
            node,
            visit,
            menu,
            auto_answer,
            discarded_auto,
            ..
        } => {
            let full = call_path.join_path(&node);
            Step::OpenGate {
                step: StepId::derive(&full, visit, None, StepKind::Decision, 1),
                node: full,
                visit,
                menu: prefix_menu(menu),
                auto_answer,
                discarded_auto,
            }
        }
        Step::ReopenGate {
            step,
            gate,
            from,
            to,
            menu,
            auto_by_fit,
        } => Step::ReopenGate {
            step,
            gate,
            from,
            to,
            menu: prefix_menu(menu),
            auto_by_fit,
        },
        Step::RouteFailure {
            step,
            from,
            to,
            round,
            rule,
        } => {
            let full_from = call_path.join_path(&from);
            let full_to = call_path.join_path(&to);
            Step::RouteFailure {
                step: step.with_call_prefix(call_path),
                from: full_from,
                to: full_to,
                round,
                rule,
            }
        }
        Step::OpenFailureDecision {
            step,
            node,
            failure,
            menu,
        } => {
            let full = call_path.join_path(&node);
            Step::OpenFailureDecision {
                step: step.with_call_prefix(call_path),
                node: full,
                failure,
                menu: prefix_menu(menu),
            }
        }
        Step::ResolveExpiredDecision {
            step,
            decision,
            option,
        } => Step::ResolveExpiredDecision {
            step,
            decision,
            option,
        },
        Step::DeliveryJudge {
            step,
            commit,
            delivery_point,
            includes_enclosing_invariants,
        } => {
            let dp = format!("{}/{delivery_point}", call_path.as_str());
            let dp_node = NodePath::parse(&dp).unwrap_or_else(|_| call_path.clone());
            let prefixed_step = if step.as_str().starts_with("run:") {
                StepId::derive(
                    &dp_node,
                    call_visit.max(1),
                    None,
                    StepKind::DeliveryJudge,
                    1,
                )
            } else {
                step.with_call_prefix(call_path)
            };
            Step::DeliveryJudge {
                step: prefixed_step,
                commit,
                delivery_point: dp,
                includes_enclosing_invariants,
            }
        }
        Step::OpenPullRequest { node, visit, .. } => {
            let full = call_path.join_path(&node);
            Step::OpenPullRequest {
                step: StepId::derive(&full, visit, None, StepKind::PullRequest, 1),
                node: full,
                visit,
            }
        }
        Step::Finish { step, outcome } => Step::Finish { step, outcome },
    }
}

fn next_inner(state: &RunState, plan: &CheckedWorkflow, is_subworkflow: bool) -> Vec<Step> {
    if state.status.is_final() || state.status == RunStatus::Stopped || state.has_unknown_event {
        return Vec::new();
    }

    // 1. Handle any expired open decisions whose `on_expiry` option is still offered and hold no notes.
    for open in state.open_decisions.values() {
        if state.expired_decisions.contains(&open.decision) {
            if let Some(exp_opt) = expiry_option(open, plan) {
                return vec![Step::ResolveExpiredDecision {
                    step: StepId::derive(
                        &open.node,
                        1,
                        None,
                        StepKind::Decision,
                        u32::try_from(state.last_seq).unwrap_or(1),
                    ),
                    decision: open.decision.clone(),
                    option: exp_opt.clone(),
                }];
            }
        }
    }

    // 2. A question about the run holds all of it. One about a step holds that step, and the node
    // that builds the plan knows which.
    if state.asks_about_the_run() {
        return Vec::new();
    }

    // 3. Resolve branch membership and remove stale values in dependency order.
    let Walk {
        env,
        active: active_walk,
        unresolved,
    } = resolve_walk(state, plan);

    // 3b. Route any failed node according to its declared `on_failure` (or `defaults.on_failure`).
    for (path, ns) in &state.nodes {
        if ns.work.is_open() {
            continue;
        }
        let Some(failure) = &ns.last_failed else {
            continue;
        };
        let Ok(nid) = NodeId::parse(path.as_str()) else {
            continue;
        };
        let Some(node) = plan.workflow.nodes.get(&nid) else {
            continue;
        };
        if let Some(step) = route_failed_node(
            &nid,
            path,
            node,
            ns,
            failure,
            state,
            plan,
            &active_walk,
            &env,
        ) {
            return vec![step];
        }
    }

    // A condition can be unknown while its producers run. Once they settle,
    // an unresolved guard must block the join just like a failed prerequisite.
    let progress = walk_progress(state, plan, &active_walk);
    for nid in &plan.topo_order {
        if unresolved.contains(nid) && progress.contains_key(nid) {
            let path = NodePath::from_node(nid);
            let visit = state.nodes.get(&path).map_or(1, |s| s.visits + 1);
            return vec![guard_failure(
                path,
                visit,
                format!("Cannot evaluate `when` for `{nid}`. Check the condition and its inputs."),
            )];
        }
    }

    // 4. Evaluate `fits` on all standing gates before starting the next node.
    for (gid, standing) in &state.gates {
        let Ok(nid) = NodeId::parse(gid.as_str()) else {
            continue;
        };
        if !active_walk.contains(&nid) {
            continue;
        }
        let Some(node) = plan.workflow.nodes.get(&nid) else {
            continue;
        };
        let NodeKind::Gate(g) = &node.kind else {
            continue;
        };
        if let Some(pos) = g.options.iter().position(|o| &o.id == standing) {
            if let Some(opt) = g.options.get(pos) {
                if let Some((_, fexpr, _)) = &opt.fits {
                    if let Ok(FitsOutcome::False) = eval_fits(fexpr, &env) {
                        for later in g.options.iter().skip(pos + 1) {
                            if later.to.is_some() {
                                continue;
                            }
                            if !option_requires_ok(later, &env) {
                                continue;
                            }
                            let eligible = match &later.fits {
                                None => true,
                                Some((_, le, _)) => {
                                    !matches!(eval_fits(le, &env), Ok(FitsOutcome::False))
                                }
                            };
                            if eligible {
                                let auto_by_fit = !state.has_changes()
                                    && !plan.ignore_given_gates
                                    && g.approvers.is_empty()
                                    && !asks_always(g, state, plan);
                                return vec![Step::ReopenGate {
                                    step: StepId::derive(
                                        &NodePath::from_node(&nid),
                                        u32::try_from(state.last_seq).unwrap_or(1),
                                        None,
                                        StepKind::Decision,
                                        1,
                                    ),
                                    gate: gid.clone(),
                                    from: standing.clone(),
                                    to: later.id.clone(),
                                    menu: reopened_menu(g, pos, &env),
                                    auto_by_fit,
                                }];
                            }
                        }
                    }
                }
            }
        }
    }

    // A node at rest goes on where it was while what it reads is what it read, and so does what it
    // left in the tree of the run. One whose plan is being written again waits for that plan.
    let goes_on = |path: &NodePath| {
        path.depth() > 1
            || matches!(
                progress.get(&path.leaf()),
                Some(Visit::AtRest | Visit::Skipped(_))
            )
    };
    let tree_kept_by = state.tree_kept_by().filter(|keeper| goes_on(keeper));

    // 5. Check standby nodes first when owed a visit by a route.
    for (nid, node) in &plan.workflow.nodes {
        if !node.common.standby || tree_kept_by.is_some() {
            continue;
        }
        let path = NodePath::from_node(nid);
        let ns = state.nodes.get(&path);
        if ns.is_some_and(|s| s.owed_by_route && !s.work.is_open()) {
            if let Some(step) = judgment_before(nid, &node.kind, state, plan, is_subworkflow) {
                return vec![step];
            }
            if let Some(asks) = out_of_visits(&path, node, 0, state) {
                return vec![asks];
            }
            let visit = ns.map_or(1, |s| s.visits + 1);
            if let Some(step) = provision_before(&path, node, visit, state) {
                return vec![step];
            }
            return vec![step_for_node(
                nid,
                node,
                visit,
                state,
                plan,
                &active_walk,
                &env,
            )];
        }
    }

    let mut writer_scheduled = state
        .writer_lease_held_by
        .as_ref()
        .is_some_and(|holder| state.nodes.get(holder).is_some_and(|ns| ns.in_flight()));

    // 5b. Go back to a node that rested, once something woke it. Its visit goes on, so it spends
    // none of the visits a person allowed.
    let mut rested = state.nodes.iter().filter(|(path, visit)| {
        let tree_is_free = !writer_scheduled && tree_kept_by.is_none_or(|keeper| keeper == *path);
        // What rests inside a call goes on with the workflow of that call.
        path.depth() == 1 && visit.work == Work::Woken && tree_is_free && goes_on(path)
    });
    if let Some((path, visit)) = rested.next() {
        let nid = path.leaf();
        if let Some(node) = plan.workflow.nodes.get(&nid) {
            let step = provision_before(path, node, visit.visits, state).unwrap_or_else(|| {
                step_for_node(&nid, node, visit.visits, state, plan, &active_walk, &env)
            });
            return vec![step];
        }
    }

    // 6. Find ready nodes in the active walk using the single "up to date" rule.
    let mut ready_steps = Vec::new();

    for nid in &plan.topo_order {
        let Some(node) = plan.workflow.nodes.get(nid) else {
            continue;
        };
        if !is_ready(nid, state, &progress) {
            continue;
        }
        let path = NodePath::from_node(nid);

        let judged_before = judgment_before(nid, &node.kind, state, plan, is_subworkflow);
        // A person can be asked beside a step that is half done in the tree of the run. Whatever
        // reads, writes or judges that tree waits.
        let only_asks = matches!(node.kind, NodeKind::Gate(_)) && judged_before.is_none();
        if tree_kept_by.is_some() && !only_asks {
            continue;
        }
        if let Some(step) = judged_before {
            return vec![step];
        }

        if node.writes_tree() || matches!(node.kind, NodeKind::Call(_)) {
            if writer_scheduled || !ready_steps.is_empty() {
                continue;
            }
            writer_scheduled = true;
        } else if writer_scheduled {
            continue;
        }

        if let Some(asks) = out_of_visits(&path, node, ready_steps.len(), state) {
            // The ones that still fit in the limit go first.
            if ready_steps.is_empty() {
                return vec![asks];
            }
            break;
        }
        let visit = state.nodes.get(&path).map_or(1, |s| s.visits + 1);
        if let Some(step) = provision_before(&path, node, visit, state) {
            return vec![step];
        }
        ready_steps.push(step_for_node(
            nid,
            node,
            visit,
            state,
            plan,
            &active_walk,
            &env,
        ));
    }

    if !ready_steps.is_empty() {
        return ready_steps;
    }

    // 7. If any node is still in flight or failed (awaiting route handling), emit nothing.
    if state
        .nodes
        .values()
        .any(|s| s.work.is_open() || s.last_failed.is_some())
    {
        return Vec::new();
    }

    // 8. Final delivery judgment at `end` when changes exist and have not been judged.
    if (!is_subworkflow || !plan.invariants.is_empty())
        && needs_delivery_judgment(state, plan, false)
    {
        return vec![Step::DeliveryJudge {
            step: StepId::run_level(StepKind::DeliveryJudge, 1),
            commit: state.head_commit.clone(),
            delivery_point: "end".to_string(),
            includes_enclosing_invariants: !is_subworkflow,
        }];
    }

    // 8b. Release any provisioned ephemeral environments before finishing the root run.
    if !is_subworkflow && !state.active_environments.is_empty() {
        return state
            .active_environments
            .keys()
            .enumerate()
            .map(|(idx, env_name)| Step::ReleaseEnv {
                step: StepId::run_level(
                    StepKind::ReleaseEnv,
                    u32::try_from(idx.saturating_add(1)).unwrap_or(u32::MAX),
                ),
                env_name: env_name.clone(),
            })
            .collect();
    }

    // 9. Every active node is up to date -> finish run.
    let outcome = if state.has_changes() {
        RunOutcome::Delivered
    } else {
        RunOutcome::NoChanges
    };
    vec![Step::Finish {
        step: StepId::run_level(StepKind::Finish, 1),
        outcome,
    }]
}

/// Provisions the environment `node` runs in, when nobody did yet.
fn provision_before(
    path: &NodePath,
    node: &crate::workflow::Node,
    visit: u32,
    state: &RunState,
) -> Option<Step> {
    let env_name = node_required_environment(node, &state.config)?;
    (!state.active_environments.contains_key(&env_name)).then(|| Step::ProvisionEnv {
        step: StepId::derive(path, visit, None, StepKind::ProvisionEnv, 1),
        node: path.clone(),
        env_name,
    })
}

/// Returns the ephemeral environment required before executing `node`, checking both
/// the node's own `environment:` field and (for command nodes) the referenced command spec.
#[must_use]
pub fn node_required_environment(
    node: &crate::workflow::Node,
    config: &crate::config::RunConfig,
) -> Option<crate::id::EnvName> {
    match &node.kind {
        NodeKind::Agent(a) => a.environment.clone(),
        NodeKind::Tasks(t) => t.environment.clone(),
        NodeKind::Command(c) => c.environment.clone().or_else(|| {
            c.run
                .as_ref()
                .and_then(|(_, cmd)| config.commands.get(cmd))
                .and_then(|spec| spec.environment.clone())
        }),
        NodeKind::Gate(_) | NodeKind::PullRequest(_) | NodeKind::Call(_) => None,
    }
}

/// Validates and decodes one raw workflow input string against a declared `kind` and enum `values`.
/// File inputs can include a trailing newline. Preserve whitespace in text.
pub fn input_value_for_parts(
    kind: InputType,
    values: &[String],
    raw: &str,
) -> Result<ExprValue, &'static str> {
    match kind {
        InputType::Bool => raw
            .trim()
            .parse()
            .map(ExprValue::Bool)
            .map_err(|_| "true or false"),
        InputType::Int => raw
            .trim()
            .parse()
            .map(ExprValue::Int)
            .map_err(|_| "an integer"),
        InputType::Document(DocumentKind::Tasks) => {
            serde_json::from_str::<crate::plan::PlanDocument>(raw)
                .map(|doc| {
                    ExprValue::DocumentCount(i64::try_from(doc.steps.len()).unwrap_or(i64::MAX))
                })
                .map_err(|_| "a tasks document in JSON")
        }
        InputType::Document(DocumentKind::Findings) => serde_json::from_str::<
            crate::document::FindingsDocument,
        >(raw)
        .map(|doc| ExprValue::DocumentCount(i64::try_from(doc.findings.len()).unwrap_or(i64::MAX)))
        .map_err(|_| "a findings document in JSON"),
        InputType::Enum if !values.iter().any(|value| value == raw) => {
            Err("one of the declared enum values")
        }
        InputType::Text | InputType::Enum | InputType::Document(_) => {
            Ok(ExprValue::Text(raw.to_string()))
        }
    }
}

/// File inputs can include a trailing newline. Preserve whitespace in text.
pub fn input_value(input: &WorkflowInput, raw: &str) -> Result<ExprValue, &'static str> {
    input_value_for_parts(input.kind, &input.values, raw)
}

/// The original positions of visible document reads in a gate. Positions
/// stay stable when a conditional read disappears, including across calls.
#[derive(Default)]
pub struct GateOutputs(BTreeSet<usize>);

impl GateOutputs {
    /// Whether a read at this zero-based position belongs to the decision.
    pub fn includes(&self, slot: usize) -> bool {
        self.0.contains(&slot)
    }
}

/// No explicit sources permits the implicit display. An empty selection
/// excludes every explicit document without falling back to another one.
pub fn gate_outputs(
    gate: &crate::workflow::GateNode,
    env: Option<&MapValueEnv>,
) -> Option<GateOutputs> {
    let mut sources = None;
    for (slot, read) in gate.shows.iter().enumerate() {
        let key = match &read.kind {
            ReadKind::NodeOutput {
                node,
                output,
                optional,
            } => optional.then(|| format!("nodes.{node}.{output}")),
            ReadKind::Input { name, optional } => optional.then(|| format!("inputs.{name}")),
            _ => continue,
        };
        let selected = sources.get_or_insert_with(GateOutputs::default);
        if key.is_some_and(|key| {
            matches!(
                env.and_then(|values| values.values.get(&key)),
                None | Some(ExprValue::Absent)
            )
        }) {
            continue;
        }
        if read.when.as_ref().is_none_or(|condition| {
            env.is_some_and(|values| {
                matches!(
                    eval_expr(condition, values),
                    Ok(Some(ExprValue::Bool(true)))
                )
            })
        }) {
            selected.0.insert(slot);
        }
    }
    sources
}

/// Builds a [`MapValueEnv`] containing typed run inputs, built-in run/project/workflow/work_item/vars
/// roots, resolved gate choices, accepted node outputs, recommender-skipped absences, and open-finding counts.
pub fn value_env_from_state(state: &RunState, plan: &CheckedWorkflow) -> MapValueEnv {
    resolve_walk(state, plan).env
}

/// Explain membership with the same facts and topological ordering used for execution.
/// An unresolved condition can still enter the walk once its producer completes.
pub fn excluded_reasons(
    state: &RunState,
    plan: &CheckedWorkflow,
) -> BTreeMap<NodePath, &'static str> {
    let walk = resolve_walk(state, plan);
    plan.workflow
        .nodes
        .iter()
        .filter_map(|(id, node)| {
            let path = NodePath::from_node(id);
            let reason = if node.is_invariant() {
                "checked at delivery"
            } else if node.common.standby {
                if state
                    .nodes
                    .get(&path)
                    .is_some_and(|n| n.work.is_open() || n.owed_by_route)
                {
                    return None;
                }
                "standby"
            } else if walk.unresolved.contains(id) {
                "waiting for a condition"
            } else if walk.active.contains(id) {
                return None;
            } else if is_recommender_skipped(id, node, state, plan) {
                "a decision already supplies the answer"
            } else if when_matches(node, &walk.env) == Some(false) {
                "condition is false or its operand is absent"
            } else {
                "required input is outside this branch"
            };
            Some((path, reason))
        })
        .collect()
}

/// Returns the set of node IDs active on the current walk of `plan` under `state`.
/// Excluded branch nodes are omitted so stale outputs from prior branches cannot be exported.
pub fn active_walk_nodes(state: &RunState, plan: &CheckedWorkflow) -> BTreeSet<NodeId> {
    resolve_walk(state, plan).active
}

/// Edits cannot cancel the checks that authorize them. Re-evaluate membership
/// with the paths known at entry or approval, retaining current routing,
/// published outputs and open findings so later decisions still take effect.
pub fn retains_checks(
    state: &RunState,
    plan: &CheckedWorkflow,
    node: &NodeId,
    history: &[Event],
) -> bool {
    if plan
        .workflow
        .nodes
        .get(node)
        .is_some_and(|n| n.common.standby)
        || resolve_walk(state, plan).active.contains(node)
    {
        return true;
    }
    if state.changed_paths.is_empty() {
        return false;
    }
    let paths = history
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::TreeAudited { changed_paths, .. } => Some(changed_paths),
            _ => None,
        })
        .flatten()
        .cloned()
        .collect::<BTreeSet<_>>();
    paths != state.changed_paths
        && resolve_walk_with_paths(state, plan, &paths)
            .active
            .contains(node)
}

/// The nodes of `plan` that no walk of a run started with `inputs` enters: a node whose `when:`
/// reads the run's inputs alone and is false for them, and a node that requires a read from such
/// a node. A run's inputs never change, so every walk excludes these nodes, and neither a failure
/// route nor a gate option starts a node outside the walk.
/// Not [`excluded_reasons`], which explains one walk: a gate's answer, an output, the changed
/// paths and the open findings exclude a node now that a later walk may enter. A standby node
/// and an invariant run outside the walk, so neither is ever in this set.
#[must_use]
pub fn nodes_inputs_rule_out(
    plan: &CheckedWorkflow,
    inputs: &BTreeMap<String, String>,
) -> BTreeSet<NodeId> {
    let env = input_env(inputs, plan);
    let mut ruled_out = BTreeSet::new();
    for id in &plan.topo_order {
        let Some(node) = plan.workflow.nodes.get(id) else {
            continue;
        };
        if node.common.standby || node.is_invariant() {
            continue;
        }
        let needs_a_ruled_out_node = plan
            .forward_deps
            .get(id)
            .into_iter()
            .flatten()
            .any(|dep| plan.has_required_read(id, dep) && ruled_out.contains(dep));
        let false_for_the_inputs =
            when_reads_inputs_alone(node) && when_matches(node, &env) == Some(false);
        if needs_a_ruled_out_node || false_for_the_inputs {
            ruled_out.insert(id.clone());
        }
    }
    ruled_out
}

/// Whether the node's `when:` is a function of the run's inputs: every reference names an input
/// and no call counts the open findings, which change while the run lives.
fn when_reads_inputs_alone(node: &crate::workflow::Node) -> bool {
    let Some((_, expr, _)) = &node.common.when else {
        return false;
    };
    let mut refs = Vec::new();
    crate::expr::collect_refs(expr, &mut refs);
    refs.iter().all(|path| path.root == "inputs") && !crate::expr::expr_calls_open(expr)
}

pub(crate) struct Walk {
    pub(crate) env: MapValueEnv,
    pub(crate) active: BTreeSet<NodeId>,
    pub(crate) unresolved: BTreeSet<NodeId>,
}

/// Apply declared types and defaults to the raw inputs of a run or simulation.
pub(crate) fn input_env(inputs: &BTreeMap<String, String>, plan: &CheckedWorkflow) -> MapValueEnv {
    let mut env = MapValueEnv::default();
    for (k, v) in inputs {
        let is_declared = InputName::parse(k)
            .ok()
            .is_some_and(|id| plan.workflow.inputs.contains_key(&id));
        if !is_declared {
            env.values
                .insert(format!("inputs.{k}"), ExprValue::Text(v.clone()));
        }
    }
    for (name, input) in &plan.workflow.inputs {
        let Some(raw) = inputs.get(name.as_str()).or(input.default.as_ref()) else {
            continue;
        };
        if let Ok(value) = input_value(input, raw) {
            env.values.insert(format!("inputs.{name}"), value);
        }
    }

    env
}

fn resolve_walk(state: &RunState, plan: &CheckedWorkflow) -> Walk {
    resolve_walk_with_paths(state, plan, &state.changed_paths)
}

fn resolve_walk_with_paths(
    state: &RunState,
    plan: &CheckedWorkflow,
    paths: &BTreeSet<String>,
) -> Walk {
    resolve_conditions(
        plan,
        known_values(state, plan, paths),
        |_, node, env| when_matches(node, env),
        |nid, node| is_recommender_skipped(nid, node, state, plan),
    )
}

/// The walk of the run with each gate it has not answered yet taken as answered by the start,
/// where that answer settles the gate. A condition the run's own work turned false leaves no step
/// out: one that ran stays, and one that did not is unresolved until the run ends. Not
/// [`resolve_walk`], which schedules: there an answer counts once the run reaches its gate, and a
/// condition is what it is now.
pub(crate) fn foreseen_walk(state: &RunState, plan: &CheckedWorkflow) -> Walk {
    let mut env = known_values(state, plan, &state.changed_paths);
    for (id, node) in &plan.workflow.nodes {
        let NodeKind::Gate(gate) = &node.kind else {
            continue;
        };
        if let Some(answer) = standing_given_answer(id, gate, state, plan) {
            env.values
                .entry(format!("gates.{id}"))
                .or_insert_with(|| ExprValue::Text(answer.id.to_string()));
        }
    }
    let has_run = |id: &NodeId| {
        let visit = state.nodes.get(&NodePath::from_node(id));
        visit.is_some_and(|visit| visit.last_finished_visit.is_some())
    };
    resolve_conditions(
        plan,
        env,
        |id, node, env| match when_matches(node, env) {
            Some(false) => match when_matches(node, &BeforeTheWork(env)) {
                None if has_run(id) => Some(true),
                None if state.status.is_final() => Some(false),
                foreseen => foreseen,
            },
            now => now,
        },
        |nid, node| is_recommender_skipped(nid, node, state, plan),
    )
}

/// The values of a run whose own work says nothing yet: neither the paths it changed nor the
/// findings it has open.
struct BeforeTheWork<'a>(&'a MapValueEnv);

impl ValueEnv for BeforeTheWork<'_> {
    fn get_ref(&self, path: &RefPath) -> Option<ExprValue> {
        let the_paths_it_changed = path.root == "run" && path.segments == ["changed"];
        (!the_paths_it_changed)
            .then(|| self.0.get_ref(path))
            .flatten()
    }

    fn open_findings(&self, _: FindingSeverity) -> Option<i64> {
        None
    }
}

/// Every value a condition of the run can read: its inputs, its answers, what its nodes gave.
fn known_values(state: &RunState, plan: &CheckedWorkflow, paths: &BTreeSet<String>) -> MapValueEnv {
    let mut env = input_env(&state.inputs, plan);
    env.values.insert(
        "run.changed".to_string(),
        ExprValue::Paths(paths.iter().cloned().collect()),
    );
    env.values.insert(
        "run.base".to_string(),
        ExprValue::Text(state.base_sha.clone()),
    );
    env.values.insert(
        "run.short_id".to_string(),
        ExprValue::Text(
            state
                .run_id
                .as_ref()
                .map(|r| r.short_id().to_string())
                .unwrap_or_default(),
        ),
    );
    env.values.insert(
        "project.slug".to_string(),
        ExprValue::Text(
            state
                .spend_project
                .clone()
                .or_else(|| state.project.as_ref().map(|p| p.as_str().to_string()))
                .unwrap_or_default(),
        ),
    );
    env.values.insert(
        "workflow.name".to_string(),
        ExprValue::Text(
            state
                .workflow
                .as_ref()
                .map(|w| w.as_str().to_string())
                .unwrap_or_default(),
        ),
    );
    env.values.insert(
        "work_item.source".to_string(),
        state
            .inputs
            .get("work_item_source")
            .cloned()
            .map_or(ExprValue::Absent, ExprValue::Text),
    );
    env.values.insert(
        "work_item.external_id".to_string(),
        state
            .inputs
            .get("work_item_id")
            .cloned()
            .map_or(ExprValue::Absent, ExprValue::Text),
    );
    env.values.insert(
        "work_item.title".to_string(),
        state
            .inputs
            .get("work_item_title")
            .cloned()
            .map_or(ExprValue::Absent, ExprValue::Text),
    );
    env.values.insert(
        "work_item.labels".to_string(),
        state
            .inputs
            .get("work_item_labels")
            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
            .map_or(ExprValue::Absent, ExprValue::ListText),
    );
    for (name, fact) in facts_in(&state.inputs) {
        let fact = ExprValue::Text(fact.to_string());
        env.values.insert(format!("work_item.facts.{name}"), fact);
    }
    for (k, v) in &state.config.workspace.vars {
        env.values
            .insert(format!("vars.{k}"), ExprValue::Text(v.clone()));
    }
    for (gid, opt) in &state.gates {
        env.values.insert(
            format!("gates.{}", gid.as_str()),
            ExprValue::Text(opt.as_str().to_string()),
        );
    }
    for (path, ns) in &state.nodes {
        let declared = NodeId::parse(path.as_str())
            .ok()
            .map(|id| plan.declared_outputs_for(&id));
        // A completed producer that omits an optional export supplies absence.
        // A preview without simulated facts must still wait for the producer.
        if NodeId::parse(path.as_str()).is_ok_and(|id| plan.call_outputs.contains_key(&id))
            && ns.last_finished_seq.is_some()
            && !ns.work.is_open()
            && ns.last_failed.is_none()
        {
            for name in declared.iter().flat_map(|d| d.keys()) {
                env.values
                    .insert(format!("nodes.{path}.{name}"), ExprValue::Absent);
            }
        }
        for (out_name, val) in &ns.outputs {
            let key = format!("nodes.{}.{}", path.as_str(), out_name.as_str());
            let kind = declared
                .as_ref()
                .and_then(|outputs| outputs.get(out_name))
                .copied();
            if let Some(ev) = output_value(kind, val) {
                env.values.insert(key, ev);
            }
        }
    }
    env.findings = state.open_findings.values().copied().collect();
    env
}

/// Evaluate one concrete set of facts, keeping pending and excluded branches distinct.
/// `condition` says whether the `when` of a node holds, [`when_matches`] for the facts as they are.
pub(crate) fn resolve_conditions(
    plan: &CheckedWorkflow,
    mut env: MapValueEnv,
    condition: impl Fn(&NodeId, &crate::workflow::Node, &MapValueEnv) -> Option<bool>,
    skip_advice: impl Fn(&NodeId, &crate::workflow::Node) -> bool,
) -> Walk {
    // Mark outputs of nodes definitively excluded by `when == false` (or a required read of a
    // definitively excluded node) as `ExprValue::Absent` in topological order so downstream
    // `present(nodes.X.out?)` resolves to `false` instead of staying `NotYetKnown` forever.
    let mut active = BTreeSet::new();
    let mut excluded: BTreeSet<NodeId> = BTreeSet::new();
    let mut unresolved = BTreeSet::new();
    for nid in &plan.topo_order {
        let Some(node) = plan.workflow.nodes.get(nid) else {
            continue;
        };
        if node.common.standby || node.is_invariant() {
            // Off-walk nodes cannot satisfy a required read in the forward walk.
            // A repair visit is scheduled separately by its route.
            excluded.insert(nid.clone());
            continue;
        }
        let condition = condition(nid, node, &env);
        let mut required = plan
            .forward_deps
            .get(nid)
            .into_iter()
            .flatten()
            .filter(|dep| plan.has_required_read(nid, dep));
        let absent = condition == Some(false)
            || required.clone().any(|dep| excluded.contains(dep))
            || skip_advice(nid, node);
        if absent {
            env.absent_nodes.insert(nid.to_string());
            excluded.insert(nid.clone());
        } else if condition.is_none() || required.any(|dep| unresolved.contains(dep)) {
            unresolved.insert(nid.clone());
        } else {
            active.insert(nid.clone());
            continue;
        }
        // Previous visits stay in the log, but cannot authorize a different branch.
        let gate = matches!(node.kind, NodeKind::Gate(_)).then(|| format!("gates.{nid}"));
        let outputs = plan.declared_outputs_for(nid);
        for key in gate
            .into_iter()
            .chain(outputs.keys().map(|out| format!("nodes.{nid}.{out}")))
        {
            if absent {
                env.values.insert(key, ExprValue::Absent);
            } else {
                env.values.remove(&key);
            }
        }
    }
    Walk {
        env,
        active,
        unresolved,
    }
}

/// Builds a [`MapValueEnv`] like [`value_env_from_state`] and layers `attributes.*`
/// declared on `node_id` (when it is an `agent` node).
pub fn value_env_for_node(
    state: &RunState,
    plan: &CheckedWorkflow,
    node_id: Option<&NodeId>,
) -> MapValueEnv {
    let mut env = value_env_from_state(state, plan);
    if let Some(nid) = node_id {
        if let Some(node) = plan.workflow.nodes.get(nid) {
            if let NodeKind::Agent(a) = &node.kind {
                for (k, vals) in &a.attributes {
                    if !vals.is_empty() {
                        env.values
                            .insert(format!("attributes.{k}"), ExprValue::Text(vals.join(",")));
                    }
                }
            }
        }
    }
    env
}

/// Whether a question is open about a step of a plan that a visit to `target` writes again:
/// `target` wrote it, or a node after `target` did and runs again with it. The answer would be
/// about a plan that is gone.
fn asks_about_a_plan_of(target: &NodeId, state: &RunState, plan: &CheckedWorkflow) -> bool {
    // A visit wrote what was accepted between its start and its end. A call wrote what the nodes
    // beneath it did.
    let wrote = |node: &NodeId, plan: u64| {
        let visit = state.nodes.get(&NodePath::from_node(node));
        visit.is_some_and(|visit| {
            let ended = visit.last_finished_seq.is_some_and(|end| plan < end);
            visit.last_started_seq.is_some_and(|start| start < plan)
                && (ended || visit.work.is_open())
        })
    };
    let mut asked = state
        .open_decisions
        .values()
        .filter_map(|open| open.about.as_ref());
    asked.any(|step| {
        let mut nodes = plan.workflow.nodes.keys();
        nodes.any(|node| {
            wrote(node, step.plan.get())
                && (node == target || plan.ancestors(node).contains(target))
        })
    })
}

/// What the run asks in the place of a visit to `node` that its limit has no room for, after the ones
/// that start with it. `None` while there is room. A person answers a gate, so no limit holds it.
fn out_of_visits(
    path: &NodePath,
    node: &crate::workflow::Node,
    starting: usize,
    state: &RunState,
) -> Option<Step> {
    let (made, allowed) = (state.total_node_visits, state.effective_visits_cap());
    let starting = u32::try_from(starting).unwrap_or(u32::MAX);
    if matches!(node.kind, NodeKind::Gate(_)) || made.saturating_add(starting) < allowed {
        return None;
    }
    let failure = Failure::Cap(LimitStop::at(
        CapKind::Visits,
        u64::from(made),
        u64::from(allowed),
    ));
    let never = crate::fold::NodeVisitState::default();
    let visit = state.nodes.get(path).unwrap_or(&never);
    let asks = open_failure_decision_step(path, node, visit, &failure, state, None);
    Some(asks)
}

#[allow(clippy::too_many_arguments)]
fn route_failed_node(
    nid: &NodeId,
    path: &NodePath,
    node: &crate::workflow::Node,
    ns: &crate::fold::NodeVisitState,
    failure: &Failure,
    state: &RunState,
    plan: &CheckedWorkflow,
    active_walk: &BTreeSet<NodeId>,
    env: &MapValueEnv,
) -> Option<Step> {
    let keys = failure.route_keys();
    let written = [&node.common.on_failure, &plan.workflow.defaults.on_failure];
    let route = written
        .into_iter()
        .find_map(|routes| keys.iter().find_map(|key| routes.get(*key)))
        .map(|(_, route)| route);

    match route {
        Some(FailureRoute::Retry { max }) if ns.consecutive_failures <= *max => {
            if node.writes_tree() && state.writer_lease_held_by.is_some() {
                return None;
            }
            let visit = ns.visits + 1;
            let again = || step_for_node(nid, node, visit, state, plan, active_walk, env);
            Some(out_of_visits(path, node, 0, state).unwrap_or_else(again))
        }
        Some(FailureRoute::To { target, max }) => {
            let target_path = NodePath::from_node(target);
            let used = state.nodes.get(&target_path).map_or(0, |s| s.route_rounds);
            let target_reachable = active_walk.contains(target)
                || plan
                    .workflow
                    .nodes
                    .get(target)
                    .is_some_and(|n| n.common.standby);
            if used < *max && target_reachable {
                if asks_about_a_plan_of(target, state, plan) {
                    return None;
                }
                return Some(Step::RouteFailure {
                    step: StepId::derive(
                        path,
                        ns.visits.max(1),
                        None,
                        StepKind::Decision,
                        u32::try_from(state.last_seq).unwrap_or(1),
                    ),
                    from: path.clone(),
                    to: target_path,
                    round: used + 1,
                    rule: RouteRule::Failure(failure.kind()),
                });
            }
            Some(open_failure_decision_step(
                path,
                node,
                ns,
                failure,
                state,
                target_reachable.then_some(target),
            ))
        }
        Some(FailureRoute::Retry { .. }) | Some(FailureRoute::Ask) | None => Some(
            open_failure_decision_step(path, node, ns, failure, state, None),
        ),
    }
}

/// The menu a failed node's decision opens with: the decision the scheduler opens for a node
/// whose visit failed and for a cap it stops a node at. A cap offers `grant` with the amount its
/// proposal names; any other failure offers `retry`, and, for a node that runs a session,
/// `rebind`. A step that starts from an agent profile fails as its node, so this is the one place that
/// lists `rebind`. Two failure decisions build their own menu and list no `rebind`, because
/// neither starts from a role: a delivery judgment runs confined commands and no model, and a
/// worker interruption asks whether the command a lost worker ran may run again, and a worker
/// runs commands, never a session. The decision stores only that `rebind` is listed: whether the
/// configuration holds a change to apply is read each time the decision is shown and again
/// when it resolves.
fn open_failure_decision_step(
    path: &NodePath,
    node: &crate::workflow::Node,
    ns: &crate::fold::NodeVisitState,
    failure: &Failure,
    state: &RunState,
    route_target: Option<&NodeId>,
) -> Step {
    let option = |id: &str, label: String| {
        OptionId::parse(id).ok().map(|id| DecisionOption {
            id,
            label,
            offered: true,
            withheld_reason: None,
            to: None,
        })
    };
    let mut menu = Vec::new();
    if let Failure::Cap(stop) = failure {
        let proposal = GrantProposal::for_cap(stop, path);
        menu.extend(option("grant", proposal.label(Prices::Shown)));
    } else {
        menu.extend(option("retry", "Retry step".to_string()));
        if node.runs_session() {
            menu.extend(option("rebind", crate::drift::REBIND_LABEL.to_string()));
        }
    }
    if let Some(target) = route_target {
        let raw_id = format!("route-{}", target.as_str());
        if let Ok(opt_id) = OptionId::parse(&raw_id) {
            menu.push(DecisionOption {
                id: opt_id,
                label: format!("Route to `{}`", target.as_str()),
                offered: true,
                withheld_reason: None,
                to: Some(NodePath::from_node(target)),
            });
        }
    }
    if let Ok(stop_id) = OptionId::parse("stop") {
        menu.push(DecisionOption {
            id: stop_id,
            label: "Stop run".to_string(),
            offered: true,
            withheld_reason: None,
            to: None,
        });
    }
    Step::OpenFailureDecision {
        step: StepId::derive(
            path,
            ns.visits.max(1),
            None,
            StepKind::Decision,
            u32::try_from(state.last_seq).unwrap_or(1),
        ),
        node: path.clone(),
        failure: failure.clone(),
        menu,
    }
}

fn output_value(kind: Option<OutputType>, val: &serde_json::Value) -> Option<ExprValue> {
    match val {
        serde_json::Value::Bool(b) => Some(ExprValue::Bool(*b)),
        serde_json::Value::Number(n) => n.as_i64().map(ExprValue::Int),
        serde_json::Value::String(s) => Some(ExprValue::Text(s.clone())),
        serde_json::Value::Array(items) => {
            let strings = items
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>();
            if kind == Some(OutputType::Paths) {
                strings.map(ExprValue::Paths)
            } else if let Some(strings) = strings {
                Some(ExprValue::ListText(strings))
            } else {
                Some(ExprValue::DocumentCount(
                    i64::try_from(items.len()).unwrap_or(i64::MAX),
                ))
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(tasks) = map.get("tasks").and_then(|v| v.as_array()) {
                return Some(ExprValue::DocumentCount(
                    i64::try_from(tasks.len()).unwrap_or(i64::MAX),
                ));
            }
            if let Some(findings) = map.get("findings").and_then(|v| v.as_array()) {
                return Some(ExprValue::DocumentCount(
                    i64::try_from(findings.len()).unwrap_or(i64::MAX),
                ));
            }
            Some(ExprValue::DocumentCount(0))
        }
        serde_json::Value::Null => Some(ExprValue::Absent),
    }
}

/// Only a false condition or an absent branch operand settles a skip.
pub(crate) fn when_matches(node: &crate::workflow::Node, env: &dyn ValueEnv) -> Option<bool> {
    let Some((_, expr, _)) = &node.common.when else {
        return Some(true);
    };
    match eval_expr(expr, env) {
        Ok(Some(ExprValue::Bool(value))) => Some(value),
        Ok(Some(ExprValue::Absent)) | Err(ExprError::AbsentOperand) => Some(false),
        _ => None,
    }
}

pub(crate) fn option_requires_ok(opt: &crate::workflow::GateOption, env: &MapValueEnv) -> bool {
    match &opt.requires {
        None => true,
        Some((_, req, _)) => matches!(eval_expr(req, env), Ok(Some(ExprValue::Bool(true)))),
    }
}

/// A session can request a different answer only for a standing gate in the
/// current branch. Recheck prerequisites because the session can post findings.
pub fn may_request_reopen(
    state: &RunState,
    plan: &CheckedWorkflow,
    path: &NodePath,
    target: &OptionId,
) -> bool {
    let (Ok(id), Ok(gid)) = (NodeId::parse(path.as_str()), GateId::parse(path.as_str())) else {
        return false;
    };
    let Some(NodeKind::Gate(gate)) = plan.workflow.nodes.get(&id).map(|n| &n.kind) else {
        return false;
    };
    let env = value_env_from_state(state, plan);
    state
        .gates
        .get(&gid)
        .is_some_and(|standing| standing != target)
        && matches!(
            env.values.get(&format!("gates.{gid}")),
            Some(ExprValue::Text(_))
        )
        && target.as_str() != "keep"
        && gate
            .options
            .iter()
            .any(|opt| &opt.id == target && opt.to.is_none() && option_requires_ok(opt, &env))
}

fn is_recommender_skipped(
    nid: &NodeId,
    node: &crate::workflow::Node,
    state: &RunState,
    plan: &CheckedWorkflow,
) -> bool {
    can_skip_advice(nid, node, plan, state.config.default_ask, |gid| {
        GateId::parse(gid.as_str())
            .ok()
            .is_some_and(|g| state.given_gates.contains_key(&g))
    })
}

/// A supplied answer replaces advice alone. Other outputs, required reads and
/// mandatory approvals keep the producer in the walk.
pub(crate) fn can_skip_advice(
    nid: &NodeId,
    node: &crate::workflow::Node,
    plan: &CheckedWorkflow,
    default_ask: crate::config::AskPolicy,
    has_answer: impl Fn(&NodeId) -> bool,
) -> bool {
    use crate::config::AskPolicy;
    let NodeKind::Agent(agent) = &node.kind else {
        return false;
    };
    if plan.ignore_given_gates
        || default_ask == AskPolicy::Always
        || plan.workflow.defaults.ask == Some(AskPolicy::Always)
        || agent.outputs.is_empty()
        || agent
            .outputs
            .values()
            .any(|ty| *ty != OutputType::Document(DocumentKind::Recommendation))
        || plan
            .required_reads
            .values()
            .any(|reads| reads.contains(nid))
    {
        return false;
    }
    let mut recommends = false;
    for (id, candidate) in &plan.workflow.nodes {
        let NodeKind::Gate(gate) = &candidate.kind else {
            continue;
        };
        if gate
            .recommended_by
            .as_ref()
            .is_some_and(|(_, producer)| producer == nid)
        {
            if !gate.approvers.is_empty() || gate.ask == Some(AskPolicy::Always) || !has_answer(id)
            {
                return false;
            }
            recommends = true;
        }
    }
    recommends
}

/// Nodes blocked by unfinished work have no entry. Skipped nodes carry the
/// latest active predecessor finish so a later visit also invalidates the join.
pub(crate) enum Visit {
    Ready,
    /// It waits for a person or a day, and nothing it read was written again since.
    AtRest,
    Current(u64),
    Skipped(u64),
}

pub(crate) fn walk_progress(
    state: &RunState,
    plan: &CheckedWorkflow,
    active_walk: &BTreeSet<NodeId>,
) -> BTreeMap<NodeId, Visit> {
    let mut progress = BTreeMap::new();
    for nid in &plan.topo_order {
        let Some(node) = plan.workflow.nodes.get(nid) else {
            continue;
        };
        let latest = plan
            .forward_deps
            .get(nid)
            .into_iter()
            .flatten()
            .try_fold(0, |latest, dep| match progress.get(dep) {
                Some(Visit::Current(seq) | Visit::Skipped(seq)) => Some(latest.max(*seq)),
                Some(Visit::Ready | Visit::AtRest) | None => None,
            });
        let Some(latest) = latest else {
            continue;
        };
        if !active_walk.contains(nid) || is_recommender_skipped(nid, node, state, plan) {
            progress.insert(nid.clone(), Visit::Skipped(latest));
            continue;
        }
        let since = state
            .nodes
            .get(&NodePath::from_node(nid))
            .and_then(|visit| {
                let start = visit.last_started_seq?;
                if start <= latest || visit.owed_by_route || visit.last_failed.is_some() {
                    return None;
                }
                match visit.work {
                    Work::Asleep | Work::Woken => Some(Visit::AtRest),
                    Work::InFlight => None,
                    Work::None => {
                        let finish = visit.last_finished_seq?;
                        (finish >= start).then_some(Visit::Current(finish))
                    }
                }
            });
        progress.insert(nid.clone(), since.unwrap_or(Visit::Ready));
    }
    progress
}

/// The single "up to date" predicate governing initial walks, rounds, failure routes, and reopenings.
pub fn is_up_to_date(
    nid: &NodeId,
    state: &RunState,
    plan: &CheckedWorkflow,
    active_walk: &BTreeSet<NodeId>,
) -> bool {
    matches!(
        walk_progress(state, plan, active_walk).get(nid),
        Some(Visit::Current(_))
    )
}

fn guard_failure(path: NodePath, visit: u32, detail: String) -> Step {
    let stop = DecisionOption {
        id: OptionId::parse("stop").unwrap_or_else(|_| OptionId::example()),
        label: format!("Stop run. {detail}"),
        offered: true,
        withheld_reason: None,
        to: None,
    };
    Step::OpenFailureDecision {
        step: StepId::derive(&path, visit, None, StepKind::Decision, 1),
        node: path,
        failure: Failure::Guards { red: vec![detail] },
        menu: vec![stop],
    }
}

/// Whether the gate stops for a person whatever was answered or recommended before.
pub(crate) fn asks_always(
    gate: &crate::workflow::GateNode,
    state: &RunState,
    plan: &CheckedWorkflow,
) -> bool {
    use crate::config::AskPolicy;
    gate.ask == Some(AskPolicy::Always)
        || plan.workflow.defaults.ask == Some(AskPolicy::Always)
        || state.config.default_ask == AskPolicy::Always
}

/// The answer the start gave to the gate, when the plan takes answers from a start.
fn given_answer<'a>(
    gate: &NodeId,
    state: &'a RunState,
    plan: &CheckedWorkflow,
) -> Option<&'a OptionId> {
    if plan.ignore_given_gates
        || plan.workflow.nodes.get(gate).is_some_and(
            |node| matches!(&node.kind, NodeKind::Gate(g) if g.observes_pull_request()),
        )
    {
        return None;
    }
    state.given_gates.get(&GateId::parse(gate.as_str()).ok()?)
}

/// Why a person answers the gate although `option` came from the start or from an agent, in the
/// words the log records; `None` when `option` settles it. `menu` is what the gate offers.
fn why_a_person_answers(
    nid: &NodeId,
    gate: &crate::workflow::GateNode,
    option: &OptionId,
    menu: &[DecisionOption],
    state: &RunState,
    plan: &CheckedWorkflow,
) -> Option<String> {
    if !gate.approvers.is_empty() {
        return Some(format!(
            "auto option `{option}` discarded because gate `{nid}` requires authorized approver confirmation"
        ));
    }
    if asks_always(gate, state, plan) {
        return Some(format!(
            "auto option `{option}` discarded because `ask: always` requires person confirmation"
        ));
    }
    if gate.shows.iter().any(|r| r.kind == ReadKind::Findings) && !state.open_findings.is_empty() {
        return Some(format!(
            "auto option `{option}` discarded because open findings require person confirmation"
        ));
    }
    let Some(entry) = menu.iter().find(|m| m.id == *option) else {
        return Some(format!("auto option `{option}` is not in gate menu"));
    };
    if !entry.offered {
        return Some(format!(
            "auto option `{option}` withheld: {}",
            entry.withheld_reason.as_deref().unwrap_or("not offered")
        ));
    }
    entry
        .to
        .is_some()
        .then(|| format!("auto option `{option}` routes backward and requires person confirmation"))
}

/// The option the start gave to the gate, when it settles the gate with what the run knows so
/// far. A gate the run has not reached withholds nothing yet, so every option counts as offered.
pub(crate) fn standing_given_answer<'a>(
    nid: &NodeId,
    gate: &'a crate::workflow::GateNode,
    state: &RunState,
    plan: &CheckedWorkflow,
) -> Option<&'a crate::workflow::GateOption> {
    let given = given_answer(nid, state, plan)?;
    let menu: Vec<DecisionOption> = (gate.options.iter())
        .map(|option| menu_entry(option, None))
        .collect();
    if why_a_person_answers(nid, gate, given, &menu, state, plan).is_some() {
        return None;
    }
    gate.options.iter().find(|option| option.id == *given)
}

/// What a person can answer at `gate` at this point of the run, and why an option cannot be chosen
/// now. The reason goes after the option's name, as in ``Revise plan: `plan` was sent back twice,
/// the most this gate allows``.
///
/// An option that sends work back to a step this run does not go through is left out. A workflow
/// has one per path it can take, and the ones of the paths not taken answer nothing here.
fn gate_menu(
    gate: &crate::workflow::GateNode,
    state: &RunState,
    active_walk: &BTreeSet<NodeId>,
    plan: &CheckedWorkflow,
    env: &MapValueEnv,
) -> Vec<DecisionOption> {
    let is_reachable = |target: &NodeId| {
        let standby = || (plan.workflow.nodes.get(target)).is_some_and(|node| node.common.standby);
        active_walk.contains(target) || standby()
    };
    let options = gate.options.iter().filter(|option| {
        let to = option.to.as_ref();
        to.is_none_or(|(_, target)| is_reachable(target))
    });
    let menu = options.map(|option| {
        let rounds = |target: &NodeId| {
            let node = state.nodes.get(&NodePath::from_node(target));
            node.map_or(0, |node| node.route_rounds)
        };
        let used_up = || {
            let ((_, target), most) = option.to.as_ref().zip(option.max)?;
            (rounds(target) >= most).then(|| {
                let times = match most {
                    1 => "once".to_string(),
                    2 => "twice".to_string(),
                    most => format!("{most} times"),
                };
                format!("`{target}` was sent back {times}, the most this gate allows")
            })
        };
        menu_entry(option, unmet_requirement(option, env).or_else(used_up))
    });
    menu.collect()
}

/// What a person can answer when the option at `standing` no longer fits: one after it, because the
/// run does not take back what it did, that goes on, because there is nothing to send back.
fn reopened_menu(
    gate: &crate::workflow::GateNode,
    standing: usize,
    env: &MapValueEnv,
) -> Vec<DecisionOption> {
    let options = gate.options.iter().enumerate();
    let menu = options
        .filter(|(_, option)| option.to.is_none())
        .map(|(at, option)| {
            let unfit = || {
                let (_, fits, source) = option.fits.as_ref()?;
                matches!(eval_fits(fits, env), Ok(FitsOutcome::False))
                    .then(|| format!("it fits only when `{source}`"))
            };
            let why_not = if at < standing {
                Some("the run has gone past it".to_string())
            } else {
                unmet_requirement(option, env).or_else(unfit)
            };
            menu_entry(option, why_not)
        });
    menu.collect()
}

fn unmet_requirement(option: &crate::workflow::GateOption, env: &MapValueEnv) -> Option<String> {
    let (_, _, source) = option.requires.as_ref()?;
    (!option_requires_ok(option, env)).then(|| format!("it requires `{source}`"))
}

fn menu_entry(option: &crate::workflow::GateOption, why_not: Option<String>) -> DecisionOption {
    DecisionOption {
        id: option.id.clone(),
        label: option.label.clone(),
        offered: why_not.is_none(),
        withheld_reason: why_not,
        to: (option.to.as_ref()).map(|(_, target)| NodePath::from_node(target)),
    }
}

fn step_for_node(
    nid: &NodeId,
    node: &crate::workflow::Node,
    visit: u32,
    state: &RunState,
    plan: &CheckedWorkflow,
    active_walk: &BTreeSet<NodeId>,
    env: &MapValueEnv,
) -> Step {
    let path = NodePath::from_node(nid);
    match &node.kind {
        NodeKind::Agent(_) => Step::RunAgent {
            step: StepId::derive(&path, visit, None, StepKind::Turn, 1),
            node: path,
            visit,
        },
        NodeKind::Command(_) => Step::RunCommand {
            step: StepId::derive(&path, visit, None, StepKind::Command, 1),
            node: path,
            visit,
        },
        NodeKind::Tasks(_) => Step::RunTasks {
            step: StepId::derive(&path, visit, None, StepKind::Turn, 1),
            node: path,
            visit,
        },
        NodeKind::PullRequest(_) => Step::OpenPullRequest {
            step: StepId::derive(&path, visit, None, StepKind::PullRequest, 1),
            node: path,
            visit,
        },
        NodeKind::Gate(g) => {
            let menu = gate_menu(g, state, active_walk, plan, env);
            if !menu.iter().any(|choice| choice.offered) {
                // A gate with no possible answer cannot resume. Offer only an
                // explicit stop, never a fabricated approval or a futile retry.
                let detail = format!(
                    "Gate `{nid}` has no available options. Check requirements and route limits."
                );
                return guard_failure(path, visit, detail);
            }

            let candidate = given_answer(nid, state, plan)
                .map(|given| (given.clone(), DecisionResolutionHow::Start))
                .or_else(|| {
                    g.recommended_by.as_ref().and_then(|(_, rec_nid)| {
                        if !is_up_to_date(rec_nid, state, plan, active_walk) {
                            return None;
                        }
                        extract_recommended_option(state, rec_nid, nid.as_str())
                            .map(|opt| (opt, DecisionResolutionHow::Recommendation))
                    })
                });

            let mut auto_answer = None;
            let mut discarded_auto = None;
            if let Some((option, how)) = candidate {
                match why_a_person_answers(nid, g, &option, &menu, state, plan) {
                    None => auto_answer = Some((option, how)),
                    reason => discarded_auto = reason,
                }
            }

            Step::OpenGate {
                step: StepId::derive(&path, visit, None, StepKind::Decision, 1),
                node: path,
                visit,
                menu,
                auto_answer,
                discarded_auto,
            }
        }
        NodeKind::Call(_) => Step::RunCall {
            step: StepId::derive(&path, visit, None, StepKind::Call, 1),
            node: path,
            visit,
        },
    }
}

/// Extracts a recommended [`OptionId`] for `gate_name` from a recommender node's
/// accepted `recommendation` output in `state`.
fn extract_recommended_option(
    state: &RunState,
    rec_nid: &NodeId,
    gate_name: &str,
) -> Option<OptionId> {
    let ns = state.nodes.get(&NodePath::from_node(rec_nid))?;
    for val in ns.outputs.values() {
        let Some(gates) = val.get("gates").and_then(serde_json::Value::as_object) else {
            continue;
        };
        let Some(entry) = gates.get(gate_name) else {
            continue;
        };
        let opt_str = entry
            .as_str()
            .or_else(|| entry.get("option").and_then(serde_json::Value::as_str));
        if let Some(raw) = opt_str {
            if let Ok(opt) = OptionId::parse(raw) {
                return Some(opt);
            }
        }
    }
    None
}

/// Scripted responses used by [`run_pure_driver`] to test workflows without processes or I/O.
#[derive(Debug, Clone, Default)]
pub struct PureScript {
    /// Frozen run inputs for conditions evaluated in the same way as a live run.
    pub inputs: BTreeMap<String, String>,
    /// Gate answers keyed by `(gate_node_id, visit_number)`.
    pub gate_answers: BTreeMap<(String, u32), OptionId>,
    /// Node outputs keyed by `(node_id, visit_number)`.
    pub node_outputs: BTreeMap<(String, u32), BTreeMap<OutputName, serde_json::Value>>,
    /// Nodes that record a commit on completion.
    pub committing_nodes: BTreeSet<String>,
}

/// Runs a [`CheckedWorkflow`] end to end purely in memory using `script`,
/// returning the full recorded event log and final [`RunState`].
pub fn run_pure_driver(
    run_id: RunId,
    plan: &CheckedWorkflow,
    given_gates: BTreeMap<GateId, OptionId>,
    script: &PureScript,
) -> (Vec<Event>, RunState) {
    let mut events = Vec::new();
    let mut seq = Seq::FIRST;
    let mut ts = Timestamp::example();

    let mut push = |body: EventBody, state: &mut RunState, log: &mut Vec<Event>| {
        let ev = Event {
            run: run_id.clone(),
            seq,
            at: ts,
            actor: Actor::engine(),
            body,
        };
        *state = crate::fold::fold(std::mem::take(state), &ev);
        log.push(ev);
        seq = seq.next();
        ts = ts.saturating_add_millis(1000);
    };

    let mut state = RunState::default();
    push(
        EventBody::RunCreated {
            target: None,
            project: crate::id::ProjectId::example(),
            workflow: crate::id::WorkflowName::example(),
            workflow_digest: Digest::example(),
            config: Box::new(crate::config::RunConfig::default()),
            base_sha: "0000000000000000000000000000000000000000".to_string(),
            inputs: script.inputs.clone(),
            given_gates,
            work_item_fingerprint: None,
            effective_level: None,
            spend_project: None,
            ask_always: false,
            agent_profile_overrides: BTreeMap::new(),
            models: Default::default(),
            merge_repair_item_id: None,
            workflow_pack: None,
            workflow_pack_digest: None,
            project_config_blob: None,
            remote_caller: false,
        },
        &mut state,
        &mut events,
    );

    /// Safety ceiling preventing infinite loops in malformed test scripts.
    const MAX_DRIVER_STEPS: usize = 256;
    for step_idx in 0..MAX_DRIVER_STEPS {
        let steps = next(&state, plan);
        let Some(step) = steps.into_iter().next() else {
            break;
        };
        match step {
            Step::RunAgent { node, visit, .. }
            | Step::RunCommand { node, visit, .. }
            | Step::RunCall { node, visit, .. }
            | Step::RunTasks { node, visit, .. }
            | Step::OpenPullRequest { node, visit, .. } => {
                push(
                    EventBody::NodeStarted {
                        node: node.clone(),
                        visit,
                        base_commit: state.head_commit.clone(),
                        reads: Vec::new(),
                        run_changed_digest: None,
                    },
                    &mut state,
                    &mut events,
                );
                if script.committing_nodes.contains(node.as_str()) {
                    let sha = format!("commit-{}-{visit}", node.as_str());
                    push(
                        EventBody::CommitRecorded {
                            sha,
                            node: node.clone(),
                            task: None,
                            step: StepId::derive(&node, visit, None, StepKind::Commit, 1),
                        },
                        &mut state,
                        &mut events,
                    );
                }
                let outputs = script
                    .node_outputs
                    .get(&(node.as_str().to_string(), visit))
                    .cloned()
                    .unwrap_or_default();
                push(
                    EventBody::NodeFinished {
                        node,
                        visit,
                        outputs,
                    },
                    &mut state,
                    &mut events,
                );
            }
            Step::OpenGate {
                node,
                visit,
                menu,
                auto_answer,
                discarded_auto,
                ..
            } => {
                push(
                    EventBody::NodeStarted {
                        node: node.clone(),
                        visit,
                        base_commit: state.head_commit.clone(),
                        reads: Vec::new(),
                        run_changed_digest: None,
                    },
                    &mut state,
                    &mut events,
                );
                let decision = DecisionId::from_parts(
                    1_767_225_600_000,
                    u128::try_from(step_idx + 1).unwrap_or(1),
                );
                push(
                    EventBody::DecisionOpened {
                        decision: decision.clone(),
                        decision_kind: DecisionKind::Gate,
                        node: node.clone(),
                        menu: menu.clone(),
                        commit: Some(state.head_commit.clone()),
                        expires_at: None,
                        parked_session: None,
                        discarded_auto,
                        allowed_approvers: None,
                        about: None,
                    },
                    &mut state,
                    &mut events,
                );
                let (chosen, how) = if let Some((opt, h)) = auto_answer {
                    (opt, h)
                } else if let Some(opt) =
                    script.gate_answers.get(&(node.as_str().to_string(), visit))
                {
                    (opt.clone(), DecisionResolutionHow::Person)
                } else if let Some(first) = menu.iter().find(|m| m.offered) {
                    (first.id.clone(), DecisionResolutionHow::Person)
                } else {
                    break;
                };
                let chosen_route = menu
                    .iter()
                    .find(|m| m.id == chosen)
                    .and_then(|m| m.to.clone());
                push(
                    EventBody::DecisionResolved {
                        decision,
                        option: chosen.clone(),
                        text: None,
                        how,
                        checked_revision: None,
                        outside_plan: None,
                    },
                    &mut state,
                    &mut events,
                );
                if let Some(target) = chosen_route {
                    let round = state.nodes.get(&target).map_or(1, |s| s.route_rounds + 1);
                    push(
                        EventBody::NodeRouted {
                            from: node,
                            to: target,
                            round,
                            rule: RouteRule::Option {
                                of: RoutingDecision::Gate,
                                option: chosen,
                            },
                        },
                        &mut state,
                        &mut events,
                    );
                }
            }
            Step::ReopenGate { gate, to, menu, .. } => {
                let decision = DecisionId::from_parts(
                    1_767_225_600_000,
                    u128::try_from(step_idx + 1000).unwrap_or(1000),
                );
                let node = NodePath::parse(gate.as_str()).unwrap_or_else(|_| NodePath::example());
                push(
                    EventBody::DecisionOpened {
                        decision: decision.clone(),
                        decision_kind: DecisionKind::Reopen,
                        node,
                        menu,
                        commit: None,
                        expires_at: None,
                        parked_session: None,
                        discarded_auto: None,
                        allowed_approvers: None,
                        about: None,
                    },
                    &mut state,
                    &mut events,
                );
                push(
                    EventBody::DecisionResolved {
                        decision,
                        option: to,
                        text: None,
                        checked_revision: None,
                        how: DecisionResolutionHow::Fit,
                        outside_plan: None,
                    },
                    &mut state,
                    &mut events,
                );
            }
            Step::RouteFailure {
                from,
                to,
                round,
                rule,
                ..
            } => {
                push(
                    EventBody::NodeRouted {
                        from,
                        to,
                        round,
                        rule,
                    },
                    &mut state,
                    &mut events,
                );
            }
            Step::OpenFailureDecision { node, menu, .. } => {
                let decision = DecisionId::from_parts(
                    1_767_225_600_000,
                    u128::try_from(step_idx + 2000).unwrap_or(2000),
                );
                push(
                    EventBody::DecisionOpened {
                        decision: decision.clone(),
                        decision_kind: DecisionKind::Failure,
                        node,
                        menu,
                        commit: Some(state.head_commit.clone()),
                        expires_at: None,
                        parked_session: None,
                        discarded_auto: None,
                        allowed_approvers: None,
                        about: None,
                    },
                    &mut state,
                    &mut events,
                );
                break;
            }
            Step::DeliveryJudge {
                step,
                commit,
                delivery_point,
                includes_enclosing_invariants,
            } => {
                push(
                    EventBody::DeliveryJudged {
                        step,
                        commit,
                        delivery_point,
                        results: Vec::new(),
                        includes_enclosing_invariants,
                    },
                    &mut state,
                    &mut events,
                );
            }
            Step::ResolveExpiredDecision {
                decision, option, ..
            } => {
                push(
                    EventBody::DecisionResolved {
                        decision,
                        option,
                        text: None,
                        checked_revision: None,
                        how: DecisionResolutionHow::Expiry,
                        outside_plan: None,
                    },
                    &mut state,
                    &mut events,
                );
            }
            Step::Finish { outcome, .. } => {
                push(
                    EventBody::RunFinished {
                        outcome,
                        receipt: Digest::example(),
                    },
                    &mut state,
                    &mut events,
                );
                break;
            }
            Step::ProvisionEnv { env_name, .. } => {
                push(
                    EventBody::EnvironmentProvisioned {
                        env_name,
                        endpoints: BTreeMap::new(),
                    },
                    &mut state,
                    &mut events,
                );
            }
            Step::ReleaseEnv { env_name, .. } => {
                push(
                    EventBody::EnvironmentReleased {
                        env_name,
                        reason: "run_completed".to_string(),
                    },
                    &mut state,
                    &mut events,
                );
            }
            Step::LeaseTree { .. } | Step::ReleaseTree { .. } | Step::CheckpointToBlob { .. } => {}
        }
    }

    (events, state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::{check_workflow, CheckContext};
    use crate::config::Config;
    use crate::event::{Actor, DecisionKind, Failure, SessionFailureCause};
    use crate::fold::fold;

    fn replay(events: &[Event]) -> RunState {
        events.iter().fold(RunState::default(), fold)
    }
    use crate::id::{ProjectId, SessionId, WorkflowName};
    use crate::workflow::parse_workflow;

    fn mk_ev(seq: u64, body: EventBody) -> Event {
        Event {
            run: RunId::example(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::example(),
            actor: Actor::engine(),
            body,
        }
    }

    fn base_created() -> EventBody {
        EventBody::RunCreated {
            target: None,
            project: ProjectId::example(),
            workflow: WorkflowName::example(),
            workflow_digest: Digest::example(),
            inputs: BTreeMap::new(),
            given_gates: BTreeMap::new(),
            config: Box::new(crate::config::RunConfig::default()),
            base_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            work_item_fingerprint: None,
            effective_level: None,
            spend_project: None,
            ask_always: false,
            agent_profile_overrides: BTreeMap::new(),
            models: Default::default(),
            merge_repair_item_id: None,
            workflow_pack: None,
            workflow_pack_digest: None,
            project_config_blob: None,
            remote_caller: false,
        }
    }

    /// Reached by: `crates/domain/src/fold.rs`, `crates/engine/src/exec_loop/tasks.rs`
    #[test]
    fn settled_findings_reactivate_delivery_checks_on_the_same_commit() {
        let workflow = parse_workflow(
            r#"version: 1
defaults: {role: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  approve:
    kind: gate
    shows: [nodes.plan.tasks]
    when: 'open("major") == 0'
    options: [{id: ok, label: Approve}]
"#,
        )
        .unwrap();
        let plan = check_workflow(workflow, &test_cfg(), &Default::default()).unwrap();
        let mut state = RunState {
            head_commit: "candidate".into(),
            ..Default::default()
        };
        let gate = NodePath::parse("approve").unwrap();
        state
            .nodes
            .entry(gate.clone())
            .or_default()
            .last_finished_seq = Some(1);
        state.gates.insert(
            GateId::parse("approve").unwrap(),
            OptionId::parse("ok").unwrap(),
        );
        let id = crate::id::FindingId::example();
        state = fold(
            state,
            &mk_ev(
                2,
                EventBody::FindingPosted {
                    id: id.clone(),
                    node: NodePath::parse("review").unwrap(),
                    severity: crate::document::FindingSeverity::Major,
                    title: "Review".into(),
                    location: crate::document::FindingLocation::Tree {
                        path: "README.md".into(),
                        line: None,
                    },
                },
            ),
        );
        assert!(excluded_reasons(&state, &plan).contains_key(&gate));
        state = fold(
            state,
            &mk_ev(
                3,
                EventBody::DeliveryJudged {
                    step: StepId::run_level(StepKind::DeliveryJudge, 1),
                    commit: "candidate".into(),
                    delivery_point: "settle".into(),
                    includes_enclosing_invariants: true,
                    results: vec![],
                },
            ),
        );
        assert!(!needs_delivery_judgment(&state, &plan, false));
        state = fold(
            state,
            &mk_ev(
                4,
                EventBody::FindingSettled {
                    id,
                    how: "fixed".into(),
                },
            ),
        );
        assert!(!excluded_reasons(&state, &plan).contains_key(&gate));
        assert!(needs_delivery_judgment(&state, &plan, false));
    }

    fn test_cfg() -> Config {
        let mut cfg = Config::default();
        cfg.run.agent_profiles.insert(
            crate::id::AgentName::parse("builder").unwrap(),
            crate::config::AgentProfile {
                model: Some("claude-sonnet-4-6".to_string()),
                ..crate::config::AgentProfile::new(crate::id::ProviderId::parse("claude").unwrap())
            },
        );
        cfg
    }

    /// Every step counts toward the visits the run may make, so what a person grants once it
    /// stops serves the steps after the one it stopped at too.
    #[test]
    fn a_visits_grant_serves_every_step_that_is_left() {
        let workflow = parse_workflow(
            "version: 1\ndefaults: {on_failure: {\"*\": ask}}\nnodes:\n  one: {kind: command, script: \"true\"}\n  two: {kind: command, after: [one], script: \"true\"}\n  three: {kind: command, after: [two], script: \"true\"}\n  four: {kind: command, after: [three], script: \"true\"}\n",
        )
        .unwrap();
        let plan = check_workflow(workflow, &test_cfg(), &CheckContext::default()).unwrap();
        let mut created = base_created();
        if let EventBody::RunCreated { config, .. } = &mut created {
            config.limits.visits = 4;
        }
        let mut state = replay(&[mk_ev(1, created)]);
        let log = |state: &mut RunState, body| {
            let event = mk_ev(state.last_seq + 1, body);
            *state = fold(std::mem::take(state), &event);
        };
        let mut failures = 3;
        let mut stops = Vec::new();
        // Twice what the run takes, so one that never ends fails too.
        for _ in 0..20 {
            let Some(step) = next(&state, &plan).into_iter().next() else {
                break;
            };
            match step {
                Step::RunCommand { node, visit, .. } => {
                    log(
                        &mut state,
                        EventBody::NodeStarted {
                            node: node.clone(),
                            visit,
                            base_commit: "a".repeat(40),
                            reads: vec![],
                            run_changed_digest: None,
                        },
                    );
                    let fails = node.as_str() == "two" && failures > 0;
                    failures -= u32::from(fails);
                    log(
                        &mut state,
                        if fails {
                            EventBody::NodeFailed {
                                node,
                                visit,
                                failure: Failure::Command {
                                    exit_code: Some(1),
                                    output: None,
                                },
                            }
                        } else {
                            EventBody::NodeFinished {
                                node,
                                visit,
                                outputs: BTreeMap::new(),
                            }
                        },
                    );
                }
                Step::OpenFailureDecision {
                    node,
                    failure,
                    menu,
                    ..
                } => {
                    let grant = match failure {
                        Failure::Cap(stop) => {
                            stops.push((node.to_string(), menu[0].label.clone()));
                            let proposed = GrantProposal::for_cap(&stop, &node);
                            Some(EventBody::GrantRecorded {
                                cap: stop.cap,
                                amount: 3,
                                node: proposed.node,
                            })
                        }
                        _ => None,
                    };
                    let decision = DecisionId::parse(format!("01J{:023}", state.last_seq)).unwrap();
                    let option = menu[0].id.clone();
                    log(
                        &mut state,
                        EventBody::DecisionOpened {
                            decision: decision.clone(),
                            decision_kind: match grant {
                                Some(_) => DecisionKind::Cap,
                                None => DecisionKind::Failure,
                            },
                            node,
                            menu,
                            commit: None,
                            expires_at: None,
                            parked_session: None,
                            discarded_auto: None,
                            allowed_approvers: None,
                            about: None,
                        },
                    );
                    log(
                        &mut state,
                        EventBody::DecisionResolved {
                            decision,
                            option,
                            text: None,
                            checked_revision: None,
                            how: DecisionResolutionHow::Person,
                            outside_plan: None,
                        },
                    );
                    if let Some(grant) = grant {
                        log(&mut state, grant);
                    }
                }
                _ => break,
            }
        }
        // `one` took a visit and `two` three, all of them red.
        assert_eq!(
            stops,
            [("two".to_owned(), "Grant the run 1 more visit".to_owned())]
        );
        assert_eq!(state.total_node_visits, 7);
    }

    /// An automatic retry is one more visit, and the limit counts them all.
    #[test]
    fn an_automatic_retry_asks_for_more_once_the_run_is_at_its_limit() {
        let workflow = parse_workflow(
            "version: 1\ndefaults: {on_failure: {command: {retry: 1}, \"*\": ask}}\nnodes:\n  one: {kind: command, script: \"false\"}\n",
        )
        .unwrap();
        let plan = check_workflow(workflow, &test_cfg(), &CheckContext::default()).unwrap();
        let one = NodePath::parse("one").unwrap();
        let next_with = |limit: u32| {
            let mut created = base_created();
            if let EventBody::RunCreated { config, .. } = &mut created {
                config.limits.visits = limit;
            }
            let state = replay(&[
                mk_ev(1, created),
                mk_ev(
                    2,
                    EventBody::NodeStarted {
                        node: one.clone(),
                        visit: 1,
                        base_commit: "a".repeat(40),
                        reads: vec![],
                        run_changed_digest: None,
                    },
                ),
                mk_ev(
                    3,
                    EventBody::NodeFailed {
                        node: one.clone(),
                        visit: 1,
                        failure: Failure::Command {
                            exit_code: Some(1),
                            output: None,
                        },
                    },
                ),
            ]);
            next(&state, &plan)
        };
        assert!(matches!(
            &next_with(2)[..],
            [Step::RunCommand { visit: 2, .. }]
        ));
        let at_the_limit = next_with(1);
        assert!(
            matches!(
                &at_the_limit[..],
                [Step::OpenFailureDecision {
                    failure: Failure::Cap(LimitStop {
                        cap: CapKind::Visits,
                        used: 1,
                        allowed: 1,
                        ..
                    }),
                    ..
                }]
            ),
            "{at_the_limit:?}"
        );
    }

    /// A called workflow's scheduler reads a grant by the path the grant names: a grant to a node
    /// under the call is that node's, in a call nested in another too; a grant to a node of the
    /// same name outside the call is not the call's; a grant to the whole run is.
    #[test]
    fn a_called_node_reads_the_grants_that_name_it() {
        let child = parse_workflow(
            "version: 1\ndefaults: {on_failure: {\"*\": ask}}\nnodes:\n  x: {kind: command, script: \"true\"}\n",
        )
        .unwrap();
        let plan = check_workflow(child, &test_cfg(), &CheckContext::default()).unwrap();
        let x = NodePath::parse("x").unwrap();
        for calls in [&["sub"][..], &["outer", "outer/inner"][..]] {
            let mut created = base_created();
            if let EventBody::RunCreated { config, .. } = &mut created {
                config.limits.visits = u32::try_from(calls.len()).unwrap();
            }
            let mut events = vec![mk_ev(1, created)];
            for (depth, call) in calls.iter().enumerate() {
                let node = NodePath::parse(call).unwrap();
                let seq = u64::try_from(events.len()).unwrap() + 1;
                events.push(mk_ev(
                    seq,
                    EventBody::NodeStarted {
                        node: node.clone(),
                        visit: 1,
                        base_commit: "a".repeat(40),
                        reads: vec![],
                        run_changed_digest: None,
                    },
                ));
                events.push(mk_ev(
                    seq + 1,
                    EventBody::CallEntered {
                        node,
                        visit: 1,
                        workflow: WorkflowName::parse("child").unwrap(),
                        workflow_digest: Digest::of_bytes(b"child"),
                        inputs: BTreeMap::new(),
                        given_gates: BTreeMap::new(),
                        call_depth: u32::try_from(depth).unwrap() + 1,
                        workflow_pack: None,
                        workflow_pack_digest: None,
                        input_documents: BTreeMap::new(),
                        prompt_files: BTreeMap::new(),
                    },
                ));
            }
            let call = NodePath::parse(calls[calls.len() - 1]).unwrap();
            let called = |grant: Option<(CapKind, Option<NodePath>)>| {
                let mut log = events.clone();
                if let Some((cap, node)) = grant {
                    let seq = u64::try_from(log.len()).unwrap() + 1;
                    let amount = 1;
                    log.push(mk_ev(seq, EventBody::GrantRecorded { cap, amount, node }));
                }
                let state = replay(&log);
                let frame = state.active_calls.get(&call).unwrap();
                project_call_state(&state, &call, frame)
            };
            let ungranted = next_for_call(&called(None), &plan);
            assert!(
                matches!(ungranted.as_slice(), [Step::OpenFailureDecision { node, failure: Failure::Cap(LimitStop { cap: CapKind::Visits, .. }), .. }] if node == &x),
                "{call}: {ungranted:?}"
            );
            let granted = next_for_call(&called(Some((CapKind::Visits, None))), &plan);
            assert!(
                matches!(granted.as_slice(), [Step::RunCommand { node, .. }] if node == &x),
                "{call}: a grant to the run: {granted:?}"
            );

            let of_a_session = |node: Option<NodePath>| {
                let cap = CapKind::SessionTokens;
                called(Some((cap, node))).granted(cap, Some(&x))
            };
            assert_eq!(of_a_session(Some(call.join_path(&x))), 1, "{call}/x");
            assert_eq!(of_a_session(Some(x.clone())), 0, "`x` outside of {call}");
            assert_eq!(of_a_session(None), 1, "the run");
        }
    }

    /// An account that refuses the agent profile is no failure a workflow route can fix: neither a
    /// `session` route nor `*` takes it, at the node or in the defaults, and the node's failure
    /// decision offers to retry once the account is back or to apply another agent profile. A session
    /// that died still takes the route.
    ///
    /// Reached by: `crates/domain/src/event.rs`
    #[test]
    fn an_account_refusal_skips_every_route_and_asks_the_person() {
        for (node_route, default_route) in [
            ("on_failure: {session: {retry: 3}}", r#"{"*": ask}"#),
            (r#"on_failure: {"*": {retry: 3}}"#, r#"{"*": ask}"#),
            ("", r#"{session: {retry: 3}, "*": ask}"#),
            ("", r#"{"*": {retry: 3}}"#),
        ] {
            let next = |cause| after_failing(node_route, default_route, Failure::Session { cause });
            for cause in [
                SessionFailureCause::QuotaExhausted,
                SessionFailureCause::RefusedAuthentication,
                SessionFailureCause::RefusedModel,
                SessionFailureCause::FlaggedRequest,
            ] {
                let steps = next(cause.clone());
                assert!(
                    matches!(steps.as_slice(), [Step::OpenFailureDecision { menu, .. }]
                        if menu.iter().map(|o| o.id.as_str()).collect::<Vec<_>>()
                            == ["retry", "rebind", "stop"]),
                    "{node_route} {default_route} {cause:?}: {steps:?}"
                );
            }
            let retried = next(SessionFailureCause::Died);
            assert!(
                goes_again(&retried),
                "{node_route} {default_route}: a died session takes the route: {retried:?}"
            );
        }
    }

    /// No work is at fault when the reviews of a step share a model. A route for every failure
    /// would send good work back, or make the same review again on the same model, so it does not
    /// take that one. A route written for it does, wherever it is.
    ///
    /// Reached by: `crates/domain/src/event.rs`
    #[test]
    fn reviews_that_share_a_model_take_only_a_route_written_for_that() {
        let alike = || Failure::Independence {
            reason: "Both ran on Sonnet 5.6.".to_owned(),
        };
        for (node_route, default_route, is_taken) in [
            (r#"on_failure: {"*": {retry: 3}}"#, r#"{"*": ask}"#, false),
            ("", r#"{"*": {retry: 3}}"#, false),
            (
                "on_failure: {independence: {retry: 3}}",
                r#"{"*": ask}"#,
                true,
            ),
            ("", r#"{independence: {retry: 3}, "*": ask}"#, true),
            (
                r#"on_failure: {"*": ask}"#,
                r#"{independence: {retry: 3}, "*": ask}"#,
                true,
            ),
        ] {
            let steps = after_failing(node_route, default_route, alike());
            assert_eq!(
                goes_again(&steps),
                is_taken,
                "{node_route} {default_route}: {steps:?}"
            );
        }
    }

    /// What comes after the only step of a workflow fails for the first time, where the step and
    /// the defaults have these routes.
    fn after_failing(node_route: &str, default_route: &str, failure: Failure) -> Vec<Step> {
        let workflow = parse_workflow(&format!(
            "version: 1\ndefaults: {{role: builder, on_failure: {default_route}}}\nnodes:\n  draft:\n    kind: agent\n    prompt: Draft\n    outputs: {{summary: text}}\n    {node_route}\n"
        ))
        .unwrap();
        let plan = check_workflow(workflow, &test_cfg(), &CheckContext::default()).unwrap();
        let node = NodePath::parse("draft").unwrap();
        let started = EventBody::NodeStarted {
            node: node.clone(),
            visit: 1,
            base_commit: "a".repeat(40),
            reads: vec![],
            run_changed_digest: None,
        };
        let failed = EventBody::NodeFailed {
            node,
            visit: 1,
            failure,
        };
        let log = [
            mk_ev(1, base_created()),
            mk_ev(2, started),
            mk_ev(3, failed),
        ];
        next(&replay(&log), &plan)
    }

    fn goes_again(steps: &[Step]) -> bool {
        let mut steps = steps.iter();
        steps.any(|step| matches!(step, Step::RunAgent { .. } | Step::LeaseTree { .. }))
    }

    /// Reached by: `crates/domain/src/fold.rs`, `crates/engine/src/exec_loop/tasks.rs`
    #[test]
    fn parked_reply_leaves_a_sibling_failure_for_the_declared_route() {
        let workflow = parse_workflow(
            r#"
version: 1
defaults: {role: builder, on_failure: {"*": ask}}
nodes:
  implement:
    kind: tasks
    plan: self
    prompt: Implement
"#,
        )
        .unwrap();
        let plan = check_workflow(workflow, &test_cfg(), &CheckContext::default()).unwrap();
        let node = NodePath::parse("implement").unwrap();
        let decision = DecisionId::example();
        let state = replay(&[
            mk_ev(1, base_created()),
            mk_ev(
                2,
                EventBody::NodeStarted {
                    node: node.clone(),
                    visit: 1,
                    base_commit: "a".repeat(40),
                    reads: vec![],
                    run_changed_digest: None,
                },
            ),
            mk_ev(
                3,
                EventBody::DecisionOpened {
                    decision: decision.clone(),
                    decision_kind: DecisionKind::OutsidePlan,
                    node: node.clone(),
                    menu: vec![],
                    commit: None,
                    expires_at: None,
                    parked_session: Some(SessionId::example()),
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            mk_ev(
                4,
                EventBody::NodeFailed {
                    node: node.clone(),
                    visit: 1,
                    failure: Failure::Session {
                        cause: SessionFailureCause::Died,
                    },
                },
            ),
        ]);
        assert!(next(&state, &plan).is_empty());
        let state = fold(
            state,
            &mk_ev(
                5,
                EventBody::DecisionResolved {
                    decision,
                    option: OptionId::parse("approve").unwrap(),
                    text: None,
                    checked_revision: None,
                    how: DecisionResolutionHow::Person,
                    outside_plan: None,
                },
            ),
        );
        assert!(
            matches!(next(&state, &plan).as_slice(), [Step::OpenFailureDecision {node: failed,..}] if failed == &node)
        );
    }

    #[test]
    fn findings_route_waits_for_review_and_failure_precedes_reopening() {
        let workflow = parse_workflow(
            r#"
version: 1
defaults: {role: builder, on_failure: {"*": ask}}
nodes:
  review:
    kind: agent
    prompt: Review
  optional:
    kind: gate
    after: [review]
    when: 'false'
    message: Optional?
    options: [{id: ok, label: OK}]
  fix:
    kind: gate
    after: [optional]
    when: 'open("major") > 0'
    message: Fix?
    options: [{id: ok, label: OK}]
  ship:
    kind: gate
    after: [fix]
    message: Ship?
    shows: [findings]
    options:
      - {id: ship, label: Ship, fits: 'open("major") == 0'}
      - {id: revise, label: Revise}
"#,
        )
        .unwrap();
        let plan = check_workflow(workflow, &test_cfg(), &CheckContext::default()).unwrap();
        let mut state = replay(&[mk_ev(1, base_created())]);
        assert!(matches!(
            next(&state, &plan).as_slice(),
            [Step::RunAgent { .. }]
        ));
        let review = NodePath::parse("review").unwrap();
        state.nodes.insert(
            review.clone(),
            crate::fold::NodeVisitState {
                visits: 1,
                last_started_seq: Some(2),
                last_finished_seq: Some(3),
                ..Default::default()
            },
        );
        assert!(
            matches!(next(&state, &plan).as_slice(), [Step::OpenGate { node, .. }] if node.as_str() == "ship")
        );
        state.nodes.insert(
            NodePath::parse("ship").unwrap(),
            crate::fold::NodeVisitState {
                visits: 1,
                last_started_seq: Some(4),
                last_finished_seq: Some(5),
                ..Default::default()
            },
        );
        assert!(matches!(
            next(&state, &plan).as_slice(),
            [Step::Finish { .. }]
        ));
        let visit = state.nodes.get_mut(&review).unwrap();
        visit.visits += 1;
        visit.last_started_seq = Some(6);
        visit.last_finished_seq = Some(7);
        assert!(
            matches!(next(&state, &plan).as_slice(), [Step::OpenGate { node, visit: 2, .. }] if node.as_str() == "ship")
        );
        state.open_findings.insert(
            crate::id::FindingId::example(),
            crate::document::FindingSeverity::Major,
        );
        assert!(
            matches!(next(&state, &plan).as_slice(), [Step::OpenGate { node, .. }] if node.as_str() == "fix")
        );
        state.gates.insert(
            GateId::parse("ship").unwrap(),
            OptionId::parse("ship").unwrap(),
        );
        assert!(matches!(
            next(&state, &plan).as_slice(),
            [Step::ReopenGate { .. }]
        ));
        state.nodes.get_mut(&review).unwrap().last_failed = Some(Failure::Session {
            cause: SessionFailureCause::Died,
        });
        assert!(
            matches!(next(&state, &plan).as_slice(), [Step::OpenFailureDecision { node, .. }] if node == &review)
        );
    }

    #[test]
    fn conditional_join_waits_for_routing_and_skips_only_settled_branches() {
        let wf = parse_workflow(
            r#"
version: 1
nodes:
  route:
    kind: gate
    message: Choose
    options: [{id: left, label: Left}, {id: right, label: Right}, {id: skip, label: Skip}]
  left:
    kind: gate
    when: 'gates.route == "left"'
    message: Left
    options: [{id: ok, label: OK}]
  right:
    kind: gate
    when: 'gates.route == "right"'
    message: Right
    options: [{id: ok, label: OK}]
  join:
    kind: gate
    after: [left, right]
    message: Join
    options: [{id: ok, label: OK}]
"#,
        )
        .unwrap();
        let plan = check_workflow(wf, &test_cfg(), &CheckContext::default()).unwrap();
        let initial = replay(&[mk_ev(1, base_created())]);
        assert!(
            matches!(next(&initial, &plan).as_slice(), [Step::OpenGate { node, .. }] if node.as_str() == "route")
        );
        for choice in ["left", "right", "skip"] {
            let mut script = PureScript::default();
            script
                .gate_answers
                .insert(("route".into(), 1), OptionId::parse(choice).unwrap());
            let (events, _) = run_pure_driver(RunId::example(), &plan, BTreeMap::new(), &script);
            let visits: Vec<_> = events
                .iter()
                .filter_map(|e| match &e.body {
                    EventBody::NodeStarted { node, .. } => Some(node.as_str()),
                    _ => None,
                })
                .collect();
            if choice == "skip" {
                assert_eq!(visits, ["route", "join"]);
            } else {
                assert_eq!(visits, ["route", choice, "join"]);
            }
        }
    }

    #[test]
    fn visit_two_parked_resume_and_retry_are_never_skipped() {
        let yaml = r#"
version: 1
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    permissions: edit
    scope: tree
    prompt: "do work"
  review:
    kind: gate
    after: [work]
    message: "ok?"
    options:
      - { id: ship, label: "Ship" }
      - { id: redo, label: "Redo", to: work }
"#;
        let wf = parse_workflow(yaml).unwrap();
        let plan = check_workflow(wf, &test_cfg(), &CheckContext::default()).unwrap();
        let work = NodePath::parse("work").unwrap();
        let review = NodePath::parse("review").unwrap();
        let d_gate = DecisionId::from_parts(1_767_225_600_000, 1);
        let d_ask = DecisionId::from_parts(1_767_225_600_000, 2);
        let d_fail = DecisionId::from_parts(1_767_225_600_000, 3);
        let sess = SessionId::example();

        // Visit 1 finishes, review routes back to work, visit 2 starts and parks on `ask`.
        let mut events = vec![
            mk_ev(1, base_created()),
            mk_ev(
                2,
                EventBody::NodeStarted {
                    node: work.clone(),
                    visit: 1,
                    base_commit: "a".repeat(40),
                    reads: Vec::new(),
                    run_changed_digest: None,
                },
            ),
            mk_ev(
                3,
                EventBody::NodeFinished {
                    node: work.clone(),
                    visit: 1,
                    outputs: BTreeMap::new(),
                },
            ),
            mk_ev(
                4,
                EventBody::NodeStarted {
                    node: review.clone(),
                    visit: 1,
                    base_commit: "a".repeat(40),
                    reads: Vec::new(),
                    run_changed_digest: None,
                },
            ),
            mk_ev(
                5,
                EventBody::DecisionOpened {
                    decision: d_gate.clone(),
                    decision_kind: DecisionKind::Gate,
                    node: review.clone(),
                    menu: vec![DecisionOption {
                        id: OptionId::parse("redo").unwrap(),
                        label: "Redo".into(),
                        offered: true,
                        withheld_reason: None,
                        to: Some(work.clone()),
                    }],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            mk_ev(
                6,
                EventBody::DecisionResolved {
                    decision: d_gate,
                    option: OptionId::parse("redo").unwrap(),
                    text: None,
                    checked_revision: None,
                    how: DecisionResolutionHow::Person,
                    outside_plan: None,
                },
            ),
            mk_ev(
                7,
                EventBody::NodeFinished {
                    node: review.clone(),
                    visit: 1,
                    outputs: BTreeMap::new(),
                },
            ),
            mk_ev(
                8,
                EventBody::NodeRouted {
                    from: review.clone(),
                    to: work.clone(),
                    round: 1,
                    rule: RouteRule::Option {
                        of: RoutingDecision::Gate,
                        option: OptionId::parse("redo").unwrap(),
                    },
                },
            ),
            // Visit 2 starts and parks on Questions.
            mk_ev(
                9,
                EventBody::NodeStarted {
                    node: work.clone(),
                    visit: 2,
                    base_commit: "a".repeat(40),
                    reads: Vec::new(),
                    run_changed_digest: None,
                },
            ),
            mk_ev(
                10,
                EventBody::DecisionOpened {
                    decision: d_ask.clone(),
                    decision_kind: DecisionKind::Questions,
                    node: work.clone(),
                    menu: vec![DecisionOption {
                        id: OptionId::parse("answer").unwrap(),
                        label: "Answer".into(),
                        offered: true,
                        withheld_reason: None,
                        to: None,
                    }],
                    commit: None,
                    expires_at: None,
                    parked_session: Some(sess),
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            mk_ev(
                11,
                EventBody::DecisionResolved {
                    decision: d_ask,
                    option: OptionId::parse("answer").unwrap(),
                    text: None,
                    checked_revision: None,
                    how: DecisionResolutionHow::Person,
                    outside_plan: None,
                },
            ),
        ];

        let state_after_ask = replay(&events);
        let steps_after_ask = next(&state_after_ask, &plan);
        assert!(
            steps_after_ask
                .iter()
                .any(|s| matches!(s, Step::RunAgent { node, .. } if *node == work)),
            "visit 2 parked resume must re-run `work`, got {steps_after_ask:?}"
        );

        // Now fail visit 2 and resolve Failure with `retry` — must also re-run `work`!
        events.push(mk_ev(
            12,
            EventBody::NodeFailed {
                node: work.clone(),
                visit: 2,
                failure: Failure::Session {
                    cause: SessionFailureCause::Died,
                },
            },
        ));
        events.push(mk_ev(
            13,
            EventBody::DecisionOpened {
                decision: d_fail.clone(),
                decision_kind: DecisionKind::Failure,
                node: work.clone(),
                menu: vec![DecisionOption {
                    id: OptionId::parse("retry").unwrap(),
                    label: "Retry".into(),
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
        ));
        events.push(mk_ev(
            14,
            EventBody::DecisionResolved {
                decision: d_fail,
                option: OptionId::parse("retry").unwrap(),
                text: None,
                checked_revision: None,
                how: DecisionResolutionHow::Person,
                outside_plan: None,
            },
        ));
        let state_after_retry = replay(&events);
        let steps_after_retry = next(&state_after_retry, &plan);
        assert!(
            steps_after_retry
                .iter()
                .any(|s| matches!(s, Step::RunAgent { node, .. } if *node == work)),
            "visit 2 failure retry must re-run `work`, got {steps_after_retry:?}"
        );
    }

    #[test]
    fn failed_standby_node_retry_restores_owed_by_route() {
        let yaml = r#"
version: 1
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    permissions: edit
    scope: tree
    prompt: "do work"
  repair:
    kind: agent
    permissions: edit
    scope: tree
    standby: true
    prompt: "repair"
  gate:
    kind: gate
    after: [work]
    message: "ok?"
    options:
      - { id: ship, label: "Ship" }
      - { id: fix, label: "Fix", to: repair }
"#;
        let wf = parse_workflow(yaml).unwrap();
        let plan = check_workflow(wf, &test_cfg(), &CheckContext::default()).unwrap();
        let work = NodePath::parse("work").unwrap();
        let repair = NodePath::parse("repair").unwrap();
        let gate = NodePath::parse("gate").unwrap();
        let d_fail = DecisionId::from_parts(1_767_225_600_000, 9);

        let events = vec![
            mk_ev(1, base_created()),
            mk_ev(
                2,
                EventBody::NodeStarted {
                    node: work.clone(),
                    visit: 1,
                    base_commit: "a".repeat(40),
                    reads: Vec::new(),
                    run_changed_digest: None,
                },
            ),
            mk_ev(
                3,
                EventBody::NodeFinished {
                    node: work,
                    visit: 1,
                    outputs: BTreeMap::new(),
                },
            ),
            mk_ev(
                4,
                EventBody::NodeRouted {
                    from: gate,
                    to: repair.clone(),
                    round: 1,
                    rule: RouteRule::Option {
                        of: RoutingDecision::Gate,
                        option: OptionId::parse("fix").unwrap(),
                    },
                },
            ),
            mk_ev(
                5,
                EventBody::NodeStarted {
                    node: repair.clone(),
                    visit: 1,
                    base_commit: "a".repeat(40),
                    reads: Vec::new(),
                    run_changed_digest: None,
                },
            ),
            mk_ev(
                6,
                EventBody::NodeFailed {
                    node: repair.clone(),
                    visit: 1,
                    failure: Failure::Session {
                        cause: SessionFailureCause::Died,
                    },
                },
            ),
            mk_ev(
                7,
                EventBody::DecisionOpened {
                    decision: d_fail.clone(),
                    decision_kind: DecisionKind::Failure,
                    node: repair.clone(),
                    menu: vec![DecisionOption {
                        id: OptionId::parse("retry").unwrap(),
                        label: "Retry".into(),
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
            mk_ev(
                8,
                EventBody::DecisionResolved {
                    decision: d_fail,
                    option: OptionId::parse("retry").unwrap(),
                    text: None,
                    checked_revision: None,
                    how: DecisionResolutionHow::Person,
                    outside_plan: None,
                },
            ),
        ];

        let state = replay(&events);
        let steps = next(&state, &plan);
        assert!(
            steps
                .iter()
                .any(|s| matches!(s, Step::RunAgent { node, .. } if *node == repair)),
            "retrying failed standby node must re-enter `repair`, got {steps:?}"
        );
    }

    /// Reached by: `crates/domain/src/expr.rs`
    #[test]
    fn runtime_errors_cannot_skip_approval_before_a_command() {
        let workflow = parse_workflow(
            r#"version: 1
inputs: {severity: {type: text}}
defaults: {on_failure: {"*": ask}}
nodes:
  approval:
    kind: gate
    ask: always
    when: 'open(inputs.severity) == 0'
    options: [{id: approve, label: Approve}]
  publish:
    kind: command
    after: [approval]
    script: "true"
"#,
        )
        .unwrap();
        let plan = check_workflow(workflow, &test_cfg(), &CheckContext::default()).unwrap();
        let mut state = replay(&[mk_ev(1, base_created())]);
        for severity in [None, Some("majro")] {
            if let Some(value) = severity {
                state.inputs.insert("severity".into(), value.into());
            }
            let steps = next(&state, &plan);
            assert!(
                matches!(steps.as_slice(), [Step::OpenFailureDecision { node, menu, .. }]
                if node.as_str() == "approval" && menu.len() == 1 && menu[0].id.as_str() == "stop"
                    && !menu[0].label.contains("majro")),
                "{steps:?}"
            );
        }
        state.inputs.insert("severity".into(), "major".into());
        assert!(matches!(
            next(&state, &plan).as_slice(),
            [Step::OpenGate { .. }]
        ));
    }

    #[test]
    fn missing_output_never_activates_a_guarded_command() {
        for predicate in [
            "nodes.prepare.allow",
            "nodes.prepare.allow == true",
            "!(nodes.prepare.allow in [false])",
        ] {
            let wf = parse_workflow(&format!(
                r#"
version: 1
inputs: {{enabled: {{type: bool, default: false}}}}
defaults: {{on_failure: {{"*": ask}}}}
nodes:
  prepare:
    kind: command
    script: "true"
    when: inputs.enabled
    outputs: {{allow: bool}}
  publish:
    kind: command
    script: "true"
    when: '{predicate}'
"#
            ))
            .unwrap();
            let plan = check_workflow(wf, &test_cfg(), &CheckContext::default()).unwrap();
            let state = replay(&[mk_ev(1, base_created())]);
            assert!(
                matches!(next(&state, &plan).as_slice(), [Step::Finish { .. }]),
                "{predicate}"
            );
        }
    }

    /// Reached by: `crates/domain/src/check.rs`
    #[test]
    fn required_standby_reads_exclude_forward_work_under_untrusted_safe() {
        let workflow = parse_workflow(
            r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  repair: {kind: command, standby: true, script: "true", outputs: {note: text}}
  publish: {kind: command, script: "true", context: [nodes.repair.note]}
"#,
        )
        .unwrap();
        let context = CheckContext {
            profile: crate::check::CheckProfile::UntrustedSafe,
            ..CheckContext::default()
        };
        let plan = check_workflow(workflow, &test_cfg(), &context).unwrap();
        let state = replay(&[mk_ev(1, base_created())]);
        let steps = next(&state, &plan);
        assert!(
            matches!(steps.as_slice(), [Step::Finish { .. }]),
            "{steps:?}"
        );
    }

    #[test]
    fn standby_gate_requires_its_approval_before_the_sender() {
        let workflow = parse_workflow(
            r#"
version: 1
nodes:
  dispatch:
    kind: gate
    message: Start?
    options: [{id: retry, label: Retry, to: repair, max: 1}, {id: done, label: Done}]
  approve:
    kind: gate
    message: Approve?
    options: [{id: accept, label: Accept}]
  repair:
    kind: gate
    standby: true
    message: Repair?
    options: [{id: fix, label: Fix, requires: 'gates.approve == "accept"'}]
"#,
        )
        .unwrap();
        let errors = check_workflow(workflow, &test_cfg(), &CheckContext::default()).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|error| error.rule == crate::check::CheckRule::StandbyReady),
            "{errors:?}"
        );
    }

    /// Reached by: `crates/domain/src/expr.rs`, `crates/engine/src/exec_loop/judge.rs`
    #[test]
    fn path_outputs_drive_branch_and_menu_predicates() {
        let wf = parse_workflow(
            r#"version: 1
inputs: {pattern: {type: text, default: "src/*.rs"}}
defaults: {on_failure: {"*": ask}}
nodes:
  scan:
    kind: command
    script: "true"
    outputs: {files: paths}
  approval:
    kind: gate
    when: 'matches(nodes.scan.files, inputs.pattern)'
    options: [{id: approve, label: Approve}]
  delivery:
    kind: gate
    after: [approval]
    options:
      - {id: publish, label: Publish, requires: 'matches(nodes.scan.files, "src/*.rs")'}
      - {id: hold, label: Hold}
"#,
        )
        .unwrap();
        let plan = check_workflow(wf, &test_cfg(), &CheckContext::default()).unwrap();
        for (files, matched) in [
            (serde_json::json!(["src/a.rs"]), true),
            (serde_json::json!(["docs/a.rs"]), false),
            (serde_json::json!([]), false),
        ] {
            let mut state = replay(&[mk_ev(1, base_created())]);
            assert!(
                matches!(next(&state, &plan).as_slice(), [Step::RunCommand { node, .. }] if node.as_str() == "scan")
            );
            state.nodes.insert(
                NodePath::parse("scan").unwrap(),
                crate::fold::NodeVisitState {
                    visits: 1,
                    last_started_seq: Some(2),
                    last_finished_seq: Some(3),
                    outputs: [(OutputName::parse("files").unwrap(), files)].into(),
                    ..Default::default()
                },
            );
            state.inputs.insert("pattern".into(), "[".into());
            assert!(
                matches!(next(&state, &plan).as_slice(), [Step::OpenFailureDecision { node, .. }] if node.as_str() == "approval")
            );
            state.inputs.remove("pattern");
            if matched {
                assert!(
                    matches!(next(&state, &plan).as_slice(), [Step::OpenGate {node, ..}] if node.as_str() == "approval")
                );
                state.gates.insert(
                    GateId::parse("approval").unwrap(),
                    OptionId::parse("approve").unwrap(),
                );
                state.nodes.insert(
                    NodePath::parse("approval").unwrap(),
                    crate::fold::NodeVisitState {
                        visits: 1,
                        last_started_seq: Some(4),
                        last_finished_seq: Some(5),
                        ..Default::default()
                    },
                );
            }
            let steps = next(&state, &plan);
            assert!(
                matches!(steps.as_slice(), [Step::OpenGate {node, menu, ..}]
                if node.as_str() == "delivery" && menu[0].offered == matched && menu[1].offered),
                "{steps:?}"
            );
        }
    }

    /// A run's inputs never change, so a node whose `when:` reads them alone and is false runs
    /// at no walk, and neither does a node that requires its output. What a later walk can
    /// change rules nothing out: an input the request does not give, a gate's answer and the
    /// open findings. Neither does an order alone (`after:`), nor a `when:` on a standby node,
    /// which a route starts outside the walk.
    #[test]
    fn only_the_runs_inputs_rule_a_node_out_for_the_whole_run() {
        let workflow = parse_workflow(
            r#"version: 1
defaults: {on_failure: {"*": ask}}
inputs:
  publish: {type: bool, default: false}
  channel: {type: text}
nodes:
  ask: {kind: gate, options: [{id: go, label: Go}, {id: stop, label: Stop}]}
  build: {kind: command, script: "true", when: 'inputs.publish', outputs: {note: text}}
  announce: {kind: command, script: "true", context: [nodes.build.note]}
  tidy: {kind: command, script: "true", after: [build]}
  on-answer: {kind: command, script: "true", after: [ask], when: 'gates.ask == "go"'}
  on-findings: {kind: command, script: "true", when: 'inputs.publish || open("major") > 0'}
  on-channel: {kind: command, script: "true", when: 'inputs.channel == "beta"'}
  repair: {kind: command, standby: true, script: "true", when: 'inputs.publish'}
"#,
        )
        .unwrap();
        let plan = check_workflow(workflow, &test_cfg(), &CheckContext::default()).unwrap();
        let ruled_out = |inputs: &[(&str, &str)]| -> Vec<String> {
            let inputs = inputs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect();
            nodes_inputs_rule_out(&plan, &inputs)
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(ruled_out(&[]), ["announce", "build"]);
        assert_eq!(
            ruled_out(&[("channel", "stable")]),
            ["announce", "build", "on-channel"]
        );
        assert_eq!(
            ruled_out(&[("publish", "true"), ("channel", "beta")]),
            Vec::<String>::new()
        );
        // The scheduler agrees at the start of the run: it enters none of them.
        let mut state = replay(&[mk_ev(1, base_created())]);
        state.inputs.insert("channel".into(), "stable".into());
        let entered = active_walk_nodes(&state, &plan);
        for id in nodes_inputs_rule_out(&plan, &state.inputs) {
            assert!(!entered.contains(&id), "{id}");
        }
    }

    #[test]
    fn invalid_enum_values_cannot_satisfy_a_negative_guard_on_replay() {
        let workflow = parse_workflow(
            r#"version: 1
inputs: {mode: {type: enum, values: [hold, publish], default: holdd}}
nodes:
  approval:
    kind: gate
    when: 'inputs.mode != "hold"'
    options: [{id: approve, label: Approve}]
"#,
        )
        .unwrap();
        let plan = check_workflow(workflow, &test_cfg(), &CheckContext::default()).unwrap();
        for (mode, allowed) in [
            (None, false),
            (Some("invalid"), false),
            (Some("hold"), false),
            (Some("publish"), true),
        ] {
            let mut state = replay(&[mk_ev(1, base_created())]);
            if let Some(mode) = mode {
                state.inputs.insert("mode".into(), mode.into());
            }
            let steps = next(&state, &plan);
            assert_eq!(
                matches!(steps.as_slice(), [Step::OpenGate { .. }]),
                allowed,
                "{mode:?}: {steps:?}"
            );
        }
    }

    #[test]
    fn gate_with_no_eligible_choices_offers_a_failure_exit() {
        let wf = parse_workflow(
            r#"version: 1
inputs: {enabled: {type: bool, default: false}}
nodes:
  approve:
    kind: gate
    message: Approve?
    options: [{id: go, label: Go, requires: inputs.enabled}]
"#,
        )
        .unwrap();
        let plan = check_workflow(wf, &test_cfg(), &CheckContext::default()).unwrap();
        let mut state = replay(&[mk_ev(1, base_created())]);
        let steps = next(&state, &plan);
        assert!(
            matches!(steps.as_slice(), [Step::OpenFailureDecision { menu, .. }]
            if menu.iter().any(|o| o.offered && o.id.as_str() == "stop")),
            "{steps:?}"
        );
        state.inputs.insert("enabled".into(), "true".into());
        assert!(
            matches!(next(&state, &plan).as_slice(), [Step::OpenGate { menu, .. }]
            if menu.iter().any(|o| o.offered && o.id.as_str() == "go"))
        );
    }

    #[test]
    fn gate_prerequisites_wait_for_producers_and_use_typed_inputs() {
        let workflow = parse_workflow(
            r#"
version: 1
inputs:
  enabled: {type: bool, default: true}
  count: {type: int, default: 1}
  issues: {type: findings}
  work: {type: tasks}
nodes:
  prepare:
    kind: gate
    message: Prepare?
    options: [{id: ok, label: OK}]
  approve:
    kind: gate
    after: [prepare]
    message: Approve?
    options: [{id: accept, label: Accept}]
  ship:
    kind: gate
    message: Ship?
    options:
      - {id: ship, label: Ship, requires: 'gates.approve == "accept"'}
      - {id: enabled, label: Enabled, requires: 'inputs.enabled'}
      - {id: positive, label: Positive, requires: 'inputs.count > 0'}
      - {id: clear, label: Clear, requires: 'count(inputs.issues) == 0'}
      - {id: empty, label: Empty, requires: 'count(inputs.work) == 0'}
      - {id: hold, label: Hold}
"#,
        )
        .unwrap();
        let plan = check_workflow(workflow, &test_cfg(), &CheckContext::default()).unwrap();
        let mut state = replay(&[mk_ev(1, base_created())]);
        for (name, choice, start) in [("prepare", "ok", 2), ("approve", "accept", 4)] {
            let steps = next(&state, &plan);
            assert!(
                matches!(steps.as_slice(), [Step::OpenGate { node, .. }] if node.as_str() == name),
                "{steps:?}"
            );
            state.gates.insert(
                GateId::parse(name).unwrap(),
                OptionId::parse(choice).unwrap(),
            );
            state.nodes.insert(
                NodePath::parse(name).unwrap(),
                crate::fold::NodeVisitState {
                    visits: 1,
                    last_started_seq: Some(start),
                    last_finished_seq: Some(start + 1),
                    ..Default::default()
                },
            );
        }
        state
            .inputs
            .insert("issues".into(), r#"{"findings":[]}"#.into());
        state.inputs.insert(
            "work".into(),
            r#"{"claim":"No work","why":{"reason":"Nothing asks for it","from":[]},"steps":[],"limits":{"same":[]},"sources":{"read":[]}}"#.into(),
        );
        for (enabled, count, expected) in [
            ("", "", true),
            ("true", "2", true),
            ("true\n", " 2\n", true),
            ("false", "0", false),
            ("bad", "bad", false),
        ] {
            if !enabled.is_empty() {
                state.inputs.insert("enabled".into(), enabled.into());
                state.inputs.insert("count".into(), count.into());
            }
            let steps = next(&state, &plan);
            let [Step::OpenGate { menu, .. }] = steps.as_slice() else {
                panic!("{steps:?}")
            };
            assert!(menu[0].offered);
            assert_eq!(menu[1].offered, expected);
            assert_eq!(menu[2].offered, expected);
            assert!(menu[3].offered && menu[4].offered);
            let mut standing = state.clone();
            standing.gates.insert(
                GateId::parse("ship").unwrap(),
                OptionId::parse("hold").unwrap(),
            );
            assert_eq!(
                may_request_reopen(
                    &standing,
                    &plan,
                    &NodePath::parse("ship").unwrap(),
                    &menu[1].id
                ),
                expected
            );
            assert_eq!(
                may_request_reopen(
                    &standing,
                    &plan,
                    &NodePath::parse("ship").unwrap(),
                    &menu[2].id
                ),
                expected
            );
        }
    }

    #[test]
    fn changing_branches_discards_skipped_approvals_and_recommendations() {
        let workflow = parse_workflow(
            r#"
version: 1
defaults: {role: builder, on_failure: {"*": ask}}
nodes:
  mode:
    kind: gate
    message: Mode?
    options: [{id: assisted, label: Assisted}, {id: manual, label: Manual}]
  suggest:
    kind: agent
    prompt: Suggest
    when: 'gates.mode == "assisted"'
    outputs: {rec: recommendation}
  approve:
    kind: gate
    when: 'gates.mode == "assisted"'
    message: Approve?
    options: [{id: accept, label: Accept}]
  publish:
    kind: gate
    when: 'gates.approve == "accept"'
    message: Publish?
    options: [{id: ok, label: OK}]
  ship:
    kind: gate
    recommended_by: suggest
    message: Ship?
    options:
      - {id: ship, label: Ship}
      - {id: expedite, label: Expedite, requires: 'gates.approve == "accept"'}
"#,
        )
        .unwrap();
        let plan = check_workflow(workflow, &test_cfg(), &CheckContext::default()).unwrap();
        let mut state = replay(&[mk_ev(1, base_created())]);
        for (name, start) in [("approve", 4), ("suggest", 6), ("ship", 8), ("mode", 10)] {
            state.nodes.insert(
                NodePath::parse(name).unwrap(),
                crate::fold::NodeVisitState {
                    visits: 1,
                    last_started_seq: Some(start),
                    last_finished_seq: Some(start + 1),
                    ..Default::default()
                },
            );
        }
        state
            .nodes
            .get_mut(&NodePath::parse("suggest").unwrap())
            .unwrap()
            .outputs
            .insert(
                OutputName::parse("rec").unwrap(),
                serde_json::json!({"gates":{"ship":"ship"}}),
            );
        for (name, choice) in [("mode", "manual"), ("approve", "accept")] {
            state.gates.insert(
                GateId::parse(name).unwrap(),
                OptionId::parse(choice).unwrap(),
            );
        }
        let steps = next(&state, &plan);
        assert!(
            matches!(steps.as_slice(), [Step::OpenGate { node, visit: 2, auto_answer: None, .. }] if node.as_str() == "ship"),
            "{steps:?}"
        );
        state.given_gates.insert(
            GateId::parse("ship").unwrap(),
            OptionId::parse("expedite").unwrap(),
        );
        let steps = next(&state, &plan);
        assert!(
            matches!(steps.as_slice(), [Step::OpenGate { auto_answer: None, menu, .. }] if !menu[1].offered),
            "{steps:?}"
        );
    }

    fn offered(menu: &[DecisionOption]) -> Vec<(&str, Option<&str>)> {
        let entries = menu.iter();
        entries
            .map(|entry| {
                assert_eq!(entry.offered, entry.withheld_reason.is_none());
                (entry.id.as_str(), entry.withheld_reason.as_deref())
            })
            .collect()
    }

    #[test]
    fn a_gate_offers_the_ways_back_of_the_path_the_run_took() {
        let workflow = parse_workflow(
            r#"
version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  depth:
    kind: gate
    options: [{id: quick, label: Quick}, {id: thorough, label: Thorough}]
  change: {kind: command, script: "true", when: 'gates.depth == "quick"'}
  plan: {kind: command, script: "true", when: 'gates.depth == "thorough"'}
  ship:
    kind: gate
    after: [change, plan]
    options:
      - {id: ship, label: Ship}
      - {id: adjust, label: Revise plan, to: plan, max: 2}
      - {id: adjust-change, label: Revise quick change, to: change, max: 1}
"#,
        )
        .unwrap();
        let plan = check_workflow(workflow, &test_cfg(), &CheckContext::default()).unwrap();
        for (depth, step, way_back, rounds, used_up) in [
            (
                "thorough",
                "plan",
                "adjust",
                2,
                "`plan` was sent back twice, the most this gate allows",
            ),
            (
                "quick",
                "change",
                "adjust-change",
                1,
                "`change` was sent back once, the most this gate allows",
            ),
        ] {
            let mut state = replay(&[mk_ev(1, base_created())]);
            let depth = OptionId::parse(depth).unwrap();
            state.gates.insert(GateId::parse("depth").unwrap(), depth);
            for (at, name) in [(2, "depth"), (4, step)] {
                state.nodes.insert(
                    NodePath::parse(name).unwrap(),
                    crate::fold::NodeVisitState {
                        visits: 1,
                        last_started_seq: Some(at),
                        last_finished_seq: Some(at + 1),
                        ..Default::default()
                    },
                );
            }
            for (rounds, why_not) in [(0, None), (rounds, Some(used_up))] {
                let sent_back = state.nodes.get_mut(&NodePath::parse(step).unwrap());
                sent_back.unwrap().route_rounds = rounds;
                let steps = next(&state, &plan);
                let [Step::OpenGate { menu, .. }] = steps.as_slice() else {
                    panic!("{steps:?}")
                };
                assert_eq!(offered(menu), [("ship", None), (way_back, why_not)]);
            }
        }
    }

    #[test]
    fn given_choice_preserves_required_recommendation_reads() {
        let workflow = parse_workflow(
            r#"
version: 1
defaults: {role: builder, on_failure: {"*": ask}}
nodes:
  suggest:
    kind: agent
    prompt: Suggest
    outputs: {rec: recommendation}
  approve:
    kind: gate
    recommended_by: suggest
    shows: [nodes.suggest.rec]
    message: Approve?
    options: [{id: accept, label: Accept}]
  publish:
    kind: gate
    when: 'gates.approve == "accept"'
    message: Publish?
    options: [{id: ok, label: OK}]
"#,
        )
        .unwrap();
        let plan = check_workflow(workflow, &test_cfg(), &CheckContext::default()).unwrap();
        let answers = BTreeMap::from([(
            GateId::parse("approve").unwrap(),
            OptionId::parse("accept").unwrap(),
        )]);
        let (events, _) = run_pure_driver(RunId::example(), &plan, answers, &PureScript::default());
        let visits: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.body {
                EventBody::NodeStarted { node, .. } => Some(node.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(visits, ["suggest", "approve", "publish"]);
    }

    /// Reached by: `crates/domain/src/check.rs`
    #[test]
    fn given_gate_skips_recommendation_but_waits_for_its_review() {
        let workflow = parse_workflow(
            r#"
version: 1
defaults: {role: builder, on_failure: {"*": ask}}
nodes:
  review:
    kind: agent
    prompt: Review
  suggest:
    kind: agent
    prompt: Suggest
    after: [review]
    outputs: {rec: recommendation}
  ship:
    kind: gate
    recommended_by: suggest
    shows: [findings]
    message: Ship?
    options: [{id: ship, label: Ship}, {id: revise, label: Revise}]
"#,
        )
        .unwrap();
        let plan = check_workflow(workflow, &test_cfg(), &CheckContext::default()).unwrap();
        for policy in [
            crate::config::AskPolicy::WhenNeeded,
            crate::config::AskPolicy::Always,
        ] {
            let options = crate::check::WalkOptions {
                default_ask: policy,
                gates: BTreeMap::from([(
                    NodeId::parse("ship").unwrap(),
                    OptionId::parse("ship").unwrap(),
                )]),
                ..Default::default()
            };
            let preview = crate::check::simulate_walk(&plan, &options);
            let steps: Vec<_> = preview
                .entries
                .iter()
                .map(|entry| entry.node.as_str())
                .collect();
            match policy {
                crate::config::AskPolicy::WhenNeeded => assert_eq!(steps, ["review", "ship"]),
                crate::config::AskPolicy::Always => {
                    assert_eq!(steps, ["review", "suggest", "ship"])
                }
            }
        }
        let mut state = replay(&[mk_ev(1, base_created())]);
        state.given_gates.insert(
            GateId::parse("ship").unwrap(),
            OptionId::parse("ship").unwrap(),
        );
        assert!(
            matches!(next(&state, &plan).as_slice(), [Step::RunAgent { node, .. }] if node.as_str() == "review")
        );
        state.nodes.insert(
            NodePath::parse("review").unwrap(),
            crate::fold::NodeVisitState {
                visits: 1,
                last_started_seq: Some(2),
                last_finished_seq: Some(3),
                ..Default::default()
            },
        );
        state.open_findings.insert(
            crate::id::FindingId::example(),
            crate::document::FindingSeverity::Major,
        );
        assert!(
            matches!(next(&state, &plan).as_slice(), [Step::OpenGate { node, auto_answer: None, .. }] if node.as_str() == "ship")
        );
    }

    #[test]
    fn recommended_by_auto_answers_when_needed_and_discards_when_always() {
        let yaml = r#"
version: 1
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  sort:
    kind: agent
    permissions: read
    prompt: "sort"
    outputs:
      rec: recommendation
  depth:
    kind: gate
    after: [sort]
    recommended_by: sort
    shows: [findings]
    message: "Choose depth"
    options:
      - { id: quick, label: "Quick" }
      - { id: thorough, label: "Thorough" }
"#;
        let wf = parse_workflow(yaml).unwrap();
        let plan = check_workflow(wf, &test_cfg(), &CheckContext::default()).unwrap();
        let sort = NodePath::parse("sort").unwrap();
        let mut outs = BTreeMap::new();
        outs.insert(
            OutputName::parse("rec").unwrap(),
            serde_json::json!({ "gates": { "depth": "quick" } }),
        );
        let events = vec![
            mk_ev(1, base_created()),
            mk_ev(
                2,
                EventBody::NodeStarted {
                    node: sort.clone(),
                    visit: 1,
                    base_commit: "a".repeat(40),
                    reads: Vec::new(),
                    run_changed_digest: None,
                },
            ),
            mk_ev(
                3,
                EventBody::NodeFinished {
                    node: sort,
                    visit: 1,
                    outputs: outs,
                },
            ),
        ];
        let state = replay(&events);
        let steps = next(&state, &plan);
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::OpenGate {
                    auto_answer: Some((opt, DecisionResolutionHow::Recommendation)),
                    discarded_auto: None,
                    ..
                } if opt.as_str() == "quick"
            )),
            "expected recommendation auto-answer `quick`, got {steps:?}"
        );

        // With `ask: always`, recommendation is discarded into `discarded_auto`.
        let mut state_always = state;
        state_always.config.default_ask = crate::config::AskPolicy::Always;
        let steps_always = next(&state_always, &plan);
        assert!(
            steps_always.iter().any(|s| matches!(
                s,
                Step::OpenGate {
                    auto_answer: None,
                    discarded_auto: Some(_),
                    ..
                }
            )),
            "expected discarded_auto under ask:always, got {steps_always:?}"
        );
    }

    #[test]
    fn reopen_gate_is_forward_only_checks_requires_and_respects_defaults_ask_always() {
        let yaml = r#"
version: 1
description: Forward-only gate reopening with requires and defaults.ask always
defaults:
  role: builder
  ask: always
  on_failure: { "*": ask }
nodes:
  sort:
    kind: agent
    prompt: Sort
    outputs:
      files: int
      ready: bool
  depth:
    kind: gate
    after: [sort]
    options:
      - id: quick
        label: Quick
        fits: nodes.sort.files <= 2
      - id: direct
        label: Direct
        fits: count(nodes.plan.tasks) <= 3
      - id: gated
        label: Gated
        requires: nodes.sort.ready == true
      - id: thorough
        label: Thorough
  plan:
    kind: agent
    after: [depth]
    prompt: Plan
    outputs:
      tasks: tasks
"#;
        let wf = parse_workflow(yaml).unwrap();
        let plan = check_workflow(wf, &test_cfg(), &CheckContext::default()).unwrap();

        let sort_np = NodePath::parse("sort").unwrap();
        let depth_np = NodePath::parse("depth").unwrap();
        let plan_np = NodePath::parse("plan").unwrap();
        let dec1 = DecisionId::from_parts(1_767_225_600_000, 1);

        let mut sort_outs = BTreeMap::new();
        sort_outs.insert(OutputName::parse("files").unwrap(), serde_json::json!(1));
        sort_outs.insert(
            OutputName::parse("ready").unwrap(),
            serde_json::json!(false),
        );

        let mut plan_outs = BTreeMap::new();
        plan_outs.insert(
            OutputName::parse("tasks").unwrap(),
            serde_json::json!({ "tasks": ["t1", "t2", "t3", "t4"] }),
        );

        let events = vec![
            mk_ev(1, base_created()),
            mk_ev(
                2,
                EventBody::NodeStarted {
                    node: sort_np.clone(),
                    visit: 1,
                    base_commit: "a".repeat(40),
                    reads: Vec::new(),
                    run_changed_digest: None,
                },
            ),
            mk_ev(
                3,
                EventBody::NodeFinished {
                    node: sort_np,
                    visit: 1,
                    outputs: sort_outs,
                },
            ),
            mk_ev(
                4,
                EventBody::NodeStarted {
                    node: depth_np.clone(),
                    visit: 1,
                    base_commit: "a".repeat(40),
                    reads: Vec::new(),
                    run_changed_digest: None,
                },
            ),
            mk_ev(
                5,
                EventBody::DecisionOpened {
                    decision: dec1.clone(),
                    decision_kind: DecisionKind::Gate,
                    node: depth_np.clone(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            mk_ev(
                6,
                EventBody::DecisionResolved {
                    decision: dec1,
                    option: OptionId::parse("direct").unwrap(),
                    text: None,
                    checked_revision: None,
                    how: DecisionResolutionHow::Person,
                    outside_plan: None,
                },
            ),
            mk_ev(
                7,
                EventBody::NodeFinished {
                    node: depth_np,
                    visit: 1,
                    outputs: BTreeMap::new(),
                },
            ),
            mk_ev(
                8,
                EventBody::NodeStarted {
                    node: plan_np.clone(),
                    visit: 1,
                    base_commit: "a".repeat(40),
                    reads: Vec::new(),
                    run_changed_digest: None,
                },
            ),
            mk_ev(
                9,
                EventBody::NodeFinished {
                    node: plan_np,
                    visit: 1,
                    outputs: plan_outs,
                },
            ),
        ];

        let state = replay(&events);
        let steps = next(&state, &plan);
        let Some(Step::ReopenGate {
            to,
            menu,
            auto_by_fit,
            ..
        }) = steps.first()
        else {
            panic!("expected Step::ReopenGate, got {steps:?}");
        };
        assert_eq!(
            to.as_str(),
            "thorough",
            "must skip `gated` whose `requires` is false and select `thorough`"
        );
        assert!(
            !auto_by_fit,
            "workflow.defaults.ask: always must prevent automatic fit promotion"
        );
        assert_eq!(
            offered(menu),
            [
                ("quick", Some("the run has gone past it")),
                (
                    "direct",
                    Some("it fits only when `count(nodes.plan.tasks) <= 3`")
                ),
                ("gated", Some("it requires `nodes.sort.ready == true`")),
                ("thorough", None),
            ]
        );
    }
}
