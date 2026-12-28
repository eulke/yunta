//! `Step::RunTasks` executor: `plan: self` and multi-task topological dependency waves,
//! isolated per-task worktrees, read-only `spec` materialization, and judged integration.
//!
//! `contract_frames` binds approvals, task evidence, and call invariants to
//! the same recorded invocations for delivery and merge queue judgment.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use yunta_contract::tools::SessionNodeKind;
use yunta_domain::check::CheckedWorkflow;
use yunta_domain::config::{Config, LimitsConfig, LoadsPolicy, RunConfig};
use yunta_domain::document::{DocumentKind, SpecDocument, TaskCriterion};
use yunta_domain::event::{
    Actor, Event, EventBody, Failure, SessionFailureCause as DomainSessionFailureCause,
    StopReason as RunStopReason,
};
use yunta_domain::fold::RunState;
use yunta_domain::id::{NodePath, OutputName, RunId, StepId, StepKind, TaskId};
use yunta_domain::plan::{PlanDocument, PlanStep};
use yunta_domain::scheduler::retains_checks;
use yunta_domain::workflow::{
    Concurrency, NodeKind, OutputType, PermissionsMode, TaskPlanSource, TasksNode,
};
use yunta_exec::judge::{CheckSpec, CheckStatus, JudgmentPhase};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_sandbox::process::ProcessMark;
use yunta_store::traits::BlobStore;

use crate::engine::Engine;
use crate::exec_loop::closing::{
    eval_criterion_command, judge_specs_with_command_specs, task_check_specs, task_gone_specs,
};
use crate::exec_loop::cut::CutSession;
use crate::exec_loop::judge::{emit_run_stopped, ensure_run_tree_leased, evaluate_gone_criterion};
use crate::exec_loop::prompt::{
    collect_carried_notes, collect_resolved_parked_context, frame_documents, line_of_the_step,
    load_and_render_prompt, load_node_skills, resolve_context_reads, BoundDocument, PlanSource,
    ResolvedRunner,
};
use crate::exec_loop::session::{
    run_confined_session, OpenTaskSession, ProcessEnd, SessionInvocation, VisitOutcome,
};
use crate::exec_loop::witness::LoginChange;
use crate::exec_loop::{
    collect_approved_judge_paths, criterion_evidence, is_non_contestable_criterion,
    next_temp_nonce, session_approved_judge_paths, short_run_id,
};
use crate::refusal::LaunchFailure;
use crate::session_links::Work;
use crate::tools::session_handler::CommandEvalTarget;
use crate::tools::validate::{is_safe_tree_relative_path, ProofFiles};

/// Maximum in-session repair turns allowed when integrating a parallel task commit onto `run_tree`.
const MAX_INTEGRATION_REPAIRS: u32 = 2;

/// Executes `Step::RunTasks` supporting both `plan: self` and `plan: nodes.<x>.tasks`
/// (including topological dependency waves, parallel task trees, read-only `spec`
/// materialization, `audit_tree`, `engine_commit`, and judged integration).
pub async fn execute_run_tasks(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    events: &[Event],
    checked: &CheckedWorkflow,
    node: NodePath,
    visit: u32,
) -> Result<bool, ProtocolError> {
    let wf_node = checked
        .workflow
        .nodes
        .get(&node.leaf())
        .ok_or_else(|| ProtocolError::not_found("node", node.as_str()))?;
    let NodeKind::Tasks(tasks_node) = &wf_node.kind else {
        return Err(ProtocolError::invalid(
            "node_kind",
            format!("node `{node}` is not a tasks node"),
        ));
    };

    let point = if matches!(&tasks_node.plan, TaskPlanSource::SelfPlan) {
        if state.effective_level == Some(0) && state.config.workspace.test_paths.is_empty() {
            return Err(ProtocolError::refused(
                "adoption_level_0_test_paths_required",
                "Adoption Level 0 (repro_only) requires non-empty `workspace.test_paths`",
            ));
        }
        Checkpoint::Edit
    } else {
        Checkpoint::Other(&node)
    };
    let mut closed_tasks =
        ClosedTasks::at(engine, state, events, checked, point).map_err(|err| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("evidence_error"),
                format!("cannot reconstruct closed-task guards for `{node}`: {err}"),
            )
        })?;

    let base_commit = state.head_commit.clone();
    if !engine.claim_visit(run_id, state, &node, visit)? {
        return Ok(false);
    }
    let launch_config = match engine.run_launch_config(state) {
        Ok(config) => config,
        Err(err) => {
            return super::session::fail_visit_on_host_config(engine, run_id, node, visit, err)
        }
    };

    ensure_run_tree_leased(engine, run_id, state, &node, true)?;
    let run_tree = engine.resolve_tree_for_run(run_id);
    let loads = crate::reach::loads(wf_node, &checked.workflow.defaults, &state.config);
    let runners = line_of_the_step(&launch_config, state, &node, wf_node, &checked.workflow)?;

    let mcp_hosts: Vec<String> = tasks_node
        .mcp
        .iter()
        .filter_map(|m| state.config.mcp.get(m))
        .flat_map(|cfg| cfg.hosts.iter().cloned())
        .collect();
    let mut node_secrets = tasks_node.secrets.clone();
    for m in &tasks_node.mcp {
        if let Some(mcfg) = state.config.mcp.get(m) {
            node_secrets.extend(mcfg.secrets.iter().cloned());
        }
    }
    let node_timeout = super::budget::node_deadline(
        state,
        &super::budget::frame_node(&node),
        wf_node.common.timeout,
    );

    match &tasks_node.plan {
        TaskPlanSource::SelfPlan => {
            let (granted_scope, decision_resolutions) =
                collect_resolved_parked_context(engine, events, &node, None);
            let prompt_body = match load_and_render_prompt(
                engine,
                run_id,
                state,
                checked,
                Some(&node),
                tasks_node.prompt.as_ref(),
                None,
            ) {
                Ok(body) => body,
                Err(detail) => {
                    engine.append_next_event(
                        run_id,
                        Actor::engine(),
                        EventBody::NodeFailed {
                            node,
                            visit,
                            failure: Failure::Session {
                                cause: DomainSessionFailureCause::RefusedFinal { detail },
                            },
                            retry_at: None,
                        },
                    )?;
                    return Ok(false);
                }
            };
            let carried_notes = collect_carried_notes(
                engine, run_id, events, state, checked, &node, None, None, None,
            );
            let context_sections = resolve_context_reads(
                engine,
                run_id,
                state,
                events,
                checked,
                &run_tree,
                &tasks_node.context,
                None,
            )
            .await;
            let skills = load_node_skills(engine, state, checked, &tasks_node.skills, None);
            let mut declared = BTreeMap::new();
            if let Ok(out_name) = OutputName::parse("tasks") {
                declared.insert(out_name, OutputType::Document(DocumentKind::Tasks));
            }
            let scope_patterns = if state.effective_level == Some(0) {
                state.config.workspace.test_paths.clone()
            } else {
                vec!["**".to_string()]
            };
            let work = Work {
                step: &node,
                task: None,
                role: None,
            };
            let cut = CutSession::find(events, work, &runners);
            let outcome = Box::pin(run_confined_session(
                engine,
                SessionInvocation {
                    run_id: run_id.clone(),
                    state: state.clone(),
                    launch_config: launch_config.clone(),
                    checked: checked.clone(),
                    node: node.clone(),
                    visit,
                    node_kind: SessionNodeKind::Tasks,
                    permissions: PermissionsMode::Edit,
                    scope_patterns,
                    granted_scope,
                    tree: run_tree.clone(),
                    base_commit: base_commit.clone(),
                    prior_proof_base: None,
                    runners,
                    prompt_body,
                    context_sections,
                    decision_resolutions,
                    declared_outputs: declared,
                    plan_self: true,
                    current_task: None,
                    accepted_plan: None,
                    accepted_plan_digest: None,
                    accepted_plan_origin: None,
                    accepted_plan_session: None,
                    accepted_spec: None,
                    accepted_spec_digest: None,
                    accepted_spec_origin: None,
                    accepted_spec_session: None,
                    recommended_gate_menus: BTreeMap::new(),
                    node_criteria: Vec::new(),
                    carried_notes,
                    max_attempts: tasks_node.attempts.max(1),
                    network: tasks_node.network.clone(),
                    secrets: node_secrets,
                    mcp_hosts,
                    skills,
                    loads,
                    max_weighted_tokens: tasks_node.max_weighted_tokens,
                    spec_protected_files: Vec::new(),
                    closed_task_guards: closed_tasks,
                    approved_judge_paths: session_approved_judge_paths(events, None, true),
                    run_approved_judge_paths: collect_approved_judge_paths(events),
                    keep_open_for_integration: false,
                    recovered_feedback: None,
                    repairing_integration: false,
                    cut,
                    knowledge_rag: tasks_node.knowledge_rag.clone(),
                    run_starter_actor_kind: super::session::run_starter_actor_kind(events),
                    node_timeout,
                    node_ask: if checked.workflow.defaults.ask
                        == Some(yunta_domain::config::AskPolicy::Always)
                        || state.config.default_ask == yunta_domain::config::AskPolicy::Always
                    {
                        Some(yunta_domain::config::AskPolicy::Always)
                    } else {
                        checked.workflow.defaults.ask
                    },
                    node_attributes: BTreeMap::new(),
                    allows_protected_proposal: Vec::new(),
                },
            ))
            .await?;

            match outcome {
                VisitOutcome::Finished {
                    outputs,
                    commit_sha,
                    ..
                } => {
                    let commit_for_close = commit_sha.clone();
                    if let Some(sha) = commit_sha {
                        engine.append_next_event(
                            run_id,
                            Actor::engine(),
                            EventBody::CommitRecorded {
                                sha,
                                node: node.clone(),
                                task: None,
                                step: StepId::derive(&node, visit, None, StepKind::Commit, 1),
                            },
                        )?;
                    }
                    // Emit `TaskClosed` for every task in the current accepted `plan: self`
                    // document before `NodeFinished` so downstream writer guards and delivery
                    // judgment always enforce every self-planned task (failing closed on missing
                    // or corrupt evidence rather than falling back to an older plan).
                    let fresh_events = engine.events_for_run(run_id)?;
                    let Some((self_plan_digest, self_plan_origin)) =
                        fresh_events.iter().rev().find_map(|ev| match &ev.body {
                            EventBody::DocumentAccepted {
                                node: ev_node,
                                doc_kind: DocumentKind::Tasks,
                                digest,
                                origin_seq,
                                ..
                            } if ev_node == &node => {
                                Some((digest.clone(), origin_seq.unwrap_or(ev.seq.get())))
                            }
                            _ => None,
                        })
                    else {
                        return Err(ProtocolError::new(
                            ErrorCode::Internal,
                            Some("evidence_error"),
                            format!(
                                "completed `plan: self` node `{node}` lacks an accepted `tasks` document"
                            ),
                        ));
                    };
                    let plan_bytes = engine.blobs().get(&self_plan_digest).map_err(|err| {
                        ProtocolError::new(
                            ErrorCode::Internal,
                            Some("evidence_error"),
                            format!(
                                "missing accepted `tasks` blob `{}` for `plan: self` node `{node}`: {err}",
                                self_plan_digest.as_str()
                            ),
                        )
                    })?;
                    let plan: PlanDocument =
                        serde_json::from_slice(&plan_bytes).map_err(|err| {
                            ProtocolError::new(
                                ErrorCode::Internal,
                                Some("evidence_error"),
                                format!(
                                    "corrupt accepted `tasks` blob `{}` for `plan: self` node `{node}`: {err}",
                                    self_plan_digest.as_str()
                                ),
                            )
                        })?;
                    for t in &plan.steps {
                        engine.append_next_event(
                            run_id,
                            Actor::engine(),
                            EventBody::TaskClosed {
                                node: node.clone(),
                                task: t.id.clone(),
                                passed: true,
                                commit: commit_for_close.clone(),
                                plan_digest: Some(self_plan_digest.clone()),
                                plan_origin: Some(self_plan_origin),
                                spec_digest: None,
                                spec_origin: None,
                            },
                        )?;
                    }
                    engine.append_next_event(
                        run_id,
                        Actor::engine(),
                        EventBody::NodeFinished {
                            node,
                            visit,
                            outputs,
                        },
                    )?;
                    Ok(false)
                }
                VisitOutcome::Parked => Ok(true),
                VisitOutcome::Stopped(reason) => {
                    emit_run_stopped(engine, run_id, reason)?;
                    Ok(true)
                }
                VisitOutcome::Failed(failure) => {
                    engine.append_next_event(
                        run_id,
                        Actor::engine(),
                        EventBody::NodeFailed {
                            node,
                            visit,
                            failure,
                            retry_at: None,
                        },
                    )?;
                    Ok(false)
                }
            }
        }
        TaskPlanSource::Ref(plan_ref) => {
            let contract = match task_contract(engine, state, events, checked, &node) {
                Ok(contract) => contract,
                Err(detail) => {
                    engine.append_next_event(
                        run_id,
                        Actor::engine(),
                        EventBody::NodeFailed {
                            node,
                            visit,
                            failure: Failure::Document {
                                output: OutputName::parse("tasks")
                                    .unwrap_or_else(|_| OutputName::example()),
                                problems: vec![detail],
                            },
                            retry_at: None,
                        },
                    )?;
                    return Ok(false);
                }
            };
            let source = plan_ref.trim().trim_end_matches('?');
            let contract_sequence = contract.sequence;
            let mut closed_ids: BTreeSet<String> = contract
                .closed(engine, &node)
                .into_iter()
                .map(|id| id.to_string())
                .collect();
            let plan_digest = contract.source.digest;
            let plan_session = contract.source.session;
            let plan_origin = contract.source.origin;
            let resolved_plan_source = Some(contract.source.source);
            let spec_digest = contract.proof.as_ref().map(|p| p.digest.clone());
            let spec_session = contract.proof.as_ref().and_then(|p| p.session.clone());
            let spec_origin = contract.proof.as_ref().and_then(|p| p.origin);
            let spec_sequence = contract.proof.as_ref().map_or(0, |p| p.seq);
            let resolved_spec_source = contract.proof.map(|p| p.source);
            let plan = contract.plan;
            let accepted_spec = contract.spec;
            if closed_ids.is_empty() && contract_sequence > spec_sequence {
                let eligible = unchanged_assignments(
                    engine,
                    events,
                    &node,
                    source,
                    contract_sequence,
                    &plan,
                    spec_sequence,
                    &base_commit,
                );
                if !eligible.is_empty()
                    && engine
                        .workspace()
                        .git()
                        .rev_parse(&run_tree, "HEAD")
                        .is_ok_and(|h| h == base_commit)
                    && matches!(engine.workspace().git().is_dirty(&run_tree), Ok(false))
                {
                    // A retained assignment supplies work, never a transferable verdict.
                    // Check its obligations on the integrated candidate, without old waivers.
                    match verify_integrated_tasks_hold(
                        engine,
                        run_id,
                        state,
                        &run_tree,
                        &closed_tasks.with_siblings(eligible.clone()),
                        accepted_spec.as_ref(),
                        &BTreeSet::new(),
                    )
                    .await?
                    {
                        IntegrationJudgment::Blocked(failure) => {
                            engine.append_next_event(
                                run_id,
                                Actor::engine(),
                                EventBody::NodeFailed {
                                    node,
                                    visit,
                                    failure,
                                    retry_at: None,
                                },
                            )?;
                            return Ok(false);
                        }
                        IntegrationJudgment::Checked(failed) if failed.is_empty() => {
                            let checked_at = engine.fold_run_state(run_id)?;
                            if checked_at.status != yunta_domain::event::RunStatus::Running
                                || checked_at.head_commit != base_commit
                            {
                                return Ok(true);
                            }
                            let mut receipts = Vec::new();
                            for task in eligible {
                                closed_ids.insert(task.id.to_string());
                                receipts.push((
                                    Actor::engine(),
                                    EventBody::TaskClosed {
                                        node: node.clone(),
                                        task: task.id,
                                        passed: true,
                                        commit: Some(base_commit.clone()),
                                        plan_digest: Some(plan_digest.clone()),
                                        plan_origin,
                                        spec_digest: spec_digest.clone(),
                                        spec_origin,
                                    },
                                ));
                            }
                            engine.append_next_events(run_id, receipts)?;
                        }
                        IntegrationJudgment::Checked(_) => {}
                    }
                }
            }
            closed_tasks.siblings = plan
                .steps
                .iter()
                .filter(|t| closed_ids.contains(t.id.as_str()))
                .cloned()
                .collect();

            let waves = topological_task_waves(&plan);
            let max_parallel = max_parallel(tasks_node, &state.config.limits).get();

            let mut current_head = base_commit;

            let plan_events = events
                .iter()
                .position(|e| e.seq.get() > contract_sequence)
                .and_then(|start| events.get(start..))
                .unwrap_or_default();
            // Tree ownership survives a provider restart, independently of a native handle.
            // A run without isolation metadata may have a manually restored checkout.
            // Validate it against the recorded base just like a parked task.
            let mut saved = BTreeMap::new();
            let mut shared = BTreeSet::new();
            let tree_plan = contract_sequence;
            for (origin, event) in task_tree_history(events) {
                if event.seq.get() <= contract_sequence {
                    continue;
                }
                if let EventBody::TaskStarted {
                    node: n,
                    task,
                    base_commit,
                    isolated,
                    repair,
                    ..
                } = &event.body
                {
                    if *n == node {
                        let label = task_tree_label(origin, &node, task);
                        if *isolated
                            || engine
                                .workspace()
                                .task_tree_path(run_id.as_str(), &label)
                                .symlink_metadata()
                                .is_ok()
                        {
                            shared.remove(task);
                            saved.insert(task, (base_commit.as_str(), repair.as_ref(), origin));
                        } else {
                            saved.remove(task);
                            shared.insert(task);
                        }
                    }
                }
            }
            let saved_base = |task: &PlanStep| saved.get(&task.id).map(|(base, ..)| *base);

            for wave in waves {
                let pending_wave: Vec<PlanStep> = wave
                    .into_iter()
                    .filter(|t| !closed_ids.contains(t.id.as_str()))
                    .collect();
                if pending_wave.is_empty() {
                    continue;
                }
                let mut remaining = pending_wave.as_slice();
                while !remaining.is_empty() {
                    // Reprice the next batch only after all earlier judgments and integrations.
                    let snapshot = engine.fold_run_state(run_id)?;
                    let room = super::budget::ceiling(engine, &snapshot, true).map(|cap| {
                        cap.saturating_sub(snapshot.committed_and_reserved(&BTreeMap::new()))
                    });
                    let width = super::budget::task_width(
                        room,
                        max_parallel,
                        super::budget::session_ceiling(
                            &snapshot,
                            &node,
                            tasks_node.max_weighted_tokens,
                        ),
                    );
                    // Local judgment can recover a saved edit even with no
                    // funded turn. Provider entry still checks admission.
                    if width == 0
                        && !remaining
                            .first()
                            .is_some_and(|t| shared.contains(&t.id) || saved.contains_key(&t.id))
                    {
                        engine.append_next_event(
                            run_id,
                            Actor::engine(),
                            EventBody::NodeFailed {
                                node,
                                visit,
                                failure: Failure::Cap {
                                    cap: yunta_domain::event::CapKind::Tokens,
                                    used: snapshot.committed_and_reserved(&BTreeMap::new()),
                                    allowed: super::budget::ceiling(engine, &snapshot, true)
                                        .unwrap_or_default(),
                                },
                                retry_at: None,
                            },
                        )?;
                        return Ok(false);
                    }
                    // A grant can widen the next batch. Finish any assignment that
                    // owns edits in the run checkout there before starting siblings.
                    let available = remaining
                        .iter()
                        .take(width)
                        .take_while(|t| !shared.contains(&t.id))
                        .count()
                        .max(1);
                    let (chunk, rest) = remaining.split_at(available);
                    remaining = rest;
                    if chunk.len() == 1 && !chunk.iter().any(|t| saved_base(t).is_some()) {
                        for task in chunk {
                            let res = Box::pin(run_single_plan_task(
                                engine,
                                run_id,
                                state,
                                checked,
                                &node,
                                visit,
                                task,
                                &plan,
                                &plan_digest,
                                plan_origin,
                                resolved_plan_source.as_ref(),
                                plan_session.as_ref(),
                                accepted_spec.as_ref(),
                                spec_digest.as_ref(),
                                spec_origin,
                                resolved_spec_source.as_ref(),
                                spec_session.as_ref(),
                                &run_tree,
                                &current_head,
                                &current_head,
                                false,
                                shared.contains(&task.id),
                                Some(contract_sequence),
                                &runners,
                                &launch_config,
                                loads,
                                tasks_node,
                                &node_secrets,
                                &mcp_hosts,
                                plan_events,
                                &closed_tasks,
                            ))
                            .await?;
                            match res {
                                TaskRunResult::Closed {
                                    commit: new_head, ..
                                } => {
                                    if let Some(head) = new_head {
                                        current_head = head;
                                    }
                                    closed_ids.insert(task.id.to_string());
                                    closed_tasks.siblings.push(task.clone());
                                }
                                TaskRunResult::Parked => return Ok(true),
                                TaskRunResult::Stopped(reason) => {
                                    emit_run_stopped(engine, run_id, reason)?;
                                    return Ok(true);
                                }
                                TaskRunResult::Failed(failure) => {
                                    engine.append_next_event(
                                        run_id,
                                        Actor::engine(),
                                        EventBody::NodeFailed {
                                            node,
                                            visit,
                                            failure,
                                            retry_at: None,
                                        },
                                    )?;
                                    return Ok(false);
                                }
                            }
                        }
                    } else {
                        // Execute parallel wave tasks CONCURRENTLY in isolated task worktrees,
                        // then integrate commits in deterministic plan order with judged integration
                        // and rollback on regression.
                        let mut prepared_trees: Vec<(PlanStep, PathBuf)> =
                            Vec::with_capacity(chunk.len());
                        for task in chunk {
                            let prior = saved.get(&task.id).copied();
                            let origin = prior.map_or(tree_plan, |(_, _, plan)| plan);
                            let task_label = task_tree_label(origin, &node, &task.id);
                            let prepared = match prior {
                                Some((base, Some(repair), _)) => {
                                    engine.workspace().resume_task_repair(
                                        run_id.as_str(),
                                        &task_label,
                                        &repair.previous_base,
                                        &repair.task_commit,
                                        base,
                                    )
                                }
                                Some((base, None, _)) => engine.workspace().resume_task_tree(
                                    run_id.as_str(),
                                    &task_label,
                                    base,
                                ),
                                None => engine.workspace().prepare_task_tree(
                                    run_id.as_str(),
                                    &task_label,
                                    &current_head,
                                ),
                            };
                            match prepared {
                                Ok(task_tree) => prepared_trees.push((task.clone(), task_tree)),
                                Err(err) => {
                                    cleanup_task_trees(engine, &prepared_trees, |t| {
                                        saved_base(t).is_none()
                                    });
                                    return Err(ProtocolError::new(
                                        ErrorCode::Internal,
                                        Some("workspace"),
                                        err.to_string(),
                                    ));
                                }
                            }
                        }

                        let futs: Vec<_> = prepared_trees
                            .iter()
                            .map(|(task, task_tree)| {
                                Box::pin(run_single_plan_task(
                                    engine,
                                    run_id,
                                    state,
                                    checked,
                                    &node,
                                    visit,
                                    task,
                                    &plan,
                                    &plan_digest,
                                    plan_origin,
                                    resolved_plan_source.as_ref(),
                                    plan_session.as_ref(),
                                    accepted_spec.as_ref(),
                                    spec_digest.as_ref(),
                                    spec_origin,
                                    resolved_spec_source.as_ref(),
                                    spec_session.as_ref(),
                                    task_tree,
                                    saved_base(task).unwrap_or(&current_head),
                                    &current_head,
                                    true,
                                    saved_base(task).is_some(),
                                    Some(
                                        saved
                                            .get(&task.id)
                                            .map_or(contract_sequence, |(_, _, s)| *s),
                                    ),
                                    &runners,
                                    &launch_config,
                                    loads,
                                    tasks_node,
                                    &node_secrets,
                                    &mcp_hosts,
                                    plan_events,
                                    &closed_tasks,
                                ))
                            })
                            .collect();
                        let results = futures_util::future::join_all(futs).await;
                        // Partition results so every live task session stays open until integrated
                        // (allowing warm in-session repair on conflict/regression) and is always
                        // closed cleanly on every exit path.
                        let mut pending: Vec<(
                            &PlanStep,
                            &PathBuf,
                            Result<TaskRunResult, ProtocolError>,
                        )> = prepared_trees
                            .iter()
                            .zip(results)
                            .map(|((task, tree), res)| (task, tree, res))
                            .collect();

                        let mut parked = BTreeSet::new();
                        for (task, _, result) in &pending {
                            if matches!(result, Ok(TaskRunResult::Parked)) {
                                parked.insert(task.id.clone());
                            }
                        }
                        // How the wave ends before every task integrates, applied once every
                        // live session of the wave is released, so a login account any of them
                        // replaced is known first.
                        let mut end: Option<WaveEnd> = None;
                        let mut login_changed: Option<LoginChange> = None;
                        for idx in 0..pending.len() {
                            // Parked also covers an external stop or shutdown. Only a live
                            // run can integrate a sibling that finished before the pause.
                            if let Some(result) = integration_interrupted(engine, run_id) {
                                end = Some(WaveEnd::Aborted(result));
                                break;
                            }
                            let (task, task_tree, task_res) = {
                                let Some(slot) = pending.get_mut(idx) else {
                                    break;
                                };
                                let res = std::mem::replace(&mut slot.2, Ok(TaskRunResult::Parked));
                                (slot.0, slot.1, res)
                            };
                            let res = match task_res {
                                Ok(r) => r,
                                Err(err) => {
                                    end = Some(WaveEnd::Aborted(Err(err)));
                                    break;
                                }
                            };
                            match res {
                                TaskRunResult::Closed {
                                    commit,
                                    mut live_session,
                                } => {
                                    let prev_head = current_head.clone();
                                    let mut commit = commit.unwrap_or_else(|| prev_head.clone());
                                    let mut integrated_ok: Option<String> = None;

                                    for repair_round in 0..=MAX_INTEGRATION_REPAIRS {
                                        if repair_round > 0 {
                                            if let Some(result) =
                                                integration_interrupted(engine, run_id)
                                            {
                                                tear_down_live(
                                                    engine,
                                                    &mut live_session,
                                                    &mut login_changed,
                                                )
                                                .await;
                                                end = Some(WaveEnd::Aborted(result));
                                                break;
                                            }
                                        }
                                        let mut conflict_detail: Option<String> = None;
                                        let integrated = if commit != prev_head {
                                            match engine
                                                .workspace()
                                                .integrate_task_commit(&run_tree, &commit)
                                            {
                                                Ok(sha) => sha,
                                                Err(err) => {
                                                    conflict_detail = Some(err.to_string());
                                                    prev_head.clone()
                                                }
                                            }
                                        } else {
                                            prev_head.clone()
                                        };

                                        let mut regressed = Vec::new();
                                        let mut blocking_failure = None;
                                        if conflict_detail.is_none() {
                                            let fresh_events =
                                                engine.events_for_run(run_id).unwrap_or_default();
                                            let accepted_contested =
                                                criterion_evidence(&fresh_events, checked, &node)
                                                    .waived;
                                            let mut tasks_to_verify = closed_tasks.clone();
                                            tasks_to_verify.siblings.push(task.clone());
                                            match verify_integrated_tasks_hold(
                                                engine,
                                                run_id,
                                                state,
                                                &run_tree,
                                                &tasks_to_verify,
                                                accepted_spec.as_ref(),
                                                &accepted_contested,
                                            )
                                            .await
                                            {
                                                Ok(IntegrationJudgment::Checked(r)) => {
                                                    regressed = r
                                                }
                                                Ok(IntegrationJudgment::Blocked(failure)) => {
                                                    blocking_failure = Some(failure);
                                                }
                                                Err(err) => {
                                                    if integrated != prev_head {
                                                        // best-effort: roll back run tree on judge error.
                                                        let _ = engine
                                                            .workspace()
                                                            .reset_tree_hard(&run_tree, &prev_head);
                                                    }
                                                    // best-effort: close task session on error.
                                                    close_live(
                                                        engine,
                                                        &mut live_session,
                                                        &mut login_changed,
                                                    )
                                                    .await;
                                                    end = Some(WaveEnd::Aborted(Err(err)));
                                                    break;
                                                }
                                            }
                                        }

                                        if let Some(result) =
                                            integration_interrupted(engine, run_id)
                                        {
                                            tear_down_live(
                                                engine,
                                                &mut live_session,
                                                &mut login_changed,
                                            )
                                            .await;
                                            end = Some(WaveEnd::Aborted(rollback_integration(
                                                engine,
                                                &run_tree,
                                                &prev_head,
                                                &integrated,
                                                result,
                                            )));
                                            break;
                                        }
                                        if conflict_detail.is_none()
                                            && regressed.is_empty()
                                            && blocking_failure.is_none()
                                        {
                                            if let Some(open) = live_session.take() {
                                                let change = match open.close(engine).await {
                                                    Ok(ended) => ended.into_login_change(),
                                                    Err(err) => {
                                                        end = Some(WaveEnd::Aborted(
                                                            rollback_integration(
                                                                engine,
                                                                &run_tree,
                                                                &prev_head,
                                                                &integrated,
                                                                Err(err),
                                                            ),
                                                        ));
                                                        break;
                                                    }
                                                };
                                                // Work of a session that replaced the login's
                                                // account never enters the run branch.
                                                if let Some(change) = change {
                                                    end = Some(
                                                        match rollback_integration(
                                                            engine,
                                                            &run_tree,
                                                            &prev_head,
                                                            &integrated,
                                                            Ok(false),
                                                        ) {
                                                            Ok(_) => WaveEnd::Failed(
                                                                change.clone().into_failure(),
                                                            ),
                                                            Err(err) => WaveEnd::Aborted(Err(err)),
                                                        },
                                                    );
                                                    note_login_change(
                                                        &mut login_changed,
                                                        Some(change),
                                                    );
                                                    break;
                                                }
                                            }
                                            integrated_ok = Some(integrated);
                                            break;
                                        }

                                        // Roll back regressed commit so it never enters the run branch.
                                        if integrated != prev_head {
                                            if let Err(err) = engine
                                                .workspace()
                                                .reset_tree_hard(&run_tree, &prev_head)
                                            {
                                                // best-effort: close task session on rollback error.
                                                close_live(
                                                    engine,
                                                    &mut live_session,
                                                    &mut login_changed,
                                                )
                                                .await;
                                                end = Some(WaveEnd::Aborted(Err(ProtocolError::new(
                                                    ErrorCode::Internal,
                                                    None,
                                                    format!(
                                                        "failed to roll back regressed integration commit: {err}"
                                                    ),
                                                ))));
                                                break;
                                            }
                                        }

                                        // Attempt warm in-session repair before failing with `Failure::Merge`.
                                        if blocking_failure.is_none()
                                            && repair_round < MAX_INTEGRATION_REPAIRS
                                        {
                                            if let Some(sess) = live_session.as_mut() {
                                                let prior_diff = engine
                                                    .workspace()
                                                    .git()
                                                    .diff_unified(
                                                        task_tree,
                                                        &sess.inv.base_commit,
                                                        Some(&commit),
                                                    )
                                                    .unwrap_or_default();
                                                // A repair can itself pause for approval. Record the
                                                // new base and worktree binding before the next turn
                                                // can open a decision.
                                                let repair_tree_seq = saved
                                                    .get(&task.id)
                                                    .map_or(contract_sequence, |(_, _, s)| *s);
                                                if let Err(err) = restart_for_repair(
                                                    engine,
                                                    &sess.inv,
                                                    task,
                                                    &commit,
                                                    &prev_head,
                                                    Some(repair_tree_seq),
                                                ) {
                                                    // best-effort: close after a failed checkout.
                                                    close_live(
                                                        engine,
                                                        &mut live_session,
                                                        &mut login_changed,
                                                    )
                                                    .await;
                                                    end = Some(WaveEnd::Aborted(Err(err)));
                                                    break;
                                                }
                                                if let Err(err) = materialize_proofs(
                                                    task_tree,
                                                    task,
                                                    accepted_spec.as_ref(),
                                                    ProofCheckout::Fresh,
                                                ) {
                                                    // best-effort: release the task after a rejected proof.
                                                    close_live(
                                                        engine,
                                                        &mut live_session,
                                                        &mut login_changed,
                                                    )
                                                    .await;
                                                    end = Some(WaveEnd::Aborted(Err(err)));
                                                    break;
                                                }
                                                sess.update_for_repair(
                                                    prev_head.clone(),
                                                    closed_tasks.clone(),
                                                );
                                                let mut repair_prompt = String::new();
                                                if let Some(ref c) = conflict_detail {
                                                    repair_prompt.push_str(&format!(
                                                        "Integration failed with a merge conflict against earlier closed tasks: {c}\n"
                                                    ));
                                                }
                                                if !regressed.is_empty() {
                                                    repair_prompt.push_str(&format!(
                                                        "Integration failed because combined criteria regressed on the integrated run tree:\n- {}\n",
                                                        regressed.join("\n- ")
                                                    ));
                                                }
                                                if conflict_detail.is_none() {
                                                    repair_prompt.push_str(
                                                        "Your task worktree has been rebased onto the latest run head with your changes applied uncommitted. Repair the regression so all task and earlier criteria pass.\n",
                                                    );
                                                } else {
                                                    repair_prompt.push_str(
                                                        "Your task worktree contains your edits on the latest run head. Resolve any conflict markers and adapt your changes so all task and earlier criteria pass.\n",
                                                    );
                                                    if !prior_diff.trim().is_empty() {
                                                        repair_prompt.push_str(
                                                            "\n### Prior Task Diff\n```diff\n",
                                                        );
                                                        repair_prompt.push_str(&prior_diff);
                                                        repair_prompt.push_str("\n```\n");
                                                    }
                                                }
                                                match sess
                                                    .repair_integration(engine, repair_prompt)
                                                    .await
                                                {
                                                    Ok(VisitOutcome::Finished {
                                                        commit_sha,
                                                        ..
                                                    }) => {
                                                        commit = commit_sha
                                                            .unwrap_or_else(|| prev_head.clone());
                                                        continue;
                                                    }
                                                    // A failed correctness check leaves the integration
                                                    // broken. Other failures must follow their own route.
                                                    Ok(VisitOutcome::Failed(
                                                        Failure::Criteria { .. }
                                                        | Failure::Guards { .. },
                                                    )) => {}
                                                    Ok(VisitOutcome::Failed(failure)) => {
                                                        if let Failure::Session { cause } = &failure
                                                        {
                                                            lose_live(
                                                                engine,
                                                                &mut live_session,
                                                                &mut login_changed,
                                                                cause,
                                                            )
                                                            .await;
                                                        }
                                                        blocking_failure = Some(failure);
                                                    }
                                                    Err(error) => {
                                                        tear_down_live(
                                                            engine,
                                                            &mut live_session,
                                                            &mut login_changed,
                                                        )
                                                        .await;
                                                        end = Some(WaveEnd::Aborted(Err(error)));
                                                        break;
                                                    }
                                                    Ok(VisitOutcome::Parked) => {
                                                        if let Some(open) = live_session.take() {
                                                            // best-effort: close parked repair session.
                                                            note_login_change(
                                                                &mut login_changed,
                                                                open.close_with_reason(
                                                                    engine, "parked",
                                                                )
                                                                .await
                                                                .ok()
                                                                .and_then(
                                                                    ProcessEnd::into_login_change,
                                                                ),
                                                            );
                                                        }
                                                        end = Some(WaveEnd::Parked);
                                                        break;
                                                    }
                                                    Ok(VisitOutcome::Stopped(reason)) => {
                                                        // best-effort: close stopped repair session.
                                                        close_live(
                                                            engine,
                                                            &mut live_session,
                                                            &mut login_changed,
                                                        )
                                                        .await;
                                                        end = Some(WaveEnd::Stopped(reason));
                                                        break;
                                                    }
                                                }
                                            }
                                        }

                                        // best-effort: close task session after exhausting integration repairs.
                                        close_live(engine, &mut live_session, &mut login_changed)
                                            .await;
                                        end = Some(WaveEnd::Failed(
                                            blocking_failure.unwrap_or_else(|| Failure::Merge {
                                                conflicts: conflict_detail.into_iter().collect(),
                                                broken_criteria: regressed,
                                            }),
                                        ));
                                        break;
                                    }

                                    if end.is_some() {
                                        break;
                                    }
                                    let Some(integrated) = integrated_ok else {
                                        break;
                                    };
                                    if let Some(result) = integration_interrupted(engine, run_id) {
                                        end = Some(WaveEnd::Aborted(rollback_integration(
                                            engine,
                                            &run_tree,
                                            &prev_head,
                                            &integrated,
                                            result,
                                        )));
                                        break;
                                    }
                                    if let Err(err) = engine.append_next_event(
                                        run_id,
                                        Actor::engine(),
                                        EventBody::TaskClosed {
                                            node: node.clone(),
                                            task: task.id.clone(),
                                            passed: true,
                                            commit: Some(integrated.clone()),
                                            plan_digest: Some(plan_digest.clone()),
                                            plan_origin,
                                            spec_digest: spec_digest.clone(),
                                            spec_origin,
                                        },
                                    ) {
                                        end = Some(WaveEnd::Aborted(rollback_integration(
                                            engine,
                                            &run_tree,
                                            &prev_head,
                                            &integrated,
                                            Err(err),
                                        )));
                                        break;
                                    }
                                    current_head = integrated;
                                    closed_ids.insert(task.id.to_string());
                                    closed_tasks.siblings.push(task.clone());
                                }
                                // Other completed tasks can still be integrated in plan order.
                                TaskRunResult::Parked => continue,
                                TaskRunResult::Stopped(reason) => {
                                    end = Some(WaveEnd::Stopped(reason));
                                    break;
                                }
                                TaskRunResult::Failed(failure) => {
                                    end = Some(WaveEnd::Failed(failure));
                                    break;
                                }
                            }
                        }

                        // Ensure every remaining open task session in this wave is closed cleanly
                        // before removing temporary task worktrees.
                        for (_, _, rem) in pending {
                            match rem {
                                Ok(TaskRunResult::Closed {
                                    live_session: Some(open),
                                    ..
                                }) => {
                                    let change =
                                        if integration_interrupted(engine, run_id).is_some() {
                                            open.teardown_without_event(engine)
                                                .await
                                                .into_login_change()
                                        } else {
                                            // best-effort: release the unintegrated sibling session.
                                            open.close(engine)
                                                .await
                                                .ok()
                                                .and_then(ProcessEnd::into_login_change)
                                        };
                                    note_login_change(&mut login_changed, change);
                                }
                                // A sibling the wave never reached may have failed because its
                                // session replaced the login's account.
                                Ok(TaskRunResult::Failed(failure)) => note_login_change(
                                    &mut login_changed,
                                    LoginChange::recorded(&failure),
                                ),
                                _ => {}
                            }
                        }

                        // A provider stop or an error does not discharge task ownership.
                        cleanup_task_trees(engine, &prepared_trees, |t| {
                            closed_ids.contains(t.id.as_str())
                        });
                        match (login_changed, end) {
                            // A changed account replaces the outcome the wave decided, also
                            // while the daemon stops.
                            (Some(change), None | Some(WaveEnd::Failed(_) | WaveEnd::Parked)) => {
                                return engine
                                    .append_login_change(run_id, &node, visit, change)
                                    .map(|()| false);
                            }
                            // The run stops or an error returns: the changed account is recorded
                            // first.
                            (Some(change), Some(other)) => {
                                // best-effort: a store refusing this event refuses the stop's too.
                                let _ = engine.append_login_change(run_id, &node, visit, change);
                                return other.apply(engine, run_id, &node, visit);
                            }
                            (None, Some(end)) => return end.apply(engine, run_id, &node, visit),
                            (None, None) => {}
                        }
                        if !parked.is_empty() {
                            return Ok(true);
                        }
                    }
                }
            }

            engine.append_next_event(
                run_id,
                Actor::engine(),
                EventBody::NodeFinished {
                    node,
                    visit,
                    outputs: BTreeMap::new(),
                },
            )?;
            Ok(false)
        }
    }
}

/// Pair events with the plan sequence used in checkout names. A new proof
/// invalidates evidence without renaming a parked checkout. Cleanup and
/// recovery must derive the same path from the history at task start.
pub(crate) fn task_tree_history(events: &[Event]) -> impl Iterator<Item = (u64, &Event)> {
    let mut plan = 0;
    events.iter().map(move |event| {
        if matches!(
            event.body,
            EventBody::DocumentAccepted {
                doc_kind: DocumentKind::Tasks,
                ..
            }
        ) {
            plan = event.seq.get();
        }
        let binding = match &event.body {
            EventBody::TaskStarted {
                binding_seq: Some(seq),
                ..
            } => *seq,
            _ => plan,
        };
        (binding, event)
    })
}

pub(crate) fn task_tree_label(plan: u64, node: &NodePath, task: &TaskId) -> String {
    crate::workflows::sha256_hex(format!("{plan}/{node}/{task}").as_bytes())
}

enum ProofCheckout<'a> {
    Fresh,
    /// TaskStarted is durable but the initial base check can precede proof installation.
    Preparing(&'a yunta_workspace::git::HermeticGit, &'a str),
    Resuming,
}

/// Replace tracked predecessors atomically. Once a provider sees the proofs,
/// existing files must match the accepted spec.
fn materialize_proofs(
    tree: &Path,
    task: &PlanStep,
    spec: Option<&SpecDocument>,
    checkout: ProofCheckout<'_>,
) -> Result<Vec<PathBuf>, ProtocolError> {
    use std::io::Write;
    let Some(proofs) = spec.and_then(|s| s.tasks.get(&task.id)) else {
        return Ok(Vec::new());
    };
    let io_err =
        |err: std::io::Error| ProtocolError::new(ErrorCode::Internal, Some("io"), err.to_string());
    let mut protected = Vec::new();
    for file in &proofs.files {
        if !is_safe_tree_relative_path(&file.path) {
            return Err(ProtocolError::refused(
                "protected",
                "proof path must stay inside the task tree",
            ));
        }
        let target = crate::workflows::ensure_no_symlink_escape_relpath(tree, &file.path)?;
        if !matches!(checkout, ProofCheckout::Fresh) && target.try_exists().map_err(io_err)? {
            let current = crate::workflows::read_confined_text_file(tree, &file.path)?;
            if current == file.content {
                protected.push(target);
                continue;
            }
            if !matches!(checkout, ProofCheckout::Preparing(git, base)
                if git.show_file_at_rev(tree, base, &file.path).is_ok_and(|prior| prior == current))
            {
                return Err(ProtocolError::refused(
                    "protected",
                    format!("restore the accepted proof at {}", file.path),
                ));
            }
        }
        let parent = target
            .parent()
            .ok_or_else(|| ProtocolError::invalid("proof", "missing proof parent"))?;
        std::fs::create_dir_all(parent).map_err(io_err)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(io_err)?;
        tmp.write_all(file.content.as_bytes()).map_err(io_err)?;
        #[cfg(unix)]
        if target.try_exists().map_err(io_err)? {
            use std::os::unix::fs::PermissionsExt;
            let mode = target
                .symlink_metadata()
                .map_err(io_err)?
                .permissions()
                .mode();
            tmp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(mode & 0o777))
                .map_err(io_err)?;
        }
        tmp.persist(&target).map_err(|err| io_err(err.error))?;
        protected.push(target);
    }
    Ok(protected)
}

fn integration_interrupted(engine: &Engine, run: &RunId) -> Option<Result<bool, ProtocolError>> {
    use yunta_domain::event::RunStatus;
    if engine.is_shutting_down() {
        return Some(Ok(true));
    }
    match engine.fold_run_state(run) {
        Ok(state)
            if state.run_id.is_some()
                && matches!(state.status, RunStatus::Running | RunStatus::Waiting) =>
        {
            None
        }
        Ok(_) => Some(Ok(true)),
        Err(err) => Some(Err(err)),
    }
}

fn rollback_integration(
    engine: &Engine,
    tree: &Path,
    base: &str,
    integrated: &str,
    result: Result<bool, ProtocolError>,
) -> Result<bool, ProtocolError> {
    let ws = engine.workspace();
    if integrated != base
        && ws
            .git()
            .rev_parse(tree, "HEAD")
            .is_ok_and(|head| head == integrated)
    {
        ws.git()
            .run(tree, &["reset", "--keep", base])
            .map_err(|err| {
                ProtocolError::new(ErrorCode::Internal, Some("workspace"), err.to_string())
            })?;
    }
    result
}

fn restart_for_repair(
    engine: &Engine,
    session: &SessionInvocation,
    task: &PlanStep,
    commit: &str,
    base: &str,
    tree_binding_seq: Option<u64>,
) -> Result<(), ProtocolError> {
    if base != session.base_commit {
        engine.append_next_event(
            &session.run_id,
            Actor::engine(),
            EventBody::TaskStarted {
                isolated: true,
                binding_seq: tree_binding_seq,
                repair: Some(yunta_domain::event::TaskRepair {
                    previous_base: session.base_commit.clone(),
                    task_commit: commit.to_owned(),
                }),
                node: session.node.clone(),
                task: task.id.clone(),
                attempt: session.visit,
                base_commit: base.to_owned(),
            },
        )?;
        engine
            .workspace()
            .switch_task_base(&session.tree, commit, base)
            .map_err(|err| {
                ProtocolError::new(ErrorCode::Internal, Some("workspace"), err.to_string())
            })?;
    }
    Ok(())
}

fn cleanup_task_trees(
    engine: &Engine,
    prepared: &[(PlanStep, PathBuf)],
    remove: impl Fn(&PlanStep) -> bool,
) {
    for (task, tree) in prepared {
        if !remove(task) {
            continue;
        }
        // best-effort: clean up temporary isolated task worktree.
        let _ = engine.workspace().remove_tree(tree);
    }
}

/// How a parallel wave ends before every task integrates.
enum WaveEnd {
    /// The node's visit fails.
    Failed(Failure),
    /// A repair turn parked on a decision.
    Parked,
    /// The run stops.
    Stopped(RunStopReason),
    /// The run stopped or closed from outside, the daemon is stopping, or an engine error ended
    /// the wave: the result returns as it is.
    Aborted(Result<bool, ProtocolError>),
}

impl WaveEnd {
    /// Records the end on the run and returns whether the run waits.
    fn apply(
        self,
        engine: &Engine,
        run_id: &RunId,
        node: &NodePath,
        visit: u32,
    ) -> Result<bool, ProtocolError> {
        match self {
            WaveEnd::Failed(failure) => engine
                .append_next_event(
                    run_id,
                    Actor::engine(),
                    EventBody::NodeFailed {
                        node: node.clone(),
                        visit,
                        failure,
                        retry_at: None,
                    },
                )
                .map(|()| false),
            WaveEnd::Parked => Ok(true),
            WaveEnd::Stopped(reason) => emit_run_stopped(engine, run_id, reason).map(|()| true),
            WaveEnd::Aborted(result) => result,
        }
    }
}

/// Keeps the first login account change a session of a wave reported.
fn note_login_change(seen: &mut Option<LoginChange>, change: Option<LoginChange>) {
    if seen.is_none() {
        *seen = change;
    }
}

/// Tears the wave's live task session down, if one is open, keeping the first login change.
async fn tear_down_live(
    engine: &Engine,
    live: &mut Option<Box<OpenTaskSession>>,
    login_changed: &mut Option<LoginChange>,
) {
    if let Some(open) = live.take() {
        note_login_change(
            login_changed,
            open.teardown_without_event(engine)
                .await
                .into_login_change(),
        );
    }
}

/// Closes the wave's live task session, if one is open, keeping the first login change.
async fn close_live(
    engine: &Engine,
    live: &mut Option<Box<OpenTaskSession>>,
    login_changed: &mut Option<LoginChange>,
) {
    if let Some(open) = live.take() {
        // best-effort: a session that fails to close has no login change to report.
        note_login_change(
            login_changed,
            open.close(engine)
                .await
                .ok()
                .and_then(ProcessEnd::into_login_change),
        );
    }
}

/// Closes the wave's live task session as lost to `cause`, so the question of the failed step says
/// which model could not go on. Not [`close_live`], which says that its work is done.
async fn lose_live(
    engine: &Engine,
    live: &mut Option<Box<OpenTaskSession>>,
    login_changed: &mut Option<LoginChange>,
    cause: &DomainSessionFailureCause,
) {
    if let Some(open) = live.take() {
        let lost = open.close_lost(engine, cause.message(), Some(cause.clone()));
        // best-effort: a session that fails to close has no login change to report.
        let end = lost.await.ok();
        note_login_change(login_changed, end.and_then(ProcessEnd::into_login_change));
    }
}

enum TaskRunResult {
    Closed {
        commit: Option<String>,
        /// The task's session, still open for integration repair, only for a task on an
        /// isolated tree; a task on the run tree closes its session before it closes.
        live_session: Option<Box<OpenTaskSession>>,
    },
    Parked,
    Stopped(RunStopReason),
    Failed(Failure),
}

/// Recheck the original criterion numbers even when an earlier proof is waived.
pub(super) fn task_base_criteria<'a>(
    task: &'a PlanStep,
    waived: &'a BTreeSet<String>,
) -> impl Iterator<Item = (String, &'a TaskCriterion)> {
    task.criteria
        .iter()
        .enumerate()
        .filter_map(move |(index, criterion)| {
            let id = format!("task:{}:c{}", task.id, index + 1);
            (!waived.contains(&id)).then_some((id, criterion))
        })
}

#[allow(clippy::too_many_arguments)]
async fn run_single_plan_task(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    checked: &CheckedWorkflow,
    node: &NodePath,
    visit: u32,
    task: &PlanStep,
    plan: &PlanDocument,
    plan_digest: &yunta_domain::id::Digest,
    plan_origin: Option<u64>,
    plan_source: Option<&crate::exec_loop::prompt::PlanSource>,
    plan_session: Option<&yunta_domain::id::SessionId>,
    accepted_spec: Option<&SpecDocument>,
    spec_digest: Option<&yunta_domain::id::Digest>,
    spec_origin: Option<u64>,
    spec_source: Option<&crate::exec_loop::prompt::PlanSource>,
    spec_session: Option<&yunta_domain::id::SessionId>,
    tree: &Path,
    base_commit: &str,
    integration_head: &str,
    isolated_tree: bool,
    restored_tree: bool,
    tree_binding_seq: Option<u64>,
    runners: &[ResolvedRunner],
    launch_config: &Config,
    loads: LoadsPolicy,
    tasks_node: &yunta_domain::workflow::TasksNode,
    node_secrets: &[yunta_domain::id::SecretName],
    mcp_hosts: &[String],
    plan_events: &[Event],
    closed_tasks: &ClosedTasks,
) -> Result<TaskRunResult, ProtocolError> {
    engine.append_next_event(
        run_id,
        Actor::engine(),
        EventBody::TaskStarted {
            isolated: isolated_tree,
            binding_seq: tree_binding_seq,
            repair: None,
            node: node.clone(),
            task: task.id.clone(),
            attempt: visit,
            base_commit: base_commit.to_string(),
        },
    )?;

    // Task-start `base` re-check: when earlier tasks already advanced `base_commit` beyond the
    // run's original base, verify this task's non-guard criteria still fail on `base_commit`
    // (skipping any criteria already accepted as contested deviations).
    let (granted_scope, decision_resolutions) =
        collect_resolved_parked_context(engine, plan_events, node, Some(&task.id));
    let fresh_events = engine.events_for_run(run_id)?;
    // A sibling can integrate while this tree waits. Its checks apply at integration,
    // not against a detached base that predates the sibling's changes.
    let mut local_guards = closed_tasks.clone();
    if isolated_tree && base_commit != integration_head {
        let visible: BTreeSet<_> = plan_events
            .iter()
            .rev()
            .skip_while(|e| {
                !matches!(&e.body, EventBody::TaskClosed { commit: Some(sha), .. } if sha == base_commit)
            })
            .filter_map(|e| match &e.body {
                EventBody::TaskClosed { node: n, task, passed: true, .. } if n == node => Some(task),
                _ => None,
            })
            .collect();
        local_guards
            .siblings
            .retain(|task| visible.contains(&task.id));
    }
    // A prior assignment can already satisfy part of a revised contract
    // on the integrated head. Judge that baseline against its original base.
    let first_in_contract = plan_events
        .first()
        .map_or(state.last_seq.saturating_add(1), |event| event.seq.get());
    let prior_base = fresh_events
        .iter()
        .rev()
        .filter(|e| e.seq.get() < first_in_contract)
        .find_map(|e| match &e.body {
            EventBody::TaskClosed {
                node: n,
                task: id,
                passed: true,
                ..
            } if n == node && *id == task.id => Some(state.base_sha.as_str()),
            _ => None,
        });
    if !local_guards.is_empty() && tree.join(".git").exists() && !base_commit.is_empty() {
        let rt = engine.runtime_handle();
        let proof_waivers = criterion_evidence(&fresh_events, checked, node).waived_proofs;
        for (crit_id, crit) in task_base_criteria(task, &proof_waivers) {
            let cmd = match crit {
                TaskCriterion::Cmd { cmd, guard, .. } if !*guard => Some((cmd.clone(), None)),
                TaskCriterion::Run { run, guard, .. } if !*guard => state
                    .config
                    .commands
                    .get(run)
                    .map(|d| (d.cmd.clone(), Some(run.clone()))),
                _ => None,
            };
            if let Some((command, cmd_name)) = cmd {
                let evaluation = eval_criterion_command(
                    &rt,
                    run_id,
                    launch_config,
                    tree,
                    prior_base.unwrap_or(base_commit),
                    &command,
                    cmd_name.as_ref(),
                    CommandEvalTarget::Base,
                )
                .await;
                match evaluation {
                    Ok(outcome) if outcome.exit_code.is_none() => {
                        return Ok(TaskRunResult::Failed(Failure::Infra {
                            detail: format!("{crit_id} on base: {}", outcome.distilled),
                            retries: 0,
                        }));
                    }
                    Err(detail) => {
                        return Ok(TaskRunResult::Failed(Failure::Infra {
                            detail: format!("{crit_id} on base: {detail}"),
                            retries: 0,
                        }))
                    }
                    Ok(outcome) if outcome.passed => {
                        let reason = format!(
                            "criterion `{command}` already passed on task base commit `{base_commit}` after earlier tasks"
                        );
                        engine.append_next_event(
                            run_id,
                            Actor::engine(),
                            EventBody::CriterionContested {
                                decision: None,
                                node: node.clone(),
                                task: Some(task.id.clone()),
                                criterion: crit_id.clone(),
                                reason: reason.clone(),
                                plan_digest: Some(plan_digest.clone()),
                                plan_origin,
                                plan_session: plan_session.cloned(),
                                spec_digest: spec_digest.cloned(),
                                spec_origin,
                                spec_session: spec_session.cloned(),
                            },
                        )?;
                        return Ok(TaskRunResult::Failed(Failure::Contested {
                            criterion: crit_id,
                            reason,
                        }));
                    }
                    Ok(_) => {}
                }
            }
        }
    }

    let work = Work {
        step: node,
        task: Some(&task.id),
        role: None,
    };
    let cut = CutSession::find(plan_events, work, runners);
    let checkout = if !restored_tree && cut.is_none() {
        ProofCheckout::Fresh
    } else if cut.is_some()
        || plan_events.iter().any(|event| {
            matches!(
                &event.body, EventBody::SessionOpened { node: n, task: owner, .. }
                    if n == node && owner.as_ref().is_none_or(|id| id == &task.id)
            )
        })
    {
        ProofCheckout::Resuming
    } else {
        ProofCheckout::Preparing(engine.workspace().git(), base_commit)
    };
    let spec_protected_files = materialize_proofs(tree, task, accepted_spec, checkout)?;

    // A dependency can integrate after node entry. A resumed isolated tree
    // can also lag behind the current run head. Bind every read to this assignment.
    let mut assignment = state.clone();
    if assignment.head_commit != base_commit {
        assignment.head_commit = base_commit.to_owned();
        if tree.join(".git").exists() && !base_commit.is_empty() && !assignment.base_sha.is_empty()
        {
            assignment.changed_paths = engine
                .workspace()
                .git()
                .diff_name_only_strict(tree, &assignment.base_sha, base_commit)
                .map_err(|err| {
                    ProtocolError::new(ErrorCode::Internal, Some("workspace"), err.to_string())
                })?
                .into_iter()
                .collect();
        }
    }
    let state = &assignment;
    let prompt_body = match load_and_render_prompt(
        engine,
        run_id,
        state,
        checked,
        Some(node),
        tasks_node.prompt.as_ref(),
        Some(task),
    ) {
        Ok(body) => body,
        Err(detail) => {
            return Ok(TaskRunResult::Failed(Failure::Session {
                cause: DomainSessionFailureCause::RefusedFinal { detail },
            }));
        }
    };
    let node_timeout = super::budget::node_deadline(
        state,
        &super::budget::frame_node(node),
        checked
            .workflow
            .nodes
            .get(&node.leaf())
            .and_then(|n| n.common.timeout),
    );
    let bound_plan_source = plan_source.cloned().or_else(|| match &tasks_node.plan {
        TaskPlanSource::Ref(plan_ref) => {
            crate::exec_loop::prompt::PlanSource::from_plan_ref(node.parent().as_ref(), plan_ref)
        }
        TaskPlanSource::SelfPlan => None,
    });
    let bound_spec_source = spec_source.cloned().or_else(|| {
        tasks_node
            .spec
            .as_ref()
            .and_then(|(_, read_kind)| match read_kind {
                yunta_domain::workflow::ReadKind::Input { name, .. } => Some(
                    crate::exec_loop::prompt::PlanSource::CallInput(name.as_str().to_string()),
                ),
                yunta_domain::workflow::ReadKind::NodeOutput {
                    node: src_node,
                    output,
                    ..
                } => {
                    let full_node = match node.parent() {
                        Some(cp) => cp.join(src_node),
                        None => NodePath::from_node(src_node),
                    };
                    Some(crate::exec_loop::prompt::PlanSource::NodeOutput(
                        full_node,
                        output.clone(),
                    ))
                }
                _ => None,
            })
    });
    let carried_notes = collect_carried_notes(
        engine,
        run_id,
        &fresh_events,
        state,
        checked,
        node,
        Some(&task.id),
        Some((plan_digest, plan_origin, bound_plan_source.as_ref(), plan)),
        spec_digest
            .zip(accepted_spec)
            .map(|(sd, s)| (sd, spec_origin, bound_spec_source.as_ref(), s)),
    );
    let context_sections = resolve_context_reads(
        engine,
        run_id,
        state,
        &fresh_events,
        checked,
        tree,
        &tasks_node.context,
        Some(task),
    )
    .await;
    let skills = load_node_skills(engine, state, checked, &tasks_node.skills, Some(task));
    let scope_patterns = if state.effective_level == Some(0) {
        if state.config.workspace.test_paths.is_empty() {
            return Err(ProtocolError::refused(
                "adoption_level_0_test_paths_required",
                "Adoption Level 0 (repro_only) requires non-empty `workspace.test_paths`",
            ));
        }
        state.config.workspace.test_paths.clone()
    } else {
        task.scope.clone()
    };

    let node_ask = if checked.workflow.defaults.ask == Some(yunta_domain::config::AskPolicy::Always)
        || state.config.default_ask == yunta_domain::config::AskPolicy::Always
    {
        Some(yunta_domain::config::AskPolicy::Always)
    } else {
        checked.workflow.defaults.ask
    };
    let mut inv = SessionInvocation {
        run_id: run_id.clone(),
        state: assignment,
        launch_config: launch_config.clone(),
        checked: checked.clone(),
        node: node.clone(),
        visit,
        node_kind: SessionNodeKind::Tasks,
        permissions: PermissionsMode::Edit,
        scope_patterns,
        granted_scope,
        tree: tree.to_path_buf(),
        base_commit: base_commit.to_string(),
        prior_proof_base: prior_base.map(str::to_owned),
        runners: runners.to_vec(),
        prompt_body,
        context_sections,
        decision_resolutions,
        declared_outputs: BTreeMap::new(),
        plan_self: false,
        current_task: Some(task.clone()),
        accepted_plan: Some(plan.clone()),
        accepted_plan_digest: Some(plan_digest.clone()),
        accepted_plan_origin: plan_origin,
        accepted_plan_session: plan_session.cloned(),
        accepted_spec_digest: spec_digest.cloned(),
        accepted_spec_origin: spec_origin,
        accepted_spec_session: spec_session.cloned(),
        accepted_spec: accepted_spec.cloned(),
        recommended_gate_menus: BTreeMap::new(),
        node_criteria: Vec::new(),
        carried_notes,
        max_attempts: tasks_node.attempts.max(1),
        network: tasks_node.network.clone(),
        secrets: node_secrets.to_vec(),
        mcp_hosts: mcp_hosts.to_vec(),
        skills,
        loads,
        max_weighted_tokens: tasks_node.max_weighted_tokens,
        spec_protected_files,
        closed_task_guards: local_guards,
        approved_judge_paths: session_approved_judge_paths(&fresh_events, Some(task), false),
        run_approved_judge_paths: collect_approved_judge_paths(&fresh_events),
        keep_open_for_integration: isolated_tree,
        recovered_feedback: None,
        repairing_integration: isolated_tree
            && plan_events.iter().any(|e| {
                matches!(
                    &e.body, EventBody::TaskStarted { node: owner, task: id, repair: Some(_), .. }
                        if owner == node && id == &task.id
                )
            }),
        cut,
        knowledge_rag: tasks_node.knowledge_rag.clone(),
        run_starter_actor_kind: super::session::run_starter_actor_kind(&fresh_events),
        node_timeout,
        node_ask,
        node_attributes: BTreeMap::new(),
        allows_protected_proposal: Vec::new(),
    };
    let outcome = match Box::pin(super::session::check_recovered_task(
        engine,
        &mut inv,
        plan_events,
    ))
    .await?
    {
        Some(outcome) => outcome,
        None => Box::pin(run_confined_session(engine, inv)).await?,
    };

    match outcome {
        VisitOutcome::Finished {
            commit_sha,
            live_session,
            ..
        } => {
            let final_sha = commit_sha.unwrap_or_else(|| base_commit.to_string());
            if !isolated_tree {
                engine.append_next_event(
                    run_id,
                    Actor::engine(),
                    EventBody::TaskClosed {
                        node: node.clone(),
                        task: task.id.clone(),
                        passed: true,
                        commit: Some(final_sha.clone()),
                        plan_digest: Some(plan_digest.clone()),
                        plan_origin,
                        spec_digest: spec_digest.cloned(),
                        spec_origin,
                    },
                )?;
                return Ok(TaskRunResult::Closed {
                    commit: Some(final_sha),
                    live_session: None,
                });
            }
            // A no-op on an older detached base contributes nothing to the newer head.
            let commit = (final_sha != base_commit).then_some(final_sha);
            Ok(TaskRunResult::Closed {
                commit,
                live_session,
            })
        }
        VisitOutcome::Parked => Ok(TaskRunResult::Parked),
        VisitOutcome::Stopped(r) => Ok(TaskRunResult::Stopped(r)),
        VisitOutcome::Failed(f) => Ok(TaskRunResult::Failed(f)),
    }
}

/// What checking the integrated tasks on the run tree found.
enum IntegrationJudgment {
    /// Every check ran; each entry names an obligation the integration broke.
    Checked(Vec<String>),
    /// The judgment could not reach a verdict: a check was inconclusive, or a check's launch
    /// was refused. The node's visit fails with it.
    Blocked(Failure),
}

/// One published plan and the proof document that applies to it. A task
/// closure belongs to both sources, even when only the proof visit changes.
struct TaskContract<'a> {
    /// A self-planner closes its tasks before publishing. Later drafts and
    /// their decisions belong to a different visit, even for identical bytes.
    history: &'a [Event],
    plan: PlanDocument,
    spec: Option<SpecDocument>,
    source: BoundDocument,
    proof: Option<BoundDocument>,
    sequence: u64,
}

impl super::judge::ActivePlansSummary {
    fn recognizes(
        &self,
        source: &BoundDocument,
        proof: Option<&BoundDocument>,
        task: &TaskId,
    ) -> bool {
        let matches =
            |doc: &BoundDocument, digest: &yunta_domain::id::Digest, lineage: super::DocLineage| {
                if digest != &doc.digest || lineage == super::DocLineage::Ambiguous {
                    return false;
                }
                if let (Some(expected), Some(actual)) = (doc.origin, lineage.origin_seq()) {
                    return expected == actual;
                }
                let origins = match doc.kind {
                    DocumentKind::Tasks => &self.plan_origins,
                    DocumentKind::Spec => &self.proof_origins,
                    _ => return false,
                };
                origins.get(digest) == Some(&1)
            };
        self.evidence_errors.is_empty()
            && self.plans.iter().any(|plan| {
                if !matches(source, &plan.plan_digest, plan.plan_lineage) {
                    return false;
                }
                plan.closed_task_bindings
                    .get(task.as_str())
                    .is_some_and(|bindings| {
                        bindings
                            .iter()
                            .any(|super::judge::ClosedTaskSpecBinding::Exact(spec)| {
                                match (spec, proof) {
                                    (None, None) => true,
                                    (Some((digest, origin)), Some(doc)) => {
                                        self.spec_docs.contains_key(digest)
                                            && matches(doc, digest, *origin)
                                    }
                                    _ => false,
                                }
                            })
                    })
            })
    }
}

impl TaskContract<'_> {
    fn closed(&self, engine: &Engine, path: &NodePath) -> BTreeSet<TaskId> {
        let mut historical = None;
        self.history
            .iter()
            .filter(|e| e.seq.get() > self.sequence)
            .filter_map(|ev| {
                let EventBody::TaskClosed {
                    node,
                    task,
                    passed: true,
                    plan_digest,
                    plan_origin,
                    spec_digest,
                    spec_origin,
                    ..
                } = &ev.body
                else {
                    return None;
                };
                if node != path {
                    return None;
                }
                // Older closures can omit a forwarded origin. Keep a closure
                // only if replay identifies a unique source and proof binding.
                if (plan_digest.is_some() && plan_origin.is_none())
                    || (spec_digest.is_some() && spec_origin.is_none())
                {
                    let bindings = historical.get_or_insert_with(|| {
                        super::judge::collect_active_plans_and_closed_tasks(engine, self.history)
                    });
                    if !bindings.recognizes(&self.source, self.proof.as_ref(), task) {
                        return None;
                    }
                }
                let matches = |doc: &BoundDocument,
                               digest: &yunta_domain::id::Digest,
                               origin: Option<u64>| {
                    digest == &doc.digest && origin.zip(doc.origin).is_none_or(|(a, b)| a == b)
                };
                if plan_digest
                    .as_ref()
                    .is_some_and(|d| !matches(&self.source, d, *plan_origin))
                {
                    return None;
                }
                match (&self.proof, spec_digest) {
                    (Some(doc), Some(d)) if matches(doc, d, *spec_origin) => {}
                    (None, None) => {}
                    (Some(_), None) if plan_digest.is_none() => {}
                    _ => return None,
                }
                Some(task.clone())
            })
            .collect()
    }
}

/// Only a replacement from the bound source can invalidate a task's evidence.
pub(super) fn uses_document(
    definition: &yunta_domain::workflow::Node,
    owner: &NodePath,
    producer: &NodePath,
    output: &OutputName,
    kind: DocumentKind,
) -> bool {
    use yunta_domain::workflow::ReadKind;
    let NodeKind::Tasks(tasks) = &definition.kind else {
        return false;
    };
    if producer.parent() != owner.parent() {
        return false;
    }
    let local = producer.leaf();
    match kind {
        DocumentKind::Tasks => match &tasks.plan {
            TaskPlanSource::SelfPlan => owner == producer,
            TaskPlanSource::Ref(source) => {
                source.trim().trim_end_matches('?') == format!("nodes.{local}.{output}")
            }
        },
        // A self-planned task executes without a spec. Its ordering
        // dependencies supply neither proofs nor replacements for them.
        DocumentKind::Spec if matches!(tasks.plan, TaskPlanSource::Ref(_)) => match &tasks.spec {
            Some((
                _,
                ReadKind::NodeOutput {
                    node, output: name, ..
                },
            )) => node == &local && name == output,
            None => definition.common.after.iter().any(|(_, id)| id == &local),
            _ => false,
        },
        _ => false,
    }
}

/// Select the plan read by a proof producer at the start of its visit.
/// Without a declared read only a single available plan is unambiguous.
pub(super) fn proof_plan(
    state: &RunState,
    checked: &CheckedWorkflow,
    author: &NodePath,
) -> Result<Option<String>, String> {
    use yunta_domain::expr::{eval_expr, ExprValue};
    use yunta_domain::workflow::{InputType, ReadKind};
    let reads = match checked.workflow.nodes.get(&author.leaf()).map(|n| &n.kind) {
        Some(NodeKind::Agent(a)) => &a.context,
        Some(NodeKind::Command(c)) => &c.context,
        _ => return Ok(None),
    };
    let is_plan = |kind: &OutputType| matches!(kind, OutputType::Document(DocumentKind::Tasks));
    let mut declared = false;
    let mut choices = BTreeSet::new();
    let env = yunta_domain::scheduler::value_env_from_state(state, checked);
    let available = |key: &str| !matches!(env.values.get(key), Some(ExprValue::Absent));
    let mut candidates = BTreeMap::new();
    for id in checked.workflow.nodes.keys() {
        for (key, kind) in checked.declared_outputs_for(id) {
            if is_plan(&kind) {
                let name = format!("nodes.{id}.{key}");
                let present = available(&name)
                    && state
                        .nodes
                        .get(&NodePath::from_node(id))
                        .is_some_and(|n| n.outputs.contains_key(&key));
                candidates.insert(name, present);
            }
        }
    }
    for (name, input) in &checked.workflow.inputs {
        if input.kind == InputType::Document(DocumentKind::Tasks) {
            candidates.insert(
                format!("inputs.{name}"),
                state.inputs.contains_key(name.as_str()),
            );
        }
    }
    for read in reads {
        let key = match &read.kind {
            ReadKind::NodeOutput { node, output, .. } => format!("nodes.{node}.{output}"),
            ReadKind::Input { name, .. } => format!("inputs.{name}"),
            _ => continue,
        };
        let Some(present) = candidates.get(&key) else {
            continue;
        };
        declared = true;
        if *present
            && read.when.as_ref().is_none_or(|condition| {
                matches!(eval_expr(condition, &env), Ok(Some(ExprValue::Bool(true))))
            })
        {
            choices.insert(key);
        }
    }
    if !declared {
        choices.extend(
            candidates
                .into_iter()
                .filter_map(|(key, present)| present.then_some(key)),
        );
    }
    if choices.len() > 1 {
        return Err(format!(
            "Multiple plans can supply the proof at {author}. Select one plan in context."
        ));
    }
    if declared && choices.is_empty() {
        return Err(format!("Missing plan for the proof at {author}"));
    }
    Ok(choices.pop_first())
}

fn task_contract<'a>(
    engine: &Engine,
    state: &RunState,
    events: &'a [Event],
    checked: &CheckedWorkflow,
    path: &NodePath,
) -> Result<TaskContract<'a>, String> {
    use yunta_domain::workflow::ReadKind;
    let wf_node = checked
        .workflow
        .nodes
        .get(&path.leaf())
        .ok_or_else(|| format!("Missing workflow node {path}"))?;
    let NodeKind::Tasks(tasks) = &wf_node.kind else {
        return Err(format!("Missing task contract for {path}"));
    };
    let scope = path.parent();
    let docs = frame_documents(events, scope.as_ref());
    let source = docs
        .iter()
        .rev()
        .find(|d| {
            d.kind == DocumentKind::Tasks
                && match &tasks.plan {
                    TaskPlanSource::Ref(name) => {
                        PlanSource::from_plan_ref(scope.as_ref(), name).as_ref() == Some(&d.source)
                    }
                    TaskPlanSource::SelfPlan => {
                        matches!(&d.source,PlanSource::NodeOutput(n,_) if n==path)
                    }
                }
        })
        .cloned()
        .ok_or_else(|| format!("Missing published plan for {path}"))?;
    let plan: PlanDocument = source.load(engine)?;
    let level = state
        .effective_level
        .map(yunta_domain::ingestion::AdoptionLevel::from_u8);
    if let Some(level) = level {
        crate::tools::validate::validate_adoption_level_0_tasks(level, &plan, &state.config)
            .map_err(|r| r.why)?;
        yunta_domain::ingestion::validate_adoption_level_2_tasks(
            level,
            &plan,
            state.merge_repair_item_id.is_some(),
        )
        .map_err(|errs| errs.join(". "))?;
    }
    let mut sequence = source.seq;
    if matches!(tasks.plan, TaskPlanSource::SelfPlan) {
        let published = super::published_documents(events);
        let history = published
            .get(&sequence)
            .and_then(|idx| events.get(..=*idx))
            .ok_or_else(|| format!("Missing publication for {path}"))?;
        return Ok(TaskContract {
            history,
            plan,
            spec: None,
            source,
            proof: None,
            sequence,
        });
    }
    // Freeze optional reads at the first visit. Work on the candidate can
    // change a predicate without replacing a single document.
    let entry = events.iter().position(|e| {
        e.seq.get() > sequence && matches!(&e.body, EventBody::NodeStarted{node,..} if node==path)
    });
    let at_entry = entry
        .and_then(|i| events.get(..i))
        .map(|prefix| super::state_at(prefix, scope.as_ref()))
        .transpose()?;
    let env =
        yunta_domain::scheduler::value_env_from_state(at_entry.as_ref().unwrap_or(state), checked);
    let available = |node: &yunta_domain::id::NodeId, output: &OutputName| {
        !matches!(
            env.values.get(&format!("nodes.{node}.{output}")),
            Some(yunta_domain::expr::ExprValue::Absent)
        )
    };
    let proof;
    let spec = match &tasks.spec {
        Some((_, ReadKind::Input { name, optional })) => {
            let decl = checked
                .workflow
                .inputs
                .get(name)
                .ok_or_else(|| format!("Missing proof input declaration for {name}"))?;
            let value = state.inputs.get(name.as_str()).or(decl.default.as_ref());
            proof = docs
                .iter()
                .find(|d| {
                    d.kind == DocumentKind::Spec
                        && matches!(&d.source, PlanSource::CallInput(key) if key==name.as_str())
                })
                .cloned();
            match (&proof, value) {
                (Some(d), _) => Some(d.load(engine)?),
                (None, None) if *optional && !decl.required => None,
                (None, None) => return Err(format!("Missing proof input {name} for {path}")),
                (None, Some(_)) if scope.is_some() => {
                    return Err(format!("Unaccepted proof input {name} for {path}"))
                }
                (None, Some(raw)) => Some(
                    serde_json::from_str(raw)
                        .map_err(|_| format!("Invalid proof input {name} for {path}"))?,
                ),
            }
        }
        Some((_, ReadKind::NodeOutput { .. })) | None => {
            let required = match &tasks.spec {
                Some((
                    _,
                    ReadKind::NodeOutput {
                        node,
                        output,
                        optional,
                    },
                )) => {
                    let producer = scope
                        .as_ref()
                        .map_or_else(|| NodePath::from_node(node), |p| p.join(node));
                    if let Some(event) = events.iter().rev().find(
                        |e| matches!(&e.body,EventBody::CallEntered{node,..} if node==&producer),
                    ) {
                        sequence = sequence.max(event.seq.get());
                    }
                    !*optional || available(node, output)
                }
                _ => false,
            };
            proof = docs
                .iter()
                .rev()
                .find(|d| {
                    let PlanSource::NodeOutput(n, out) = &d.source else {
                        return false;
                    };
                    d.kind == DocumentKind::Spec
                        && uses_document(wf_node, path, n, out, DocumentKind::Spec)
                        && (required
                            || available(&n.leaf(), out)
                            || at_entry.as_ref().is_some_and(|a| d.seq > a.last_seq))
                })
                .cloned();
            if required && proof.is_none() {
                return Err(format!("Missing proof document for {path}"));
            }
            proof.as_ref().map(|d| d.load(engine)).transpose()?
        }
        _ => return Err(format!("Unsupported proof source for {path}")),
    };
    let spec = spec
        .map(|doc| {
            let spec = crate::tools::validate::validate_spec_for_run(
                doc,
                &plan,
                &state.config,
                &collect_approved_judge_paths(events),
            )
            .map_err(|e| format!("Invalid proof document for {path}: {}", e.why))?;
            if let Some(level) = level {
                crate::tools::validate::validate_adoption_level_0_spec(level, &spec, &state.config)
                    .map_err(|r| r.why)?;
            }
            Ok::<_, String>(spec)
        })
        .transpose()?;
    sequence = sequence.max(proof.as_ref().map_or(0, |p| p.seq));
    Ok(TaskContract {
        history: events,
        plan,
        spec,
        source,
        proof,
        sequence,
    })
}

/// An editor guards completed work. Delivery also requires every assignment
/// of each applied plan to close against its current proof document.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Checkpoint<'a> {
    Edit,
    /// A referenced task plan tracks its own siblings at their actual integration base.
    Other(&'a NodePath),
    /// A child gate or invariant checks the child's proposals. Publication
    /// anywhere in the call stack requires all enclosing proposals too.
    Call(&'a NodePath),
    Delivery,
}

/// A completed child retains local gate answers and inputs after returning.
/// Recheck the recorded workflow, never a namesake from the caller.
struct Frame<'a> {
    state: std::borrow::Cow<'a, RunState>,
    checked: std::borrow::Cow<'a, CheckedWorkflow>,
    entered: u64,
    /// Membership controls gate proposals. A task already integrated into the
    /// tree keeps its checks even if later edits change the entry condition.
    on_walk: bool,
    docs: Vec<BoundDocument>,
}

type Frames<'a> = BTreeMap<Option<NodePath>, Frame<'a>>;
/// An approved proposal can be implemented without a task session.
/// Only an executed contract has closing evidence.
type Applied<'a> = (NodePath, TaskContract<'a>, Option<super::CriterionEvidence>);

fn contract_frames<'a>(
    engine: &Engine,
    state: &'a RunState,
    events: &[Event],
    checked: &'a CheckedWorkflow,
) -> Result<Frames<'a>, String> {
    use std::borrow::Cow;
    let mut frames = Frames::new();
    let docs = frame_documents(events, None);
    if !events
        .iter()
        .any(|e| matches!(e.body, EventBody::CallEntered { .. }))
    {
        frames.insert(
            None,
            Frame {
                state: Cow::Borrowed(state),
                checked: Cow::Borrowed(checked),
                entered: 0,
                on_walk: true,
                docs,
            },
        );
        return Ok(frames);
    }
    let (root, calls) = crate::engine::recorded_calls(events);
    let id = root
        .run_id
        .as_ref()
        .ok_or("Missing run for task verification")?;
    let root_checked = if root.workflow_digest == state.workflow_digest {
        Cow::Borrowed(checked)
    } else {
        Cow::Owned(
            engine
                .checked_workflow_for_run(id)
                .ok_or("Cannot load enclosing workflow for task verification")?,
        )
    };
    let mut excluded = BTreeSet::<NodePath>::new();
    for (path, rec) in &calls {
        let parent = path.parent();
        let local = path.leaf();
        let (s, wf, enclosing_on_walk) = if let Some(p) = &parent {
            if excluded.contains(p) {
                excluded.insert(path.clone());
                continue;
            }
            let frame = frames
                .get(&parent)
                .ok_or_else(|| format!("Missing enclosing call {p}"))?;
            (frame.state.as_ref(), frame.checked.as_ref(), frame.on_walk)
        } else {
            (&root, root_checked.as_ref(), true)
        };
        if !wf.workflow.nodes.contains_key(&local) {
            return Err(format!("Unknown call {path}"));
        }
        // Entry conditions can change as the child edits. A live invocation
        // owns its checks until it returns, just as it owns scheduler control.
        let live = root.active_calls.contains_key(path);
        if !live && !rec.completed {
            excluded.insert(path.clone());
            continue;
        }
        let frame = rec
            .frame
            .as_ref()
            .ok_or_else(|| format!("Missing call frame for {path}"))?;
        let entered = events.partition_point(|event| event.seq.get() < frame.entered_seq);
        let on_walk = live
            || (enclosing_on_walk && retains_checks(s, wf, &local, events.split_at(entered).0));
        let mut ancestors = Vec::new();
        let mut cursor = parent;
        while let Some(prefix) = cursor {
            if let Some(owner) = calls.get(&prefix).and_then(|r| r.frame.as_ref()) {
                ancestors.push(owner.workflow.clone());
            }
            cursor = prefix.parent();
        }
        ancestors.reverse();
        let child = engine
            .checked_workflow_for_recorded_call(id, events, &root, path, frame, &ancestors)
            .ok_or_else(|| format!("Cannot load recorded workflow at {path}"))?;
        frames.insert(
            Some(path.clone()),
            Frame {
                state: Cow::Owned(yunta_domain::scheduler::project_call_state(
                    &root, path, frame,
                )),
                checked: Cow::Owned(child),
                entered: frame.entered_seq,
                on_walk,
                docs: frame_documents(events, Some(path)),
            },
        );
    }
    frames.insert(
        None,
        Frame {
            state: Cow::Owned(root),
            checked: root_checked,
            entered: 0,
            on_walk: true,
            docs,
        },
    );
    Ok(frames)
}

/// Completed calls supply invariants at publication. The caller separately
/// checks the active call stack. Each retained path has a single invocation.
pub(crate) fn completed_invariants(
    engine: &Engine,
    root: &RunState,
    events: &[Event],
    checked: &CheckedWorkflow,
) -> Result<Vec<(String, yunta_domain::workflow::Workflow)>, String> {
    Ok(contract_frames(engine, root, events, checked)?
        .into_iter()
        .filter_map(|(path, frame)| {
            let path = path?;
            if !frame.on_walk
                || root.active_calls.contains_key(&path)
                || !frame
                    .checked
                    .workflow
                    .nodes
                    .values()
                    .any(|n| n.is_invariant())
            {
                return None;
            }
            Some((path.to_string(), frame.checked.into_owned().workflow))
        })
        .collect())
}

/// The author or exporting call selects its inputs and path conditions at
/// entry. A later approval selects publications, not a new author invocation.
fn producer_entry<'a>(events: &'a [Event], producer: &NodePath, seq: u64) -> &'a [Event] {
    let index = events.partition_point(|event| event.seq.get() < seq);
    let (prefix, _) = events.split_at(index);
    let start = prefix
        .iter()
        .rposition(|event| {
            matches!(
                &event.body,
                EventBody::NodeStarted { node, .. } | EventBody::CallEntered { node, .. }
                if node == producer
            )
        })
        .unwrap_or(index);
    prefix.split_at(start).0
}

fn current(frame: &Frame<'_>, doc: &BoundDocument, history: &[Event]) -> bool {
    if !frame
        .docs
        .iter()
        .any(|d| d.source == doc.source && d.seq == doc.seq)
    {
        return false;
    }
    let PlanSource::NodeOutput(node, _) = &doc.source else {
        return true;
    };
    let entry = producer_entry(history, node, doc.seq);
    retains_checks(&frame.state, &frame.checked, &node.leaf(), entry)
}

/// Resolve the plan in the proof writer's original invocation, before any
/// forwarding or re-export. A later publication cannot inherit its proof.
fn proof_source(
    proof: &BoundDocument,
    events: &[Event],
    frames: &Frames<'_>,
) -> Result<Option<BoundDocument>, String> {
    let seq = proof.origin.unwrap_or(proof.seq);
    let index = events.partition_point(|e| e.seq.get() < seq);
    let Some(EventBody::DocumentAccepted { node: author, .. }) = events.get(index).map(|e| &e.body)
    else {
        return Err(format!("Missing proof publication at {seq}"));
    };
    let scope = author.parent();
    let Some(frame) = frames.get(&scope).filter(|f| f.on_walk && f.entered <= seq) else {
        return Ok(None);
    };
    let history = producer_entry(events, author, seq);
    let entry = super::state_at(history, scope.as_ref())?;
    let source = proof_plan(&entry, &frame.checked, author)?
        .and_then(|r| PlanSource::from_plan_ref(scope.as_ref(), &r))
        .ok_or_else(|| format!("Missing source plan for the proof at {author}"))?;
    let plan = frame_documents(history, scope.as_ref())
        .into_iter()
        .find(|d| d.source == source && d.kind == DocumentKind::Tasks)
        .ok_or_else(|| format!("Missing published plan for the proof at {author}"))?;
    Ok(current(frame, &plan, history).then_some(plan))
}

/// Bind every visible plan and proof to its publication at decision open.
/// Task execution already supplies checks for the same origin, including
/// exports and forwarded inputs.
fn include_approved_plans<'a>(
    engine: &Engine,
    events: &'a [Event],
    frames: &Frames<'_>,
    scope: Option<&NodePath>,
    contracts: &mut Vec<Applied<'a>>,
) -> Result<(), String> {
    use yunta_domain::event::DecisionKind;
    use yunta_domain::workflow::ReadKind;
    let mut pending = BTreeMap::new();
    let mut approvals = BTreeMap::new();
    for (index, event) in events.iter().enumerate() {
        match &event.body {
            EventBody::DecisionOpened {
                decision,
                node,
                menu,
                decision_kind,
                ..
            } if matches!(decision_kind, DecisionKind::Gate | DecisionKind::Reopen) => {
                pending.insert(decision, (node, menu, decision_kind, index));
            }
            EventBody::DecisionResolved {
                decision, option, ..
            } => {
                let Some((node, menu, kind, opened)) = pending.remove(decision) else {
                    continue;
                };
                if *kind == DecisionKind::Reopen && option.as_str() == "keep" {
                    continue;
                }
                if menu
                    .iter()
                    .any(|item| item.id == *option && item.to.is_some())
                {
                    approvals.remove(node);
                    continue;
                }
                approvals.insert(node, opened);
            }
            _ => {}
        }
    }
    let mut plans: BTreeSet<_> = contracts
        .iter()
        .map(|(_, c, _)| c.source.identity())
        .collect();
    let mut proofs: BTreeSet<_> = contracts
        .iter()
        .filter_map(|(_, c, _)| c.proof.as_ref().map(BoundDocument::identity))
        .collect();
    let mut additions = Vec::new();
    for (gate, opened) in approvals {
        if scope.is_some_and(|prefix| gate.strip_prefix(prefix).is_none()) {
            continue;
        }
        let scope = gate.parent();
        let Some(frame) = frames.get(&scope).filter(|f| f.on_walk) else {
            continue;
        };
        if events
            .get(opened)
            .is_none_or(|e| e.seq.get() <= frame.entered)
        {
            continue;
        }
        let Some(def) = frame.checked.workflow.nodes.get(&gate.leaf()) else {
            continue;
        };
        let NodeKind::Gate(g) = &def.kind else {
            continue;
        };
        let history = events.get(..opened).unwrap_or_default();
        if !retains_checks(&frame.state, &frame.checked, &gate.leaf(), history) {
            continue;
        }
        let Some(selection) = super::gate_outputs(
            engine.blobs().as_ref(),
            &frame.checked.workflow,
            gate,
            history,
            Some(&frame.checked),
        )?
        else {
            continue;
        };
        let docs = frame_documents(history, scope.as_ref());
        for (slot, read) in g
            .shows
            .iter()
            .enumerate()
            .filter(|(i, _)| selection.includes(*i))
        {
            let source = match &read.kind {
                ReadKind::NodeOutput { node, output, .. } => PlanSource::NodeOutput(
                    scope
                        .as_ref()
                        .map_or_else(|| NodePath::from_node(node), |p| p.join(node)),
                    output.clone(),
                ),
                ReadKind::Input { name, .. } => PlanSource::CallInput(name.to_string()),
                _ => continue,
            };
            let Some(doc) = docs.iter().find(|d| d.source == source) else {
                continue;
            };
            if !current(frame, doc, history) {
                continue;
            }
            let (source, proof) = match doc.kind {
                DocumentKind::Tasks => (doc.clone(), None),
                DocumentKind::Spec if proofs.insert(doc.identity()) => {
                    let Some(source) = proof_source(doc, history, frames)? else {
                        continue;
                    };
                    (source, Some(doc.clone()))
                }
                _ => continue,
            };
            let include = proof.is_none() && plans.insert(source.identity());
            if !include && proof.is_none() {
                continue;
            }
            let mut plan: PlanDocument = source.load(engine)?;
            let spec = proof
                .as_ref()
                .map(|d| {
                    let doc: SpecDocument = d.load(engine)?;
                    crate::tools::validate::validate_spec_for_run(
                        doc,
                        &plan,
                        &frame.state.config,
                        &collect_approved_judge_paths(history),
                    )
                    .map_err(|e| {
                        format!(
                            "Invalid proof document for {gate} at position {}: {}",
                            slot + 1,
                            e.why
                        )
                    })
                })
                .transpose()?;
            if !include {
                for task in &mut plan.steps {
                    task.criteria.clear();
                }
            }
            let sequence = source.seq.max(proof.as_ref().map_or(0, |p| p.seq));
            additions.push((
                gate.clone(),
                TaskContract {
                    history,
                    plan,
                    spec,
                    source,
                    proof,
                    sequence,
                },
                None,
            ));
        }
    }
    contracts.extend(additions);
    Ok(())
}

fn applied_contracts<'a>(
    engine: &Engine,
    state: &RunState,
    events: &'a [Event],
    checked: &CheckedWorkflow,
    point: Checkpoint<'_>,
) -> Result<Vec<Applied<'a>>, String> {
    let frames = contract_frames(engine, state, events, checked)?;
    let published = super::published_documents(events);
    let mut owners = BTreeMap::new();
    for event in events {
        if let EventBody::TaskClosed {
            node, passed: true, ..
        } = &event.body
        {
            owners.insert(node, event.seq);
        }
    }
    let mut contracts = Vec::new();
    for (path, last_close) in owners {
        if point == Checkpoint::Other(path) {
            continue;
        }
        let Some(frame) = frames
            .get(&path.parent())
            .filter(|f| f.entered < last_close.get())
        else {
            continue;
        };
        let state = frame.state.as_ref();
        let checked = frame.checked.as_ref();
        let require_complete = point == Checkpoint::Delivery
            || matches!(point, Checkpoint::Call(prefix) if path.strip_prefix(prefix).is_some());
        if !require_complete {
            // A later plan can require a new proof author after this gate.
            // Establish that the applied version has a closure before
            // loading either document and validating the pair.
            let definition = checked
                .workflow
                .nodes
                .get(&path.leaf())
                .ok_or_else(|| format!("Missing workflow node {path}"))?;
            if events
                .iter()
                .rev()
                .take_while(|e| e.seq > last_close)
                .any(|e| {
                    matches!(&e.body, EventBody::DocumentAccepted{node,output,doc_kind,..}
                    if published.contains_key(&e.seq.get()) &&
                       uses_document(definition,path,node,output,*doc_kind))
                })
            {
                continue;
            }
        }
        let mut contract = task_contract(engine, state, events, checked, path)?;
        let closed = contract.closed(engine, path);
        if !require_complete {
            contract.plan.steps.retain(|task| closed.contains(&task.id));
        } else if let Some(task) = contract
            .plan
            .steps
            .iter()
            .find(|task| !closed.contains(&task.id))
        {
            return Err(format!(
                "Task {} needs judgment against the current plan and proofs",
                task.id
            ));
        }
        let evidence = criterion_evidence(contract.history, checked, path);
        contracts.push((path.clone(), contract, Some(evidence)));
    }
    if point == Checkpoint::Delivery {
        for event in events
            .iter()
            .filter(|e| published.contains_key(&e.seq.get()))
        {
            if let EventBody::DocumentAccepted {
                digest,
                doc_kind: DocumentKind::Tasks | DocumentKind::Spec,
                ..
            } = &event.body
            {
                let bytes = engine
                    .blobs()
                    .get(digest)
                    .map_err(|_| format!("Missing task document {digest}"))?;
                if yunta_domain::id::Digest::of_bytes(&bytes) != *digest {
                    return Err(format!("Corrupt task document {digest}"));
                }
            }
        }
    }
    match point {
        Checkpoint::Call(scope) => {
            include_approved_plans(engine, events, &frames, Some(scope), &mut contracts)?
        }
        Checkpoint::Delivery => {
            include_approved_plans(engine, events, &frames, None, &mut contracts)?
        }
        Checkpoint::Edit | Checkpoint::Other(_) => {}
    }
    Ok(contracts)
}

/// Checks have a flat name space. Qualify collisions only after matching
/// each local check to its own proof and authorization.
#[derive(Clone, Default)]
pub(crate) struct TaskChecks {
    pub(crate) proofs: ProofFiles,
    pub(crate) pending_proofs: Vec<(CheckSpec, Vec<String>)>,
    pub(crate) specs: Vec<CheckSpec>,
    pub(crate) gone: Vec<(String, String, String, String)>,
    pub(crate) waived: BTreeSet<String>,
    pub(crate) red_on_base: BTreeSet<String>,
}

pub(crate) fn delivery_tasks(
    engine: &Engine,
    state: &RunState,
    events: &[Event],
    checked: &CheckedWorkflow,
    config: &yunta_domain::config::Config,
) -> Result<TaskChecks, String> {
    applied_checks(
        engine,
        state,
        events,
        checked,
        &config.run,
        Checkpoint::Delivery,
    )
}

pub(super) fn applied_checks(
    engine: &Engine,
    state: &RunState,
    events: &[Event],
    checked: &CheckedWorkflow,
    config: &RunConfig,
    point: Checkpoint<'_>,
) -> Result<TaskChecks, String> {
    let contracts = applied_contracts(engine, state, events, checked, point)?;
    let mut seen = BTreeSet::new();
    let mut shared = BTreeSet::new();
    for (_, contract, _) in &contracts {
        for task in &contract.plan.steps {
            if !seen.insert(&task.id) {
                shared.insert(&task.id);
            }
        }
    }
    let mut checks = TaskChecks::default();
    let mut repeated = BTreeSet::new();
    let mut local = BTreeSet::new();
    for (owner, contract, _) in &contracts {
        for task in &contract.plan.steps {
            if !local.insert((owner, &task.id)) {
                repeated.insert((owner, &task.id));
            }
        }
    }
    let no_evidence = super::CriterionEvidence::default();
    for (index_in_run, (owner, contract, closing)) in contracts.iter().enumerate() {
        let evidence = closing.as_ref().unwrap_or(&no_evidence);
        for task in &contract.plan.steps {
            if let Some(spec) = contract
                .spec
                .as_ref()
                .and_then(|doc| doc.tasks.get(&task.id))
            {
                checks.proofs.include(spec)?;
            }
            for (index, criterion) in task.criteria.iter().enumerate() {
                if let TaskCriterion::Run { run, guard, .. } = criterion {
                    let id = format!("task:{}:c{}", task.id, index + 1);
                    if !config.commands.contains_key(run)
                        && (*guard || !evidence.waived.contains(&id))
                    {
                        return Err(format!(
                            "task criterion `{id}` on `{owner}` references missing command `{run}`"
                        ));
                    }
                }
            }
            let mut bind = |id: String, guard: bool| {
                let name = if repeated.contains(&(owner, &task.id)) {
                    format!("{owner}/{index_in_run}/{id}")
                } else if shared.contains(&task.id) || matches!(point, Checkpoint::Other(_)) {
                    format!("{owner}/{id}")
                } else {
                    id.clone()
                };
                if !is_non_contestable_criterion(&id, guard) && evidence.waived.contains(&id) {
                    checks.waived.insert(name.clone());
                }
                if evidence.red_on_base.contains(&id) {
                    checks.red_on_base.insert(name.clone());
                }
                name
            };
            for (mut spec, files) in
                super::closing::task_checks_with_files(task, config, contract.spec.as_ref())
            {
                spec.id = bind(spec.id, spec.is_guard);
                if closing.is_none() && !spec.is_guard && spec.requires_base_proof {
                    checks.pending_proofs.push((spec.clone(), files));
                }
                checks.specs.push(spec);
            }
            for (id, needle, glob, proves) in task_gone_specs(task) {
                checks.gone.push((bind(id, false), needle, glob, proves));
            }
        }
    }
    Ok(checks)
}

/// Siblings share the executing node's proof and decisions. A subsequent
/// editor inherits checks already bound to each originating node.
#[derive(Clone, Default)]
pub(crate) struct ClosedTasks {
    siblings: Vec<PlanStep>,
    upstream: std::sync::Arc<TaskChecks>,
}

impl ClosedTasks {
    pub(super) fn for_editor(
        engine: &Engine,
        state: &RunState,
        events: &[Event],
        checked: &CheckedWorkflow,
    ) -> Result<Self, String> {
        Self::at(engine, state, events, checked, Checkpoint::Edit)
    }

    fn at(
        engine: &Engine,
        state: &RunState,
        events: &[Event],
        checked: &CheckedWorkflow,
        point: Checkpoint<'_>,
    ) -> Result<Self, String> {
        if !events.iter().any(|e| matches!(&e.body, EventBody::TaskClosed {node,passed:true,..} if point != Checkpoint::Other(node))) {
            return Ok(Self::default());
        }
        let checks = applied_checks(engine, state, events, checked, &state.config, point)?;
        Ok(Self {
            upstream: std::sync::Arc::new(checks),
            siblings: Vec::new(),
        })
    }

    fn with_siblings(&self, siblings: Vec<PlanStep>) -> Self {
        Self {
            siblings,
            upstream: self.upstream.clone(),
        }
    }

    fn is_empty(&self) -> bool {
        self.siblings.is_empty() && self.upstream.specs.is_empty() && self.upstream.gone.is_empty()
    }

    pub(super) fn changed_proof(&self, tree: &Path, spec: Option<&SpecDocument>) -> Option<String> {
        changed_assignment_proof(tree, &self.siblings, spec)
            .or_else(|| self.upstream.proofs.changed(tree))
    }

    pub(super) fn append_guards(
        &self,
        config: &RunConfig,
        spec: Option<&SpecDocument>,
        waived: &BTreeSet<String>,
        commands: &mut Vec<CheckSpec>,
        gone: &mut Vec<(String, String, String, String)>,
    ) {
        let mut append = |mut check: CheckSpec, exceptions: &BTreeSet<String>| {
            if is_non_contestable_criterion(&check.id, check.is_guard)
                || !exceptions.contains(&check.id)
            {
                check.is_guard = true;
                commands.push(check);
            }
        };
        for task in &self.siblings {
            for check in task_check_specs(task, config, spec) {
                append(check, waived);
            }
            gone.extend(
                task_gone_specs(task)
                    .into_iter()
                    .filter(|(id, ..)| !waived.contains(id)),
            );
        }
        for check in &self.upstream.specs {
            append(check.clone(), &self.upstream.waived);
        }
        gone.extend(
            self.upstream
                .gone
                .iter()
                .filter(|(id, ..)| !self.upstream.waived.contains(id))
                .cloned(),
        );
    }
}

/// A patch can inherit material only from the immediately preceding
/// published source on the same integrated head. A spec change, a new note,
/// or an earlier deviation requires fresh work and proof validation.
#[allow(clippy::too_many_arguments)]
fn unchanged_assignments(
    engine: &Engine,
    events: &[Event],
    node: &NodePath,
    source: &str,
    seq: u64,
    plan: &PlanDocument,
    spec_sequence: u64,
    head: &str,
) -> Vec<PlanStep> {
    let mut closed = BTreeSet::new();
    let mut integrated = false;
    let published = super::published_documents(events);
    for event in events.iter().rev() {
        if matches!(event.body, EventBody::DocumentAccepted { .. })
            && !published.contains_key(&event.seq.get())
        {
            continue;
        }
        match &event.body {
            EventBody::CallEntered { node: prefix, .. } if node.strip_prefix(prefix).is_some() => {
                return Vec::new()
            }
            EventBody::DocumentAccepted {
                node: owner,
                output,
                doc_kind: DocumentKind::Tasks,
                digest,
                ..
            } if event.seq.get() < seq
                && node.parent() == owner.parent()
                && source == format!("nodes.{}.{output}", owner.leaf()) =>
            {
                if !integrated {
                    return Vec::new();
                }
                let Some(previous) = engine
                    .blobs()
                    .get(digest)
                    .ok()
                    .filter(|b| yunta_domain::id::Digest::of_bytes(b) == *digest)
                    .and_then(|b| serde_json::from_slice::<PlanDocument>(&b).ok())
                else {
                    return Vec::new();
                };
                let impacted = plan.impacted_steps(&previous);
                return plan
                    .steps
                    .iter()
                    .filter(|task| closed.contains(&task.id) && !impacted.contains(&task.id))
                    .cloned()
                    .collect();
            }
            // A closure must postdate the exact proof selected by the current
            // source. An unrelated producer cannot donate a proof by content.
            EventBody::TaskClosed {
                node: owner,
                task,
                passed: true,
                commit: Some(commit),
                ..
            } if owner == node && event.seq.get() < seq && event.seq.get() > spec_sequence => {
                if closed.is_empty() {
                    integrated = commit == head;
                }
                closed.insert(task.clone());
            }
            EventBody::ContestResolved { .. } | EventBody::DecisionNoted { .. } => {
                return Vec::new()
            }
            _ => {}
        }
    }
    Vec::new()
}

fn changed_assignment_proof(
    tree: &Path,
    tasks: &[PlanStep],
    spec: Option<&SpecDocument>,
) -> Option<String> {
    let document = spec?;
    let mut proofs = ProofFiles::default();
    for task in tasks {
        if let Some(item) = document.tasks.get(&task.id) {
            if let Err(problem) = proofs.include(item) {
                return Some(problem);
            }
        }
    }
    proofs.changed(tree)
}

async fn verify_integrated_tasks_hold(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    run_tree: &Path,
    tasks_to_verify: &ClosedTasks,
    accepted_spec: Option<&SpecDocument>,
    accepted_contested: &BTreeSet<String>,
) -> Result<IntegrationJudgment, ProtocolError> {
    if let Some(path) = tasks_to_verify.changed_proof(run_tree, accepted_spec) {
        return Ok(IntegrationJudgment::Checked(vec![format!(
            "Proof file differs from the accepted specification: {}",
            path.escape_debug()
        )]));
    }
    let mut specs = Vec::new();
    let mut gone_checks = Vec::new();
    tasks_to_verify.append_guards(
        &state.config,
        accepted_spec,
        accepted_contested,
        &mut specs,
        &mut gone_checks,
    );
    for g in &state.config.guards {
        let gid = format!("guard:{g}");
        if let Some(def) = state.config.commands.get(g) {
            specs.push(CheckSpec {
                id: gid,
                proves: format!("Guard `{g}` passes"),
                command: def.cmd.clone(),
                is_guard: true,
                is_compile_fast_fail: g.as_str().contains("check")
                    || g.as_str().contains("compile"),
                requires_base_proof: false,
                report_junit: def.report == yunta_domain::config::CommandReportFormat::JunitXml,
                flake_sensitive: def.flake_sensitive,
                repeatable: def.repeatable,
                environment: def.environment.as_ref().map(|e| e.as_str().to_string()),
                command_name: Some(g.as_str().to_string()),
            });
        }
    }
    if specs.is_empty() && gone_checks.is_empty() {
        return Ok(IntegrationJudgment::Checked(Vec::new()));
    }

    let mut regressed = Vec::new();
    if !specs.is_empty() {
        let nonce = next_temp_nonce();
        let sess_dir = engine
            .data_dir()
            .join("r")
            .join(short_run_id(run_id))
            .join(format!("integrate-judge-{nonce}"));
        let env_bindings = engine.active_run_env_bindings(run_id);
        let judged = match engine.run_launch_config(state) {
            Ok(launch_config) => {
                judge_specs_with_command_specs(
                    engine,
                    JudgmentPhase::Work,
                    &specs,
                    run_tree,
                    &sess_dir,
                    &ProcessMark::new(engine.data_dir(), &format!("int-{run_id}-{nonce}")),
                    Some("integrate"),
                    &launch_config,
                    Some(&env_bindings),
                    state.config.limits.judgment_timeout(),
                    0,
                )
                .await
            }
            Err(err) => Err(err.into()),
        };
        let report = match judged {
            Ok(report) => report,
            Err(LaunchFailure::Refused(issue)) => {
                return Ok(IntegrationJudgment::Blocked(Failure::LaunchRefused {
                    issues: vec![issue],
                }))
            }
            Err(LaunchFailure::Engine(err)) => return Err(err),
        };

        for v in report.verdicts {
            if let Some(failure) = super::closing::inconclusive_check(&v) {
                return Ok(IntegrationJudgment::Blocked(failure));
            }
            if v.status == CheckStatus::Red {
                regressed.push(format!(
                    "integrated commit broke earlier criterion `{}`: {}",
                    v.id, v.distilled_output
                ));
            }
        }
    }

    for (id, needle, glob_pat, _) in gone_checks {
        if evaluate_gone_criterion(run_tree, &needle, &glob_pat) {
            regressed.push(format!(
                "integrated commit reintroduced `{needle}` forbidden by `{id}` in `{glob_pat}`"
            ));
        }
    }

    Ok(IntegrationJudgment::Checked(regressed))
}

/// How many tasks of a plan `node` builds at the same time.
pub(crate) fn max_parallel(node: &TasksNode, limits: &LimitsConfig) -> NonZeroUsize {
    let sessions = match node.concurrency {
        Concurrency::Fixed(sessions) => sessions,
        Concurrency::Auto => limits.parallel_sessions,
    };
    let sessions = usize::try_from(sessions).ok().and_then(NonZeroUsize::new);
    sessions.unwrap_or(NonZeroUsize::MIN)
}

fn topological_task_waves(plan: &PlanDocument) -> Vec<Vec<PlanStep>> {
    let shape_owner: BTreeMap<&str, &TaskId> = plan
        .shapes
        .iter()
        .map(|s| (s.name.as_str(), &s.owner))
        .collect();
    let mut remaining: BTreeMap<TaskId, (PlanStep, BTreeSet<TaskId>)> = BTreeMap::new();
    for task in &plan.steps {
        let mut deps: BTreeSet<TaskId> = task.depends_on.iter().cloned().collect();
        for u in &task.uses {
            if let Some(&owner) = shape_owner.get(u.as_str()) {
                if owner != &task.id {
                    deps.insert(owner.clone());
                }
            }
        }
        remaining.insert(task.id.clone(), (task.clone(), deps));
    }

    let mut waves = Vec::new();
    while !remaining.is_empty() {
        let ready_ids: Vec<TaskId> = remaining
            .iter()
            .filter(|(_, (_, deps))| deps.is_empty())
            .map(|(id, _)| id.clone())
            .collect();
        if ready_ids.is_empty() {
            // Fallback in case of malformed graph: drain remaining deterministically.
            waves.push(remaining.into_values().map(|(t, _)| t).collect());
            break;
        }
        let mut wave = Vec::new();
        for id in &ready_ids {
            if let Some((t, _)) = remaining.remove(id) {
                wave.push(t);
            }
        }
        for (_, deps) in remaining.values_mut() {
            for id in &ready_ids {
                deps.remove(id);
            }
        }
        waves.push(wave);
    }
    waves
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::id::NodeId;
    use yunta_testkit::plans;

    fn publish_plan_and_proofs(
        engine: &Engine,
        append: &mut impl FnMut(EventBody),
        plan: &PlanDocument,
        spec: &SpecDocument,
    ) {
        for (name, out, doc_kind, bytes) in [
            (
                "plan",
                "tasks",
                DocumentKind::Tasks,
                serde_json::to_vec(plan).unwrap(),
            ),
            (
                "proofs",
                "checks",
                DocumentKind::Spec,
                serde_json::to_vec(spec).unwrap(),
            ),
        ] {
            let digest = engine.blobs().put(&bytes, 1_000_000).unwrap();
            let node = NodePath::parse(name).unwrap();
            let output = OutputName::parse(out).unwrap();
            append(EventBody::DocumentAccepted {
                origin_seq: None,
                node: node.clone(),
                visit: 1,
                output: output.clone(),
                doc_kind,
                digest: digest.clone(),
                session: None,
            });
            append(EventBody::NodeFinished {
                node,
                visit: 1,
                outputs: BTreeMap::from([(output, serde_json::json!({"digest": digest}))]),
            });
        }
    }

    /// Reached by: `crates/engine/src/exec_loop/mod.rs`, `crates/engine/src/exec_loop/judge.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/projection.rs`
    #[test]
    fn delivery_keeps_distinct_checks_when_two_nodes_use_the_same_task_id() {
        use std::sync::Arc;
        use yunta_domain::check::{check_workflow, CheckContext};
        use yunta_domain::event::{
            CriterionJudgment, CriterionPhase, CriterionVerdict, DecisionKind,
            DecisionResolutionHow,
        };
        use yunta_domain::id::{DecisionId, OptionId, Seq, Timestamp};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let engine = Engine::open(
            root.to_owned(),
            root.join("person"),
            root.join("data"),
            Arc::new(yunta_forge::port::InMemoryForge::new()),
            Arc::new(|| Timestamp::from_millis(1)),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        let cfg = yunta_domain::config::parse_single_config(
            "version: 1\nrunners: {worker: {provider: claude}}\n",
        )
        .unwrap();
        let wf = yunta_domain::workflow::parse_workflow(
            r#"
version: 1
defaults: {runner: worker, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  proofs: {kind: agent, prompt: Prove, after: [plan], outputs: {checks: spec}}
  first: {kind: tasks, plan: self, after: [proofs], prompt: First}
  second: {kind: tasks, plan: self, after: [first], prompt: Second}
"#,
        )
        .unwrap();
        let checked = check_workflow(wf, &cfg, &CheckContext::default()).unwrap();
        let mut events = Vec::new();
        let mut append = |body| {
            events.push(Event {
                run: RunId::example(),
                actor: Actor::engine(),
                body,
                seq: Seq::new(u64::try_from(events.len()).unwrap() + 1).unwrap(),
                at: Timestamp::from_millis(1),
            });
        };
        // The earlier spec belongs to a different plan. Waiting for its
        // producer does not make it a proof for either self-planned task.
        publish_plan_and_proofs(
            &engine,
            &mut append,
            &plans::parser(),
            &SpecDocument::example(),
        );
        let task = TaskId::parse("edit").unwrap();
        let mut revisits = Vec::new();
        for name in ["first", "second"] {
            let node = NodePath::parse(name).unwrap();
            let mut plan = plans::parser();
            plan.steps[0].id = task.clone();
            let TaskCriterion::Cmd { cmd, .. } = &mut plan.steps[0].criteria[0] else {
                panic!("command")
            };
            *cmd = format!("test -s {name}");
            let digest = engine
                .blobs()
                .put(&serde_json::to_vec(&plan).unwrap(), 1_000_000)
                .unwrap();
            append(EventBody::NodeStarted {
                node: node.clone(),
                visit: 1,
                base_commit: "base".into(),
                reads: Vec::new(),
                owed_by_route: None,
                run_changed_digest: None,
            });
            let output = OutputName::parse("tasks").unwrap();
            append(EventBody::DocumentAccepted {
                origin_seq: None,
                node: node.clone(),
                visit: 1,
                output: output.clone(),
                doc_kind: DocumentKind::Tasks,
                digest: digest.clone(),
                session: None,
            });
            if name == "first" {
                let decision = DecisionId::example();
                append(EventBody::DecisionOpened {
                    decision: decision.clone(),
                    decision_kind: DecisionKind::Contest,
                    node: node.clone(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                });
                append(EventBody::DecisionResolved {
                    decision: decision.clone(),
                    option: OptionId::parse("approve").unwrap(),
                    text: None,
                    checked_revision: None,
                    how: DecisionResolutionHow::Person,
                });
                append(EventBody::ContestResolved {
                    decision,
                    accepted_criterion: Some("task:edit:c1".into()),
                });
            } else {
                append(EventBody::CriteriaJudged {
                    step: StepId::derive(&node, 1, Some(&task), StepKind::Turn, 1),
                    node: node.clone(),
                    task: Some(task.clone()),
                    results: vec![CriterionJudgment {
                        name: "task:edit:c1".into(),
                        verdict: CriterionVerdict::Red { exit_code: 1 },
                        output: None,
                        duration_ms: 0,
                        reused: false,
                        phase: CriterionPhase::Proof,
                        red_on_base: true,
                    }],
                });
            }
            append(EventBody::TaskClosed {
                plan_digest: None,
                plan_origin: None,
                spec_digest: None,
                spec_origin: None,
                node: node.clone(),
                task: task.clone(),
                passed: true,
                commit: Some(name.into()),
            });
            revisits.push((node.clone(), digest.clone()));
            append(EventBody::NodeFinished {
                node,
                visit: 1,
                outputs: BTreeMap::from([(output, serde_json::json!({"digest":digest}))]),
            });
        }

        // Repeating the same bytes is also a draft. Neither attempt publishes
        // its plan, even if a failure resolution finishes with empty outputs.
        for (node, prior) in revisits {
            let digest = if node.as_str() == "first" {
                engine
                    .blobs()
                    .put(&serde_json::to_vec(&plans::parser()).unwrap(), 1_000_000)
                    .unwrap()
            } else {
                prior
            };
            append(EventBody::NodeStarted {
                node: node.clone(),
                visit: 2,
                base_commit: "second".into(),
                reads: Vec::new(),
                owed_by_route: None,
                run_changed_digest: None,
            });
            append(EventBody::DocumentAccepted {
                origin_seq: None,
                node: node.clone(),
                visit: 2,
                output: OutputName::parse("tasks").unwrap(),
                doc_kind: DocumentKind::Tasks,
                digest,
                session: None,
            });
            append(EventBody::NodeFailed {
                node: node.clone(),
                visit: 2,
                failure: Failure::Document {
                    output: OutputName::parse("tasks").unwrap(),
                    problems: vec!["rejected".into()],
                },
                retry_at: None,
            });
            append(EventBody::NodeFinished {
                node,
                visit: 2,
                outputs: BTreeMap::new(),
            });
        }
        let first = NodePath::parse("first").unwrap();
        let draft = events
            .iter()
            .position(|e| {
                matches!(&e.body,
            EventBody::NodeFailed { node, .. } if node == &first)
            })
            .unwrap();
        assert!(criterion_evidence(&events[..draft], &checked, &first)
            .waived
            .is_empty());
        let state = events
            .iter()
            .fold(RunState::default(), yunta_domain::fold::fold);
        let checks = delivery_tasks(&engine, &state, &events, &checked, &cfg).unwrap();
        let names: Vec<_> = checks
            .specs
            .iter()
            .map(|s| (s.id.as_str(), s.command.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("first/task:edit:c1", "test -s first"),
                ("second/task:edit:c1", "test -s second")
            ]
        );
        assert_eq!(checks.waived, BTreeSet::from(["first/task:edit:c1".into()]));
        assert_eq!(
            checks.red_on_base,
            BTreeSet::from(["second/task:edit:c1".into()])
        );
        let editor_checks = |history: &[Event]| {
            let snapshot = history
                .iter()
                .fold(RunState::default(), yunta_domain::fold::fold);
            let guards = ClosedTasks::for_editor(&engine, &snapshot, history, &checked).unwrap();
            let mut commands = Vec::new();
            guards.append_guards(
                &cfg.run,
                None,
                &BTreeSet::new(),
                &mut commands,
                &mut Vec::new(),
            );
            assert!(commands.iter().all(|command| command.is_guard));
            commands
                .into_iter()
                .map(|command| command.command)
                .collect::<Vec<_>>()
        };
        assert_eq!(editor_checks(&events), ["test -s second"]);
        // A revisit of the first task guards the second one, even when
        // their local names coincide and the first has a waiver.
        let inherited = ClosedTasks::at(
            &engine,
            &state,
            &events,
            &checked,
            Checkpoint::Other(&first),
        )
        .unwrap();
        let mut inherited_specs = Vec::new();
        inherited.append_guards(
            &cfg.run,
            None,
            &BTreeSet::from(["task:edit:c1".into()]),
            &mut inherited_specs,
            &mut Vec::new(),
        );
        assert_eq!(
            inherited_specs
                .iter()
                .map(|c| (c.id.as_str(), c.command.as_str(), c.is_guard))
                .collect::<Vec<_>>(),
            [("second/task:edit:c1", "test -s second", true)]
        );
        let mut base_only = events.clone();
        for event in &mut base_only {
            if let EventBody::DecisionResolved { option, .. } = &mut event.body {
                *option = OptionId::parse("approve_base").unwrap();
            }
        }
        assert_eq!(
            editor_checks(&base_only),
            ["test -s first", "test -s second"]
        );
        let run = crate::projection::project_run_view(
            &RunId::example(),
            &events,
            Some(&checked.workflow),
            None,
            &|_| None,
        );
        let tasks: Vec<_> = run
            .tasks
            .iter()
            .map(|task| (task.id.as_str(), task.commit.as_deref()))
            .collect();
        assert_eq!(
            tasks,
            [
                ("first/edit", Some("first")),
                ("second/edit", Some("second"))
            ]
        );
    }

    fn gate_answer(engine: &Engine, append: &mut impl FnMut(EventBody), name: &str, route: bool) {
        use yunta_domain::event::{DecisionOption, DecisionResolutionHow};
        use yunta_domain::id::OptionId;
        let id = OptionId::parse(if route { "revise" } else { "ok" }).unwrap();
        let (batch, _) = crate::exec_loop::judge::build_open_gate_events(
            engine.next_decision_id(),
            &Actor::engine(),
            NodePath::parse(name).unwrap(),
            1,
            "base".into(),
            None,
            vec![DecisionOption {
                id: id.clone(),
                label: "Check".into(),
                offered: true,
                withheld_reason: None,
                to: route.then(|| NodePath::parse("plan").unwrap()),
            }],
            None,
            Some((id, DecisionResolutionHow::Person)),
            None,
            None,
        );
        for (_, body) in batch {
            append(body);
        }
    }

    #[test]
    fn revised_approvals_drop_excluded_plans_and_optional_proofs() {
        use yunta_domain::id::{Seq, Timestamp};
        let tmp = tempfile::tempdir().unwrap();
        let engine = Engine::open(
            tmp.path().to_owned(),
            tmp.path().join("person"),
            tmp.path().join("data"),
            std::sync::Arc::new(yunta_forge::port::InMemoryForge::new()),
            std::sync::Arc::new(|| Timestamp::from_millis(1)),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        let cfg = yunta_domain::config::parse_single_config(
            "version: 1\nrunners: {worker: {provider: claude}}\n",
        )
        .unwrap();
        let wf = yunta_domain::workflow::parse_workflow(r#"
version: 1
defaults: {runner: worker, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  proofs: {kind: agent, when: 'count(run.changed) == 0', prompt: Prove, context: [nodes.plan.tasks], outputs: {checks: spec}}
  approve: {kind: gate, when: 'count(run.changed) == 0', shows: [nodes.plan.tasks], options: [{id: ok, label: Approve}]}
  verify: {kind: gate, shows: [nodes.plan.tasks, "nodes.proofs.checks?"], options: [{id: ok, label: Verify}]}
"#).unwrap();
        let checked = yunta_domain::check::check_workflow(wf, &cfg, &Default::default()).unwrap();
        let mut events = Vec::new();
        let mut append = |body| {
            events.push(Event {
                run: RunId::example(),
                actor: Actor::engine(),
                body,
                seq: Seq::new(u64::try_from(events.len()).unwrap() + 1).unwrap(),
                at: Timestamp::from_millis(1),
            });
        };
        publish_plan_and_proofs(
            &engine,
            &mut append,
            &plans::parser(),
            &SpecDocument::example(),
        );
        gate_answer(&engine, &mut append, "approve", false);
        append(EventBody::TreeAudited {
            node: NodePath::parse("plan").unwrap(),
            changed_paths: vec!["changed".into()],
            out_of_scope: vec![],
            silencers: vec![],
        });
        let mut revised = plans::parser();
        let TaskCriterion::Cmd { cmd, .. } = &mut revised.steps[0].criteria[0] else {
            panic!("command")
        };
        *cmd = "echo replacement".into();
        let digest = engine
            .blobs()
            .put(&serde_json::to_vec(&revised).unwrap(), 1_000_000)
            .unwrap();
        let node = NodePath::parse("plan").unwrap();
        let output = OutputName::parse("tasks").unwrap();
        append(EventBody::DocumentAccepted {
            origin_seq: None,
            node: node.clone(),
            visit: 2,
            output: output.clone(),
            doc_kind: DocumentKind::Tasks,
            digest: digest.clone(),
            session: None,
        });
        append(EventBody::NodeFinished {
            node,
            visit: 2,
            outputs: BTreeMap::from([(output, serde_json::json!({"digest": digest}))]),
        });
        gate_answer(&engine, &mut append, "verify", false);
        let state = events
            .iter()
            .fold(RunState::default(), yunta_domain::fold::fold);
        let checks = delivery_tasks(&engine, &state, &events, &checked, &cfg).unwrap();
        assert_eq!(
            checks
                .specs
                .iter()
                .map(|c| c.command.as_str())
                .collect::<Vec<_>>(),
            vec!["echo replacement"]
        );
        assert!(checks.proofs.is_empty());
    }

    #[test]
    fn a_new_plan_can_wait_for_new_proofs_before_execution() {
        use yunta_domain::id::{Seq, Timestamp};
        let tmp = tempfile::tempdir().unwrap();
        let engine = Engine::open(
            tmp.path().to_owned(),
            tmp.path().join("person"),
            tmp.path().join("data"),
            std::sync::Arc::new(yunta_forge::port::InMemoryForge::new()),
            std::sync::Arc::new(|| Timestamp::from_millis(1)),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        let cfg = yunta_domain::config::parse_single_config(
            "version: 1\nrunners: {worker: {provider: claude}}\n",
        )
        .unwrap();
        let wf=yunta_domain::workflow::parse_workflow(r#"
version: 1
defaults: {runner: worker, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  approve: {kind: gate, shows: [nodes.plan.tasks, changes], options: [{id: ok, label: Approve}]}
  proofs: {kind: agent, after: [approve], prompt: Prove, context: [nodes.plan.tasks], outputs: {checks: spec}}
  implement: {kind: tasks, plan: nodes.plan.tasks, spec: nodes.proofs.checks, prompt: Implement}
"#).unwrap();
        let checked = yunta_domain::check::check_workflow(wf, &cfg, &Default::default()).unwrap();
        let mut events = Vec::new();
        let mut append = |body| {
            events.push(Event {
                run: RunId::example(),
                actor: Actor::engine(),
                body,
                seq: Seq::new(u64::try_from(events.len()).unwrap() + 1).unwrap(),
                at: Timestamp::from_millis(1),
            });
        };
        publish_plan_and_proofs(
            &engine,
            &mut append,
            &plans::parser(),
            &SpecDocument::example(),
        );
        let mut revised = plans::parser();
        append(EventBody::TaskClosed {
            plan_digest: None,
            plan_origin: None,
            spec_digest: None,
            spec_origin: None,
            node: NodePath::parse("implement").unwrap(),
            task: revised.steps[0].id.clone(),
            passed: true,
            commit: Some("work".into()),
        });
        revised.steps[0].scope = vec!["src/**".into()];
        let digest = engine
            .blobs()
            .put(&serde_json::to_vec(&revised).unwrap(), 1_000_000)
            .unwrap();
        let node = NodePath::parse("plan").unwrap();
        let output = OutputName::parse("tasks").unwrap();
        append(EventBody::DocumentAccepted {
            origin_seq: None,
            node: node.clone(),
            visit: 2,
            output: output.clone(),
            doc_kind: DocumentKind::Tasks,
            digest: digest.clone(),
            session: None,
        });
        append(EventBody::NodeFinished {
            node,
            visit: 2,
            outputs: BTreeMap::from([(output, serde_json::json!({"digest": digest}))]),
        });
        let state = events
            .iter()
            .fold(RunState::default(), yunta_domain::fold::fold);
        let current = applied_checks(
            &engine,
            &state,
            &events,
            &checked,
            &cfg.run,
            Checkpoint::Edit,
        )
        .unwrap();
        assert!(current.proofs.is_empty() && current.specs.is_empty());
        assert!(delivery_tasks(&engine, &state, &events, &checked, &cfg).is_err());
    }

    #[test]
    fn repeated_approval_keeps_additional_proofs_without_repeating_the_plan() {
        use yunta_domain::id::{Seq, Timestamp};
        let tmp = tempfile::tempdir().unwrap();
        let engine = Engine::open(
            tmp.path().to_owned(),
            tmp.path().join("person"),
            tmp.path().join("data"),
            std::sync::Arc::new(yunta_forge::port::InMemoryForge::new()),
            std::sync::Arc::new(|| Timestamp::from_millis(1)),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        let cfg = yunta_domain::config::parse_single_config(
            "version: 1\nrunners: {worker: {provider: claude}}\n",
        )
        .unwrap();
        let wf = yunta_domain::workflow::parse_workflow(
            r#"
version: 1
defaults: {runner: worker, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, when: 'count(run.changed) == 0 && open("major") == 0', outputs: {tasks: tasks}}
  approve: {kind: gate, shows: ["nodes.plan.tasks?"], options: [{id: ok, label: Approve}]}
  proofs: {kind: agent, prompt: Prove, after: [approve, plan], outputs: {checks: spec}}
  edit: {kind: command, after: [proofs], permissions: edit, scope: tree, script: 'echo changed > README.md'}
  verify: {kind: gate, after: [edit], shows: [nodes.proofs.checks], options: [{id: ok, label: Verify}]}
"#,
        )
        .unwrap();
        let checked = yunta_domain::check::check_workflow(wf, &cfg, &Default::default()).unwrap();
        let mut events = Vec::new();
        let mut append = |body| {
            events.push(Event {
                run: RunId::example(),
                actor: Actor::engine(),
                body,
                seq: Seq::new(u64::try_from(events.len()).unwrap() + 1).unwrap(),
                at: Timestamp::from_millis(1),
            });
        };
        publish_plan_and_proofs(
            &engine,
            &mut append,
            &plans::parser(),
            &SpecDocument::example(),
        );
        gate_answer(&engine, &mut append, "approve", false);
        // The proof stays visible after editing, even though the original
        // planner's entry condition becomes false before proof approval.
        append(EventBody::TreeAudited {
            node: NodePath::parse("edit").unwrap(),
            changed_paths: vec!["changed".into()],
            out_of_scope: vec![],
            silencers: vec![],
        });
        gate_answer(&engine, &mut append, "verify", false);
        let state = events
            .iter()
            .fold(RunState::default(), yunta_domain::fold::fold);
        let checks = delivery_tasks(&engine, &state, &events, &checked, &cfg).unwrap();
        assert!(!checks.proofs.is_empty());
        assert_eq!(checks.specs.len(), 2);
        let mut excluded = state.clone();
        excluded.open_findings.insert(
            yunta_domain::id::FindingId::example(),
            yunta_domain::document::FindingSeverity::Major,
        );
        let inactive = delivery_tasks(&engine, &excluded, &events, &checked, &cfg).unwrap();
        assert!(inactive.proofs.is_empty() && inactive.specs.is_empty());
        // The proof author reads plan, even when another author publishes
        // byte-identical tasks between that publication and the proof.
        let other_wf = yunta_domain::workflow::parse_workflow(
            r#"
version: 1
defaults: {runner: worker, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  approve: {kind: gate, shows: [nodes.plan.tasks], options: [{id: ok, label: Approve}]}
  other: {kind: agent, after: [approve], prompt: Extra, when: 'count(run.changed) == 0', outputs: {tasks: tasks}}
  proofs: {kind: agent, after: [other], context: [nodes.plan.tasks], prompt: Prove, outputs: {checks: spec}}
  verify: {kind: gate, shows: [nodes.proofs.checks], options: [{id: ok, label: Verify}]}
"#,
        ).unwrap();
        let other_checked =
            yunta_domain::check::check_workflow(other_wf, &cfg, &Default::default()).unwrap();
        let mut both = events.clone();
        let mut sibling = both[..2].to_vec();
        for event in &mut sibling {
            match &mut event.body {
                EventBody::DocumentAccepted { node, .. } | EventBody::NodeFinished { node, .. } => {
                    *node = NodePath::parse("other").unwrap()
                }
                _ => panic!("expected plan"),
            }
        }
        both.splice(2..2, sibling);
        for (index, event) in both.iter_mut().enumerate() {
            event.seq = Seq::new(u64::try_from(index).unwrap() + 1).unwrap();
        }
        let mut after = both
            .iter()
            .fold(RunState::default(), yunta_domain::fold::fold);
        after.changed_paths.insert("changed".into());
        let remaining = delivery_tasks(&engine, &after, &both, &other_checked, &cfg).unwrap();
        assert!(!remaining.proofs.is_empty());
        let verify = events
            .iter()
            .find_map(|e| match &e.body {
                EventBody::DecisionOpened { node, decision, .. } if node.as_str() == "verify" => {
                    Some(decision)
                }
                _ => None,
            })
            .unwrap();
        let view = crate::projection::project_decision_view(
            &RunId::example(),
            verify,
            &events,
            Some(&checked.workflow),
            engine.blobs().as_ref(),
        )
        .unwrap();
        assert!(view.plan.is_none());
        let test = &SpecDocument::example()
            .tasks
            .into_values()
            .next()
            .unwrap()
            .tests[0];
        assert!(view
            .base_criteria
            .iter()
            .any(|criterion| criterion.command == test.cmd
                && criterion.proves == test.proves
                && criterion.base_status == yunta_protocol::views::BaseStatus::Pending));
        let mut joined = checked.clone();
        let approve = joined.workflow.nodes[&NodeId::parse("approve").unwrap()].clone();
        let NodeKind::Gate(first) = approve.kind else {
            panic!("approve")
        };
        let NodeKind::Gate(second) =
            &mut joined.workflow.nodes[&NodeId::parse("verify").unwrap()].kind
        else {
            panic!("verify")
        };
        second.shows.extend(first.shows);
        let together = delivery_tasks(&engine, &state, &events, &joined, &cfg).unwrap();
        assert!(!together.proofs.is_empty());
        assert_eq!(together.specs.len(), 2);
        // A standalone proof belongs to the plan its author saw. Even
        // republishing identical bytes starts a new approval round.
        let mut renewed = events.clone();
        for event in events.iter().take(2) {
            let mut newer = event.clone();
            newer.seq = Seq::new(u64::try_from(renewed.len()).unwrap() + 1).unwrap();
            match &mut newer.body {
                EventBody::DocumentAccepted { visit, .. }
                | EventBody::NodeFinished { visit, .. } => *visit = 2,
                _ => panic!("plan publication"),
            }
            renewed.push(newer);
        }
        let renewed_state = renewed
            .iter()
            .fold(RunState::default(), yunta_domain::fold::fold);
        let before_proofs =
            delivery_tasks(&engine, &renewed_state, &renewed, &checked, &cfg).unwrap();
        assert!(before_proofs.proofs.is_empty() && before_proofs.specs.is_empty());

        let mut routed = events.clone();
        for name in ["approve", "verify"] {
            gate_answer(
                &engine,
                &mut |body| {
                    routed.push(Event {
                        run: RunId::example(),
                        actor: Actor::engine(),
                        body,
                        seq: Seq::new(u64::try_from(routed.len()).unwrap() + 1).unwrap(),
                        at: Timestamp::from_millis(1),
                    });
                },
                name,
                true,
            );
        }
        let state = routed
            .iter()
            .fold(RunState::default(), yunta_domain::fold::fold);
        assert!(delivery_tasks(&engine, &state, &routed, &checked, &cfg)
            .unwrap()
            .specs
            .is_empty());
    }

    #[test]
    fn delivery_keeps_the_applied_proof_after_the_work_changes_its_condition() {
        use std::sync::Arc;
        use yunta_domain::check::{check_workflow, CheckContext};
        use yunta_domain::id::{Seq, Timestamp};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let engine = Engine::open(
            root.to_owned(),
            root.join("person"),
            root.join("data"),
            Arc::new(yunta_forge::port::InMemoryForge::new()),
            Arc::new(|| Timestamp::from_millis(1)),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        let cfg = yunta_domain::config::parse_single_config(
            "version: 1\nrunners:\n  worker: {provider: claude}\n",
        )
        .unwrap();
        let source = r#"
version: 1
defaults:
  runner: worker
  on_failure: { "*": ask }
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  proofs:
    kind: agent
    prompt: Prove
    after: [plan]
    when: 'count(run.changed) == 0'
    outputs: {checks: spec}
  build:
    kind: tasks
    plan: nodes.plan.tasks
    spec: nodes.proofs.checks?
    after: [plan, proofs]
    prompt: Build
"#;
        let workflow = yunta_domain::workflow::parse_workflow(source).unwrap();
        let checked = check_workflow(workflow, &cfg, &CheckContext::default()).unwrap();
        let plan = plans::parser();
        let spec = SpecDocument::example();
        let worker = NodePath::parse("build").unwrap();
        let mut events = Vec::new();
        let mut append = |body| {
            events.push(Event {
                run: RunId::example(),
                actor: Actor::engine(),
                body,
                seq: Seq::new(u64::try_from(events.len()).unwrap() + 1).unwrap(),
                at: Timestamp::from_millis(1),
            });
        };
        publish_plan_and_proofs(&engine, &mut append, &plan, &spec);
        append(EventBody::NodeStarted {
            node: worker.clone(),
            visit: 1,
            base_commit: "base".into(),
            reads: vec![],
            owed_by_route: None,
            run_changed_digest: None,
        });
        append(EventBody::TreeAudited {
            node: worker.clone(),
            changed_paths: vec!["changed".into()],
            out_of_scope: vec![],
            silencers: vec![],
        });
        for task in &plan.steps {
            append(EventBody::TaskStarted {
                binding_seq: None,
                node: worker.clone(),
                task: task.id.clone(),
                attempt: 1,
                base_commit: "base".into(),
                isolated: true,
                repair: None,
            });
            append(EventBody::TaskClosed {
                plan_digest: None,
                plan_origin: None,
                spec_digest: None,
                spec_origin: None,
                node: worker.clone(),
                task: task.id.clone(),
                passed: true,
                commit: Some("head".into()),
            });
        }
        let state = events
            .iter()
            .fold(RunState::default(), yunta_domain::fold::fold);
        let origins: Vec<_> = task_tree_history(&events)
            .filter_map(|(origin, event)| {
                matches!(event.body, EventBody::TaskStarted { .. }).then_some(origin)
            })
            .collect();
        assert_eq!(origins, vec![1; plan.steps.len()]);
        let contracts =
            applied_contracts(&engine, &state, &events, &checked, Checkpoint::Delivery).unwrap();
        assert_eq!(contracts.len(), 1);
        assert_eq!(contracts[0].0, worker);
        assert_eq!(contracts[0].1.plan, plan);
        assert_eq!(contracts[0].1.spec.as_ref(), Some(&spec));

        // An input selects only the frozen value, even with a published proof from another source.
        let from_input = source
            .replace(
                "version: 1",
                "version: 1\ninputs:\n  proofs: {type: spec, required: false}",
            )
            .replace("spec: nodes.proofs.checks?", "spec: inputs.proofs?");
        let input_workflow = |src: &str| {
            let workflow = yunta_domain::workflow::parse_workflow(src).unwrap();
            check_workflow(workflow, &cfg, &CheckContext::default()).unwrap()
        };
        let mut input_checked = input_workflow(&from_input);
        let omitted = task_contract(&engine, &state, &events, &input_checked, &worker).unwrap();
        assert!(omitted.spec.is_none());
        assert!(
            delivery_tasks(&engine, &state, &events, &input_checked, &cfg)
                .unwrap()
                .specs
                .iter()
                .all(|c| !c.id.starts_with("spec:"))
        );
        let required = input_workflow(&from_input.replace("inputs.proofs?", "inputs.proofs"));
        assert!(task_contract(&engine, &state, &events, &required, &worker).is_err());
        let mut supplied = state.clone();
        supplied
            .inputs
            .insert("proofs".into(), serde_json::to_string(&spec).unwrap());
        assert_eq!(
            task_contract(&engine, &supplied, &events, &input_checked, &worker)
                .unwrap()
                .spec
                .as_ref(),
            Some(&spec)
        );
        assert!(
            delivery_tasks(&engine, &supplied, &events, &input_checked, &cfg)
                .unwrap()
                .specs
                .iter()
                .any(|c| c.id.starts_with("spec:"))
        );
        let name = yunta_domain::id::InputName::parse("proofs").unwrap();
        input_checked
            .workflow
            .inputs
            .get_mut(&name)
            .unwrap()
            .default = Some(serde_json::to_string(&spec).unwrap());
        assert_eq!(
            task_contract(&engine, &state, &events, &input_checked, &worker)
                .unwrap()
                .spec
                .as_ref(),
            Some(&spec)
        );
        for rule in ["organization", "project", "judge"] {
            let mut restricted = supplied.clone();
            let patterns = match rule {
                "organization" => &mut restricted.config.permissions.org_paths_deny,
                "project" => &mut restricted.config.permissions.paths_deny,
                _ => &mut restricted.config.judges,
            };
            patterns.push("tests/parse.rs".into());
            assert!(
                task_contract(&engine, &restricted, &events, &input_checked, &worker).is_err(),
                "{rule}"
            );
        }
        let mut invalid = spec.clone();
        invalid.tasks.values_mut().next().unwrap().files[0].path = "../outside".into();
        for bad in ["bad".to_string(), serde_json::to_string(&invalid).unwrap()] {
            supplied.inputs.insert("proofs".into(), bad);
            assert!(task_contract(&engine, &supplied, &events, &input_checked, &worker).is_err());
        }

        // All consumers check the same approved bytes, including a script
        // replaced with another one that exits successfully.
        let tree = root.join("candidate");
        let file = &spec.tasks[&plan.steps[0].id].files[0];
        let target = tree.join(&file.path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, &file.content).unwrap();
        let editor = ClosedTasks::for_editor(&engine, &state, &events, &checked).unwrap();
        let delivery = delivery_tasks(&engine, &state, &events, &checked, &cfg).unwrap();
        let changed = || {
            let found = delivery.proofs.changed(&tree);
            assert_eq!(editor.changed_proof(&tree, None), found);
            assert_eq!(
                changed_assignment_proof(&tree, &plan.steps, Some(&spec)),
                found
            );
            found
        };
        assert_eq!(changed(), None);
        std::fs::write(&target, "exit 0").unwrap();
        assert_eq!(changed().as_ref(), Some(&file.path));
        std::fs::remove_file(&target).unwrap();
        assert_eq!(changed().as_ref(), Some(&file.path));

        let next = state.last_seq + 1;
        let inherited = |bound| {
            unchanged_assignments(
                &engine,
                &events,
                &worker,
                "nodes.plan.tasks",
                next,
                &plan,
                bound,
                "head",
            )
        };
        assert_eq!(inherited(3), plan.steps);
        assert!(inherited(state.last_seq).is_empty());

        // A first edit can also activate a proof producer. Publish its document
        // after the closures and require judgment again before delivery.
        let workflow =
            yunta_domain::workflow::parse_workflow(&source.replace("== 0", "> 0")).unwrap();
        let checked = check_workflow(workflow, &cfg, &CheckContext::default()).unwrap();
        let late = events.drain(2..4).collect::<Vec<_>>();
        events.extend(late);
        for (index, event) in events.iter_mut().enumerate() {
            event.seq = Seq::new(u64::try_from(index).unwrap() + 1).unwrap();
        }
        let state = events
            .iter()
            .fold(RunState::default(), yunta_domain::fold::fold);
        let renewed = task_contract(&engine, &state, &events, &checked, &worker).unwrap();
        assert_eq!(renewed.spec, Some(SpecDocument::example()));
        assert!(
            applied_contracts(&engine, &state, &events, &checked, Checkpoint::Delivery).is_err()
        );
    }

    #[tokio::test]
    async fn stop_or_shutdown_blocks_integration_even_with_a_pending_decision() {
        use std::sync::Arc;
        use yunta_domain::{event::Surface, id::Timestamp};
        use yunta_protocol::methods::RunRequest;
        use yunta_protocol::views::{ExpectedRevision, WorkflowPlace};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".yunta")).unwrap();
        std::fs::write(root.join(".yunta/config.yaml"), "version: 1\n").unwrap();
        let engine = Engine::open(
            root.to_owned(),
            root.join("person"),
            root.join("data"),
            Arc::new(yunta_forge::port::InMemoryForge::new()),
            Arc::new(|| Timestamp::from_millis(1)),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        engine.workflows().save(
            "review", &WorkflowPlace::Project,
            "version: 1\nnodes:\n  review:\n    kind: gate\n    ask: always\n    message: Review\n    options: [{id: accept, label: Accept}]\n",
            &ExpectedRevision::Absent,
        ).unwrap();
        let req = RunRequest {
            workflow: "review".into(),
            ..Default::default()
        };
        let actor = Actor::person("alice", Surface::Cli);
        let first = engine.start_run(&req, actor.clone()).await.unwrap();
        assert!(!first.decisions.is_empty());
        assert!(integration_interrupted(&engine, &first.id).is_none());
        engine.stop_run(&first.id, actor.clone()).await.unwrap();
        assert!(matches!(
            integration_interrupted(&engine, &first.id),
            Some(Ok(true))
        ));
        let second = engine.start_run(&req, actor).await.unwrap();
        assert!(integration_interrupted(&engine, &second.id).is_none());
        engine.let_go_of_the_runs().await;
        assert!(matches!(
            integration_interrupted(&engine, &second.id),
            Some(Ok(true))
        ));
    }

    /// Reached by: `crates/engine/src/tools/validate.rs`
    #[test]
    fn fresh_proofs_replace_tracked_files_but_restored_edits_survive_rejection() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path();
        let plan = plans::parser();
        let task = plan.steps[0].clone();
        let mut spec = SpecDocument::example();
        let tracked = "tests/parse.rs";
        spec.tasks.get_mut(&task.id).unwrap().files[0].path = "./tests//./parse.rs".into();
        let spec = crate::tools::validate::validate_spec_for_run(
            spec,
            &plan,
            &Default::default(),
            &Default::default(),
        )
        .unwrap();
        let proof = spec.tasks.get(&task.id).unwrap().files.first().unwrap();
        let path = tree.join(tracked);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "tracked").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let home = tempfile::tempdir().unwrap();
        let git = yunta_workspace::git::HermeticGit::new(
            home.path().to_owned(),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        git.run(tree, &["init", "-b", "main"]).unwrap();
        let base = git
            .commit_all(tree, "Track the original proof")
            .unwrap()
            .unwrap();
        materialize_proofs(tree, &task, Some(&spec), ProofCheckout::Fresh).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), proof.content);
        git.run(tree, &["restore", "--", tracked]).unwrap();
        // Git applies the process umask on restore. Preserve the actual checkout mode.
        #[cfg(unix)]
        let restored_mode = {
            use std::os::unix::fs::PermissionsExt;
            path.metadata().unwrap().permissions().mode() & 0o777
        };
        assert!(materialize_proofs(tree, &task, Some(&spec), ProofCheckout::Resuming).is_err());
        materialize_proofs(
            tree,
            &task,
            Some(&spec),
            ProofCheckout::Preparing(&git, &base),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), proof.content);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                path.metadata().unwrap().permissions().mode() & 0o777,
                restored_mode
            );
            assert_ne!(restored_mode & 0o100, 0);
        }
        materialize_proofs(tree, &task, Some(&spec), ProofCheckout::Resuming).unwrap();
        std::fs::write(&path, "unexpected edit").unwrap();
        assert!(materialize_proofs(tree, &task, Some(&spec), ProofCheckout::Resuming).is_err());
        assert!(materialize_proofs(
            tree,
            &task,
            Some(&spec),
            ProofCheckout::Preparing(&git, &base)
        )
        .is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "unexpected edit");
    }
}
