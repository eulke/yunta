//! Real `Step::RunAgent` execution loop and core confined session driver:
//! per-session proxy & 17-tool Unix server, live provider streaming, token cap
//! enforcement, cross-provider `quota_exhausted` handover, and closing judgment.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use yunta_contract::rules::{refusal, RuleId};
use yunta_contract::tools::{tools_for_session, RunTool, SessionNodeKind, SessionToolContext};
use yunta_domain::check::CheckedWorkflow;
use yunta_domain::config::{AskPolicy, LoadsPolicy};
use yunta_domain::document::{DocumentKind, SpecDocument, TaskItem, TasksDocument};
use yunta_domain::event::{
    Actor, Event, EventBody, Failure, SessionFailureCause as DomainSessionFailureCause,
    StopReason as RunStopReason,
};
use yunta_domain::fold::RunState;
use yunta_domain::id::{
    Digest, GateId, NodePath, OptionId, OutputName, RunId, SessionId, StepId, StepKind,
};
use yunta_domain::workflow::{NodeCriterion, NodeKind, OutputType, PermissionsMode};
use yunta_exec::prompt::HandoverDigest;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::KnowledgeResolveParams;
use yunta_protocol::views::VoiceMessage;
use yunta_providers::port::{
    DefaultPolicyBroker, PolicyBroker, Session, SessionEnd, SessionEvent, SessionFailureCause,
    SessionSpec, StopReason as ProviderStopReason, Turn, Usage,
};
use yunta_providers::skills::SkillSpec;
use yunta_sandbox::hardlink::verify_no_hardlink_aliases;
use yunta_sandbox::proxy::EgressProxy;

use crate::engine::Engine;
use crate::exec_loop::closing::{
    collect_findings_json, effective_session_scope, eval_criterion_command,
    evaluate_closing_judgment, run_live_check, ClosingVerdict,
};
use crate::exec_loop::confinement::{
    bind_session_proxy_with_policy_and_extra_private, build_session_confinement,
    exemptible_protected_patterns, expand_protected_paths_with_judges,
    hard_unconditional_protected_patterns, resolve_declared_secrets_with_patterns,
    SessionConfinementInput,
};
use crate::exec_loop::judge::{emit_run_stopped, ensure_run_tree_leased};
use crate::exec_loop::prompt::{
    build_compiled_visit_prompt, build_handover_digest, build_parked_resume_turn_prompt,
    build_system_rules, collect_carried_notes, collect_recommended_gate_menus,
    collect_resolved_parked_context, find_parked_resume_candidate, load_and_render_prompt,
    load_node_skills, resolve_context_reads, resolve_runner_chain, resolve_scope_patterns,
    ParkedResumeCandidate, ResolvedRunner,
};
use crate::exec_loop::{
    collect_approved_judge_paths, compute_run_changed_paths, effective_inline_limit,
    next_temp_nonce, short_run_id, LiveSessionHandle, MAX_STORED_OUTPUT_BYTES,
};
use crate::tools::session_handler::{
    CarriedNoteInfo, CommandEvalTarget, SessionRunToolHandler, SessionToolRuntime, SessionToolState,
};
use crate::tools::RunToolServer;

/// Maximum extra steering turns honored inside a single session visit before capping.
const MAX_STEERING_TURNS: u32 = 16;

/// Safe upper bound on Unix domain socket path bytes (staying below macOS `SUN_LEN` = 104).
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 96;

/// Milliseconds per second used when parsing bare-integer relative `retry-after` hints.
const MS_PER_SECOND: i64 = 1_000;
/// Threshold above which a bare integer `come_back_at` value is treated as epoch milliseconds
/// rather than a relative duration in seconds.
const EPOCH_MS_THRESHOLD: i64 = 1_000_000_000_000;

fn parse_retry_after_timestamp(
    raw: &str,
    now: yunta_domain::id::Timestamp,
) -> yunta_domain::id::Timestamp {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return now;
    }
    if let Ok(num) = trimmed.parse::<i64>() {
        if num >= EPOCH_MS_THRESHOLD {
            return yunta_domain::id::Timestamp::from_millis(num);
        }
        return yunta_domain::id::Timestamp::from_millis(
            now.as_millis()
                .saturating_add(num.max(0).saturating_mul(MS_PER_SECOND)),
        );
    }
    if let Ok(span) = trimmed.to_ascii_lowercase().parse::<jiff::Span>() {
        if !span.is_negative() {
            if let Ok(dur) = span.to_duration(jiff::SpanRelativeTo::days_are_24_hours()) {
                let delta_ms = i64::try_from(dur.as_millis()).unwrap_or(i64::MAX);
                return yunta_domain::id::Timestamp::from_millis(
                    now.as_millis().saturating_add(delta_ms),
                );
            }
        }
    }
    if let Ok(ts) = trimmed.parse::<jiff::Timestamp>() {
        return yunta_domain::id::Timestamp::from_millis(ts.as_millisecond());
    }
    if let Ok(http_time) = httpdate::parse_http_date(trimmed) {
        if let Ok(ts) = jiff::Timestamp::try_from(http_time) {
            return yunta_domain::id::Timestamp::from_millis(ts.as_millisecond());
        }
    }
    now
}

/// Executes `Step::RunAgent` with confined session(s), voice streaming, fallback handover,
/// context reads, skill delivery, notes enforcement, and closing judgment.
pub async fn execute_run_agent(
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
    let NodeKind::Agent(agent_node) = &wf_node.kind else {
        return Err(ProtocolError::invalid(
            "node_kind",
            format!("node `{node}` is not an agent node"),
        ));
    };

    let writes_tree = agent_node.permissions == PermissionsMode::Edit;
    if writes_tree
        && state.effective_level == Some(0)
        && state.config.workspace.test_paths.is_empty()
    {
        return Err(ProtocolError::refused(
            "adoption_level_0_test_paths_required",
            "Adoption Level 0 (repro_only) requires non-empty `workspace.test_paths`",
        ));
    }
    let closed_task_guards = collect_closed_task_guards(engine, events).map_err(|err| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("evidence_error"),
            format!("cannot reconstruct closed-task guards for `{node}`: {err}"),
        )
    })?;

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

    ensure_run_tree_leased(engine, run_id, state, &node, writes_tree)?;
    let tree = engine.resolve_tree_for_run(run_id);

    let prompt_body = match load_and_render_prompt(
        engine,
        run_id,
        state,
        checked,
        Some(&node),
        agent_node.prompt.as_ref(),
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
    let node_timeout = wf_node
        .common
        .timeout
        .map(|d| Duration::from_secs(d.0.max(1)));
    let node_ask = if agent_node.ask == Some(yunta_domain::config::AskPolicy::Always)
        || checked.workflow.defaults.ask == Some(yunta_domain::config::AskPolicy::Always)
        || state.config.default_ask == yunta_domain::config::AskPolicy::Always
    {
        Some(yunta_domain::config::AskPolicy::Always)
    } else {
        agent_node.ask.or(checked.workflow.defaults.ask)
    };
    let node_attributes: BTreeMap<String, Vec<String>> = agent_node
        .attributes
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let allows_protected_proposal = agent_node.allows_protected_proposal.clone();
    let run_changed = compute_run_changed_paths(engine, &tree, &state.base_sha);
    let scope_patterns = if writes_tree && state.effective_level == Some(0) {
        state.config.workspace.test_paths.clone()
    } else {
        resolve_scope_patterns(
            agent_node.scope.as_ref().map(|(_, s)| s),
            &state.config,
            &run_changed,
        )
    };
    let (granted_scope, decision_resolutions) =
        collect_resolved_parked_context(engine, events, &node, None);
    let parked_resume = find_parked_resume_candidate(events, &node, None);
    let recommended_gate_menus =
        collect_recommended_gate_menus(&checked.workflow, node.leaf().as_str());
    let active_nodes = yunta_domain::scheduler::active_walk_nodes(state, checked);
    let resolved_docs = crate::exec_loop::prompt::latest_plan_and_spec_with_digests(
        engine,
        events,
        node.parent().as_ref(),
        Some(&active_nodes),
        None,
        None,
    );
    let (accepted_plan_digest, accepted_plan_session, accepted_plan) = match resolved_docs.plan {
        Some((d, sess, p)) => (Some(d), sess, Some(p)),
        None => (None, None, None),
    };
    let (accepted_spec_digest, accepted_spec_session, accepted_spec) = match resolved_docs.spec {
        Some((d, sess, s)) => (Some(d), sess, Some(s)),
        None => (None, None, None),
    };
    let accepted_plan_origin = resolved_docs.plan_origin;
    let accepted_spec_origin = resolved_docs.spec_origin;
    let accepted_plan_source = resolved_docs.plan_source;
    let accepted_spec_source = resolved_docs.spec_source;
    let carried_notes = collect_carried_notes(
        engine,
        run_id,
        events,
        state,
        checked,
        &node,
        None,
        accepted_plan_digest
            .as_ref()
            .zip(accepted_plan.as_ref())
            .map(|(d, p)| (d, accepted_plan_origin, accepted_plan_source.as_ref(), p)),
        accepted_spec_digest
            .as_ref()
            .zip(accepted_spec.as_ref())
            .map(|(d, s)| (d, accepted_spec_origin, accepted_spec_source.as_ref(), s)),
    );
    let context_sections = resolve_context_reads(
        engine,
        run_id,
        state,
        events,
        checked,
        &tree,
        &agent_node.context,
        None,
    )
    .await;
    let skills = load_node_skills(engine, state, checked, &agent_node.skills, None);
    let load_person_config = !engine.is_remote_mode()
        && agent_node
            .loads
            .or(checked.workflow.defaults.loads)
            .unwrap_or(state.config.default_loads)
            == LoadsPolicy::Person;
    let mcp_hosts: Vec<String> = agent_node
        .mcp
        .iter()
        .filter_map(|m| state.config.mcp.get(m))
        .flat_map(|cfg| cfg.hosts.iter().cloned())
        .collect();
    let mut secrets = agent_node.secrets.clone();
    for m in &agent_node.mcp {
        if let Some(mcfg) = state.config.mcp.get(m) {
            secrets.extend(mcfg.secrets.iter().cloned());
        }
    }
    // Agent nodes (including `scope: tree` nodes such as `fix-findings`) never receive write
    // exemptions for `config.judges`; only planners inspect `run_approved_judge_paths` for `submit`.
    let run_approved_judge_paths = collect_approved_judge_paths(events);
    let starter_actor_kind = run_starter_actor_kind(events);
    let declared_outputs: BTreeMap<OutputName, OutputType> =
        wf_node.declared_outputs().into_iter().collect();

    // Multi-runner read-only agent node (`runners: [a, b, ...]`) launches one confined
    // session per declared runner concurrently over the shared read-only tree.
    if agent_node.runners.len() > 1 {
        let futs: Vec<_> = agent_node
            .runners
            .iter()
            .map(|runner_name| {
                let chain = resolve_runner_chain(state, events, Some(runner_name));
                Box::pin(run_confined_session(
                    engine,
                    SessionInvocation {
                        run_id: run_id.clone(),
                        state: state.clone(),
                        checked: checked.clone(),
                        node: node.clone(),
                        visit,
                        node_kind: SessionNodeKind::Agent,
                        permissions: agent_node.permissions,
                        scope_patterns: scope_patterns.clone(),
                        granted_scope: granted_scope.clone(),
                        tree: tree.clone(),
                        base_commit: base_commit.clone(),
                        runners: chain,
                        prompt_body: prompt_body.clone(),
                        context_sections: context_sections.clone(),
                        decision_resolutions: decision_resolutions.clone(),
                        declared_outputs: declared_outputs.clone(),
                        plan_self: false,
                        current_task: None,
                        accepted_plan: accepted_plan.clone(),
                        accepted_plan_digest: accepted_plan_digest.clone(),
                        accepted_plan_origin,
                        accepted_plan_session: accepted_plan_session.clone(),
                        accepted_spec: accepted_spec.clone(),
                        accepted_spec_digest: accepted_spec_digest.clone(),
                        accepted_spec_origin,
                        accepted_spec_session: accepted_spec_session.clone(),
                        recommended_gate_menus: recommended_gate_menus.clone(),
                        node_criteria: agent_node.criteria.clone(),
                        carried_notes: carried_notes.clone(),
                        max_attempts: agent_node.attempts.max(1),
                        network: agent_node.network.clone(),
                        secrets: secrets.clone(),
                        mcp_hosts: mcp_hosts.clone(),
                        skills: skills.clone(),
                        load_person_config,
                        max_weighted_tokens: agent_node.max_weighted_tokens,
                        spec_protected_files: Vec::new(),
                        closed_task_guards: Vec::new(),
                        approved_judge_paths: BTreeSet::new(),
                        run_approved_judge_paths: run_approved_judge_paths.clone(),
                        keep_open_for_integration: false,
                        repairing_integration: false,
                        parked_resume: None,
                        knowledge_rag: agent_node.knowledge_rag.clone(),
                        run_starter_actor_kind: starter_actor_kind,
                        node_timeout,
                        node_ask,
                        node_attributes: node_attributes.clone(),
                        allows_protected_proposal: allows_protected_proposal.clone(),
                    },
                ))
            })
            .collect();
        let outcomes = futures_util::future::join_all(futs).await;
        let mut merged_outputs = BTreeMap::new();
        for res in outcomes {
            match res? {
                VisitOutcome::Finished { outputs, .. } => {
                    merged_outputs.extend(outputs);
                }
                VisitOutcome::Parked => return Ok(true),
                VisitOutcome::Stopped(reason) => {
                    emit_run_stopped(engine, run_id, reason)?;
                    return Ok(true);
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
                    return Ok(false);
                }
            }
        }
        engine.append_next_event(
            run_id,
            Actor::engine(),
            EventBody::NodeFinished {
                node,
                visit,
                outputs: merged_outputs,
            },
        )?;
        return Ok(false);
    }

    let runners = resolve_runner_chain(
        state,
        events,
        agent_node
            .runner
            .as_ref()
            .or_else(|| agent_node.runners.first())
            .or(checked.workflow.defaults.runner.as_ref()),
    );

    let outcome = Box::pin(run_confined_session(
        engine,
        SessionInvocation {
            run_id: run_id.clone(),
            state: state.clone(),
            checked: checked.clone(),
            node: node.clone(),
            visit,
            node_kind: SessionNodeKind::Agent,
            permissions: agent_node.permissions,
            scope_patterns,
            granted_scope,
            tree: tree.clone(),
            base_commit: base_commit.clone(),
            runners,
            prompt_body,
            context_sections,
            decision_resolutions,
            declared_outputs,
            plan_self: false,
            current_task: None,
            accepted_plan,
            accepted_plan_digest,
            accepted_plan_origin,
            accepted_plan_session,
            accepted_spec,
            accepted_spec_digest,
            accepted_spec_origin,
            accepted_spec_session,
            recommended_gate_menus,
            node_criteria: agent_node.criteria.clone(),
            carried_notes,
            max_attempts: agent_node.attempts.max(1),
            network: agent_node.network.clone(),
            secrets,
            mcp_hosts,
            skills,
            load_person_config,
            max_weighted_tokens: agent_node.max_weighted_tokens,
            spec_protected_files: Vec::new(),
            closed_task_guards,
            approved_judge_paths: BTreeSet::new(),
            run_approved_judge_paths,
            keep_open_for_integration: false,
            repairing_integration: false,
            parked_resume,
            knowledge_rag: agent_node.knowledge_rag.clone(),
            run_starter_actor_kind: starter_actor_kind,
            node_timeout,
            node_ask,
            node_attributes,
            allows_protected_proposal,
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

/// Closed task guard paired with the exact plan, spec, and workflow scope it was closed under
/// so downstream writer closing/live checks preserve per-closure spec tests and contest isolation.
#[derive(Clone)]
pub(crate) struct ClosedTaskGuard {
    pub(crate) task: TaskItem,
    pub(crate) plan_digest: Option<Digest>,
    pub(crate) plan_lineage: super::DocLineage,
    pub(crate) spec_digest: Option<Digest>,
    pub(crate) spec_lineage: super::DocLineage,
    pub(crate) spec: Option<SpecDocument>,
    pub(crate) scope: Option<NodePath>,
}

#[derive(Clone)]
pub(crate) struct SessionInvocation {
    pub(crate) run_id: RunId,
    pub(crate) state: RunState,
    pub(crate) checked: CheckedWorkflow,
    pub(crate) node: NodePath,
    pub(crate) visit: u32,
    pub(crate) node_kind: SessionNodeKind,
    pub(crate) permissions: PermissionsMode,
    pub(crate) scope_patterns: Vec<String>,
    /// Prior `ScopeDecided` grants carried across retries/visits, preserved even under `plan: self`.
    pub(crate) granted_scope: Vec<String>,
    pub(crate) tree: PathBuf,
    pub(crate) base_commit: String,
    pub(crate) runners: Vec<ResolvedRunner>,
    pub(crate) prompt_body: String,
    pub(crate) context_sections: String,
    pub(crate) decision_resolutions: Vec<String>,
    pub(crate) declared_outputs: BTreeMap<OutputName, OutputType>,
    pub(crate) plan_self: bool,
    pub(crate) current_task: Option<TaskItem>,
    pub(crate) accepted_plan: Option<TasksDocument>,
    pub(crate) accepted_plan_digest: Option<Digest>,
    pub(crate) accepted_plan_origin: Option<u64>,
    pub(crate) accepted_plan_session: Option<SessionId>,
    pub(crate) accepted_spec: Option<SpecDocument>,
    pub(crate) accepted_spec_digest: Option<Digest>,
    pub(crate) accepted_spec_origin: Option<u64>,
    pub(crate) accepted_spec_session: Option<SessionId>,
    pub(crate) recommended_gate_menus: BTreeMap<GateId, BTreeSet<OptionId>>,
    pub(crate) node_criteria: Vec<NodeCriterion>,
    pub(crate) carried_notes: Vec<CarriedNoteInfo>,
    pub(crate) max_attempts: u32,
    pub(crate) network: Option<yunta_domain::workflow::NetworkSpec>,
    pub(crate) secrets: Vec<yunta_domain::id::SecretName>,
    pub(crate) mcp_hosts: Vec<String>,
    pub(crate) skills: Vec<SkillSpec>,
    pub(crate) load_person_config: bool,
    pub(crate) max_weighted_tokens: Option<u64>,
    pub(crate) spec_protected_files: Vec<PathBuf>,
    pub(crate) closed_task_guards: Vec<ClosedTaskGuard>,
    /// Exact judge paths permitted for writes during this session (empty for non-task agent nodes).
    pub(crate) approved_judge_paths: BTreeSet<String>,
    /// Run-level judge paths already approved via `JudgeChange` (used by planners during `submit`).
    pub(crate) run_approved_judge_paths: BTreeSet<String>,
    pub(crate) keep_open_for_integration: bool,
    pub(crate) repairing_integration: bool,
    pub(crate) parked_resume: Option<ParkedResumeCandidate>,
    pub(crate) knowledge_rag: Vec<yunta_domain::id::SourceId>,
    pub(crate) run_starter_actor_kind: yunta_domain::event::ActorKind,
    pub(crate) node_timeout: Option<Duration>,
    pub(crate) node_ask: Option<AskPolicy>,
    pub(crate) node_attributes: BTreeMap<String, Vec<String>>,
    pub(crate) allows_protected_proposal: Vec<String>,
}

/// Extracts the `ActorKind` from the initial `RunCreated` event (fail-closed `ActorKind::Engine`).
pub(crate) fn run_starter_actor_kind(events: &[Event]) -> yunta_domain::event::ActorKind {
    events
        .iter()
        .find(|ev| matches!(ev.body, EventBody::RunCreated { .. }))
        .map_or(yunta_domain::event::ActorKind::Engine, |ev| ev.actor.kind)
}

pub(crate) fn collect_closed_task_guards(
    engine: &Engine,
    events: &[Event],
) -> Result<Vec<ClosedTaskGuard>, String> {
    let active = crate::exec_loop::judge::collect_active_plans_and_closed_tasks(engine, events);
    if !active.evidence_errors.is_empty() {
        return Err(active.evidence_errors.join("; "));
    }
    let mut guards = Vec::new();
    for entry in active.plans {
        for task in &entry.plan.tasks {
            let Some(closures) = entry.closed_task_bindings.get(task.id.as_str()) else {
                continue;
            };
            for binding in closures {
                let (spec, spec_digest, spec_lineage) = match binding {
                    crate::exec_loop::judge::ClosedTaskSpecBinding::Exact(sd) => (
                        sd.as_ref()
                            .and_then(|(d, _)| active.spec_docs.get(d).cloned()),
                        sd.as_ref().map(|(d, _)| d.clone()),
                        sd.as_ref()
                            .map_or(super::DocLineage::UniqueHistorical, |(_, lin)| *lin),
                    ),
                    crate::exec_loop::judge::ClosedTaskSpecBinding::LegacyFallback => (
                        entry.default_spec.clone(),
                        entry.default_spec_digest.clone(),
                        entry
                            .default_spec_lineage
                            .unwrap_or(super::DocLineage::UniqueHistorical),
                    ),
                };
                guards.push(ClosedTaskGuard {
                    task: task.clone(),
                    plan_digest: Some(entry.plan_digest.clone()),
                    plan_lineage: entry.plan_lineage,
                    spec_digest,
                    spec_lineage,
                    spec,
                    scope: entry.scope.clone(),
                });
            }
        }
    }
    Ok(guards)
}

/// Live confined task session kept open across cherry-pick and integration judgment so
/// merge conflicts or integration regressions can be repaired in-session with warm context.
pub(crate) struct OpenTaskSession {
    pub(crate) inv: SessionInvocation,
    live_check_ctx: Arc<Mutex<(String, Vec<ClosedTaskGuard>)>>,
    session_id: SessionId,
    runner_name: String,
    provider_id: yunta_domain::id::ProviderId,
    is_auto_model: bool,
    recorded_model: String,
    model_resolved_logged: bool,
    writes_tree: bool,
    redactor: yunta_sandbox::env::SecretRedactor,
    session: Session,
    proxy: Option<EgressProxy>,
    _tool_server: RunToolServer,
    tool_state: Arc<Mutex<SessionToolState>>,
    steer_inbox: Arc<Mutex<VecDeque<(String, Digest, bool)>>>,
    turn_ordinal: u32,
    attempt: u32,
    steering_turns: u32,
    session_usage: Usage,
    run_token_cap: u64,
    session_token_cap: u64,
    voice_seq: u64,
    last_response_text: String,
    last_green_criteria: Vec<String>,
    last_red_criteria: Vec<String>,
    degraded_caps_logged: BTreeSet<String>,
}

fn live_run_weighted_tokens(engine: &Engine, run_id: &RunId, fallback: u64) -> u64 {
    engine
        .events_for_run(run_id)
        .map(|evs| {
            evs.iter().fold(0u64, |acc, ev| match &ev.body {
                EventBody::TurnFinished { usage, .. } => acc.saturating_add(usage.weighted_tokens),
                _ => acc,
            })
        })
        .unwrap_or(fallback)
}

impl OpenTaskSession {
    /// Synchronizes the session invocation and live `check` tool context when a warm
    /// integration repair rebases the task onto a newer run head with updated guards.
    pub(crate) fn update_for_repair(
        &mut self,
        base_commit: String,
        closed_task_guards: Vec<ClosedTaskGuard>,
    ) {
        self.inv.base_commit = base_commit.clone();
        self.inv.repairing_integration = true;
        self.inv.closed_task_guards = closed_task_guards.clone();
        if let Ok(mut ctx) = self.live_check_ctx.lock() {
            *ctx = (base_commit, closed_task_guards);
        }
    }

    fn check_token_caps(
        &self,
        engine: &Engine,
        in_flight_turn_weighted: u64,
    ) -> Option<SessionFailureCause> {
        let sess_used = self.session_usage.weighted_tokens;
        if self.session_token_cap > 0 && sess_used > self.session_token_cap {
            return Some(SessionFailureCause::CapExceeded {
                cap: "tokens".to_string(),
                used: sess_used,
                limit: self.session_token_cap,
            });
        }
        let persisted_run_used = live_run_weighted_tokens(
            engine,
            &self.inv.run_id,
            self.inv.state.tokens.weighted_tokens,
        );
        let run_used = persisted_run_used.saturating_add(in_flight_turn_weighted);
        let base_run_cap = engine
            .fold_run_state(&self.inv.run_id)
            .map(|s| s.effective_token_cap())
            .unwrap_or(self.run_token_cap);
        let effective_run_cap = match engine
            .active_policy()
            .and_then(|p| p.max_tokens_per_run)
            .filter(|&c| c > 0)
        {
            Some(org_cap) if base_run_cap > 0 => base_run_cap.min(org_cap),
            Some(org_cap) => org_cap,
            None => base_run_cap,
        };
        if effective_run_cap > 0 && run_used > effective_run_cap {
            return Some(SessionFailureCause::CapExceeded {
                cap: "tokens".to_string(),
                used: run_used,
                limit: effective_run_cap,
            });
        }
        None
    }

    /// Drives provider turns starting from `initial_prompt` until closing judgment passes,
    /// the session parks, attempts exhaust, or a fallback-eligible failure occurs.
    pub(crate) async fn drive_turns(
        &mut self,
        engine: &Engine,
        initial_prompt: String,
        max_closing_attempts: u32,
    ) -> Result<(Option<SessionFailureCause>, Option<VisitOutcome>), ProtocolError> {
        let mut next_turn_prompt = initial_prompt;
        let mut local_attempts = 0u32;
        let deadline = self
            .inv
            .node_timeout
            .map(|dur| tokio::time::Instant::now() + dur);

        loop {
            // Stop immediately during graceful daemon shutdown without writing failure or stop events.
            if engine.is_shutting_down() {
                return Ok((None, Some(VisitOutcome::Parked)));
            }
            // Stop immediately if the run was externally stopped, finished, or closed.
            if let Ok(latest) = engine.fold_run_state(&self.inv.run_id) {
                if latest.status == yunta_domain::event::RunStatus::Stopped
                    || latest.status.is_final()
                {
                    return Ok((None, Some(VisitOutcome::Parked)));
                }
            }
            let project_id = self
                .inv
                .state
                .project
                .as_ref()
                .map_or("default", yunta_domain::id::ProjectId::as_str);
            if engine
                .check_turn_spend_ceiling(&self.inv.run_id, project_id)
                .is_err()
            {
                return Ok((
                    None,
                    Some(VisitOutcome::Stopped(RunStopReason::Cap {
                        cap: yunta_domain::event::CapKind::Tokens,
                    })),
                ));
            }
            self.turn_ordinal = self.turn_ordinal.saturating_add(1);
            let drained_steers: Vec<(String, Digest)> = self
                .steer_inbox
                .lock()
                .map(|mut q| {
                    q.drain(..)
                        .filter(|(m, _, _)| !m.trim().is_empty())
                        .map(|(m, d, _)| (m, d))
                        .collect()
                })
                .unwrap_or_default();
            let mut turn_prompt = next_turn_prompt.clone();
            let mut carried_digests = Vec::with_capacity(drained_steers.len());
            if !drained_steers.is_empty() {
                turn_prompt.push_str("\n\n### Person Steering Messages\n");
                for (m, d) in drained_steers {
                    turn_prompt.push_str("- ");
                    turn_prompt.push_str(&m);
                    turn_prompt.push('\n');
                    carried_digests.push(d);
                }
            }
            let step = StepId::derive(
                &self.inv.node,
                self.inv.visit,
                self.inv.current_task.as_ref().map(|t| &t.id),
                StepKind::Turn,
                self.turn_ordinal,
            );
            engine.append_next_event(
                &self.inv.run_id,
                Actor::engine(),
                EventBody::TurnStarted {
                    session: self.session_id.clone(),
                    step,
                    carried_messages: carried_digests,
                },
            )?;

            if let Err(err) = self
                .session
                .control
                .send(Turn {
                    id: format!("turn-{}", self.turn_ordinal),
                    prompt: turn_prompt,
                })
                .await
            {
                if engine.is_shutting_down() {
                    return Ok((None, Some(VisitOutcome::Parked)));
                }
                return Ok((
                    None,
                    Some(VisitOutcome::Failed(Failure::Session {
                        cause: DomainSessionFailureCause::RefusedFinal {
                            detail: format!("cannot send turn to `{}`: {err}", self.runner_name),
                        },
                    })),
                ));
            }

            let mut turn_usage = Usage::default();
            let mut turn_stop: Option<ProviderStopReason> = None;
            let mut terminal_fail: Option<SessionFailureCause> = None;

            while let Some(ev) = if let Some(dl) = deadline {
                match tokio::time::timeout_at(dl, self.session.events.recv()).await {
                    Ok(ev) => ev,
                    Err(_) => {
                        // best-effort: signal interrupt to provider when node timeout expires.
                        let _ = self.session.control.interrupt().await;
                        let limit_secs = self.inv.node_timeout.map_or(0, |d| d.as_secs());
                        terminal_fail = Some(SessionFailureCause::CapExceeded {
                            cap: "wall_time".to_string(),
                            used: limit_secs,
                            limit: limit_secs,
                        });
                        None
                    }
                }
            } else {
                self.session.events.recv().await
            } {
                match ev {
                    SessionEvent::Voice { delta } => {
                        self.voice_seq = self.voice_seq.saturating_add(1);
                        engine.emit_voice(VoiceMessage {
                            run_id: self.inv.run_id.clone(),
                            session_id: self.session_id.clone(),
                            seq: self.voice_seq,
                            turn: Some(self.turn_ordinal),
                            kind: "voice".to_string(),
                            text: self.redactor.redact(&delta),
                        });
                    }
                    SessionEvent::ToolActivity {
                        tool,
                        phase,
                        detail,
                        ..
                    } => {
                        self.voice_seq = self.voice_seq.saturating_add(1);
                        let phase_label = match phase {
                            yunta_providers::port::ToolPhase::Started => "started",
                            yunta_providers::port::ToolPhase::Finished { is_error: true } => {
                                "error"
                            }
                            yunta_providers::port::ToolPhase::Finished { is_error: false } => {
                                "finished"
                            }
                        };
                        let clean_tool = self.redactor.redact(&tool);
                        let clean_detail = detail
                            .map(|d| format!(": {}", self.redactor.redact(&d)))
                            .unwrap_or_default();
                        let txt = format!("{clean_tool} ({phase_label}){clean_detail}");
                        engine.emit_voice(VoiceMessage {
                            run_id: self.inv.run_id.clone(),
                            session_id: self.session_id.clone(),
                            seq: self.voice_seq,
                            turn: Some(self.turn_ordinal),
                            kind: "tool".to_string(),
                            text: txt,
                        });
                    }
                    SessionEvent::Usage(u) => {
                        turn_usage.saturating_add_assign(u);
                        self.session_usage.saturating_add_assign(u);
                        if terminal_fail.is_none() {
                            if let Some(cap_fail) =
                                self.check_token_caps(engine, turn_usage.weighted_tokens)
                            {
                                // best-effort: signal interrupt to provider when token cap is reached.
                                let _ = self.session.control.interrupt().await;
                                terminal_fail = Some(cap_fail);
                            }
                        }
                    }
                    SessionEvent::CapabilityDegraded(deg) => {
                        if self.degraded_caps_logged.insert(deg.capability.clone()) {
                            // best-effort: record advisory capability degradation event.
                            let _ = engine.append_next_event(
                                &self.inv.run_id,
                                Actor::engine(),
                                EventBody::CapabilityDegraded {
                                    session: self.session_id.clone(),
                                    capability: deg.capability,
                                    why: deg.reason,
                                },
                            );
                        }
                    }
                    SessionEvent::ModelResolved { model } => {
                        let trimmed = model.trim();
                        if !trimmed.is_empty() {
                            engine.record_observed_provider_models(
                                &self.inv.state.config,
                                &self.provider_id,
                                Some(trimmed),
                                self.is_auto_model,
                                &[],
                            );
                            if !self.model_resolved_logged && self.recorded_model != trimmed {
                                engine.append_next_event(
                                    &self.inv.run_id,
                                    Actor::engine(),
                                    EventBody::SessionModelResolved {
                                        session: self.session_id.clone(),
                                        model: trimmed.to_string(),
                                    },
                                )?;
                                self.recorded_model = trimmed.to_string();
                                self.model_resolved_logged = true;
                            }
                        }
                    }
                    SessionEvent::Notice { .. } | SessionEvent::Permission { .. } => {}
                    SessionEvent::TurnEnded {
                        stop_reason,
                        usage,
                        response_text,
                        ..
                    } => {
                        if let Some(u) = usage {
                            if turn_usage.is_zero() {
                                turn_usage.saturating_add_assign(u);
                                self.session_usage.saturating_add_assign(u);
                            }
                        }
                        if terminal_fail.is_none() {
                            if let Some(cap_fail) =
                                self.check_token_caps(engine, turn_usage.weighted_tokens)
                            {
                                terminal_fail = Some(cap_fail);
                            }
                        }
                        self.last_response_text = response_text;
                        turn_stop = Some(stop_reason);
                        break;
                    }
                    SessionEvent::Ended(end) => {
                        if let SessionEnd::Failed(cause) = end {
                            if terminal_fail.is_none() {
                                terminal_fail = Some(cause);
                            }
                        }
                        break;
                    }
                }
            }

            // Re-check graceful daemon shutdown right after the turn stream ends so an
            // in-flight `shutdown_async` interrupt/close never writes `TurnFinished`,
            // `NodeFailed`, `SessionLost`, or loops into a steering turn.
            if engine.is_shutting_down() {
                return Ok((None, Some(VisitOutcome::Parked)));
            }

            // Re-check run status right after the turn stream ends so an external
            // `run.close` or `run.stop` never hits `RunFinalized` on `TurnFinished`,
            // never loops on `ProviderStopReason::Interrupted`, and never runs closing judgment.
            if let Ok(latest) = engine.fold_run_state(&self.inv.run_id) {
                if latest.status.is_final() {
                    return Ok((None, Some(VisitOutcome::Parked)));
                }
                if latest.status == yunta_domain::event::RunStatus::Stopped {
                    let stop_str = match &turn_stop {
                        Some(ProviderStopReason::EndTurn) => "end_turn".to_string(),
                        Some(ProviderStopReason::Interrupted) => "interrupted".to_string(),
                        Some(ProviderStopReason::MaxTokens) => "max_tokens".to_string(),
                        Some(ProviderStopReason::Error { message }) => format!("error: {message}"),
                        None => "ended".to_string(),
                    };
                    // best-effort: record final turn usage while run log is still non-final.
                    let _ = engine.append_next_event(
                        &self.inv.run_id,
                        Actor::engine(),
                        EventBody::TurnFinished {
                            session: self.session_id.clone(),
                            usage: turn_usage.to_token_totals(),
                            stop_reason: stop_str,
                        },
                    );
                    engine.record_turn_spend(
                        &self.inv.run_id,
                        self.inv
                            .state
                            .project
                            .as_ref()
                            .map_or("default", yunta_domain::id::ProjectId::as_str),
                        turn_usage.weighted_tokens,
                        (!self.recorded_model.is_empty()).then_some(self.recorded_model.as_str()),
                    );
                    return Ok((None, Some(VisitOutcome::Parked)));
                }
            }

            let stop_str = match &turn_stop {
                Some(ProviderStopReason::EndTurn) => "end_turn".to_string(),
                Some(ProviderStopReason::Interrupted) => "interrupted".to_string(),
                Some(ProviderStopReason::MaxTokens) => "max_tokens".to_string(),
                Some(ProviderStopReason::Error { message }) => format!("error: {message}"),
                None => "ended".to_string(),
            };
            engine.append_next_event(
                &self.inv.run_id,
                Actor::engine(),
                EventBody::TurnFinished {
                    session: self.session_id.clone(),
                    usage: turn_usage.to_token_totals(),
                    stop_reason: stop_str,
                },
            )?;
            engine.record_turn_spend(
                &self.inv.run_id,
                self.inv
                    .state
                    .project
                    .as_ref()
                    .map_or("default", yunta_domain::id::ProjectId::as_str),
                turn_usage.weighted_tokens,
                (!self.recorded_model.is_empty()).then_some(self.recorded_model.as_str()),
            );

            if terminal_fail.is_none() {
                while let Ok(buffered) = self.session.events.try_recv() {
                    if let SessionEvent::Ended(SessionEnd::Failed(cause)) = buffered {
                        terminal_fail = Some(cause);
                        break;
                    }
                }
            }
            if terminal_fail.is_none() {
                if let Some(ProviderStopReason::Error { message }) = &turn_stop {
                    terminal_fail = Some(yunta_providers::port::classify_provider_error(message));
                } else if turn_stop.is_none() {
                    terminal_fail = Some(SessionFailureCause::Died {
                        exit_code: None,
                        stderr_tail: "provider session ended before completing turn".to_string(),
                    });
                }
            }

            if let Some(cause) = terminal_fail {
                match cause {
                    SessionFailureCause::QuotaExhausted { .. }
                    | SessionFailureCause::RefusedAuthentication { .. } => {
                        return Ok((Some(cause), None));
                    }
                    SessionFailureCause::Limit { come_back_at, .. } => {
                        let now = engine.now();
                        let ts = come_back_at
                            .as_deref()
                            .map(|s| parse_retry_after_timestamp(s, now))
                            .unwrap_or(now);
                        return Ok((
                            None,
                            Some(VisitOutcome::Stopped(RunStopReason::ProviderLimit {
                                come_back_at: ts,
                            })),
                        ));
                    }
                    SessionFailureCause::CapExceeded { cap, used, limit } => {
                        let kind = match cap.as_str() {
                            "wall_time" => yunta_domain::event::CapKind::WallTime,
                            "memory" => yunta_domain::event::CapKind::Memory,
                            "processes" => yunta_domain::event::CapKind::Processes,
                            "disk" => yunta_domain::event::CapKind::Disk,
                            "visits" => yunta_domain::event::CapKind::Visits,
                            "depth" => yunta_domain::event::CapKind::Depth,
                            _ => yunta_domain::event::CapKind::Tokens,
                        };
                        return Ok((
                            None,
                            Some(VisitOutcome::Failed(Failure::Cap {
                                cap: kind,
                                used,
                                allowed: limit,
                            })),
                        ));
                    }
                    other => {
                        let domain_cause = match other {
                            SessionFailureCause::Silent => DomainSessionFailureCause::Silent,
                            SessionFailureCause::Died {
                                exit_code,
                                stderr_tail,
                            } => {
                                if stderr_tail.is_empty() {
                                    DomainSessionFailureCause::Died
                                } else {
                                    let code_str = exit_code
                                        .map_or_else(|| "signal".to_string(), |c| c.to_string());
                                    DomainSessionFailureCause::RefusedFinal {
                                        detail: format!(
                                            "process exited (code {code_str}): {stderr_tail}"
                                        ),
                                    }
                                }
                            }
                            SessionFailureCause::ProtocolError { message } => {
                                DomainSessionFailureCause::RefusedFinal { detail: message }
                            }
                            _ => DomainSessionFailureCause::Died,
                        };
                        return Ok((
                            None,
                            Some(VisitOutcome::Failed(Failure::Session {
                                cause: domain_cause,
                            })),
                        ));
                    }
                }
            }

            if self
                .tool_state
                .lock()
                .ok()
                .and_then(|g| g.parked_decision.clone())
                .is_some()
            {
                return Ok((None, Some(VisitOutcome::Parked)));
            }

            let has_queued_steer = self
                .steer_inbox
                .lock()
                .map(|q| !q.is_empty())
                .unwrap_or(false);
            if (matches!(turn_stop, Some(ProviderStopReason::Interrupted)) || has_queued_steer)
                && self.steering_turns < MAX_STEERING_TURNS
            {
                self.steering_turns = self.steering_turns.saturating_add(1);
                if has_queued_steer {
                    next_turn_prompt =
                        "Continue based on the person steering messages below.".to_string();
                    continue;
                }
                if matches!(turn_stop, Some(ProviderStopReason::Interrupted)) {
                    next_turn_prompt =
                        "Your previous turn was interrupted. Wait for or follow updated instructions and complete the visit."
                            .to_string();
                    continue;
                }
            }
            if matches!(turn_stop, Some(ProviderStopReason::MaxTokens)) {
                self.attempt = self.attempt.saturating_add(1);
                local_attempts = local_attempts.saturating_add(1);
                if local_attempts < max_closing_attempts {
                    next_turn_prompt = "Your previous turn was truncated at `max_tokens`. Continue and finish the remaining work before ending your turn.".to_string();
                    continue;
                }
                return Ok((
                    None,
                    Some(VisitOutcome::Failed(Failure::Session {
                        cause: DomainSessionFailureCause::RefusedFinal {
                            detail:
                                "provider turn truncated at `max_tokens` limit before completing work"
                                    .to_string(),
                        },
                    })),
                ));
            }

            self.attempt = self.attempt.saturating_add(1);
            local_attempts = local_attempts.saturating_add(1);
            let closing = Box::pin(evaluate_closing_judgment(
                engine,
                &self.inv,
                &self.session_id,
                self.attempt,
                &self.tool_state,
                &mut self.last_green_criteria,
                &mut self.last_red_criteria,
            ))
            .await?;

            match closing {
                ClosingVerdict::Passed { needs_commit } => {
                    let commit_sha = if needs_commit
                        && self.writes_tree
                        && self.inv.tree.join(".git").exists()
                    {
                        let ignored_markers =
                            yunta_sandbox::bwrap::active_markers_under(&self.inv.tree);
                        match engine.workspace().engine_commit_excluding(
                            &self.inv.tree,
                            self.inv.run_id.as_str(),
                            self.inv.node.as_str(),
                            &format!("yunta: complete {}", self.inv.node.as_str()),
                            &ignored_markers,
                            self.inv.repairing_integration,
                        ) {
                            Ok(commit) => commit,
                            Err(err @ yunta_workspace::git::WorkspaceError::ConflictMarkers) => {
                                if local_attempts < max_closing_attempts {
                                    next_turn_prompt = err.to_string();
                                    continue;
                                }
                                return Ok((
                                    None,
                                    Some(VisitOutcome::Failed(Failure::Merge {
                                        conflicts: vec![err.to_string()],
                                        broken_criteria: Vec::new(),
                                    })),
                                ));
                            }
                            Err(err) => {
                                return Err(ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("workspace"),
                                    err.to_string(),
                                ))
                            }
                        }
                    } else {
                        None
                    };
                    // Preserve edits on their recorded base until the run integrates them.
                    // A repair or shutdown can pause even after the task commit is created.
                    if self.inv.keep_open_for_integration && commit_sha.is_some() {
                        engine
                            .workspace()
                            .git()
                            .run(&self.inv.tree, &["reset", "--mixed", &self.inv.base_commit])
                            .map_err(|err| {
                                ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("workspace"),
                                    err.to_string(),
                                )
                            })?;
                    }
                    let outputs = self
                        .tool_state
                        .lock()
                        .map(|g| g.accepted_outputs.clone())
                        .unwrap_or_default();
                    return Ok((
                        None,
                        Some(VisitOutcome::Finished {
                            outputs,
                            commit_sha,
                            live_session: None,
                        }),
                    ));
                }
                ClosingVerdict::Retryable { feedback, failure } => {
                    if local_attempts < max_closing_attempts {
                        next_turn_prompt = feedback;
                        continue;
                    }
                    return Ok((None, Some(VisitOutcome::Failed(failure))));
                }
                ClosingVerdict::Terminal(failure) => {
                    return Ok((None, Some(VisitOutcome::Failed(failure))));
                }
            }
        }
    }

    /// Cleanly terminates the live provider session, proxy, and tool socket and records
    /// `EventBody::SessionClosed`.
    pub(crate) async fn close(self, engine: &Engine) -> Result<(), ProtocolError> {
        self.close_with_reason(engine, "completed").await
    }

    /// Releases local provider handle, egress proxy, and tool server without
    /// appending any event (used when the run has already been finalized externally).
    pub(crate) async fn teardown_without_event(mut self, engine: &Engine) {
        engine.unregister_live_session(&self.session_id);
        // best-effort: close provider session process during cleanup.
        let _ = self.session.control.close().await;
        if let Some(p) = self.proxy.take() {
            p.close().await;
        }
        drop(self._tool_server);
    }

    /// Terminates the live provider session with an explicit close `reason`,
    /// persisting any provider `resume_handle` learned during the session.
    pub(crate) async fn close_with_reason(
        mut self,
        engine: &Engine,
        reason: &str,
    ) -> Result<(), ProtocolError> {
        let resume_handle = self.session.control.resume_handle();
        engine.unregister_live_session(&self.session_id);
        // best-effort: close provider session process during cleanup.
        let _ = self.session.control.close().await;
        let hosts_used: Vec<String> = if let Some(p) = self.proxy.take() {
            let stats = p.close().await;
            stats.bytes_by_host.into_keys().collect()
        } else {
            Vec::new()
        };
        drop(self._tool_server);
        engine.append_next_event(
            &self.inv.run_id,
            Actor::engine(),
            EventBody::SessionClosed {
                session: self.session_id,
                reason: reason.to_string(),
                hosts_used,
                resume_handle,
            },
        )
    }

    /// Terminates a lost provider session cleanly and records `EventBody::SessionLost`.
    async fn close_lost(
        mut self,
        engine: &Engine,
        cause_label: String,
    ) -> Result<(), ProtocolError> {
        engine.unregister_live_session(&self.session_id);
        // best-effort: close provider session process during fallback handover.
        let _ = self.session.control.close().await;
        if let Some(p) = self.proxy.take() {
            p.close().await;
        }
        drop(self._tool_server);
        engine.append_next_event(
            &self.inv.run_id,
            Actor::engine(),
            EventBody::SessionLost {
                session: self.session_id,
                cause: cause_label,
            },
        )
    }
}

pub(crate) enum VisitOutcome {
    Finished {
        outputs: BTreeMap<OutputName, Value>,
        commit_sha: Option<String>,
        live_session: Option<Box<OpenTaskSession>>,
    },
    Parked,
    Stopped(RunStopReason),
    Failed(Failure),
}

pub(crate) async fn run_confined_session(
    engine: &Engine,
    inv: SessionInvocation,
) -> Result<VisitOutcome, ProtocolError> {
    let mut handover: Option<HandoverDigest> = None;
    let mut last_stop_reason = RunStopReason::QuotaExhausted;

    let active_policy = engine.active_policy();
    // Enforce organization policy on the primary runner before materializing knowledge to disk.
    if let (Some(pol), Some(first_runner)) = (active_policy.as_ref(), inv.runners.first()) {
        if let Err((rule, msg)) = pol.check_provider_and_model(
            first_runner.provider_id.as_str(),
            first_runner.model.as_deref(),
        ) {
            return Ok(VisitOutcome::Failed(Failure::Session {
                cause: DomainSessionFailureCause::RefusedFinal {
                    detail: format!("[{rule}] {msg}"),
                },
            }));
        }
    }

    // Materialize authorized project/org knowledge once into `runs/<run>/ro/knowledge.md`.
    let knowledge_ro_dir = engine
        .data_dir()
        .join("runs")
        .join(inv.run_id.as_str())
        .join("ro");
    let project_id = inv
        .state
        .project
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_else(|| "default".to_string());
    let rag_attributes: BTreeMap<String, Value> = inv
        .node_attributes
        .iter()
        .map(|(k, vals)| (k.clone(), serde_json::json!(vals)))
        .collect();
    let kb_res = engine.knowledge().materialize_for_run_with_auth(
        &knowledge_ro_dir,
        &KnowledgeResolveParams {
            project_id: Some(project_id.clone()),
            actor_groups: Vec::new(),
            attributes: inv.node_attributes.clone(),
            budget_bytes: None,
        },
        Some(engine.workspace().git()),
        || engine.remote_git_auth(),
    );
    let materialized_knowledge = kb_res.ok();
    let has_on_demand_knowledge = engine
        .knowledge()
        .sources()
        .is_ok_and(|sources| !sources.is_empty())
        || (!inv.knowledge_rag.is_empty() && engine.rag().sources().is_ok_and(|s| !s.is_empty()));

    let redaction_patterns = active_policy
        .as_ref()
        .map_or(&[][..], |p| p.redaction_patterns.as_slice());
    for (runner_idx, runner) in inv.runners.iter().enumerate() {
        // Authoritative fail-closed organization policy enforcement right before opening
        // every provider session (primary, fallback hops, and `run.resume --runner` overrides).
        if let Some(pol) = active_policy.as_ref() {
            if let Err((rule, msg)) =
                pol.check_provider_and_model(runner.provider_id.as_str(), runner.model.as_deref())
            {
                return Ok(VisitOutcome::Failed(Failure::Session {
                    cause: DomainSessionFailureCause::RefusedFinal {
                        detail: format!("[{rule}] {msg}"),
                    },
                }));
            }
        }

        let mut all_secret_names = inv.secrets.clone();
        all_secret_names.extend(runner.provider_secrets.iter().cloned());
        let (resolved_secrets, _) = resolve_declared_secrets_with_patterns(
            &inv.state.config,
            &all_secret_names,
            redaction_patterns,
        );
        engine.remember_redaction_secrets(resolved_secrets.values().cloned());
        let mut base_secret_vals = engine.collect_redaction_secrets();
        base_secret_vals.extend(resolved_secrets.values().cloned());
        let redactor =
            yunta_sandbox::env::SecretRedactor::with_patterns(base_secret_vals, redaction_patterns);

        let mut pending_native_handle: Option<String> = None;
        let mut pending_degraded_why: Option<String> = None;
        if runner_idx == 0 && handover.is_none() {
            if let Some(cand) = &inv.parked_resume {
                let model_matches = if cand.runner_name.is_some() {
                    cand.requested_model == runner.model
                } else {
                    runner.model.is_none()
                        || cand.model == runner.model.as_deref().unwrap_or("default")
                };
                if cand.provider == runner.provider_id && model_matches {
                    if let Some(handle) = cand
                        .resume_handle
                        .as_deref()
                        .map(str::trim)
                        .filter(|h| !h.is_empty())
                    {
                        pending_native_handle = Some(handle.to_string());
                    } else {
                        pending_degraded_why = Some(format!(
                            "parked session `{}` recorded no resume handle; opened fresh session over intact worktree",
                            cand.session_id
                        ));
                        handover = Some(build_handover_digest(
                            engine,
                            &inv,
                            &runner.name,
                            "parked session resumed without handle",
                            &[],
                            &[],
                            "",
                        ));
                    }
                } else {
                    handover = Some(build_handover_digest(
                        engine,
                        &inv,
                        cand.provider.as_str(),
                        "parked session resumed on different runner",
                        &[],
                        &[],
                        "",
                    ));
                }
            }
        }

        loop {
            let resume_handle = pending_native_handle.take();
            let attempted_native_resume = resume_handle.is_some();

            let session_id = engine.next_session_id();
            let short_run = short_run_id(&inv.run_id);
            let sess_nonce = next_temp_nonce();
            let sess_dir = engine
                .data_dir()
                .join("r")
                .join(short_run)
                .join("s")
                .join(format!("{sess_nonce}"));
            tokio::fs::create_dir_all(&sess_dir)
                .await
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;

            // Build the authorized run-tool list from the node's session context.
            let tool_ctx = SessionToolContext {
                node_kind: inv.node_kind,
                permissions: inv.permissions,
                has_outputs: !inv.declared_outputs.is_empty(),
                plan_self: inv.plan_self,
                has_criteria: !inv.node_criteria.is_empty()
                    || inv
                        .current_task
                        .as_ref()
                        .is_some_and(|t| !t.criteria.is_empty()),
                carries_notes: !inv.carried_notes.is_empty(),
                has_on_demand_knowledge,
                is_planner: inv
                    .declared_outputs
                    .values()
                    .any(|t| *t == OutputType::Document(DocumentKind::Tasks))
                    || inv.plan_self,
                is_spec_writer: inv
                    .declared_outputs
                    .values()
                    .any(|t| *t == OutputType::Document(DocumentKind::Spec)),
                is_recommender: inv
                    .declared_outputs
                    .values()
                    .any(|t| *t == OutputType::Document(DocumentKind::Recommendation)),
            };
            let offered_specs = tools_for_session(&tool_ctx);
            let allowed_tools: Vec<RunTool> = offered_specs.iter().map(|s| s.tool).collect();

            // Build live policy broker: hard unconditional roots + `org_paths_deny` + `spec` files
            // are never exempt; `config.judges` and project-only `paths_deny` exempt ONLY the exact
            // human-approved `approved_judge_paths`.
            let mut uncond_patterns = hard_unconditional_protected_patterns(&inv.state.config);
            let exemptible_patterns = exemptible_protected_patterns(&inv.state.config);
            let mut spec_rel_paths = Vec::new();
            for sp in &inv.spec_protected_files {
                if let Ok(rel) = sp.strip_prefix(&inv.tree) {
                    let rel_s = rel.to_string_lossy().replace('\\', "/");
                    uncond_patterns.push(rel_s.clone());
                    spec_rel_paths.push(rel_s);
                }
            }
            let mut protected_paths = expand_protected_paths_with_judges(
                &inv.tree,
                &inv.state.config,
                &inv.approved_judge_paths,
            );
            for sp in &inv.spec_protected_files {
                protected_paths.push(sp.clone());
            }
            verify_no_hardlink_aliases(&protected_paths).map_err(|err| {
                ProtocolError::refused("protected_hardlink_alias", err.to_string())
            })?;

            let writes_tree =
                inv.permissions == PermissionsMode::Edit || inv.node_kind == SessionNodeKind::Tasks;
            let broker_patterns = if writes_tree {
                let mut pats = inv.scope_patterns.clone();
                if inv.state.effective_level == Some(0) {
                    for g in &inv.granted_scope {
                        if crate::tools::validate::scope_pattern_contained_in(
                            g,
                            &inv.state.config.workspace.test_paths,
                        ) {
                            pats.push(g.clone());
                        }
                    }
                    pats.retain(|p| {
                        crate::tools::validate::scope_pattern_contained_in(
                            p,
                            &inv.state.config.workspace.test_paths,
                        )
                    });
                } else {
                    pats.extend(inv.granted_scope.iter().cloned());
                }
                pats
            } else {
                Vec::new()
            };
            let approved_judge_list: Vec<String> =
                inv.approved_judge_paths.iter().cloned().collect();
            let policy = Arc::new(
                DefaultPolicyBroker::new(inv.tree.clone(), &broker_patterns, protected_paths, true)
                    .and_then(|b| b.with_protected_patterns(&uncond_patterns))
                    .and_then(|b| b.with_judge_patterns(&exemptible_patterns, &approved_judge_list))
                    .map(|b| {
                        b.with_command_policy(
                            &inv.state.config.permissions.commands_allow,
                            &inv.state.config.permissions.commands_deny,
                        )
                    })
                    .map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("policy"), e.to_string())
                    })?,
            );

            let initial_tool_state = if inv.parked_resume.is_some() {
                let run_events = engine.events_for_run(&inv.run_id).unwrap_or_default();
                super::prompt::hydrate_parked_tool_state(
                    engine.blobs().as_ref(),
                    &run_events,
                    &inv.node,
                    inv.current_task.as_ref().map(|t| &t.id),
                    &inv.declared_outputs,
                    inv.plan_self,
                )
            } else {
                SessionToolState::default()
            };
            let tool_state = Arc::new(Mutex::new(initial_tool_state));
            let rt_handle = tokio::runtime::Handle::current();

            // Wire callbacks for all 17 run tools against live engine state.
            let engine_ref = engine.runtime_handle();
            let run_id_ev = inv.run_id.clone();
            let session_plan = inv.checked.clone();
            let expected_reopen_parent = inv.node.parent();
            let append_event = Arc::new(move |body: EventBody| {
                if let EventBody::DecisionOpened {
                    decision_kind: yunta_domain::event::DecisionKind::Reopen,
                    node,
                    menu,
                    ..
                } = &body
                {
                    if node.parent() != expected_reopen_parent {
                        return Err("reopen target must belong to the requesting workflow frame"
                            .to_string());
                    }
                    let events = engine_ref
                        .events_for_run(&run_id_ev)
                        .map_err(|e| e.to_string())?;
                    let state = events
                        .iter()
                        .fold(RunState::default(), yunta_domain::fold::fold);
                    let (scoped_state, local_gate_node) = match node.parent() {
                        Some(call_path) => {
                            let Some(frame) = state.active_calls.get(&call_path) else {
                                return Err("the enclosing sub-workflow call is no longer active"
                                    .to_string());
                            };
                            (
                                yunta_domain::scheduler::project_call_state(
                                    &state, &call_path, frame,
                                ),
                                NodePath::from_node(&node.leaf()),
                            )
                        }
                        None => (state, node.clone()),
                    };
                    // A reopen request places the proposed answer before the keep choice.
                    if !menu.first().is_some_and(|target| {
                        yunta_domain::scheduler::may_request_reopen(
                            &scoped_state,
                            &session_plan,
                            &local_gate_node,
                            &target.id,
                        )
                    }) {
                        return Err(
                            "the current workflow does not offer this reopen choice".to_string()
                        );
                    }
                }
                engine_ref
                    .append_next_event(&run_id_ev, Actor::engine(), body)
                    .map_err(|e| e.to_string())
            });

            let engine_dec = engine.runtime_handle();
            let next_decision_id = Arc::new(move || engine_dec.next_decision_id());

            let engine_fid = engine.runtime_handle();
            let next_finding_id = Arc::new(move || engine_fid.next_finding_id());

            let engine_find = engine.runtime_handle();
            let run_id_find = inv.run_id.clone();
            let list_findings = Arc::new(move |include_closed: bool| {
                collect_findings_json(&engine_find, &run_id_find, include_closed)
            });

            let policy_expand = Arc::clone(&policy);
            let expand_scope = Arc::new(move |extra: &[String]| {
                policy_expand
                    .add_writable_patterns(extra)
                    .map_err(|e| e.to_string())
            });

            // Synchronous confined command evaluator for `red-at-base`, `spec-red`, `finding-fails-now`.
            let engine_cmd = engine.runtime_handle();
            let rt_cmd = rt_handle.clone();
            let run_id_cmd = inv.run_id.clone();
            let tree_cmd = inv.tree.clone();
            let base_sha_cmd = inv.state.base_sha.clone();
            let cfg_cmd = inv.state.config.clone();
            let eval_command = Arc::new(
                move |cmd: &str,
                      cmd_name: Option<&yunta_domain::id::CommandName>,
                      target: CommandEvalTarget| {
                    let cmd_owned = cmd.to_string();
                    let cmd_name_owned = cmd_name.cloned();
                    let engine_c = engine_cmd.clone();
                    let run_id_c = run_id_cmd.clone();
                    let tree_c = tree_cmd.clone();
                    let base_c = base_sha_cmd.clone();
                    let cfg_c = cfg_cmd.clone();
                    rt_cmd.block_on(async move {
                        eval_criterion_command(
                            &engine_c,
                            &run_id_c,
                            &cfg_c,
                            &tree_c,
                            &base_c,
                            &cmd_owned,
                            cmd_name_owned.as_ref(),
                            target,
                        )
                        .await
                    })
                },
            );

            // Synchronous `check` callback running live closing judgment.
            let engine_chk = engine.runtime_handle();
            let rt_chk = rt_handle.clone();
            let run_id_chk = inv.run_id.clone();
            let checked_chk = inv.checked.clone();
            let node_chk = inv.node.clone();
            let tree_chk = inv.tree.clone();
            let live_check_ctx = Arc::new(Mutex::new((
                inv.base_commit.clone(),
                inv.closed_task_guards.clone(),
            )));
            let live_check_ctx_chk = Arc::clone(&live_check_ctx);
            let cfg_chk = inv.state.config.clone();
            let scope_chk = inv.scope_patterns.clone();
            let granted_scope_chk = inv.granted_scope.clone();
            let writes_chk = writes_tree;
            let task_chk = inv.current_task.clone();
            let plan_digest_chk = inv.accepted_plan_digest.clone();
            let plan_origin_chk = inv.accepted_plan_origin;
            let spec_chk = inv.accepted_spec.clone();
            let spec_digest_chk = inv.accepted_spec_digest.clone();
            let spec_origin_chk = inv.accepted_spec_origin;
            let spec_prot_chk = inv.spec_protected_files.clone();
            let node_criteria_chk = inv.node_criteria.clone();
            let plan_self_chk = inv.plan_self;
            let approved_judges_chk = inv.approved_judge_paths.clone();
            let level0_test_paths_chk = (inv.state.effective_level == Some(0))
                .then(|| inv.state.config.workspace.test_paths.clone());
            let state_chk = Arc::clone(&tool_state);
            let live_check = Arc::new(move |filter: Option<&str>| {
                let filter_owned = filter.map(String::from);
                let engine_c = engine_chk.clone();
                let run_id_c = run_id_chk.clone();
                let checked_c = checked_chk.clone();
                let node_c = node_chk.clone();
                let tree_c = tree_chk.clone();
                let (base_c, closed_guards_c) = live_check_ctx_chk
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                let cfg_c = cfg_chk.clone();
                let scope_c = scope_chk.clone();
                let granted_c = granted_scope_chk.clone();
                let task_c = task_chk.clone();
                let plan_digest_c = plan_digest_chk.clone();
                let spec_c = spec_chk.clone();
                let spec_digest_c = spec_digest_chk.clone();
                let spec_prot_c = spec_prot_chk.clone();
                let ncrit_c = node_criteria_chk.clone();
                let approved_j_c = approved_judges_chk.clone();
                let level0_c = level0_test_paths_chk.clone();
                let st_c = Arc::clone(&state_chk);
                rt_chk.block_on(async move {
                    let (
                        extra_scope,
                        plan_self_tasks,
                        submitted_plan_digest,
                        submitted_plan_origin,
                        submitted_spec,
                        submitted_spec_digest,
                        submitted_spec_origin,
                    ) = st_c
                        .lock()
                        .map(|g| {
                            (
                                g.granted_extra_scope.clone(),
                                g.accepted_tasks.clone(),
                                g.accepted_tasks_digest.clone(),
                                g.accepted_tasks_origin,
                                g.accepted_spec.clone(),
                                g.accepted_spec_digest.clone(),
                                g.accepted_spec_origin,
                            )
                        })
                        .unwrap_or_default();
                    let resolve_submitted_origin = |dk: yunta_domain::document::DocumentKind,
                                                    d: &yunta_domain::id::Digest|
                     -> Option<u64> {
                        engine_c
                            .events_for_run(&run_id_c)
                            .ok()?
                            .iter()
                            .rev()
                            .find_map(|ev| match &ev.body {
                                EventBody::DocumentAccepted {
                                    node,
                                    doc_kind,
                                    digest,
                                    origin_seq,
                                    ..
                                } if node == &node_c && *doc_kind == dk && digest == d => {
                                    Some(origin_seq.unwrap_or(ev.seq.get()))
                                }
                                _ => None,
                            })
                    };
                    let (effective_plan_digest, effective_plan_origin) = match submitted_plan_digest
                    {
                        Some(d) => {
                            let orig = submitted_plan_origin.or_else(|| {
                                resolve_submitted_origin(
                                    yunta_domain::document::DocumentKind::Tasks,
                                    &d,
                                )
                            });
                            (Some(d), orig)
                        }
                        None => (plan_digest_c, plan_origin_chk),
                    };
                    let effective_spec = submitted_spec.or(spec_c);
                    let (effective_spec_digest, effective_spec_origin) = match submitted_spec_digest
                    {
                        Some(d) => {
                            let orig = submitted_spec_origin.or_else(|| {
                                resolve_submitted_origin(
                                    yunta_domain::document::DocumentKind::Spec,
                                    &d,
                                )
                            });
                            (Some(d), orig)
                        }
                        None => (spec_digest_c, spec_origin_chk),
                    };
                    let full_scope = effective_session_scope(
                        plan_self_chk,
                        &scope_c,
                        &granted_c,
                        plan_self_tasks.as_ref(),
                        &extra_scope,
                        level0_c.as_deref(),
                    );
                    let res = run_live_check(
                        &engine_c,
                        &run_id_c,
                        &checked_c,
                        &node_c,
                        &cfg_c,
                        &tree_c,
                        &base_c,
                        &full_scope,
                        level0_c.as_deref(),
                        writes_chk,
                        task_c.as_ref(),
                        plan_self_tasks.as_ref(),
                        effective_plan_digest.as_ref(),
                        effective_plan_origin,
                        effective_spec.as_ref(),
                        effective_spec_digest.as_ref(),
                        effective_spec_origin,
                        &closed_guards_c,
                        &spec_prot_c,
                        &ncrit_c,
                        &approved_j_c,
                        filter_owned.as_deref(),
                    )
                    .await
                    .map_err(|e| refusal(RuleId::Shape, Some(&e)))?;
                    Ok(res)
                })
            });

            let knowledge_handler = has_on_demand_knowledge.then(|| {
                SessionRunToolHandler::<yunta_store::backend::BlobBackend>::knowledge_handler(
                    Arc::clone(engine.knowledge()),
                    project_id.clone(),
                    Vec::new(),
                )
            });

            let rag_search: Option<crate::tools::session_handler::RagSearchFn> =
                has_on_demand_knowledge.then(|| {
                    let rt_for_rag = engine.runtime_handle();
                    let run_id_for_rag = inv.run_id.clone();
                    let node_for_rag = inv.node.clone();
                    let visit_for_rag = inv.visit;
                    let project_for_rag = project_id.clone();
                    let declared_rag_sources: BTreeSet<String> = inv
                        .knowledge_rag
                        .iter()
                        .map(|s| s.as_str().to_string())
                        .collect();
                    let network_is_none =
                        matches!(inv.network, Some(yunta_domain::workflow::NetworkSpec::None));
                    let node_is_edit = writes_tree
                        || !inv.secrets.is_empty()
                        || matches!(
                            inv.network,
                            Some(yunta_domain::workflow::NetworkSpec::Hosts(ref h)) if !h.is_empty()
                        )
                        || matches!(inv.network, Some(yunta_domain::workflow::NetworkSpec::Open));
                    let starter_actor_kind = inv.run_starter_actor_kind;
                    let allow_untrusted = active_policy
                        .as_ref()
                        .is_some_and(|p| p.rag_allow_untrusted_with_edit);
                    let redactor_for_rag = redactor.clone();
                    let append_for_rag = Arc::clone(&append_event);
                    let rag_attrs_for_query = rag_attributes.clone();
                    let handle_for_rag = tokio::runtime::Handle::current();
                    Arc::new(move |source_id: &str, query: &str| {
                        if !rt_for_rag.rag.has_source(source_id) {
                            return Ok(None);
                        }
                        if !declared_rag_sources.contains(source_id) {
                            return Err(yunta_contract::rules::ToolRefusal {
                                rule: yunta_contract::rules::RuleId::ToolNotOffered,
                                why: format!(
                                    "RAG source `{source_id}` is not declared in this node's `knowledge_rag` list"
                                ),
                                remedy: "only query RAG sources explicitly declared in the node's `knowledge_rag`".to_string(),
                            });
                        }
                        let step_id = yunta_domain::id::StepId::derive(
                            &node_for_rag,
                            visit_for_rag,
                            None,
                            yunta_domain::id::StepKind::SessionOpen,
                            1,
                        );
                        let ctx = crate::rag::RagQueryContext {
                            run_id: run_id_for_rag.clone(),
                            node_path: node_for_rag.clone(),
                            visit_index: visit_for_rag,
                            step_id: step_id.clone(),
                            project_id: project_for_rag.clone(),
                            actor_kind: starter_actor_kind,
                            actor_groups: Vec::new(),
                            actor_subject: None,
                            actor_oidc_token: None,
                            project_attributes: rag_attrs_for_query.clone(),
                            network_is_none,
                            node_is_edit,
                            policy_allow_untrusted_with_edit: allow_untrusted,
                            use_replay_cache: true,
                        };
                        let res = if matches!(
                            handle_for_rag.runtime_flavor(),
                            tokio::runtime::RuntimeFlavor::MultiThread
                        ) {
                            tokio::task::block_in_place(|| {
                                handle_for_rag.block_on(rt_for_rag.rag.query(
                                    source_id,
                                    query,
                                    &ctx,
                                    &redactor_for_rag,
                                    &rt_for_rag.blobs,
                                ))
                            })
                        } else {
                            let rt_clone = rt_for_rag.clone();
                            let sid_owned = source_id.to_string();
                            let query_owned = query.to_string();
                            let ctx_clone = ctx.clone();
                            let redactor_clone = redactor_for_rag.clone();
                            std::thread::spawn(move || {
                                let rt = tokio::runtime::Builder::new_current_thread()
                                    .enable_all()
                                    .build()
                                    .map_err(|e| {
                                        ProtocolError::new(
                                            ErrorCode::Internal,
                                            Some("rag_runtime"),
                                            e.to_string(),
                                        )
                                    })?;
                                rt.block_on(rt_clone.rag.query(
                                    &sid_owned,
                                    &query_owned,
                                    &ctx_clone,
                                    &redactor_clone,
                                    &rt_clone.blobs,
                                ))
                            })
                            .join()
                            .unwrap_or_else(|_| {
                                Err(ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("rag_runtime"),
                                    "RAG worker thread panicked",
                                ))
                            })
                        }
                        .map_err(|e| {
                            yunta_contract::rules::ToolRefusal {
                                rule: yunta_contract::rules::RuleId::Shape,
                                why: e.fix,
                                remedy: "verify RAG source permissions, network policy, and query"
                                    .to_string(),
                            }
                        })?;
                        let (rag_res, op, typed_source) = res;
                        // best-effort: pin RAG result blob to run GC root set.
                        let _ = yunta_store::traits::EventStore::record_object_ref(
                            &*rt_for_rag.store,
                            yunta_store::traits::ObjectRefOwner::Run,
                            run_id_for_rag.as_str(),
                            &rag_res.result_digest,
                        );
                        let item_count = u32::try_from(rag_res.chunks.len()).unwrap_or(u32::MAX);
                        // best-effort: record KnowledgeConsulted event for session RAG lookup.
                        let _ = append_for_rag(EventBody::KnowledgeConsulted {
                            node: node_for_rag.clone(),
                            visit: visit_for_rag,
                            step: step_id,
                            source_id: typed_source,
                            op,
                            query_digest: rag_res.query_digest.clone(),
                            result_digest: rag_res.result_digest.clone(),
                            item_count,
                            status: rag_res.status,
                        });
                        serde_json::to_value(rag_res).map(Some).map_err(|e| {
                            yunta_contract::rules::ToolRefusal {
                                rule: yunta_contract::rules::RuleId::Shape,
                                why: e.to_string(),
                                remedy: "retry with valid query".to_string(),
                            }
                        })
                    }) as crate::tools::session_handler::RagSearchFn
                });

            let max_object_bytes = if inv.state.config.limits.object_size.0 == 0 {
                MAX_STORED_OUTPUT_BYTES
            } else {
                inv.state.config.limits.object_size.0
            };

            let contest_rounds_used = u32::try_from(
                engine
                    .events_for_run(&inv.run_id)
                    .unwrap_or_default()
                    .iter()
                    .filter(|ev| match &ev.body {
                        EventBody::CriterionContested { node, task, .. } => {
                            node == &inv.node
                                && task.as_ref() == inv.current_task.as_ref().map(|t| &t.id)
                        }
                        _ => false,
                    })
                    .count(),
            )
            .unwrap_or(u32::MAX);

            let handler = Arc::new(SessionRunToolHandler::new(SessionToolRuntime {
                session_id: session_id.clone(),
                node: inv.node.clone(),
                visit: inv.visit,
                tree: inv.tree.clone(),
                config: inv.state.config.clone(),
                max_object_bytes,
                declared_outputs: inv.declared_outputs.clone(),
                plan_self: inv.plan_self,
                current_task: inv.current_task.clone(),
                accepted_plan: inv.accepted_plan.clone(),
                accepted_plan_digest: inv.accepted_plan_digest.clone(),
                accepted_plan_origin: inv.accepted_plan_origin,
                accepted_plan_session: inv.accepted_plan_session.clone(),
                accepted_spec: inv.accepted_spec.clone(),
                accepted_spec_digest: inv.accepted_spec_digest.clone(),
                accepted_spec_origin: inv.accepted_spec_origin,
                accepted_spec_session: inv.accepted_spec_session.clone(),
                recommended_gate_menus: inv.recommended_gate_menus.clone(),
                carried_notes: inv.carried_notes.clone(),
                spec_protected_files: spec_rel_paths,
                approved_judge_paths: inv.run_approved_judge_paths.clone(),
                effective_level: inv
                    .state
                    .effective_level
                    .map(yunta_domain::ingestion::AdoptionLevel::from_u8),
                has_tasks_exec_node: inv
                    .checked
                    .workflow
                    .nodes
                    .values()
                    .any(|n| matches!(n.kind, NodeKind::Tasks(_))),
                is_merge_repair: inv.state.merge_repair_item_id.is_some(),
                gate_approvers: inv
                    .checked
                    .workflow
                    .nodes
                    .iter()
                    .filter_map(|(id, node)| match &node.kind {
                        NodeKind::Gate(g) => Some((id.as_str().to_string(), g.approvers.clone())),
                        _ => None,
                    })
                    .collect(),
                node_ask: inv.node_ask,
                allows_protected_proposal: inv.allows_protected_proposal.clone(),
                contest_rounds_used,
                blobs: Arc::clone(engine.blobs()),
                knowledge: knowledge_handler,
                rag_search,
                append_event,
                next_decision_id,
                next_finding_id,
                eval_command,
                live_check,
                list_findings,
                expand_scope,
                state: Arc::clone(&tool_state),
            }));

            // Bind per-session tool server on a short socket path (< 104 bytes on macOS `SUN_LEN`).
            let candidate_sock = sess_dir.join("t.sock");
            let tool_sock = if candidate_sock.as_os_str().len() < MAX_UNIX_SOCKET_PATH_BYTES {
                candidate_sock
            } else {
                PathBuf::from(format!(
                    "/tmp/yunta-t-{}-{sess_nonce}.sock",
                    std::process::id()
                ))
            };
            let run_digests = engine.run_blob_digests(&inv.run_id);
            let store_for_read = engine.store_arc();
            let run_id_for_read = inv.run_id.to_string();
            let is_run_blob: crate::tools::RunBlobScopeFn = Arc::new(move |digest| {
                store_for_read
                    .is_object_scoped_to_run(&run_id_for_read, digest)
                    .unwrap_or(false)
            });
            let tool_server = RunToolServer::bind_scoped(
                &tool_sock,
                allowed_tools,
                handler,
                Arc::clone(engine.blobs()),
                run_digests,
                Some(is_run_blob),
                max_object_bytes,
                effective_inline_limit(&inv.state.config),
            )
            .await
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("tools"), e.to_string()))?;

            let effective_gateway_cap = {
                let base_cap = engine
                    .fold_run_state(&inv.run_id)
                    .map(|s| s.effective_token_cap())
                    .unwrap_or_else(|_| inv.state.effective_token_cap());
                match active_policy
                    .as_ref()
                    .and_then(|p| p.max_tokens_per_run)
                    .filter(|&c| c > 0)
                {
                    Some(org_cap) if base_cap > 0 => base_cap.min(org_cap),
                    Some(org_cap) => org_cap,
                    None => base_cap,
                }
            };
            let run_starter_actor = engine
                .events_for_run(&inv.run_id)
                .ok()
                .and_then(|evs| {
                    evs.into_iter().find_map(|ev| {
                        matches!(ev.body, EventBody::RunCreated { .. }).then_some(ev.actor.id)
                    })
                })
                .unwrap_or_else(|| "engine".to_string());
            /// Default gateway session JWT lifetime in milliseconds (`4` hours) scaled up to the run's wall/idle limits.
            const DEFAULT_GATEWAY_TTL_MS: i64 = 4 * 60 * 60 * 1_000;
            let limit_secs = inv
                .state
                .config
                .limits
                .session_wall
                .map(yunta_domain::id::DurationSpec::as_secs)
                .unwrap_or_else(|| {
                    inv.state
                        .config
                        .limits
                        .session_idle
                        .as_secs()
                        .saturating_mul(6)
                });
            let session_ttl_ms = i64::try_from(limit_secs.saturating_mul(1_000))
                .unwrap_or(DEFAULT_GATEWAY_TTL_MS)
                .max(DEFAULT_GATEWAY_TTL_MS);
            let gateway_cred = engine.mint_gateway_session_token(
                &inv.run_id,
                &session_id,
                &project_id,
                &run_starter_actor,
                runner.kind.as_str(),
                effective_gateway_cap,
                session_ttl_ms,
            );
            let mut extra_private_endpoints: Vec<(String, u16)> = Vec::new();
            let mut session_secret_vals = engine.collect_redaction_secrets();
            session_secret_vals.extend(resolved_secrets.values().cloned());
            if let Some((ref gw_url, _, ref jwt)) = gateway_cred {
                if let Ok(parsed) = url::Url::parse(gw_url) {
                    if let (Some(host), Some(port)) =
                        (parsed.host_str(), parsed.port_or_known_default())
                    {
                        extra_private_endpoints.push((
                            host.trim_start_matches('[')
                                .trim_end_matches(']')
                                .to_string(),
                            port,
                        ));
                    }
                }
                if !jwt.is_empty() {
                    session_secret_vals.push(jwt.clone());
                }
            }
            // Bind per-session egress proxy using live host `upstream_proxy` credentials
            // (redacted in persisted `RunCreated.config` so event logs never hold passwords).
            let mut proxy_config = inv.state.config.clone();
            if let Some(live_proxy) = engine.load_config().upstream_proxy {
                proxy_config.upstream_proxy = Some(live_proxy);
            }
            let proxy = bind_session_proxy_with_policy_and_extra_private(
                &sess_dir,
                super::confinement::proxy_password()?,
                Some(&runner.declaration),
                inv.network.as_ref(),
                &proxy_config,
                &inv.mcp_hosts,
                &extra_private_endpoints,
                engine.is_external_sandbox(),
                active_policy.as_ref(),
            )
            .await
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("proxy"), e))?;
            session_secret_vals.extend(proxy.iter().flat_map(EgressProxy::redaction_values));
            let session_redactor = yunta_sandbox::env::SecretRedactor::with_patterns(
                session_secret_vals,
                redaction_patterns,
            );
            let proxy_ep = proxy.as_ref().map(|p| p.endpoint().clone());

            let helper_bin = super::confinement::resolve_helper_binary();
            let mut effective_declaration = runner.declaration.clone();
            if gateway_cred.is_some() {
                // In key-through-gateway mode, strip macOS Keychain access from the provider
                // declaration so `~/Library/Keychains` remains strictly unreadable.
                let is_keychain_path = |p: &String| {
                    p == "Library/Keychains" || p == "Library/Preferences/com.apple.security.plist"
                };
                effective_declaration
                    .readable
                    .retain(|p| !is_keychain_path(p));
                effective_declaration.state.retain(|p| !is_keychain_path(p));
            }
            let mut confinement = build_session_confinement(&SessionConfinementInput {
                tree: &inv.tree,
                project_root: engine.project_root(),
                data_dir: engine.data_dir(),
                session_dir: &sess_dir,
                knowledge_ro_dir: &knowledge_ro_dir,
                session_mark: session_id.as_str(),
                step_id: Some(&format!("{}@{}", inv.node, inv.visit)),
                writable_tree: writes_tree,
                approved_judge_paths: &inv.approved_judge_paths,
                spec_protected_files: &inv.spec_protected_files,
                declaration: &effective_declaration,
                config: &inv.state.config,
                provider_env: &runner.provider_env,
                secrets: &resolved_secrets,
                proxy: proxy_ep.as_ref(),
                mcp_socket: Some(tool_server.socket_path()),
                external_sandbox: engine.is_external_sandbox(),
                helper_binary: helper_bin.clone(),
                program_override: runner.program_override.as_deref(),
                load_person_config: inv.load_person_config,
            })
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("sandbox"), e.to_string()))?;
            if let Some((ref gw_url, ref gw_header, ref jwt)) = gateway_cred {
                let gw_base = gw_url.trim_end_matches('/');
                confinement
                    .env
                    .insert("YUNTA_GATEWAY_URL".to_string(), gw_base.to_string());
                confinement
                    .env
                    .insert("YUNTA_GATEWAY_HEADER".to_string(), gw_header.clone());
                confinement
                    .env
                    .insert("YUNTA_RUN_TOKEN".to_string(), jwt.clone());
                match runner.kind {
                    yunta_providers::declaration::ProviderKind::Claude => {
                        confinement
                            .env
                            .insert("ANTHROPIC_BASE_URL".to_string(), gw_base.to_string());
                        confinement
                            .env
                            .insert("ANTHROPIC_AUTH_TOKEN".to_string(), jwt.clone());
                        confinement.env.remove("ANTHROPIC_API_KEY");
                    }
                    yunta_providers::declaration::ProviderKind::Codex => {
                        confinement
                            .env
                            .insert("OPENAI_BASE_URL".to_string(), format!("{gw_base}/v1"));
                        confinement
                            .env
                            .insert("OPENAI_API_KEY".to_string(), jwt.clone());
                    }
                    yunta_providers::declaration::ProviderKind::Acp => {
                        confinement
                            .env
                            .insert("OPENAI_BASE_URL".to_string(), format!("{gw_base}/v1"));
                        confinement
                            .env
                            .insert("OPENAI_API_KEY".to_string(), jwt.clone());
                    }
                }
            }
            let (run_env_eps, run_env_vars) = engine.active_run_env_bindings(&inv.run_id);
            super::confinement::apply_env_endpoints(&mut confinement, &run_env_eps, &run_env_vars);
            let mut denied_ports = engine.denied_loopback_ports_for_run(&inv.run_id);
            let allowed_gw_ports: Vec<u16> = extra_private_endpoints
                .iter()
                .filter(|(host, _)| {
                    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
                })
                .map(|(_, port)| *port)
                .collect();
            denied_ports.retain(|p| !allowed_gw_ports.contains(p));
            confinement.denied_loopback_ports = denied_ports;
            #[cfg(target_os = "linux")]
            if !engine.is_external_sandbox() {
                let decl_for_dirs = effective_declaration.clone();
                // best-effort: pre-create declared provider state directories before bwrap launch.
                let _ = tokio::task::spawn_blocking(move || {
                    super::confinement::ensure_provider_state_dirs(&decl_for_dirs);
                })
                .await;
            }

            let driver = (engine.provider_factory())(runner.kind);
            let session_spec = SessionSpec {
                session_id: session_id.to_string(),
                step_id: Some(format!("{}@{}", inv.node, inv.visit)),
                provider: runner.declaration.clone(),
                program_override: runner.program_override.clone(),
                extra_args: runner.extra_args.clone(),
                model: runner.model.clone(),
                effort: runner.effort.clone(),
                system_prompt: Some(build_system_rules(&offered_specs)),
                tree: inv.tree.clone(),
                session_dir: sess_dir.clone(),
                confinement,
                mcp_socket: Some(tool_server.socket_path().to_path_buf()),
                yunta_binary: helper_bin,
                skills: inv.skills.clone(),
                load_person_config: inv.load_person_config,
                resume_handle: resume_handle.clone(),
                policy: Arc::clone(&policy) as Arc<dyn PolicyBroker>,
                redactor: session_redactor.clone(),
            };

            let session = match driver.open(session_spec).await {
                Ok(s) if attempted_native_resume && !s.capabilities.resume => {
                    // best-effort: close session that does not support resume before fresh fallback.
                    let _ = s.control.close().await;
                    if let Some(p) = proxy {
                        p.close().await;
                    }
                    drop(tool_server);
                    pending_degraded_why = Some(format!(
                    "provider `{}` does not advertise resume capability; opened fresh session over intact worktree",
                    runner.name
                ));
                    handover = Some(build_handover_digest(
                        engine,
                        &inv,
                        &runner.name,
                        "provider does not support session resume",
                        &[],
                        &[],
                        "",
                    ));
                    continue;
                }
                Ok(s) => s,
                Err(err) if attempted_native_resume => {
                    if let Some(p) = proxy {
                        p.close().await;
                    }
                    drop(tool_server);
                    pending_degraded_why = Some(format!(
                    "native resume failed for `{}`: {err}; opened fresh session over intact worktree",
                    runner.name
                ));
                    handover = Some(build_handover_digest(
                        engine,
                        &inv,
                        &runner.name,
                        &format!("native resume failed: {err}"),
                        &[],
                        &[],
                        "",
                    ));
                    continue;
                }
                Err(err) => {
                    if let Some(p) = proxy {
                        p.close().await;
                    }
                    drop(tool_server);
                    if engine.is_shutting_down() {
                        return Ok(VisitOutcome::Parked);
                    }
                    return Ok(VisitOutcome::Failed(Failure::Session {
                        cause: DomainSessionFailureCause::RefusedFinal {
                            detail: format!("failed to open `{}` session: {err}", runner.name),
                        },
                    }));
                }
            };

            let opened_handle = session
                .control
                .resume_handle()
                .or(resume_handle)
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty());
            let initial_resolved_model = session
                .control
                .resolved_model()
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty());
            let observed_available_models = session.control.observed_available_models();
            engine.record_observed_provider_models(
                &inv.state.config,
                &runner.provider_id,
                initial_resolved_model.as_deref(),
                runner.model.is_none(),
                &observed_available_models,
            );
            let opened_model = initial_resolved_model
                .clone()
                .or_else(|| runner.model.clone())
                .unwrap_or_else(|| "auto".to_string());
            if let Err(err) = engine.append_next_event(
                &inv.run_id,
                Actor::engine(),
                EventBody::SessionOpened {
                    task: inv.current_task.as_ref().map(|t| t.id.clone()),
                    session: session_id.clone(),
                    node: inv.node.clone(),
                    visit: inv.visit,
                    provider: runner.provider_id.clone(),
                    model: opened_model.clone(),
                    requested_model: runner.model.clone(),
                    runner_name: yunta_domain::id::RunnerName::parse(&runner.name).ok(),
                    resume_handle: opened_handle,
                },
            ) {
                // best-effort: close newly opened provider session before unwinding.
                let _ = session.control.close().await;
                if let Some(p) = proxy {
                    p.close().await;
                }
                drop(tool_server);
                if engine.is_shutting_down() || err.rule.as_deref() == Some("daemon_shutting_down")
                {
                    return Ok(VisitOutcome::Parked);
                }
                return Err(err);
            }
            let mut degraded_caps_logged = BTreeSet::new();
            if let Some(why) = pending_degraded_why.take() {
                degraded_caps_logged.insert("resume".to_string());
                if let Err(err) = engine.append_next_event(
                    &inv.run_id,
                    Actor::engine(),
                    EventBody::CapabilityDegraded {
                        session: session_id.clone(),
                        capability: "resume".to_string(),
                        why,
                    },
                ) {
                    // best-effort: close newly opened provider session before unwinding.
                    let _ = session.control.close().await;
                    if let Some(p) = proxy {
                        p.close().await;
                    }
                    drop(tool_server);
                    if engine.is_shutting_down()
                        || err.rule.as_deref() == Some("daemon_shutting_down")
                    {
                        return Ok(VisitOutcome::Parked);
                    }
                    return Err(err);
                }
            }

            let initial_prompt = if attempted_native_resume {
                build_parked_resume_turn_prompt(&inv)
            } else {
                // Build immutable-first KV-cache-ordered prompt (system rules are sent once via
                // `SessionSpec.system_prompt` above).
                build_compiled_visit_prompt(
                    &inv,
                    materialized_knowledge
                        .as_ref()
                        .map(|k| k.compiled.markdown.as_str())
                        .unwrap_or(""),
                    handover.as_ref(),
                )
            };

            let steer_inbox = Arc::new(Mutex::new(VecDeque::<(String, Digest, bool)>::new()));
            engine.register_live_session(
                session_id.clone(),
                LiveSessionHandle {
                    run_id: inv.run_id.clone(),
                    control: Arc::clone(&session.control),
                    steer_inbox: Arc::clone(&steer_inbox),
                },
            );

            let run_token_cap = inv.state.effective_token_cap();
            let cfg_sess_cap = inv.state.config.limits.weighted_tokens_per_session;
            let session_token_cap = match (cfg_sess_cap, inv.max_weighted_tokens) {
                (0, Some(node_cap)) => node_cap,
                (sess_cap, Some(node_cap)) if node_cap > 0 => sess_cap.min(node_cap),
                (sess_cap, _) => sess_cap,
            };
            let mut open = OpenTaskSession {
                inv: inv.clone(),
                live_check_ctx,
                session_id,
                runner_name: runner.name.clone(),
                provider_id: runner.provider_id.clone(),
                is_auto_model: runner.model.is_none(),
                recorded_model: opened_model,
                model_resolved_logged: initial_resolved_model.is_some(),
                writes_tree,
                redactor: session_redactor,
                session,
                proxy,
                _tool_server: tool_server,
                tool_state,
                steer_inbox,
                turn_ordinal: 0,
                attempt: 0,
                steering_turns: 0,
                session_usage: Usage::default(),
                run_token_cap,
                session_token_cap,
                voice_seq: 0,
                last_response_text: String::new(),
                last_green_criteria: Vec::new(),
                last_red_criteria: Vec::new(),
                degraded_caps_logged,
            };

            let (fallback_cause, session_result) = match open
                .drive_turns(engine, initial_prompt, inv.max_attempts)
                .await
            {
                Ok(res) => res,
                Err(err) => {
                    // Always unregister the live session and close provider/proxy/tool resources
                    // before unwinding so neither shutdown nor store/judgment errors leak child
                    // processes or stale `live_sessions` entries.
                    open.teardown_without_event(engine).await;
                    if engine.is_shutting_down()
                        || err.rule.as_deref() == Some("daemon_shutting_down")
                    {
                        return Ok(VisitOutcome::Parked);
                    }
                    return Err(err);
                }
            };

            // If graceful daemon shutdown began while this session was live, release local
            // resources without writing durable failure/close/stop events so the restarted
            // daemon can resume the interrupted run cleanly.
            if engine.is_shutting_down() {
                open.teardown_without_event(engine).await;
                return Ok(VisitOutcome::Parked);
            }

            // If an operator stopped or closed the run while this session was live,
            // exit cleanly without triggering native-resume retry or fallback runners.
            if let Ok(latest) = engine.fold_run_state(&inv.run_id) {
                if latest.status.is_final() {
                    open.teardown_without_event(engine).await;
                    return Ok(VisitOutcome::Parked);
                }
                if latest.status == yunta_domain::event::RunStatus::Stopped {
                    // best-effort: release proxy, tool server, and provider handle after external stop.
                    let _ = open.close_with_reason(engine, "run_stopped").await;
                    return Ok(VisitOutcome::Parked);
                }
            }

            // If native resume failed immediately on turn 1 before any progress (for example,
            // a CLI rejected `--resume <handle>`), degrade cleanly and retry as a fresh session
            // over the intact worktree with all resolved decision answers intact.
            if attempted_native_resume
                && open.turn_ordinal == 1
                && open.attempt == 0
                && matches!(
                    session_result,
                    Some(VisitOutcome::Failed(Failure::Session { .. }))
                )
            {
                let err_detail = match &session_result {
                    Some(VisitOutcome::Failed(Failure::Session { cause })) => match cause {
                        DomainSessionFailureCause::Died => "provider process exited".to_string(),
                        DomainSessionFailureCause::Silent => {
                            "provider stopped responding".to_string()
                        }
                        DomainSessionFailureCause::RefusedAuthentication => {
                            "authentication refused".to_string()
                        }
                        DomainSessionFailureCause::RefusedModel => "model refused".to_string(),
                        DomainSessionFailureCause::RefusedFinal { detail } => detail.clone(),
                        DomainSessionFailureCause::Unreachable => {
                            "provider unreachable".to_string()
                        }
                        DomainSessionFailureCause::QuotaExhausted => "quota exhausted".to_string(),
                        DomainSessionFailureCause::ContextExhausted => {
                            "context window exhausted".to_string()
                        }
                        DomainSessionFailureCause::Limit { .. } => "rate limit reached".to_string(),
                    },
                    _ => "resume turn failed".to_string(),
                };
                handover = Some(build_handover_digest(
                    engine,
                    &open.inv,
                    &runner.name,
                    &format!("native resume failed on first turn: {err_detail}"),
                    &open.last_green_criteria,
                    &open.last_red_criteria,
                    &open.last_response_text,
                ));
                pending_degraded_why = Some(format!(
                "native resume failed on first turn for `{}` ({err_detail}); opened fresh session over intact worktree",
                runner.name
            ));
                open.close_lost(engine, format!("native_resume_failed: {err_detail}"))
                    .await?;
                continue;
            }

            if let Some(cause) = fallback_cause {
                let cause_label = match &cause {
                    SessionFailureCause::QuotaExhausted { message } => {
                        last_stop_reason = RunStopReason::QuotaExhausted;
                        format!("quota_exhausted: {message}")
                    }
                    SessionFailureCause::RefusedAuthentication { message } => {
                        last_stop_reason = RunStopReason::Authentication;
                        format!("authentication: {message}")
                    }
                    SessionFailureCause::Limit { message, .. } => format!("limit: {message}"),
                    SessionFailureCause::ProtocolError { message } => {
                        format!("protocol_error: {message}")
                    }
                    SessionFailureCause::Died { stderr_tail, .. } => format!("died: {stderr_tail}"),
                    SessionFailureCause::Silent => "silent".to_string(),
                    SessionFailureCause::CapExceeded { cap, .. } => format!("cap_exceeded: {cap}"),
                };
                // Build deterministic HandoverDigest over the intact worktree for the next fallback runner.
                handover = Some(build_handover_digest(
                    engine,
                    &open.inv,
                    &runner.name,
                    &cause_label,
                    &open.last_green_criteria,
                    &open.last_red_criteria,
                    &open.last_response_text,
                ));
                open.close_lost(engine, cause_label).await?;
                break;
            }

            if open.inv.keep_open_for_integration {
                if let Some(VisitOutcome::Finished {
                    outputs,
                    commit_sha,
                    ..
                }) = session_result
                {
                    return Ok(VisitOutcome::Finished {
                        outputs,
                        commit_sha,
                        live_session: Some(Box::new(open)),
                    });
                }
            }

            let close_reason = if matches!(session_result, Some(VisitOutcome::Parked)) {
                "parked"
            } else {
                "completed"
            };
            open.close_with_reason(engine, close_reason).await?;

            if let Some(res) = session_result {
                return Ok(res);
            }
            break;
        }
    }

    // All runners in the fallback chain exhausted with quota/auth errors: keep worktree intact.
    Ok(VisitOutcome::Stopped(last_stop_reason))
}
