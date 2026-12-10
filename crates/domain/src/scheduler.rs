//! Pure deterministic scheduler (`next(&RunState, &CheckedWorkflow) -> Vec<Step>`)
//! and in-memory pure driver for exhaustive log-cut replay and route testing.
//!
//! `next` never reads the clock, disk, or environment. Calling `next` twice on
//! identical state returns the exact same [`Step`] sequence with identical [`StepId`]s.

use std::collections::{BTreeMap, BTreeSet};

use crate::check::CheckedWorkflow;
use crate::document::DocumentKind;
use crate::event::{
    Actor, DecisionKind, DecisionOption, DecisionResolutionHow, Event, EventBody, RunOutcome,
    RunStatus,
};
use crate::expr::{eval_expr, eval_fits, ExprValue, FitsOutcome, MapValueEnv};
use crate::fold::RunState;
use crate::id::{
    DecisionId, Digest, GateId, NodeId, NodePath, OptionId, OutputName, RunId, Seq, StepId,
    StepKind, Timestamp,
};
use crate::workflow::{NodeKind, OutputType, ReadKind};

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
    },
    ReopenGate {
        step: StepId,
        gate: GateId,
        from: OptionId,
        to: OptionId,
        auto_by_fit: bool,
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

    let env = value_env_from_state(state);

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
                            let eligible = match &later.fits {
                                None => true,
                                Some((_, le, _)) => {
                                    !matches!(eval_fits(le, &env), Ok(FitsOutcome::False))
                                }
                            };
                            if eligible {
                                let auto_by_fit = !state.has_changes()
                                    && g.ask != Some(crate::config::AskPolicy::Always)
                                    && state.config.default_ask != crate::config::AskPolicy::Always;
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

    // 5. Check standby nodes first when owed a visit by a route.
    for (nid, node) in &plan.workflow.nodes {
        if !node.common.standby {
            continue;
        }
        let path = NodePath::from_node(nid);
        let ns = state.nodes.get(&path);
        if ns.is_some_and(|s| s.owed_by_route && !s.in_flight) {
            let visit = ns.map_or(1, |s| s.visits + 1);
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
    let mut writer_scheduled = state.writer_lease_held_by.is_some();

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

        let visit = state.nodes.get(&path).map_or(1, |s| s.visits + 1);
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

fn value_env_from_state(state: &RunState) -> MapValueEnv {
    let mut env = MapValueEnv::default();
    for (k, v) in &state.inputs {
        env.values
            .insert(format!("inputs.{k}"), ExprValue::Text(v.clone()));
    }
    for (gid, opt) in &state.gates {
        env.values.insert(
            format!("gates.{}", gid.as_str()),
            ExprValue::Text(opt.as_str().to_string()),
        );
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
    env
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
    let (Some(started_seq), Some(_finished_seq)) = (ns.last_started_seq, ns.last_finished_seq)
    else {
        return false;
    };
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
            let settles_findings = g.shows.iter().any(|r| r.kind == ReadKind::Findings)
                && !state.open_findings.is_empty();

            let auto_answer = if !ask_always && !settles_findings {
                GateId::parse(nid.as_str())
                    .ok()
                    .and_then(|gid| state.given_gates.get(&gid))
                    .filter(|given| {
                        menu.iter()
                            .any(|m| m.id == **given && m.offered && m.to.is_none())
                    })
                    .map(|given| (given.clone(), DecisionResolutionHow::Start))
            } else {
                None
            };

            Step::OpenGate {
                step: StepId::derive(&path, visit, None, StepKind::Decision, 1),
                node: path,
                visit,
                menu,
                auto_answer,
            }
        }
        NodeKind::Call(_) => Step::RunCommand {
            step: StepId::derive(&path, visit, None, StepKind::Command, 1),
            node: path,
            visit,
        },
    }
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
                        discarded_auto: None,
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
            Step::ReopenGate { gate, to, .. } => {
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
                        menu: vec![DecisionOption {
                            id: to.clone(),
                            label: to.as_str().to_string(),
                            offered: true,
                            withheld_reason: None,
                            to: None,
                        }],
                        commit: None,
                        expires_at: None,
                        parked_session: None,
                        discarded_auto: None,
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
            Step::LeaseTree { .. }
            | Step::ReleaseTree { .. }
            | Step::ProvisionEnv { .. }
            | Step::ReleaseEnv { .. }
            | Step::CheckpointToBlob { .. } => {}
        }
    }

    (events, state)
}
