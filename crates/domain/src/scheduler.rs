//! Pure deterministic scheduler (`next(&RunState, &CheckedWorkflow) -> Vec<Step>`)
//! and in-memory pure driver for exhaustive log-cut replay and route testing.
//!
//! `next` never reads the clock, disk, or environment. Calling `next` twice on
//! identical state returns the exact same [`Step`] sequence with identical [`StepId`]s.

use std::collections::{BTreeMap, BTreeSet};

use crate::check::CheckedWorkflow;
use crate::document::DocumentKind;
use crate::event::{
    Actor, CapKind, DeadlineKind, DecisionKind, DecisionOption, DecisionResolutionHow, Event,
    EventBody, Failure, RunOutcome, RunStatus,
};
use crate::expr::{eval_expr, eval_fits, ExprValue, FitsOutcome, MapValueEnv};
use crate::fold::RunState;
use crate::id::{
    DecisionId, Digest, GateId, InputName, NodeId, NodePath, OptionId, OutputName, RunId, Seq,
    StepId, StepKind, Timestamp,
};
use crate::workflow::{FailureRoute, InputType, NodeKind, OutputType, ReadKind};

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
        rule: String,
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

/// Pure scheduler computing the exact next [`Step`]s from `state` and `plan`.
pub fn next(state: &RunState, plan: &CheckedWorkflow) -> Vec<Step> {
    if state.status.is_final() || state.status == RunStatus::Stopped || state.has_unknown_event {
        return Vec::new();
    }

    // 1. Handle any expired open decisions whose `on_expiry` option is still offered and hold no notes.
    for open in state.open_decisions.values() {
        if state.expired_decisions.contains(&open.decision) && open.notes.is_empty() {
            if let Ok(nid) = NodeId::parse(open.node.as_str()) {
                if let Some(node) = plan.workflow.nodes.get(&nid) {
                    if let NodeKind::Gate(g) = &node.kind {
                        if let Some((_, exp_opt)) = &g.on_expiry {
                            let offered = open.menu.iter().any(|m| m.id == *exp_opt && m.offered);
                            if offered {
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
                }
            }
        }
    }

    // 2. If any decision is open (or a session is parked), wait for resolution.
    if !state.open_decisions.is_empty() || state.has_parked_session() {
        return Vec::new();
    }

    let env = value_env_from_state(state, plan);

    // 3. Evaluate `fits` on all standing gates before starting the next node.
    for (gid, standing) in &state.gates {
        let Ok(nid) = NodeId::parse(gid.as_str()) else {
            continue;
        };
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
                                    && g.approvers.is_empty()
                                    && g.ask != Some(crate::config::AskPolicy::Always)
                                    && plan.workflow.defaults.ask
                                        != Some(crate::config::AskPolicy::Always)
                                    && state.config.default_ask != crate::config::AskPolicy::Always;
                                let mut reopen_menu = Vec::with_capacity(g.options.len());
                                for (idx, opt_item) in g.options.iter().enumerate() {
                                    let is_earlier = idx < pos;
                                    let is_from = idx == pos;
                                    let requires_ok = option_requires_ok(opt_item, &env);
                                    let fits_ok = match &opt_item.fits {
                                        None => true,
                                        Some((_, le, _)) => {
                                            !matches!(eval_fits(le, &env), Ok(FitsOutcome::False))
                                        }
                                    };
                                    let offered = idx > pos
                                        && requires_ok
                                        && fits_ok
                                        && opt_item.to.is_none();
                                    let withheld_reason = if is_earlier {
                                        Some(
                                            "earlier option cannot be reopened backward"
                                                .to_string(),
                                        )
                                    } else if is_from {
                                        Some("standing option no longer fits".to_string())
                                    } else if !requires_ok {
                                        Some("requires expression is false".to_string())
                                    } else if !fits_ok {
                                        Some("fits expression is false".to_string())
                                    } else if opt_item.to.is_some() {
                                        Some(
                                            "route option not offered on fits reopening"
                                                .to_string(),
                                        )
                                    } else {
                                        None
                                    };
                                    reopen_menu.push(DecisionOption {
                                        id: opt_item.id.clone(),
                                        label: opt_item.label.clone(),
                                        offered,
                                        withheld_reason,
                                        to: opt_item
                                            .to
                                            .as_ref()
                                            .map(|(_, t)| NodePath::from_node(t)),
                                    });
                                }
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
                                    menu: reopen_menu,
                                    auto_by_fit,
                                }];
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. Compute current active walk (excluding invariants, false `when`, inherited missing required reads).
    let active_walk = active_walk_from_state(state, plan, &env);

    // 4b. Route any failed node according to its declared `on_failure` (or `defaults.on_failure`),
    // unless a retry backoff deadline is currently pending.
    let retry_wait_pending = state
        .deadlines
        .values()
        .any(|(kind, _)| *kind == DeadlineKind::RetryWait);
    if !retry_wait_pending {
        for (path, ns) in &state.nodes {
            if ns.in_flight {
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
    }

    // 5. Check standby nodes first when owed a visit by a route.
    for (nid, node) in &plan.workflow.nodes {
        if !node.common.standby {
            continue;
        }
        let path = NodePath::from_node(nid);
        let ns = state.nodes.get(&path);
        if ns.is_some_and(|s| s.owed_by_route && !s.in_flight) {
            if !matches!(node.kind, NodeKind::Gate(_)) {
                let visits_cap = state.effective_visits_cap();
                if state.total_node_visits >= visits_cap {
                    let failure = Failure::Cap {
                        cap: CapKind::Visits,
                        used: u64::from(state.total_node_visits),
                        allowed: u64::from(visits_cap),
                    };
                    let default_ns = crate::fold::NodeVisitState::default();
                    return vec![open_failure_decision_step(
                        &path,
                        ns.unwrap_or(&default_ns),
                        &failure,
                        state,
                        None,
                    )];
                }
            }
            let visit = ns.map_or(1, |s| s.visits + 1);
            if let Some(env_name) = node_required_environment(node, &state.config) {
                if !state.active_environments.contains_key(&env_name) {
                    return vec![Step::ProvisionEnv {
                        step: StepId::derive(&path, visit, None, StepKind::ProvisionEnv, 1),
                        node: path,
                        env_name,
                    }];
                }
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

    // 6. Find ready nodes in the active walk using the single "up to date" rule.
    let mut ready_steps = Vec::new();
    let mut writer_scheduled = state
        .writer_lease_held_by
        .as_ref()
        .is_some_and(|holder| state.nodes.get(holder).is_some_and(|ns| ns.in_flight));

    for nid in &plan.topo_order {
        if !active_walk.contains(nid) {
            continue;
        }
        let Some(node) = plan.workflow.nodes.get(nid) else {
            continue;
        };
        if is_recommender_skipped(nid, node, state, plan) {
            continue;
        }
        let path = NodePath::from_node(nid);
        if is_up_to_date(nid, state, plan, &active_walk) {
            continue;
        }
        if state
            .nodes
            .get(&path)
            .is_some_and(|s| s.in_flight || s.last_failed.is_some())
        {
            continue;
        }
        // All in-walk dependencies must be up to date.
        let deps_ready = plan
            .forward_deps
            .get(nid)
            .into_iter()
            .flat_map(|s| s.iter())
            .filter(|d| {
                active_walk.contains(*d)
                    && plan
                        .workflow
                        .nodes
                        .get(*d)
                        .is_some_and(|dn| !is_recommender_skipped(d, dn, state, plan))
            })
            .all(|d| is_up_to_date(d, state, plan, &active_walk));
        if !deps_ready {
            continue;
        }

        // Delivery judgment before a delivery point (`pull_request` or gate showing `changes`)
        // when the commit changed and has not yet been judged.
        let is_delivery_point = matches!(&node.kind, NodeKind::PullRequest(_))
            || matches!(&node.kind, NodeKind::Gate(g) if g.shows.iter().any(|r| r.kind == ReadKind::Changes));
        if is_delivery_point
            && state.has_changes()
            && !state.delivered_judged_commits.contains(&state.head_commit)
        {
            return vec![Step::DeliveryJudge {
                step: StepId::derive(
                    &path,
                    state.nodes.get(&path).map_or(1, |s| s.visits + 1),
                    None,
                    StepKind::DeliveryJudge,
                    1,
                ),
                commit: state.head_commit.clone(),
                delivery_point: nid.as_str().to_string(),
            }];
        }

        if node.writes_tree() {
            if writer_scheduled || !ready_steps.is_empty() {
                continue;
            }
            writer_scheduled = true;
        } else if writer_scheduled {
            continue;
        }

        if !matches!(node.kind, NodeKind::Gate(_)) {
            let visits_cap = state.effective_visits_cap();
            let projected_visits = state
                .total_node_visits
                .saturating_add(u32::try_from(ready_steps.len()).unwrap_or(u32::MAX));
            if projected_visits >= visits_cap {
                if !ready_steps.is_empty() {
                    break;
                }
                let failure = Failure::Cap {
                    cap: CapKind::Visits,
                    used: u64::from(state.total_node_visits),
                    allowed: u64::from(visits_cap),
                };
                let default_ns = crate::fold::NodeVisitState::default();
                return vec![open_failure_decision_step(
                    &path,
                    state.nodes.get(&path).unwrap_or(&default_ns),
                    &failure,
                    state,
                    None,
                )];
            }
        }
        let visit = state.nodes.get(&path).map_or(1, |s| s.visits + 1);
        if let Some(env_name) = node_required_environment(node, &state.config) {
            if !state.active_environments.contains_key(&env_name) {
                return vec![Step::ProvisionEnv {
                    step: StepId::derive(&path, visit, None, StepKind::ProvisionEnv, 1),
                    node: path,
                    env_name,
                }];
            }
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
        .any(|s| s.in_flight || s.last_failed.is_some())
    {
        return Vec::new();
    }

    // 8. Final delivery judgment at `end` when changes exist and have not been judged.
    if state.has_changes() && !state.delivered_judged_commits.contains(&state.head_commit) {
        return vec![Step::DeliveryJudge {
            step: StepId::run_level(StepKind::DeliveryJudge, 1),
            commit: state.head_commit.clone(),
            delivery_point: "end".to_string(),
        }];
    }

    // 8b. Release any provisioned ephemeral environments before finishing the run.
    if !state.active_environments.is_empty() {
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

/// Returns the ephemeral environment required before executing `node`, checking both
/// the node's own `environment:` field and (for command nodes) the referenced command spec.
fn node_required_environment(
    node: &crate::workflow::Node,
    config: &crate::config::Config,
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

/// Builds a [`MapValueEnv`] containing typed run inputs, built-in run/project/workflow/work_item/vars
/// roots, resolved gate choices, accepted node outputs, recommender-skipped absences, and open-finding counts.
pub fn value_env_from_state(state: &RunState, plan: &CheckedWorkflow) -> MapValueEnv {
    let mut env = MapValueEnv::default();
    for (k, v) in &state.inputs {
        let typed_val = InputName::parse(k)
            .ok()
            .and_then(|id| plan.workflow.inputs.get(&id))
            .map(|decl| match decl.kind {
                InputType::Bool => match v.trim() {
                    "true" => ExprValue::Bool(true),
                    "false" => ExprValue::Bool(false),
                    _ => ExprValue::Text(v.clone()),
                },
                InputType::Int => v
                    .trim()
                    .parse::<i64>()
                    .map(ExprValue::Int)
                    .unwrap_or_else(|_| ExprValue::Text(v.clone())),
                InputType::Text | InputType::Enum | InputType::Document(_) => {
                    ExprValue::Text(v.clone())
                }
            })
            .unwrap_or_else(|| ExprValue::Text(v.clone()));
        env.values.insert(format!("inputs.{k}"), typed_val);
    }

    env.values.insert(
        "run.changed".to_string(),
        ExprValue::Paths(state.changed_paths.iter().cloned().collect()),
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
        "work_item.issue_type".to_string(),
        state
            .inputs
            .get("issue_type")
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
    for (nid, node) in &plan.workflow.nodes {
        if is_recommender_skipped(nid, node, state, plan) {
            for out_name in node.declared_outputs().keys() {
                env.values.insert(
                    format!("nodes.{}.{}", nid.as_str(), out_name.as_str()),
                    ExprValue::Absent,
                );
            }
        }
    }
    for (path, ns) in &state.nodes {
        for (out_name, val) in &ns.outputs {
            let key = format!("nodes.{}.{}", path.as_str(), out_name.as_str());
            if let Some(ev) = json_to_expr_value(val) {
                env.values.insert(key, ev);
            }
        }
    }
    env.findings = state.open_findings.values().copied().collect();

    // Mark outputs of nodes definitively excluded by `when == false` (or a required read of a
    // definitively excluded node) as `ExprValue::Absent` in topological order so downstream
    // `present(nodes.X.out?)` resolves to `false` instead of staying `NotYetKnown` forever.
    let mut excluded: BTreeSet<NodeId> = BTreeSet::new();
    for nid in &plan.topo_order {
        let Some(node) = plan.workflow.nodes.get(nid) else {
            continue;
        };
        if node.common.standby || node.is_invariant() {
            continue;
        }
        let when_is_false = node.common.when.as_ref().is_some_and(|(_, expr, _)| {
            matches!(eval_expr(expr, &env), Ok(Some(ExprValue::Bool(false))))
        });
        let req_dep_excluded = plan
            .forward_deps
            .get(nid)
            .into_iter()
            .flat_map(|s| s.iter())
            .any(|dep| plan.has_required_read(nid, dep) && excluded.contains(dep));
        if when_is_false || req_dep_excluded {
            excluded.insert(nid.clone());
            for out_name in node.declared_outputs().keys() {
                env.values.insert(
                    format!("nodes.{}.{}", nid.as_str(), out_name.as_str()),
                    ExprValue::Absent,
                );
            }
        }
    }
    env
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
    let key = failure.kind().as_str();
    let route = node
        .common
        .on_failure
        .get(key)
        .or_else(|| node.common.on_failure.get("*"))
        .or_else(|| plan.workflow.defaults.on_failure.get(key))
        .or_else(|| plan.workflow.defaults.on_failure.get("*"))
        .map(|(_, r)| r);

    match route {
        Some(FailureRoute::Retry { max }) if ns.consecutive_failures <= *max => {
            if node.writes_tree() && state.writer_lease_held_by.is_some() {
                return None;
            }
            Some(step_for_node(
                nid,
                node,
                ns.visits + 1,
                state,
                plan,
                active_walk,
                env,
            ))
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
                    rule: key.to_string(),
                });
            }
            Some(open_failure_decision_step(
                path,
                ns,
                failure,
                state,
                target_reachable.then_some(target),
            ))
        }
        Some(FailureRoute::Retry { .. }) | Some(FailureRoute::Ask) | None => {
            Some(open_failure_decision_step(path, ns, failure, state, None))
        }
    }
}

fn open_failure_decision_step(
    path: &NodePath,
    ns: &crate::fold::NodeVisitState,
    failure: &Failure,
    state: &RunState,
    route_target: Option<&NodeId>,
) -> Step {
    let mut menu = Vec::new();
    if matches!(failure, Failure::Cap { .. }) {
        if let Ok(grant_id) = OptionId::parse("grant") {
            menu.push(DecisionOption {
                id: grant_id,
                label: format!("Grant more budget for `{}`", path.as_str()),
                offered: true,
                withheld_reason: None,
                to: None,
            });
        }
    } else if let Ok(retry_id) = OptionId::parse("retry") {
        menu.push(DecisionOption {
            id: retry_id,
            label: format!("Retry `{}`", path.as_str()),
            offered: true,
            withheld_reason: None,
            to: None,
        });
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

fn json_to_expr_value(val: &serde_json::Value) -> Option<ExprValue> {
    match val {
        serde_json::Value::Bool(b) => Some(ExprValue::Bool(*b)),
        serde_json::Value::Number(n) => n.as_i64().map(ExprValue::Int),
        serde_json::Value::String(s) => Some(ExprValue::Text(s.clone())),
        serde_json::Value::Array(items) => {
            let strings: Vec<String> = items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            if strings.len() == items.len() {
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

fn active_walk_from_state(
    _state: &RunState,
    plan: &CheckedWorkflow,
    env: &MapValueEnv,
) -> BTreeSet<NodeId> {
    let mut in_walk = BTreeSet::new();
    for nid in &plan.topo_order {
        let Some(node) = plan.workflow.nodes.get(nid) else {
            continue;
        };
        if node.common.standby || node.is_invariant() {
            continue;
        }
        if let Some((_, when_expr, _)) = &node.common.when {
            match eval_expr(when_expr, env) {
                Ok(Some(ExprValue::Bool(false))) => continue,
                Ok(None) => continue,
                _ => {}
            }
        }
        // Required read of an excluded node excludes this node too.
        let missing_req = plan
            .forward_deps
            .get(nid)
            .into_iter()
            .flat_map(|s| s.iter())
            .any(|dep| plan.has_required_read(nid, dep) && !in_walk.contains(dep));
        if missing_req {
            continue;
        }
        in_walk.insert(nid.clone());
    }
    in_walk
}

fn option_requires_ok(opt: &crate::workflow::GateOption, env: &MapValueEnv) -> bool {
    match &opt.requires {
        None => true,
        Some((_, req, _)) => !matches!(eval_expr(req, env), Ok(Some(ExprValue::Bool(false)))),
    }
}

fn is_recommender_skipped(
    nid: &NodeId,
    node: &crate::workflow::Node,
    state: &RunState,
    plan: &CheckedWorkflow,
) -> bool {
    let NodeKind::Agent(a) = &node.kind else {
        return false;
    };
    let only_rec = !a.outputs.is_empty()
        && a.outputs
            .values()
            .all(|t| *t == OutputType::Document(DocumentKind::Recommendation));
    if !only_rec {
        return false;
    }
    let gates: Vec<&NodeId> = plan
        .workflow
        .nodes
        .iter()
        .filter_map(|(gid, gn)| match &gn.kind {
            NodeKind::Gate(g) if g.recommended_by.as_ref().is_some_and(|(_, r)| r == nid) => {
                Some(gid)
            }
            _ => None,
        })
        .collect();
    !gates.is_empty()
        && gates.iter().all(|gid| {
            GateId::parse(gid.as_str())
                .ok()
                .is_some_and(|g| state.given_gates.contains_key(&g))
        })
}

/// The single "up to date" predicate governing initial walks, rounds, failure routes, and reopenings.
pub fn is_up_to_date(
    nid: &NodeId,
    state: &RunState,
    plan: &CheckedWorkflow,
    active_walk: &BTreeSet<NodeId>,
) -> bool {
    let path = NodePath::from_node(nid);
    let Some(ns) = state.nodes.get(&path) else {
        return false;
    };
    let (Some(started_seq), Some(finished_seq)) = (ns.last_started_seq, ns.last_finished_seq)
    else {
        return false;
    };
    if finished_seq < started_seq {
        return false;
    }
    if ns.in_flight || ns.owed_by_route || ns.last_failed.is_some() {
        return false;
    }
    // Every in-walk dependency must be up to date AND have finished before our last visit started.
    for dep in plan
        .forward_deps
        .get(nid)
        .into_iter()
        .flat_map(|s| s.iter())
    {
        if !active_walk.contains(dep) {
            continue;
        }
        if let Some(dep_node) = plan.workflow.nodes.get(dep) {
            if is_recommender_skipped(dep, dep_node, state, plan) {
                continue;
            }
        }
        if !is_up_to_date(dep, state, plan, active_walk) {
            return false;
        }
        let dep_path = NodePath::from_node(dep);
        let dep_finished = state
            .nodes
            .get(&dep_path)
            .and_then(|s| s.last_finished_seq)
            .unwrap_or(u64::MAX);
        if dep_finished >= started_seq {
            return false;
        }
    }
    true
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
            let mut menu = Vec::new();
            for opt in &g.options {
                let mut offered = true;
                let mut withheld = None;
                if let Some((_, req, _)) = &opt.requires {
                    if matches!(eval_expr(req, env), Ok(Some(ExprValue::Bool(false)))) {
                        offered = false;
                        withheld = Some("requires expression is false".to_string());
                    }
                }
                if offered {
                    if let Some((_, target)) = &opt.to {
                        let t_node = plan.workflow.nodes.get(target);
                        let in_walk_or_standby = active_walk.contains(target)
                            || t_node.is_some_and(|n| n.common.standby);
                        if !in_walk_or_standby {
                            offered = false;
                            withheld = Some(format!("target `{target}` is outside the walk"));
                        } else if let Some(cap) = opt.max {
                            let used = state
                                .nodes
                                .get(&NodePath::from_node(target))
                                .map_or(0, |s| s.route_rounds);
                            if used >= cap {
                                offered = false;
                                withheld = Some(format!("round cap ({cap}) exhausted"));
                            }
                        }
                    }
                }
                menu.push(DecisionOption {
                    id: opt.id.clone(),
                    label: opt.label.clone(),
                    offered,
                    withheld_reason: withheld,
                    to: opt.to.as_ref().map(|(_, t)| NodePath::from_node(t)),
                });
            }

            let ask_always = g.ask == Some(crate::config::AskPolicy::Always)
                || plan.workflow.defaults.ask == Some(crate::config::AskPolicy::Always)
                || state.config.default_ask == crate::config::AskPolicy::Always;
            let has_approvers = !g.approvers.is_empty();
            let settles_findings = g.shows.iter().any(|r| r.kind == ReadKind::Findings)
                && !state.open_findings.is_empty();

            let candidate = GateId::parse(nid.as_str())
                .ok()
                .and_then(|gid| state.given_gates.get(&gid))
                .map(|given| (given.clone(), DecisionResolutionHow::Start))
                .or_else(|| {
                    g.recommended_by.as_ref().and_then(|(_, rec_nid)| {
                        extract_recommended_option(state, rec_nid, nid.as_str())
                            .map(|opt| (opt, DecisionResolutionHow::Recommendation))
                    })
                });

            let mut auto_answer = None;
            let mut discarded_auto = None;
            if let Some((cand_opt, how)) = candidate {
                if has_approvers {
                    discarded_auto = Some(format!(
                        "auto option `{cand_opt}` discarded because gate `{nid}` requires authorized approver confirmation"
                    ));
                } else if ask_always {
                    discarded_auto = Some(format!(
                        "auto option `{cand_opt}` discarded because `ask: always` requires person confirmation"
                    ));
                } else if settles_findings {
                    discarded_auto = Some(format!(
                        "auto option `{cand_opt}` discarded because open findings require person confirmation"
                    ));
                } else if let Some(entry) = menu.iter().find(|m| m.id == cand_opt) {
                    if !entry.offered {
                        discarded_auto = Some(format!(
                            "auto option `{cand_opt}` withheld: {}",
                            entry.withheld_reason.as_deref().unwrap_or("not offered")
                        ));
                    } else if entry.to.is_some() {
                        discarded_auto = Some(format!(
                            "auto option `{cand_opt}` routes backward and requires person confirmation"
                        ));
                    } else {
                        auto_answer = Some((cand_opt, how));
                    }
                } else {
                    discarded_auto = Some(format!("auto option `{cand_opt}` is not in gate menu"));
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
        NodeKind::Call(_) => Step::RunCommand {
            step: StepId::derive(&path, visit, None, StepKind::Command, 1),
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
            project: crate::id::ProjectId::example(),
            workflow: crate::id::WorkflowName::example(),
            workflow_digest: Digest::example(),
            config: Box::new(crate::config::Config::default()),
            base_sha: "0000000000000000000000000000000000000000".to_string(),
            inputs: BTreeMap::new(),
            given_gates,
            work_item_fingerprint: None,
            effective_level: None,
            spend_project: None,
            ask_always: false,
            runner_overrides: BTreeMap::new(),
            merge_repair_item_id: None,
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
            | Step::RunTasks { node, visit, .. }
            | Step::OpenPullRequest { node, visit, .. } => {
                push(
                    EventBody::NodeStarted {
                        node: node.clone(),
                        visit,
                        base_commit: state.head_commit.clone(),
                        reads: Vec::new(),
                        owed_by_route: None,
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
                        owed_by_route: None,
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
                            rule: chosen.as_str().to_string(),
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
                    },
                    &mut state,
                    &mut events,
                );
                push(
                    EventBody::DecisionResolved {
                        decision,
                        option: to,
                        text: None,
                        how: DecisionResolutionHow::Fit,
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
            } => {
                push(
                    EventBody::DeliveryJudged {
                        step,
                        commit,
                        delivery_point,
                        results: Vec::new(),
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
                        how: DecisionResolutionHow::Expiry,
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
            project: ProjectId::example(),
            workflow: WorkflowName::example(),
            workflow_digest: Digest::example(),
            inputs: BTreeMap::new(),
            given_gates: BTreeMap::new(),
            config: Box::new(Config::default()),
            base_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            work_item_fingerprint: None,
            effective_level: None,
            spend_project: None,
            ask_always: false,
            runner_overrides: BTreeMap::new(),
            merge_repair_item_id: None,
        }
    }

    fn test_cfg() -> Config {
        let mut cfg = Config::default();
        cfg.runners.insert(
            crate::id::RunnerName::parse("builder").unwrap(),
            crate::config::RunnerConfig {
                provider: crate::id::ProviderId::parse("claude").unwrap(),
                model: Some("claude-sonnet-4-6".to_string()),
                effort: None,
                fallback: Vec::new(),
            },
        );
        cfg
    }

    #[test]
    fn visit_two_parked_resume_and_retry_are_never_skipped() {
        let yaml = r#"
version: 1
defaults:
  runner: builder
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
                    owed_by_route: None,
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
                    owed_by_route: None,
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
                },
            ),
            mk_ev(
                6,
                EventBody::DecisionResolved {
                    decision: d_gate,
                    option: OptionId::parse("redo").unwrap(),
                    text: None,
                    how: DecisionResolutionHow::Person,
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
                    rule: "gate:redo".into(),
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
                    owed_by_route: Some(Seq::new(8).unwrap()),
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
                },
            ),
            mk_ev(
                11,
                EventBody::DecisionResolved {
                    decision: d_ask,
                    option: OptionId::parse("answer").unwrap(),
                    text: None,
                    how: DecisionResolutionHow::Person,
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
                retry_at: None,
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
            },
        ));
        events.push(mk_ev(
            14,
            EventBody::DecisionResolved {
                decision: d_fail,
                option: OptionId::parse("retry").unwrap(),
                text: None,
                how: DecisionResolutionHow::Person,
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
  runner: builder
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
                    owed_by_route: None,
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
                    rule: "gate:fix".into(),
                },
            ),
            mk_ev(
                5,
                EventBody::NodeStarted {
                    node: repair.clone(),
                    visit: 1,
                    base_commit: "a".repeat(40),
                    reads: Vec::new(),
                    owed_by_route: None,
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
                    retry_at: None,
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
                },
            ),
            mk_ev(
                8,
                EventBody::DecisionResolved {
                    decision: d_fail,
                    option: OptionId::parse("retry").unwrap(),
                    text: None,
                    how: DecisionResolutionHow::Person,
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

    #[test]
    fn recommended_by_auto_answers_when_needed_and_discards_when_always() {
        let yaml = r#"
version: 1
defaults:
  runner: builder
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
                    owed_by_route: None,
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
  runner: builder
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
                    owed_by_route: None,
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
                    owed_by_route: None,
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
                },
            ),
            mk_ev(
                6,
                EventBody::DecisionResolved {
                    decision: dec1,
                    option: OptionId::parse("direct").unwrap(),
                    text: None,
                    how: DecisionResolutionHow::Person,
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
                    owed_by_route: None,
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
        let by_id: BTreeMap<&str, &DecisionOption> =
            menu.iter().map(|o| (o.id.as_str(), o)).collect();
        assert!(
            !by_id["quick"].offered,
            "earlier option `quick` must NOT be offered on backward reopen even when its fits is true"
        );
        assert!(!by_id["direct"].offered, "standing option must be withheld");
        assert!(
            !by_id["gated"].offered,
            "later option with false `requires` must be withheld"
        );
        assert!(
            by_id["thorough"].offered,
            "eligible later option `thorough` must be offered"
        );
    }
}
