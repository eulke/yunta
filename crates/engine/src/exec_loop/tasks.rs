//! `Step::RunTasks` executor: `plan: self` and multi-task topological dependency waves,
//! isolated per-task worktrees, read-only `spec` materialization, and judged integration.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use yunta_contract::tools::SessionNodeKind;
use yunta_domain::check::CheckedWorkflow;
use yunta_domain::config::LoadsPolicy;
use yunta_domain::document::{DocumentKind, SpecDocument, TaskCriterion, TaskItem, TasksDocument};
use yunta_domain::event::{
    Actor, Event, EventBody, Failure, SessionFailureCause as DomainSessionFailureCause,
    StopReason as RunStopReason,
};
use yunta_domain::fold::RunState;
use yunta_domain::id::{NodePath, OutputName, RunId, StepId, StepKind, TaskId};
use yunta_domain::workflow::{Concurrency, NodeKind, OutputType, PermissionsMode, TaskPlanSource};
use yunta_exec::judge::{CheckSpec, CheckStatus, JudgmentPhase};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_store::traits::BlobStore;

use crate::engine::Engine;
use crate::exec_loop::closing::{
    eval_criterion_command, judge_specs_with_command_specs, task_check_specs, task_gone_specs,
};
use crate::exec_loop::judge::{emit_run_stopped, ensure_run_tree_leased, evaluate_gone_criterion};
use crate::exec_loop::prompt::{
    collect_carried_notes, collect_resolved_parked_context, find_parked_resume_candidate,
    latest_plan_and_spec_with_digests, load_and_render_prompt, load_node_skills,
    resolve_context_reads, resolve_runner_chain, ResolvedRunner,
};
use crate::exec_loop::session::{
    run_confined_session, OpenTaskSession, SessionInvocation, VisitOutcome,
};
use crate::exec_loop::{
    collect_accepted_contested_criteria, collect_approved_judge_paths,
    is_non_contestable_criterion, next_temp_nonce, session_approved_judge_paths, short_run_id,
};
use crate::tools::session_handler::CommandEvalTarget;
use crate::tools::validate::is_safe_tree_relative_path;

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

    let self_plan_precheck = if matches!(&tasks_node.plan, TaskPlanSource::SelfPlan) {
        if state.effective_level == Some(0) && state.config.workspace.test_paths.is_empty() {
            return Err(ProtocolError::refused(
                "adoption_level_0_test_paths_required",
                "Adoption Level 0 (repro_only) requires non-empty `workspace.test_paths`",
            ));
        }
        let guards = super::session::collect_closed_task_guards(engine, events).map_err(|err| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("evidence_error"),
                format!("cannot reconstruct closed-task guards for `{node}`: {err}"),
            )
        })?;
        Some(guards)
    } else {
        None
    };

    let base_commit = state.head_commit.clone();
    engine.append_next_event(
        run_id,
        Actor::engine(),
        EventBody::NodeStarted {
            node: node.clone(),
            visit,
            base_commit: base_commit.clone(),
            reads: Vec::new(),
            owed_by_route: None,
            run_changed_digest: None,
        },
    )?;

    ensure_run_tree_leased(engine, run_id, state, &node, true)?;
    let run_tree = engine.resolve_tree_for_run(run_id);
    let runners = resolve_runner_chain(
        state,
        events,
        tasks_node
            .runner
            .as_ref()
            .or(checked.workflow.defaults.runner.as_ref()),
    );
    let load_person_config = !engine.is_remote_mode()
        && tasks_node
            .loads
            .or(checked.workflow.defaults.loads)
            .unwrap_or(state.config.default_loads)
            == LoadsPolicy::Person;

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
    let node_timeout = wf_node
        .common
        .timeout
        .map(|d| Duration::from_secs(d.0.max(1)));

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
            let closed_task_guards = self_plan_precheck.unwrap_or_default();
            let outcome = Box::pin(run_confined_session(
                engine,
                SessionInvocation {
                    run_id: run_id.clone(),
                    state: state.clone(),
                    checked: checked.clone(),
                    node: node.clone(),
                    visit,
                    node_kind: SessionNodeKind::Tasks,
                    permissions: PermissionsMode::Edit,
                    scope_patterns,
                    granted_scope,
                    tree: run_tree.clone(),
                    base_commit: base_commit.clone(),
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
                    load_person_config,
                    max_weighted_tokens: tasks_node.max_weighted_tokens,
                    spec_protected_files: Vec::new(),
                    closed_task_guards,
                    approved_judge_paths: session_approved_judge_paths(events, None, true),
                    run_approved_judge_paths: collect_approved_judge_paths(events),
                    keep_open_for_integration: false,
                    repairing_integration: false,
                    parked_resume: find_parked_resume_candidate(events, &node, None),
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
                    live_session,
                } => {
                    if let Some(open) = live_session {
                        open.close(engine).await?;
                    }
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
                    let plan: TasksDocument =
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
                    for t in &plan.tasks {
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
            let active_nodes = yunta_domain::scheduler::active_walk_nodes(state, checked);
            let resolved_docs = latest_plan_and_spec_with_digests(
                engine,
                events,
                node.parent().as_ref(),
                Some(&active_nodes),
                Some(plan_ref),
                tasks_node.spec.as_ref().map(|(_, r)| r),
            );
            let Some((plan_digest, plan_session, plan)) = resolved_docs.plan else {
                let detail = resolved_docs.plan_error.unwrap_or_else(|| {
                    format!("no accepted `tasks` plan document found for `{plan_ref}` in run log")
                });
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
            };
            let spec_required = tasks_node.spec.as_ref().is_some_and(|(_, r)| {
                !matches!(
                    r,
                    yunta_domain::workflow::ReadKind::NodeOutput { optional: true, .. }
                        | yunta_domain::workflow::ReadKind::Input { optional: true, .. }
                )
            });
            if let Some(spec_err) = resolved_docs.spec_error {
                engine.append_next_event(
                    run_id,
                    Actor::engine(),
                    EventBody::NodeFailed {
                        node: node.clone(),
                        visit,
                        failure: Failure::Document {
                            output: OutputName::parse("spec")
                                .unwrap_or_else(|_| OutputName::example()),
                            problems: vec![spec_err],
                        },
                        retry_at: None,
                    },
                )?;
                return Ok(false);
            }
            if spec_required && resolved_docs.spec.is_none() {
                engine.append_next_event(
                    run_id,
                    Actor::engine(),
                    EventBody::NodeFailed {
                        node: node.clone(),
                        visit,
                        failure: Failure::Document {
                            output: OutputName::parse("spec")
                                .unwrap_or_else(|_| OutputName::example()),
                            problems: vec![format!(
                                "required `spec` document for tasks node `{node}` did not resolve to an accepted spec"
                            )],
                        },
                        retry_at: None,
                    },
                )?;
                return Ok(false);
            }
            let (spec_digest, spec_session, accepted_spec) = match resolved_docs.spec {
                Some((sd, ss, s)) => (Some(sd), ss, Some(s)),
                None => (None, None, None),
            };
            let resolved_plan_source = resolved_docs.plan_source;
            let resolved_spec_source = resolved_docs.spec_source;

            // Canonical consuming `tasks` entry validation boundary: validate every resolved
            // `(plan, spec)` pair (direct, forwarded `inputs`, or child `exports`) against
            // adoption-level scope rules and `spec-covers-plan` BEFORE preparing worktrees or
            // materializing proof files.
            if let Some(lvl) = state.effective_level {
                let level = yunta_domain::ingestion::AdoptionLevel::from_u8(lvl);
                if let Err(refusal) = crate::tools::validate::validate_adoption_level_0_tasks(
                    level,
                    &plan,
                    &state.config,
                ) {
                    engine.append_next_event(
                        run_id,
                        Actor::engine(),
                        EventBody::NodeFailed {
                            node,
                            visit,
                            failure: Failure::Document {
                                output: OutputName::parse("tasks")
                                    .unwrap_or_else(|_| OutputName::example()),
                                problems: vec![refusal.why],
                            },
                            retry_at: None,
                        },
                    )?;
                    return Ok(false);
                }
                if let Err(errs) = yunta_domain::ingestion::validate_adoption_level_2_tasks(
                    level,
                    &plan,
                    state.merge_repair_item_id.is_some(),
                ) {
                    engine.append_next_event(
                        run_id,
                        Actor::engine(),
                        EventBody::NodeFailed {
                            node,
                            visit,
                            failure: Failure::Document {
                                output: OutputName::parse("tasks")
                                    .unwrap_or_else(|_| OutputName::example()),
                                problems: errs,
                            },
                            retry_at: None,
                        },
                    )?;
                    return Ok(false);
                }
            }
            if let Some(ref spec_doc) = accepted_spec {
                if let Err(refusal) =
                    crate::tools::validate::validate_spec_against_plan(spec_doc, &plan)
                {
                    engine.append_next_event(
                        run_id,
                        Actor::engine(),
                        EventBody::NodeFailed {
                            node,
                            visit,
                            failure: Failure::Document {
                                output: OutputName::parse("spec")
                                    .unwrap_or_else(|_| OutputName::example()),
                                problems: vec![refusal.why],
                            },
                            retry_at: None,
                        },
                    )?;
                    return Ok(false);
                }
                if let Some(lvl) = state.effective_level {
                    let level = yunta_domain::ingestion::AdoptionLevel::from_u8(lvl);
                    if let Err(refusal) = crate::tools::validate::validate_adoption_level_0_spec(
                        level,
                        spec_doc,
                        &state.config,
                    ) {
                        engine.append_next_event(
                            run_id,
                            Actor::engine(),
                            EventBody::NodeFailed {
                                node,
                                visit,
                                failure: Failure::Document {
                                    output: OutputName::parse("spec")
                                        .unwrap_or_else(|_| OutputName::example()),
                                    problems: vec![refusal.why],
                                },
                                retry_at: None,
                            },
                        )?;
                        return Ok(false);
                    }
                }
            }

            // Seed already-closed tasks from the exact `(plan, spec)` binding boundary so retries
            // continue from the first unclosed task while re-running tasks whenever a plan or spec
            // (explicit or implicit) is replaced or invalidated.
            let plan_origin = resolved_docs.plan_origin;
            let spec_origin = resolved_docs.spec_origin;
            let binding_seq = resolved_docs.binding_seq;
            let mut closed_ids: BTreeSet<String> = BTreeSet::new();
            for ev in events {
                if ev.seq.get() > binding_seq {
                    if let EventBody::TaskClosed {
                        node: tnode,
                        task,
                        passed: true,
                        plan_digest: closed_plan,
                        plan_origin: closed_plan_origin,
                        spec_digest: closed_spec,
                        spec_origin: closed_spec_origin,
                        ..
                    } = &ev.body
                    {
                        let plan_ok = closed_plan.as_ref().is_none_or(|d| {
                            d == &plan_digest
                                && match (plan_origin, *closed_plan_origin) {
                                    (Some(a), Some(b)) => a == b,
                                    _ => true,
                                }
                        });
                        let spec_ok = match (&spec_digest, closed_spec) {
                            (Some(expected), Some(actual)) => {
                                expected == actual
                                    && match (spec_origin, *closed_spec_origin) {
                                        (Some(a), Some(b)) => a == b,
                                        _ => true,
                                    }
                            }
                            (None, None) => true,
                            (Some(_), None) if closed_plan.is_none() => true,
                            _ => false,
                        };
                        if tnode == &node && plan_ok && spec_ok {
                            closed_ids.insert(task.to_string());
                        }
                    }
                }
            }
            let waves = topological_task_waves(&plan);
            let max_parallel = match tasks_node.concurrency {
                Concurrency::Fixed(n) => usize::try_from(n.max(1)).unwrap_or(1),
                Concurrency::Auto => {
                    usize::try_from(state.config.limits.parallel_sessions.max(1)).unwrap_or(1)
                }
            };

            let mut current_head = base_commit;

            for wave in waves {
                let pending_wave: Vec<TaskItem> = wave
                    .into_iter()
                    .filter(|t| !closed_ids.contains(t.id.as_str()))
                    .collect();
                if pending_wave.is_empty() {
                    continue;
                }
                let plan_events = events
                    .iter()
                    .position(|e| e.seq.get() > binding_seq)
                    .and_then(|start| events.get(start..))
                    .unwrap_or_default();
                // Tree ownership survives a provider restart, independently of a native handle.
                // A run without isolation metadata may have a manually restored checkout.
                // Earlier `TaskStarted` events lacking `binding_seq` derive their worktree label
                // from the latest global `DocumentAccepted(Tasks)` sequence at that start and
                // retain that identity across subsequent resumes and repairs.
                let mut global_tasks_doc_seq: u64 = 0;
                let mut prior_tree_seqs: BTreeMap<&TaskId, u64> = BTreeMap::new();
                let mut saved = BTreeMap::new();
                for event in events {
                    if let EventBody::DocumentAccepted {
                        doc_kind: DocumentKind::Tasks,
                        ..
                    } = &event.body
                    {
                        global_tasks_doc_seq = event.seq.get();
                    }
                    if event.seq.get() <= binding_seq {
                        continue;
                    }
                    match &event.body {
                        EventBody::TaskStarted {
                            node: n,
                            task,
                            base_commit,
                            isolated,
                            repair,
                            binding_seq: ev_binding_seq,
                            ..
                        } if *n == node => {
                            let tree_seq = match ev_binding_seq {
                                Some(bs) => {
                                    if *bs != binding_seq && prior_tree_seqs.get(task) != Some(bs) {
                                        continue;
                                    }
                                    *bs
                                }
                                None => {
                                    let seq = saved
                                        .get(task)
                                        .map(|(_, _, s)| *s)
                                        .unwrap_or(global_tasks_doc_seq);
                                    prior_tree_seqs.insert(task, seq);
                                    seq
                                }
                            };
                            let label = task_tree_label(tree_seq, &node, task);
                            if *isolated
                                || engine
                                    .workspace()
                                    .task_tree_path(run_id.as_str(), &label)
                                    .symlink_metadata()
                                    .is_ok()
                            {
                                saved.insert(
                                    task,
                                    (base_commit.as_str(), repair.as_ref(), tree_seq),
                                );
                            }
                        }
                        EventBody::TaskClosed {
                            node: n,
                            task,
                            passed: true,
                            ..
                        } if *n == node => {
                            // A closed task's isolated worktree was already integrated and removed.
                            saved.remove(task);
                            prior_tree_seqs.remove(task);
                        }
                        _ => {}
                    }
                }
                let saved_base = |task: &TaskItem| saved.get(&task.id).map(|(base, _, _)| *base);
                for chunk in pending_wave.chunks(max_parallel) {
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
                                false,
                                Some(binding_seq),
                                &runners,
                                load_person_config,
                                tasks_node,
                                &node_secrets,
                                &mcp_hosts,
                                plan_events,
                            ))
                            .await?;
                            match res {
                                TaskRunResult::Closed {
                                    commit: new_head,
                                    live_session,
                                } => {
                                    if let Some(open) = live_session {
                                        open.close(engine).await?;
                                    }
                                    if let Some(head) = new_head {
                                        current_head = head;
                                    }
                                    closed_ids.insert(task.id.to_string());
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
                        let mut prepared_trees: Vec<(TaskItem, PathBuf)> =
                            Vec::with_capacity(chunk.len());
                        for task in chunk {
                            let tree_seq = saved.get(&task.id).map_or(binding_seq, |(_, _, s)| *s);
                            let task_label = task_tree_label(tree_seq, &node, &task.id);
                            let prepared = match saved.get(&task.id).copied() {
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
                                    Some(saved.get(&task.id).map_or(binding_seq, |(_, _, s)| *s)),
                                    &runners,
                                    load_person_config,
                                    tasks_node,
                                    &node_secrets,
                                    &mcp_hosts,
                                    plan_events,
                                ))
                            })
                            .collect();
                        let results = futures_util::future::join_all(futs).await;
                        // Partition results so every live task session stays open until integrated
                        // (allowing warm in-session repair on conflict/regression) and is always
                        // closed cleanly on every exit path.
                        let mut pending: Vec<(
                            &TaskItem,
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
                        let mut early_return: Option<Result<bool, ProtocolError>> = None;
                        for idx in 0..pending.len() {
                            // Parked also covers an external stop or shutdown. Only a live
                            // run can integrate a sibling that finished before the pause.
                            if let Some(result) = integration_interrupted(engine, run_id) {
                                early_return = Some(result);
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
                                    early_return = Some(Err(err));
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
                                                if let Some(open) = live_session.take() {
                                                    open.teardown_without_event(engine).await;
                                                }
                                                early_return = Some(result);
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
                                        let mut infrastructure = None;
                                        if conflict_detail.is_none() {
                                            let integration_prep = engine
                                                .events_for_run(run_id)
                                                .and_then(|fresh_events| {
                                                    let accepted_contested =
                                                        collect_accepted_contested_criteria(
                                                            &fresh_events,
                                                        );
                                                    let mut guards_to_verify =
                                                        super::session::collect_closed_task_guards(
                                                            engine,
                                                            &fresh_events,
                                                        )
                                                        .map_err(|err| {
                                                            ProtocolError::new(
                                                                ErrorCode::Internal,
                                                                Some("evidence_error"),
                                                                format!(
                                                                    "cannot reconstruct closed-task guards for integration: {err}"
                                                                ),
                                                            )
                                                        })?;
                                                    guards_to_verify.push(
                                                        super::session::ClosedTaskGuard {
                                                            task: task.clone(),
                                                            plan_digest: Some(plan_digest.clone()),
                                                            plan_lineage:
                                                                super::DocLineage::from_opt_origin(
                                                                    plan_origin,
                                                                ),
                                                            spec_digest: spec_digest.clone(),
                                                            spec_lineage:
                                                                super::DocLineage::from_opt_origin(
                                                                    spec_origin,
                                                                ),
                                                            spec: accepted_spec.clone(),
                                                            scope: node.parent(),
                                                        },
                                                    );
                                                    Ok((guards_to_verify, accepted_contested))
                                                });
                                            let (guards_to_verify, accepted_contested) =
                                                match integration_prep {
                                                    Ok(v) => v,
                                                    Err(err) => {
                                                        if integrated != prev_head {
                                                            // best-effort: roll back run tree on evidence error.
                                                            let _ =
                                                                engine.workspace().reset_tree_hard(
                                                                    &run_tree, &prev_head,
                                                                );
                                                        }
                                                        if let Some(open) = live_session.take() {
                                                            // best-effort: close task session on error.
                                                            let _ = open.close(engine).await;
                                                        }
                                                        early_return = Some(Err(err));
                                                        break;
                                                    }
                                                };
                                            match verify_integrated_tasks_hold(
                                                engine,
                                                run_id,
                                                state,
                                                &run_tree,
                                                &guards_to_verify,
                                                &accepted_contested,
                                            )
                                            .await
                                            {
                                                Ok(IntegrationJudgment::Checked(r)) => {
                                                    regressed = r
                                                }
                                                Ok(IntegrationJudgment::Inconclusive(failure)) => {
                                                    infrastructure = Some(failure);
                                                }
                                                Err(err) => {
                                                    if integrated != prev_head {
                                                        // best-effort: roll back run tree on judge error.
                                                        let _ = engine
                                                            .workspace()
                                                            .reset_tree_hard(&run_tree, &prev_head);
                                                    }
                                                    if let Some(open) = live_session.take() {
                                                        // best-effort: close task session on error.
                                                        let _ = open.close(engine).await;
                                                    }
                                                    early_return = Some(Err(err));
                                                    break;
                                                }
                                            }
                                        }

                                        if let Some(result) =
                                            integration_interrupted(engine, run_id)
                                        {
                                            if let Some(open) = live_session.take() {
                                                open.teardown_without_event(engine).await;
                                            }
                                            early_return = Some(rollback_integration(
                                                engine,
                                                &run_tree,
                                                &prev_head,
                                                &integrated,
                                                result,
                                            ));
                                            break;
                                        }
                                        if conflict_detail.is_none()
                                            && regressed.is_empty()
                                            && infrastructure.is_none()
                                        {
                                            if let Some(open) = live_session.take() {
                                                if let Err(err) = open.close(engine).await {
                                                    early_return = Some(rollback_integration(
                                                        engine,
                                                        &run_tree,
                                                        &prev_head,
                                                        &integrated,
                                                        Err(err),
                                                    ));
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
                                                if let Some(open) = live_session.take() {
                                                    // best-effort: close task session on rollback error.
                                                    let _ = open.close(engine).await;
                                                }
                                                early_return = Some(Err(ProtocolError::new(
                                                    ErrorCode::Internal,
                                                    None,
                                                    format!(
                                                        "failed to roll back regressed integration commit: {err}"
                                                    ),
                                                )));
                                                break;
                                            }
                                        }

                                        // Attempt warm in-session repair before failing with `Failure::Merge`.
                                        if infrastructure.is_none()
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
                                                    .map_or(binding_seq, |(_, _, s)| *s);
                                                if let Err(err) = restart_for_repair(
                                                    engine,
                                                    &sess.inv,
                                                    task,
                                                    &commit,
                                                    &prev_head,
                                                    Some(repair_tree_seq),
                                                ) {
                                                    if let Some(open) = live_session.take() {
                                                        // best-effort: close after a failed checkout.
                                                        let _ = open.close(engine).await;
                                                    }
                                                    early_return = Some(Err(err));
                                                    break;
                                                }
                                                if let Err(err) = materialize_proofs(
                                                    task_tree,
                                                    task,
                                                    accepted_spec.as_ref(),
                                                    ProofCheckout::Fresh,
                                                ) {
                                                    if let Some(open) = live_session.take() {
                                                        // best-effort: release the task after a rejected proof.
                                                        let _ = open.close(engine).await;
                                                    }
                                                    early_return = Some(Err(err));
                                                    break;
                                                }
                                                let repair_guards = engine
                                                    .events_for_run(run_id)
                                                    .and_then(|repair_events| {
                                                        super::session::collect_closed_task_guards(
                                                            engine,
                                                            &repair_events,
                                                        )
                                                        .map_err(|err| {
                                                            ProtocolError::new(
                                                                ErrorCode::Internal,
                                                                Some("evidence_error"),
                                                                format!(
                                                                    "cannot reconstruct closed-task guards for repair: {err}"
                                                                ),
                                                            )
                                                        })
                                                    });
                                                let repair_guards = match repair_guards {
                                                    Ok(g) => g,
                                                    Err(err) => {
                                                        if let Some(open) = live_session.take() {
                                                            // best-effort: close session on evidence error.
                                                            let _ = open.close(engine).await;
                                                        }
                                                        early_return = Some(Err(err));
                                                        break;
                                                    }
                                                };
                                                sess.update_for_repair(
                                                    prev_head.clone(),
                                                    repair_guards,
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
                                                    .drive_turns(engine, repair_prompt, 1)
                                                    .await
                                                {
                                                    Ok((
                                                        None,
                                                        Some(VisitOutcome::Finished {
                                                            commit_sha,
                                                            ..
                                                        }),
                                                    )) => {
                                                        commit = commit_sha
                                                            .unwrap_or_else(|| prev_head.clone());
                                                        continue;
                                                    }
                                                    Ok((
                                                        None,
                                                        Some(VisitOutcome::Failed(
                                                            failure @ Failure::Infra { .. },
                                                        )),
                                                    )) => {
                                                        infrastructure = Some(failure);
                                                    }
                                                    Ok((None, Some(VisitOutcome::Parked))) => {
                                                        if let Some(open) = live_session.take() {
                                                            // best-effort: close parked repair session.
                                                            let _ = open
                                                                .close_with_reason(engine, "parked")
                                                                .await;
                                                        }
                                                        parked.insert(task.id.clone());
                                                        early_return = Some(Ok(true));
                                                        break;
                                                    }
                                                    Ok((
                                                        None,
                                                        Some(VisitOutcome::Stopped(reason)),
                                                    )) => {
                                                        if let Some(open) = live_session.take() {
                                                            // best-effort: close stopped repair session.
                                                            let _ = open.close(engine).await;
                                                        }
                                                        early_return = Some(
                                                            emit_run_stopped(
                                                                engine, run_id, reason,
                                                            )
                                                            .map(|()| true),
                                                        );
                                                        break;
                                                    }
                                                    _ => {}
                                                }
                                            }
                                        }

                                        if let Some(open) = live_session.take() {
                                            // best-effort: close task session after exhausting integration repairs.
                                            let _ = open.close(engine).await;
                                        }
                                        early_return = Some(
                                            engine
                                                .append_next_event(
                                                    run_id,
                                                    Actor::engine(),
                                                    EventBody::NodeFailed {
                                                        node: node.clone(),
                                                        visit,
                                                        failure: infrastructure.unwrap_or_else(
                                                            || Failure::Merge {
                                                                conflicts: conflict_detail
                                                                    .into_iter()
                                                                    .collect(),
                                                                broken_criteria: regressed,
                                                            },
                                                        ),
                                                        retry_at: None,
                                                    },
                                                )
                                                .map(|()| false),
                                        );
                                        break;
                                    }

                                    if early_return.is_some() {
                                        break;
                                    }
                                    let Some(integrated) = integrated_ok else {
                                        break;
                                    };
                                    if let Some(result) = integration_interrupted(engine, run_id) {
                                        early_return = Some(rollback_integration(
                                            engine,
                                            &run_tree,
                                            &prev_head,
                                            &integrated,
                                            result,
                                        ));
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
                                        early_return = Some(rollback_integration(
                                            engine,
                                            &run_tree,
                                            &prev_head,
                                            &integrated,
                                            Err(err),
                                        ));
                                        break;
                                    }
                                    current_head = integrated;
                                    closed_ids.insert(task.id.to_string());
                                }
                                // Other completed tasks can still be integrated in plan order.
                                TaskRunResult::Parked => continue,
                                TaskRunResult::Stopped(reason) => {
                                    early_return = Some(
                                        emit_run_stopped(engine, run_id, reason).map(|()| true),
                                    );
                                    break;
                                }
                                TaskRunResult::Failed(failure) => {
                                    early_return = Some(
                                        engine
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
                                    );
                                    break;
                                }
                            }
                        }

                        // Ensure every remaining open task session in this wave is closed cleanly
                        // before removing temporary task worktrees.
                        for (_, _, rem) in pending {
                            if let Ok(TaskRunResult::Closed {
                                live_session: Some(open),
                                ..
                            }) = rem
                            {
                                if integration_interrupted(engine, run_id).is_some() {
                                    open.teardown_without_event(engine).await;
                                } else {
                                    // best-effort: release the unintegrated sibling session.
                                    let _ = open.close(engine).await;
                                }
                            }
                        }

                        // A provider stop or an error does not discharge task ownership.
                        cleanup_task_trees(engine, &prepared_trees, |t| {
                            closed_ids.contains(t.id.as_str())
                        });
                        if let Some(ret) = early_return {
                            return ret;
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
    task: &TaskItem,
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
    task: &TaskItem,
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
    prepared: &[(TaskItem, PathBuf)],
    remove: impl Fn(&TaskItem) -> bool,
) {
    for (task, tree) in prepared {
        if !remove(task) {
            continue;
        }
        // best-effort: clean up temporary isolated task worktree.
        let _ = engine.workspace().remove_tree(tree);
    }
}

enum TaskRunResult {
    Closed {
        commit: Option<String>,
        live_session: Option<Box<OpenTaskSession>>,
    },
    Parked,
    Stopped(RunStopReason),
    Failed(Failure),
}

#[allow(clippy::too_many_arguments)]
async fn run_single_plan_task(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    checked: &CheckedWorkflow,
    node: &NodePath,
    visit: u32,
    task: &TaskItem,
    plan: &TasksDocument,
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
    load_person_config: bool,
    tasks_node: &yunta_domain::workflow::TasksNode,
    node_secrets: &[yunta_domain::id::SecretName],
    mcp_hosts: &[String],
    plan_events: &[Event],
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
    let accepted_contested = collect_accepted_contested_criteria(&fresh_events);
    // Reconstruct closed-task guards across ALL active plans while preserving detached-base
    // visibility: a sibling that integrated after this worktree branched is checked at
    // integration, not against a detached base that predates the sibling's changes.
    let local_guards = if isolated_tree && base_commit != integration_head {
        match fresh_events.iter().rposition(|e| {
            matches!(
                &e.body,
                EventBody::TaskClosed { commit: Some(sha), .. }
                    | EventBody::CommitRecorded { sha, .. }
                    if sha == base_commit
            )
        }) {
            Some(cutoff) => {
                super::session::collect_closed_task_guards(engine, &fresh_events[..=cutoff])
                    .map_err(|err| {
                        ProtocolError::new(
                            ErrorCode::Internal,
                            Some("evidence_error"),
                            format!("cannot reconstruct closed-task guards for `{node}`: {err}"),
                        )
                    })?
            }
            None => Vec::new(),
        }
    } else {
        super::session::collect_closed_task_guards(engine, &fresh_events).map_err(|err| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("evidence_error"),
                format!("cannot reconstruct closed-task guards for `{node}`: {err}"),
            )
        })?
    };
    if !local_guards.is_empty() && tree.join(".git").exists() && !base_commit.is_empty() {
        let rt = engine.runtime_handle();
        for (idx, crit) in task.criteria.iter().enumerate() {
            let crit_id = format!("task:{}:c{}", task.id, idx + 1);
            if accepted_contested.is_accepted_for_plan(
                Some(plan_digest),
                plan_origin,
                spec_digest,
                spec_origin,
                node.parent().as_ref(),
                &crit_id,
            ) {
                continue;
            }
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
                    &state.config,
                    tree,
                    base_commit,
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

    let parked_resume = find_parked_resume_candidate(plan_events, node, Some(&task.id));
    let checkout = if !restored_tree && parked_resume.is_none() {
        ProofCheckout::Fresh
    } else if parked_resume.is_some()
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
    let node_timeout = checked
        .workflow
        .nodes
        .get(&node.leaf())
        .and_then(|n| n.common.timeout)
        .map(|d| Duration::from_secs(d.0.max(1)));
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

    let outcome = Box::pin(run_confined_session(
        engine,
        SessionInvocation {
            run_id: run_id.clone(),
            state: state.clone(),
            checked: checked.clone(),
            node: node.clone(),
            visit,
            node_kind: SessionNodeKind::Tasks,
            permissions: PermissionsMode::Edit,
            scope_patterns,
            granted_scope,
            tree: tree.to_path_buf(),
            base_commit: base_commit.to_string(),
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
            accepted_spec: accepted_spec.cloned(),
            accepted_spec_digest: spec_digest.cloned(),
            accepted_spec_origin: spec_origin,
            accepted_spec_session: spec_session.cloned(),
            recommended_gate_menus: BTreeMap::new(),
            node_criteria: Vec::new(),
            carried_notes,
            max_attempts: tasks_node.attempts.max(1),
            network: tasks_node.network.clone(),
            secrets: node_secrets.to_vec(),
            mcp_hosts: mcp_hosts.to_vec(),
            skills,
            load_person_config,
            max_weighted_tokens: tasks_node.max_weighted_tokens,
            spec_protected_files,
            closed_task_guards: local_guards,
            approved_judge_paths: session_approved_judge_paths(&fresh_events, Some(task), false),
            run_approved_judge_paths: collect_approved_judge_paths(&fresh_events),
            keep_open_for_integration: isolated_tree,
            repairing_integration: isolated_tree && plan_events.iter().any(|e| {
                matches!(
                    &e.body, EventBody::TaskStarted { node: owner, task: id, repair: Some(_), .. }
                        if owner == node && id == &task.id
                )
            }),
            parked_resume,
            knowledge_rag: tasks_node.knowledge_rag.clone(),
            run_starter_actor_kind: super::session::run_starter_actor_kind(&fresh_events),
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
            commit_sha,
            live_session,
            ..
        } => {
            let final_sha = commit_sha.unwrap_or_else(|| base_commit.to_string());
            if !isolated_tree {
                if let Some(open) = live_session {
                    open.close(engine).await?;
                }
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

enum IntegrationJudgment {
    Checked(Vec<String>),
    Inconclusive(Failure),
}

#[allow(clippy::too_many_arguments)]
async fn verify_integrated_tasks_hold(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    run_tree: &Path,
    guards_to_verify: &[super::session::ClosedTaskGuard],
    accepted_contested: &crate::exec_loop::AcceptedContests,
) -> Result<IntegrationJudgment, ProtocolError> {
    let mut specs = Vec::new();
    let mut gone_checks = Vec::new();
    for guard in guards_to_verify {
        for spec in task_check_specs(&guard.task, &state.config, guard.spec.as_ref()) {
            if is_non_contestable_criterion(&spec.id, spec.is_guard)
                || !accepted_contested.is_accepted_for_lineage(
                    guard.plan_digest.as_ref().map(|d| (d, guard.plan_lineage)),
                    guard.spec_digest.as_ref().map(|d| (d, guard.spec_lineage)),
                    guard.scope.as_ref(),
                    &spec.id,
                )
            {
                specs.push(spec);
            }
        }
        for g in task_gone_specs(&guard.task) {
            if !accepted_contested.is_accepted_for_lineage(
                guard.plan_digest.as_ref().map(|d| (d, guard.plan_lineage)),
                None,
                guard.scope.as_ref(),
                &g.0,
            ) {
                gone_checks.push(g);
            }
        }
    }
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
                has_proof_files: false,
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
        let report = judge_specs_with_command_specs(
            engine,
            JudgmentPhase::Work,
            &specs,
            run_tree,
            &sess_dir,
            &format!("int-{run_id}-{nonce}"),
            Some("integrate"),
            &state.config,
            Some(&env_bindings),
            state.config.limits.judgment_timeout(),
            0,
        )
        .await?;

        for v in report.verdicts {
            if let Some(failure) = super::closing::inconclusive_check(&v) {
                return Ok(IntegrationJudgment::Inconclusive(failure));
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

fn topological_task_waves(plan: &TasksDocument) -> Vec<Vec<TaskItem>> {
    let shape_owner: BTreeMap<&str, &TaskId> = plan
        .shapes
        .iter()
        .map(|s| (s.name.as_str(), &s.owner))
        .collect();
    let mut remaining: BTreeMap<TaskId, (TaskItem, BTreeSet<TaskId>)> = BTreeMap::new();
    for task in &plan.tasks {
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
        engine.shutdown_async().await;
        assert!(matches!(
            integration_interrupted(&engine, &second.id),
            Some(Ok(true))
        ));
    }

    #[test]
    fn fresh_proofs_replace_tracked_files_but_restored_edits_survive_rejection() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path();
        let task = TasksDocument::example().tasks.pop().unwrap();
        let spec = SpecDocument::example();
        let proof = spec.tasks.get(&task.id).unwrap().files.first().unwrap();
        let path = tree.join(&proof.path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "tracked").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let home = tempfile::tempdir().unwrap();
        let git = yunta_workspace::git::HermeticGit::new(home.path().to_owned()).unwrap();
        git.run(tree, &["init", "-b", "main"]).unwrap();
        let base = git
            .commit_all(tree, "Track the original proof")
            .unwrap()
            .unwrap();
        materialize_proofs(tree, &task, Some(&spec), ProofCheckout::Fresh).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), proof.content);
        git.run(tree, &["restore", "--", &proof.path]).unwrap();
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
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o755);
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
