//! Pure projection builders folding run events and blobs into [`RunView`],
//! [`DecisionView`], [`StatsView`], and [`VerifyReport`].

use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::document::{
    DocumentKind, QuestionsDocument, Receipt, RecommendationDocument, SpecDocument, TasksDocument,
};
use yunta_domain::event::{
    CriterionPhase, CriterionVerdict, DecisionKind, Event, EventBody, NoteKey, RunOutcome,
};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{DecisionId, Digest, GateId, NodePath, OptionId, RunId, SessionId, TaskId};
use yunta_domain::workflow::{NodeKind, Workflow};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::views::{
    BaseCriterionView, DecisionMenuEntry, DecisionSummaryView, DecisionView, DeliveryView,
    DocumentDelivererView, FindingView, NodeRouteView, NoteAnswerView, NoteView, PartDiffState,
    PullRequestView, RecommendationView, RoundComparisonView, RouteView, RunView, SessionView,
    StatsView, TaskView, TreeView, UsageView, VerifyReport,
};
use yunta_store::traits::BlobStore;

use crate::notes::{
    compare_passage_across_rounds, derive_note_state, extract_passage, part_lines,
    route_note_for_option,
};
use crate::workflows::sha256_hex;

/// Folds `events` into a [`RunView`] snapshot using optional `workflow` metadata.
pub fn project_run_view(
    run_id: &RunId,
    events: &[Event],
    workflow: Option<&Workflow>,
    request_text: Option<String>,
) -> RunView {
    let mut state = RunState::default();
    let mut sessions_map: BTreeMap<SessionId, SessionView> = BTreeMap::new();
    let mut decision_summaries: BTreeMap<DecisionId, DecisionSummaryView> = BTreeMap::new();
    let mut findings_map: BTreeMap<String, FindingView> = BTreeMap::new();
    let mut session_tasks = BTreeMap::new();
    let mut tasks_map: BTreeMap<(String, NodePath), TaskView> = BTreeMap::new();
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
    let mut deliveries: Vec<DeliveryView> = Vec::new();
    let mut trees_map: BTreeMap<String, TreeView> = BTreeMap::new();
    let mut pr_view: Option<PullRequestView> = None;
    let mut lost_worker: Option<String> = None;
    let mut resumed_worker: Option<String> = None;
    let mut checkpoint_digest: Option<String> = None;
    let mut interrupted_non_repeatable = false;

    for ev in events {
        let duplicate = matches!(&ev.body, EventBody::TurnFinished { session,metrics,.. } if !state.owns_charge(session,metrics.as_ref()));
        state = fold(state, ev);
        if duplicate {
            continue;
        }
        match &ev.body {
            EventBody::SessionOpened {
                session,
                node,
                visit,
                provider,
                model,
                runner_name,
                task,
                ..
            } => {
                if let Some(id) = task {
                    session_tasks.insert(session.clone(), id.to_string());
                }
                sessions_map.insert(
                    session.clone(),
                    SessionView {
                        accounting: Some(yunta_protocol::views::SessionAccounting {
                            task: task.as_ref().map(ToString::to_string),
                            ..Default::default()
                        }),
                        id: session.clone(),
                        node: node.clone(),
                        visit: *visit,
                        runner: runner_name
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| provider.to_string()),
                        provider: provider.to_string(),
                        model: model.clone(),
                        active: true,
                        parked: false,
                        backend: "os-sandbox".to_string(),
                    },
                );
            }
            EventBody::TurnStarted {
                session,
                allocation: Some(grant),
                ..
            } => {
                if let Some(a) = sessions_map
                    .get_mut(session)
                    .and_then(|s| s.accounting.as_mut())
                {
                    a.reserved_weighted = grant.tokens;
                    a.review_role = grant.role.as_ref().map(ToString::to_string);
                }
            }
            EventBody::ReviewCompleted {
                session,
                role,
                candidate,
                ..
            } => {
                if let Some(accounting) = sessions_map
                    .get_mut(session)
                    .and_then(|s| s.accounting.as_mut())
                {
                    accounting.review_role = Some(role.to_string());
                    accounting.reviewed_commit = Some(candidate.clone());
                }
            }
            EventBody::TurnFinished {
                session,
                usage,
                metrics,
                ..
            } => {
                if let Some(a) = sessions_map
                    .get_mut(session)
                    .and_then(|s| s.accounting.as_mut())
                {
                    if metrics.as_ref().is_some_and(|m| m.unsettled) {
                        let held = a.reserved_weighted.saturating_add(a.in_flight_weighted);
                        a.in_flight_weighted = a.in_flight_weighted.max(usage.weighted_tokens);
                        a.reserved_weighted = held.saturating_sub(a.in_flight_weighted);
                        continue;
                    }
                    a.reserved_weighted = 0;
                    a.in_flight_weighted = 0;
                    a.turns = a.turns.saturating_add(1);
                    a.tokens.add_assign(*usage);
                    if let Some(m) = metrics {
                        a.uncertain |= m.uncertain;
                        a.reconciled_turns += u64::from(m.provisional.is_some());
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
            EventBody::SessionModelResolved { session, model } => {
                if let Some(s) = sessions_map.get_mut(session) {
                    s.model = model.clone();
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
                        id: decision.clone(),
                        kind: *decision_kind,
                        node: node.clone(),
                        open: true,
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
            EventBody::FindingPosted {
                id,
                severity,
                title,
                ..
            } => {
                findings_map.insert(
                    id.to_string(),
                    FindingView {
                        id: id.to_string(),
                        severity: *severity,
                        summary: title.clone(),
                        location: None,
                        settled: false,
                        proposed_criterion: None,
                        answer: None,
                    },
                );
            }
            EventBody::FindingSettled { id, .. } | EventBody::FindingWithdrawn { id, .. } => {
                if let Some(f) = findings_map.get_mut(id.as_str()) {
                    f.settled = true;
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
                    for owner in owners {
                        tasks_map.retain(|(_, path), _| path != owner);
                        for id in ids.iter().filter_map(|v| v.as_str()) {
                            tasks_map.insert(
                                (id.to_owned(), owner.clone()),
                                TaskView {
                                    id: id.into(),
                                    title: id.into(),
                                    status: "pending".into(),
                                    commit: None,
                                    carried_notes: Vec::new(),
                                },
                            );
                        }
                    }
                }
            }
            EventBody::TaskStarted { node, task, .. } => {
                tasks_map.insert(
                    (task.to_string(), node.clone()),
                    TaskView {
                        id: task.to_string(),
                        title: task.to_string(),
                        status: "running".to_string(),
                        commit: None,
                        carried_notes: Vec::new(),
                    },
                );
            }
            EventBody::TaskClosed {
                node,
                task,
                passed,
                commit,
                ..
            } => {
                let entry = tasks_map
                    .entry((task.to_string(), node.clone()))
                    .or_insert_with(|| TaskView {
                        id: task.to_string(),
                        title: task.to_string(),
                        status: "closed".to_string(),
                        commit: None,
                        carried_notes: Vec::new(),
                    });
                entry.status = if *passed {
                    "passed".to_string()
                } else {
                    "failed".to_string()
                };
                entry.commit = commit.clone();
            }
            EventBody::DeliveryJudged {
                commit, results, ..
            } => {
                let passed_checks = results
                    .iter()
                    .filter(|r| matches!(r.verdict, CriterionVerdict::Green))
                    .count();
                let failed_checks = results
                    .iter()
                    .filter(|r| {
                        !matches!(
                            r.verdict,
                            CriterionVerdict::Green | CriterionVerdict::Skipped { .. }
                        )
                    })
                    .count();
                let command_ms = results.iter().map(|r| r.duration_ms).sum();
                deliveries.push(DeliveryView {
                    commit: commit.clone(),
                    passed: failed_checks == 0,
                    passed_checks,
                    failed_checks,
                    clone_ms: 0,
                    command_ms,
                });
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
            EventBody::PullRequestOpened { url, number, .. } => {
                pr_view = Some(PullRequestView {
                    number: *number,
                    url: url.clone(),
                    head_branch: String::new(),
                    base_branch: "main".to_string(),
                    state: "open".to_string(),
                });
            }
            EventBody::PullRequestChanged { state: st, .. } => {
                if let Some(pr) = pr_view.as_mut() {
                    pr.state = st.clone();
                }
            }
            EventBody::NodeFailed {
                failure: yunta_domain::event::Failure::Interrupted { .. },
                ..
            } => {
                interrupted_non_repeatable = true;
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
        summary.open = state.open_decisions.contains_key(&summary.id);
    }

    // Process exit and pending human input are independent. Several questions can share a session.
    for session in sessions_map.values_mut() {
        session.active = state.active_sessions.contains_key(&session.id);
        session.parked = state.parked_sessions.contains_key(&session.id);
    }
    let mut seen = BTreeSet::new();
    let mut shared = BTreeSet::new();
    for (id, _) in tasks_map.keys() {
        if !seen.insert(id) {
            shared.insert(id.clone());
        }
    }
    for ((id, owner), task) in &mut tasks_map {
        if shared.contains(id) {
            task.id = format!("{owner}/{id}");
        }
        if task.status != "running" {
            continue;
        }
        let linked = |s: &&SessionView| &s.node == owner && session_tasks.get(&s.id) == Some(id);
        if sessions_map.values().filter(linked).any(|s| s.parked) {
            task.status = "waiting".into();
        } else if !state.open_decisions.is_empty()
            && !sessions_map.values().filter(linked).any(|s| s.active)
        {
            task.status = "pending".into();
        }
    }
    let mut route_nodes = Vec::new();
    if let Some(wf) = workflow {
        for (nid, node) in &wf.nodes {
            let np = NodePath::parse(nid.as_str()).ok();
            let visit_state = np.as_ref().and_then(|p| state.nodes.get(p));
            let kind = match &node.kind {
                NodeKind::Agent(_) => "agent",
                NodeKind::Tasks(_) => "tasks",
                NodeKind::Command(_) => "command",
                NodeKind::Gate(_) => "gate",
                NodeKind::PullRequest(_) => "pull_request",
                NodeKind::Call(_) => "call",
            };
            let status = if state
                .open_decisions
                .values()
                .any(|d| d.node.as_str() == nid.as_str() && d.parked_session.is_some())
            {
                "waiting"
            } else if let Some(vs) = visit_state {
                if vs.in_flight {
                    "running"
                } else if vs.last_failed.is_some() {
                    "failed"
                } else if vs.last_finished_visit.is_some() {
                    "finished"
                } else {
                    "pending"
                }
            } else {
                "pending"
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
                    if agent.runners.len() > 1 {
                        review_roles.extend(
                            agent
                                .review_roles()
                                .into_iter()
                                .map(|role| (role.to_string(), None)),
                        );
                        let mut current = None;
                        for e in events.iter().rev() {
                            match &e.body {
                                EventBody::NodeFinished { node, visit, .. }
                                    if node == &path
                                        && Some(*visit) != visit_state.map(|n| n.visits) =>
                                {
                                    break
                                }
                                EventBody::ReviewCompleted {
                                    node,
                                    role,
                                    session,
                                    candidate,
                                    contract,
                                    ..
                                } if node == &path => {
                                    if candidate != &state.head_commit
                                        || current.is_some_and(|c| c != contract)
                                    {
                                        break;
                                    }
                                    current = Some(contract);
                                    if let Some(slot) = review_roles.get_mut(role.as_str()) {
                                        slot.get_or_insert_with(|| session.clone());
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                route_nodes.push(NodeRouteView {
                    review_roles,
                    path,
                    kind: kind.to_string(),
                    in_walk: !node.common.standby,
                    excluded_reason: node.common.standby.then(|| "standby".to_string()),
                    status: status.to_string(),
                    visits: visit_state.map_or(0, |v| v.visits),
                    parked_by,
                });
            }
        }
    }

    for id in state.allocations.keys() {
        if let Some(a) = sessions_map.get_mut(id).and_then(|s| s.accounting.as_mut()) {
            a.uncertain = true;
        }
    }

    let total_in = state
        .tokens
        .uncached_input
        .saturating_add(state.tokens.cache_read)
        .saturating_add(state.tokens.cache_write);
    let cache_hit_rate = if total_in > 0 {
        state.tokens.cache_read as f64 / total_in as f64
    } else {
        0.0
    };

    let usage = UsageView {
        tokens: state.tokens,
        weighted_tokens: state.tokens.weighted_tokens,
        cap: state.effective_token_cap(),
        cache_hit_rate,
    };

    RunView {
        id: run_id.clone(),
        revision: state.last_seq,
        workflow: state
            .workflow
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
        status: state.status,
        stop_reason: state.stop_reason,
        outcome: state.outcome,
        request: request_text,
        base_sha: state.base_sha,
        head_commit: state.head_commit,
        branch: state.bound_branch,
        route: RouteView { nodes: route_nodes },
        tasks: tasks_map.into_values().collect(),
        decisions: decision_summaries.into_values().collect(),
        findings: findings_map.into_values().collect(),
        sessions: sessions_map.into_values().collect(),
        usage,
        trees: trees_map.into_values().collect(),
        delivery: deliveries,
        pull_request: pr_view,
        receipt: state.receipt,
        worker_recovery: lost_worker.map(|lost| yunta_protocol::views::WorkerRecoveryView {
            lost_worker: lost,
            resumed_worker: resumed_worker.unwrap_or_else(|| "pending".to_string()),
            checkpoint_digest: checkpoint_digest.unwrap_or_else(|| "none".to_string()),
            interrupted_non_repeatable,
        }),
        work_item_fingerprint: state.work_item_fingerprint,
        project: state
            .spend_project
            .or_else(|| state.project.map(|p| p.as_str().to_string())),
    }
}

/// Hydrates a complete [`DecisionView`] for `decision_id` by folding `events` and
/// reading referenced documents and notes from `blobs`.
pub fn project_decision_view<B: BlobStore>(
    run_id: &RunId,
    decision_id: &DecisionId,
    events: &[Event],
    workflow: Option<&Workflow>,
    blobs: &B,
) -> Result<DecisionView, ProtocolError> {
    let mut request_question = None;
    let mut infrastructure = BTreeMap::new();
    let mut caps = BTreeMap::new();
    let mut session_tasks = BTreeMap::new();
    let mut scope_requests = BTreeMap::new();
    let mut contests = BTreeMap::new();
    let mut target_kind: Option<DecisionKind> = None;
    let mut target_node: Option<NodePath> = None;
    let mut raw_menu = Vec::new();
    let mut open = false;
    let mut resolved_option: Option<OptionId> = None;
    let mut resolved_text: Option<String> = None;

    let mut latest_plan_digest: Option<Digest> = None;
    let mut prev_round_plan_digest: Option<Digest> = None;
    let mut latest_spec_digest: Option<Digest> = None;
    let mut spec_writer_node: Option<NodePath> = None;
    let mut latest_recommendation_digest: Option<Digest> = None;
    let mut node_diff_digests: BTreeMap<NodePath, Digest> = BTreeMap::new();
    let mut target_diff_digest: Option<Digest> = None;
    let mut document_deliverers: BTreeMap<String, DocumentDelivererView> = BTreeMap::new();
    let mut base_criteria: Vec<BaseCriterionView> = Vec::new();
    let mut notes_by_decision: BTreeMap<DecisionId, BTreeMap<NoteKey, Digest>> = BTreeMap::new();
    let mut note_answers: BTreeMap<NoteKey, Vec<NoteAnswerView>> = BTreeMap::new();
    let mut failed_sessions: BTreeSet<SessionId> = BTreeSet::new();
    let mut session_commits: BTreeMap<SessionId, String> = BTreeMap::new();
    let mut sessions_by_node_visit: BTreeMap<(NodePath, u32), (SessionId, String, String)> =
        BTreeMap::new();
    let mut session_info = BTreeMap::new();
    let mut started_tasks: BTreeSet<TaskId> = BTreeSet::new();
    let target = events.iter().find_map(|e| match &e.body {
        EventBody::DecisionOpened {
            decision,
            node,
            decision_kind,
            ..
        } if decision == decision_id => Some((node, *decision_kind)),
        _ => None,
    });
    let until_decision = events
        .iter()
        .position(|e| {
            matches!(
                &e.body, EventBody::DecisionOpened {decision, ..} if decision == decision_id
            )
        })
        .unwrap_or(events.len());
    let history = events.get(..until_decision).unwrap_or_default();
    let sources = match target.zip(workflow) {
        // A guard failure can describe a selection that cannot be made.
        // Its recovery menu must remain readable without that selection.
        Some(((path, DecisionKind::Failure), workflow))
            if yunta_domain::id::NodeId::parse(path.as_str())
                .ok()
                .and_then(|id| workflow.nodes.get(&id))
                .is_some_and(|node| matches!(&node.kind, NodeKind::Gate(_))) =>
        {
            Some(yunta_domain::scheduler::GateOutputs::default())
        }
        Some(((path, DecisionKind::Gate | DecisionKind::Reopen), workflow)) => {
            crate::exec_loop::gate_outputs(workflow, path, history, None)
                .map_err(|detail| ProtocolError::refused("gate_inputs", &detail))?
        }
        _ => None,
    };
    let published = crate::exec_loop::published_documents(history);
    let mut prior = None;
    let mut prev_same_node_decision: Option<(DecisionId, OptionId, Option<String>)> = None;
    let mut findings: Vec<FindingView> = Vec::new();
    let mut route_rounds_by_node: BTreeMap<NodePath, u32> = BTreeMap::new();
    let mut run_finished = false;

    for ev in events {
        match &ev.body {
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
                model,
                task,
                ..
            } => {
                if let Some(id) = task {
                    session_tasks.insert(session.clone(), id);
                }
                let info = (session.clone(), provider.to_string(), model.clone());
                session_info.insert(session.clone(), info.clone());
                sessions_by_node_visit.insert((node.clone(), *visit), info);
            }
            EventBody::SessionModelResolved { session, model } => {
                if let Some((_, _, observed)) = session_info.get_mut(session) {
                    *observed = model.clone();
                }
                for (sid, _, m) in sessions_by_node_visit.values_mut() {
                    if sid == session {
                        *m = model.clone();
                    }
                }
                for deliverer in document_deliverers.values_mut() {
                    if deliverer.session_id.as_ref() == Some(session) {
                        deliverer.model = Some(model.clone());
                    }
                }
            }
            EventBody::NodeFailed {
                node,
                visit,
                failure,
                ..
            } => {
                if let yunta_domain::event::Failure::Cap { cap, used, allowed } = failure {
                    caps.insert(node, (*cap, *used, *allowed));
                }
                if let yunta_domain::event::Failure::Infra { detail, .. } = failure {
                    infrastructure.insert(node, detail);
                } else {
                    infrastructure.remove(node);
                }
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
            EventBody::NodeStarted {
                node,
                run_changed_digest,
                ..
            } => {
                infrastructure.remove(node);
                if let Some(d) = run_changed_digest {
                    node_diff_digests.insert(node.clone(), d.clone());
                }
            }
            EventBody::DocumentAccepted {
                node,
                visit,
                output,
                doc_kind,
                digest,
                session,
            } => {
                if target_node.is_some()
                    || (workflow.is_some()
                        && matches!(target, Some((_, DecisionKind::Gate | DecisionKind::Reopen)))
                        && matches!(
                            doc_kind,
                            DocumentKind::Tasks
                                | DocumentKind::Spec
                                | DocumentKind::Recommendation
                                | DocumentKind::Findings
                        )
                        && !published.contains_key(&ev.seq.get()))
                {
                    continue;
                }
                let shown = sources
                    .as_ref()
                    .is_none_or(|sources| sources.contains(&(node.as_str(), output.as_str())));
                if *doc_kind == DocumentKind::Tasks && shown {
                    latest_plan_digest = Some(digest.clone());
                } else if *doc_kind == DocumentKind::Spec && shown {
                    latest_spec_digest = Some(digest.clone());
                    spec_writer_node = Some(node.clone());
                } else if *doc_kind == DocumentKind::Recommendation {
                    latest_recommendation_digest = Some(digest.clone());
                }
                let info = if let Some(session) = session {
                    session_info.get(session)
                } else {
                    sessions_by_node_visit.get(&(node.clone(), *visit))
                };
                document_deliverers.insert(
                    output.to_string(),
                    DocumentDelivererView {
                        node: node.clone(),
                        visit: *visit,
                        session_id: session.clone().or_else(|| info.map(|x| x.0.clone())),
                        runner: info.map(|x| x.1.clone()),
                        model: info.map(|x| x.2.clone()),
                    },
                );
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
                            base_status: match &r.verdict {
                                CriterionVerdict::Green => "green".to_string(),
                                CriterionVerdict::Red { .. } => "red".to_string(),
                                CriterionVerdict::Skipped { .. } => "skipped".to_string(),
                                CriterionVerdict::NoResult { .. } => "no_result".to_string(),
                            },
                            proof_files: Vec::new(),
                        });
                    }
                }
            }
            EventBody::TaskStarted { task, .. } => {
                started_tasks.insert(task.clone());
            }
            EventBody::FindingPosted {
                id,
                severity,
                title,
                ..
            } => {
                findings.push(FindingView {
                    id: id.to_string(),
                    severity: *severity,
                    summary: title.clone(),
                    location: None,
                    settled: false,
                    proposed_criterion: None,
                    answer: None,
                });
            }
            EventBody::FindingSettled { id, .. } | EventBody::FindingWithdrawn { id, .. } => {
                if let Some(f) = findings.iter_mut().find(|x| x.id == id.as_str()) {
                    f.settled = true;
                }
            }
            EventBody::ScopeRequested {
                decision,
                session,
                paths,
                reason,
            } => {
                scope_requests.insert((session, decision.as_ref()), (paths, reason));
            }
            EventBody::CriterionContested {
                decision,
                task,
                criterion,
                reason,
                node,
            } => {
                contests.insert((node, decision.as_ref()), (task, criterion, reason));
            }
            EventBody::DecisionOpened {
                decision,
                decision_kind,
                node,
                menu,
                parked_session,
                ..
            } => {
                if target_node.is_none()
                    && decision != decision_id
                    && target == Some((node, *decision_kind))
                {
                    prior = Some(decision);
                    prev_round_plan_digest = latest_plan_digest.clone();
                }
                if decision == decision_id {
                    let task = parked_session
                        .as_ref()
                        .and_then(|s| session_tasks.get(s))
                        .map_or_else(|| node.to_string(), ToString::to_string);
                    match decision_kind {
                        DecisionKind::Cap => {
                            if let Some((cap, used, allowed)) = caps.get(node) {
                                let needed = workflow
                                    .and_then(|workflow| {
                                        workflow.nodes.get(
                                            &yunta_domain::id::NodeId::parse(node.as_str()).ok()?,
                                        )
                                    })
                                    .and_then(|n| match &n.kind {
                                        NodeKind::Agent(a)
                                            if a.runners.len() > 1
                                                && *cap == yunta_domain::event::CapKind::Tokens =>
                                        {
                                            let ceiling =
                                                events.iter().find_map(|e| match &e.body {
                                                    EventBody::RunCreated { config, .. } => Some(
                                                        config.limits.weighted_tokens_per_session,
                                                    ),
                                                    _ => None,
                                                });
                                            ceiling
                                                .into_iter()
                                                .chain(a.max_weighted_tokens)
                                                .filter(|v| *v > 0)
                                                .min()
                                        }
                                        _ => None,
                                    });
                                let gap = needed
                                    .map(|n| {
                                        format!(
                                            " The next review needs {n}. Shortfall is {}.",
                                            used.saturating_add(n).saturating_sub(*allowed)
                                        )
                                    })
                                    .unwrap_or_default();
                                request_question = Some(
                                    if *cap == yunta_domain::event::CapKind::SessionTokens {
                                        format!("The session at {node} used {used} of {allowed} tokens. Retry checks the remaining run balance before starting a new session. A run grant cannot raise this session limit.")
                                    } else {
                                        let resource = yunta_domain::fold::cap_key(*cap);
                                        format!("The {resource} limit at {node} is {allowed}. Usage or commitments total {used}.{gap} Grant adds the amount entered to the run only. Session, node and organization limits still apply.")
                                    },
                                );
                            }
                        }
                        DecisionKind::Failure => {
                            if let Some(detail) = infrastructure.get(node) {
                                request_question =
                                    Some(format!("Check unavailable on `{node}`. {detail}"));
                            } else if let [stop] = menu.as_slice() {
                                if stop.id.as_str() == "stop" {
                                    request_question = Some(stop.label.clone());
                                }
                            }
                        }
                        DecisionKind::Scope => {
                            if let Some((paths, reason)) = parked_session.as_ref().and_then(|s| {
                                scope_requests
                                    .get(&(s, Some(decision)))
                                    .or_else(|| scope_requests.get(&(s, None)))
                            }) {
                                request_question = Some(format!(
                                    "Allow {task} to edit {}?\n{reason}",
                                    paths.join(", ")
                                ));
                            }
                        }
                        DecisionKind::Contest => {
                            if let Some((owner, criterion, reason)) = contests
                                .get(&(node, Some(decision)))
                                .or_else(|| contests.get(&(node, None)))
                            {
                                let task = owner.as_ref().map_or(task, ToString::to_string);
                                request_question = Some(format!(
                                    "Accept {criterion} without proof for {task}? Waiving the base proof keeps candidate and delivery checks. Full approval waives all three.\n{reason}"
                                ));
                            }
                        }
                        _ => {}
                    }
                    target_kind = Some(*decision_kind);
                    target_node = Some(node.clone());
                    raw_menu = menu.clone();
                    target_diff_digest = node_diff_digests.get(node).cloned();
                    open = true;
                }
            }
            EventBody::DecisionNoted {
                decision,
                part,
                passage,
                text,
            } => {
                let key = NoteKey {
                    decision: decision.clone(),
                    part: part.clone(),
                    passage: *passage,
                    author: ev.actor.id.clone(),
                };
                let map = notes_by_decision.entry(decision.clone()).or_default();
                if let Some(d) = text {
                    map.insert(key, d.clone());
                } else {
                    map.remove(&key);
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
                } else if target_node.is_none() && prior == Some(decision) {
                    prev_same_node_decision = Some((decision.clone(), option.clone(), txt));
                }
            }
            _ => {}
        }
    }

    let kind =
        target_kind.ok_or_else(|| ProtocolError::not_found("decision", decision_id.as_str()))?;
    let node =
        target_node.ok_or_else(|| ProtocolError::not_found("decision", decision_id.as_str()))?;

    let plan: Option<TasksDocument> = latest_plan_digest.as_ref().and_then(|d| {
        blobs
            .get(d)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    });
    let prev_plan: Option<TasksDocument> = prev_round_plan_digest.as_ref().and_then(|d| {
        blobs
            .get(d)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    });

    let mut proof_files: BTreeMap<String, String> = BTreeMap::new();
    if let Some(spec_digest) = &latest_spec_digest {
        if let Ok(bytes) = blobs.get(spec_digest) {
            if let Ok(spec) = serde_json::from_slice::<SpecDocument>(&bytes) {
                for (id, task_spec) in &spec.tasks {
                    if sources.is_some()
                        && matches!(kind, DecisionKind::Gate | DecisionKind::Reopen)
                    {
                        for test in crate::exec_loop::closing::proof_checks(id, task_spec) {
                            base_criteria.push(BaseCriterionView {
                                task_id: id.to_string(),
                                criterion_id: test.id,
                                command: test.command,
                                proves: test.proves,
                                base_status: "pending".into(),
                                is_guard: test.is_guard,
                                proof_files: task_spec
                                    .files
                                    .iter()
                                    .map(|file| file.path.clone())
                                    .collect(),
                            });
                        }
                    }
                    for file in &task_spec.files {
                        proof_files.insert(file.path.clone(), file.content.clone());
                    }
                }
            }
        }
    }

    let diff_files: BTreeMap<String, Vec<(usize, String)>> = target_diff_digest
        .as_ref()
        .and_then(|d| blobs.get(d).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();

    let recommendation_doc: Option<RecommendationDocument> = latest_recommendation_digest
        .as_ref()
        .and_then(|d| blobs.get(d).ok())
        .and_then(|b| serde_json::from_slice(&b).ok());
    let gate_rec = GateId::parse(node.as_str())
        .ok()
        .and_then(|gid| recommendation_doc.as_ref().and_then(|r| r.gates.get(&gid)));
    let rec_by = workflow
        .and_then(|w| {
            yunta_domain::id::NodeId::parse(node.as_str())
                .ok()
                .and_then(|nid| w.nodes.get(&nid))
        })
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
            p.tasks
                .iter()
                .map(|t| t.id.clone())
                .filter(|id| !started_tasks.contains(id))
                .collect()
        })
        .unwrap_or_default();

    let raw_notes = notes_by_decision
        .get(decision_id)
        .cloned()
        .unwrap_or_default();

    let gate_node_def = workflow
        .and_then(|w| {
            yunta_domain::id::NodeId::parse(node.as_str())
                .ok()
                .and_then(|nid| w.nodes.get(&nid))
        })
        .and_then(|n| match &n.kind {
            NodeKind::Gate(g) => Some(g),
            _ => None,
        });
    let downstream_next_nodes: Vec<NodePath> = workflow
        .map(|w| {
            w.nodes
                .iter()
                .filter(|(_, n)| {
                    n.common
                        .after
                        .iter()
                        .any(|dep| dep.1.as_str() == node.as_str())
                })
                .filter_map(|(nid, _)| NodePath::parse(nid.as_str()).ok())
                .collect()
        })
        .unwrap_or_default();
    let gate_shows_findings = gate_node_def.is_some_and(|g| {
        g.shows
            .iter()
            .any(|r| matches!(r.kind, yunta_domain::workflow::ReadKind::Findings))
    });
    let open_finding_counts: BTreeMap<String, usize> = if gate_shows_findings {
        let mut counts = BTreeMap::new();
        for f in &findings {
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

    let mut menu_entries = Vec::new();
    for opt in &raw_menu {
        let routing: Vec<_> = if let Some(wf) = workflow {
            raw_notes
                .keys()
                .map(|k| {
                    route_note_for_option(
                        &k.part,
                        k.passage,
                        opt.to.as_ref(),
                        wf,
                        plan.as_ref(),
                        spec_writer_node.as_ref(),
                        &unstarted_tasks,
                    )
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
        let intervention = matches!(kind, DecisionKind::Scope | DecisionKind::Contest);
        let next_nodes = if intervention {
            vec![node.clone()]
        } else if opt.to.is_none() {
            downstream_next_nodes.clone()
        } else {
            Vec::new()
        };
        let settles_findings = if opt.to.is_none() {
            open_finding_counts.clone()
        } else {
            BTreeMap::new()
        };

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
                .filter(|_| !intervention)
                .map(|p| p.tasks.len()),
            settles_findings,
            note_routing: routing,
            recommended: gate_rec.is_some_and(|r| r.option == opt.id),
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
            let quoted_lines =
                extract_passage(&k.part, k.passage, plan.as_ref(), &proof_files, &diff_files)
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

    let previous_round = prev_same_node_decision.map(|(prev_id, opt_taken, ans_text)| {
        let prev_raw = notes_by_decision.get(&prev_id).cloned().unwrap_or_default();
        let prev_notes: Vec<NoteView> = prev_raw
            .iter()
            .enumerate()
            .map(|(idx, (k, digest))| {
                let text = blobs
                    .get(digest)
                    .ok()
                    .and_then(|b| String::from_utf8(b).ok())
                    .unwrap_or_default();
                let old_lines = extract_passage(
                    &k.part,
                    k.passage,
                    prev_plan.as_ref(),
                    &proof_files,
                    &diff_files,
                )
                .unwrap_or_default();
                let part_res = part_lines(&k.part, plan.as_ref(), &proof_files, &diff_files);
                let new_part_lines = part_res.ok();
                let pstatus = Some(compare_passage_across_rounds(
                    &old_lines,
                    new_part_lines.as_deref(),
                ));
                let answers = note_answers.get(k).cloned().unwrap_or_default();
                NoteView {
                    index: idx + 1,
                    author: k.author.clone(),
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
            answer_text: ans_text,
            notes: prev_notes,
            part_changes: match (&prev_plan, &plan) {
                (Some(before), Some(after)) => {
                    let impacted = after.impacted_tasks(before);
                    let mut diffs: BTreeMap<_, _> = before
                        .tasks
                        .iter()
                        .map(|t| (format!("task:{}", t.id), PartDiffState::Gone))
                        .collect();
                    for t in &after.tasks {
                        let key = format!("task:{}", t.id);
                        let diff = if !diffs.contains_key(&key) {
                            PartDiffState::New
                        } else if impacted.contains(&t.id) {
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

    let mut question = if let Some(request) = request_question {
        request
    } else if let Some(qdoc) = &questions {
        if qdoc.questions.len() == 1 {
            qdoc.questions
                .first()
                .map(|q| q.text.clone())
                .unwrap_or_else(|| format!("Questions on `{node}`"))
        } else {
            format!("{} questions on `{node}`", qdoc.questions.len())
        }
    } else {
        format!("Decision on `{node}`")
    };

    if let Some(round) = &previous_round {
        for (part, change) in &round.part_changes {
            let label = match change {
                PartDiffState::New => "added",
                PartDiffState::Gone => "removed",
                PartDiffState::Changed => "requires revalidation",
                PartDiffState::Stands | PartDiffState::Settled => continue,
            };
            question.push_str(&format!(" {part} {label}."));
        }
    }
    Ok(DecisionView {
        id: decision_id.clone(),
        run: run_id.clone(),
        kind,
        node: node.clone(),
        open,
        question,
        menu: menu_entries,
        recommendation,
        plan,
        questions,
        document_deliverers,
        base_criteria,
        proof_files,
        diff_files,
        findings,
        notes,
        previous_round,
        resolved_option,
        resolved_text,
    })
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

/// Decodes the stored per-file diff lines captured when `decision_id`'s gate opened.
pub fn decision_diff_files<B: BlobStore>(
    decision_id: &DecisionId,
    events: &[Event],
    blobs: &B,
) -> BTreeMap<String, Vec<(usize, String)>> {
    let mut node_diff_digests: BTreeMap<NodePath, Digest> = BTreeMap::new();
    let mut target_digest: Option<Digest> = None;
    for ev in events {
        match &ev.body {
            EventBody::NodeStarted {
                node,
                run_changed_digest: Some(d),
                ..
            } => {
                node_diff_digests.insert(node.clone(), d.clone());
            }
            EventBody::DecisionOpened { decision, node, .. } if decision == decision_id => {
                target_digest = node_diff_digests.get(node).cloned();
            }
            _ => {}
        }
    }
    target_digest
        .as_ref()
        .and_then(|d| blobs.get(d).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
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
    for cited in &receipt.cited_objects {
        if let Err(err) = blobs.get(cited) {
            reasons.push(format!("cited object `{cited}` failed verification: {err}"));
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
                        commit, results, ..
                    } if commit == delivered => Some(results),
                    _ => None,
                });
                if let Some(results) = latest_delivery {
                    for r in results {
                        if !matches!(
                            r.verdict,
                            CriterionVerdict::Green | CriterionVerdict::Skipped { .. }
                        ) {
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

/// Computes aggregate token and session statistics across `runs`.
pub fn compute_stats(runs: &[RunView]) -> StatsView {
    let mut stats = StatsView {
        runs: runs.len(),
        ..StatsView::default()
    };
    for r in runs {
        stats.sessions = stats.sessions.saturating_add(r.sessions.len());
        stats.tokens.uncached_input = stats
            .tokens
            .uncached_input
            .saturating_add(r.usage.tokens.uncached_input);
        stats.tokens.cache_write = stats
            .tokens
            .cache_write
            .saturating_add(r.usage.tokens.cache_write);
        stats.tokens.cache_read = stats
            .tokens
            .cache_read
            .saturating_add(r.usage.tokens.cache_read);
        stats.tokens.output = stats.tokens.output.saturating_add(r.usage.tokens.output);
        stats.weighted_tokens = stats
            .weighted_tokens
            .saturating_add(r.usage.weighted_tokens);
    }
    stats.tokens.weighted_tokens = stats.weighted_tokens;
    let total_in = stats.tokens.uncached_input + stats.tokens.cache_read + stats.tokens.cache_write;
    stats.cache_hit_rate = if total_in > 0 {
        stats.tokens.cache_read as f64 / total_in as f64
    } else {
        0.0
    };
    stats
}
