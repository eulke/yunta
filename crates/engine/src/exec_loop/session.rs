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
use yunta_domain::config::{AskPolicy, Config, LoadsPolicy};
use yunta_domain::document::{DocumentKind, SpecDocument, TaskItem, TasksDocument};
use yunta_domain::event::{
    Actor, Event, EventBody, Failure, SessionFailureCause as DomainSessionFailureCause,
    StopReason as RunStopReason,
};
use yunta_domain::fold::RunState;
use yunta_domain::id::{
    Digest, GateId, NodePath, OptionId, OutputName, RunId, SessionId, StepId, StepKind,
};
use yunta_domain::workflow::{Independence, NodeCriterion, NodeKind, OutputType, PermissionsMode};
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
use yunta_store::traits::BlobStore;

use crate::engine::Engine;
use crate::exec_loop::closing::{
    collect_findings_json, effective_session_scope, eval_criterion_command,
    evaluate_closing_judgment, run_live_check, ClosingVerdict,
};
use crate::exec_loop::confinement::{
    bind_session_proxy_with_gateway_extras, build_session_confinement,
    exemptible_protected_patterns, expand_protected_paths_with_judges,
    hard_unconditional_protected_patterns, host_home_dir, resolve_declared_secrets,
    SessionConfinementInput, SessionProxyGatewayExtras,
};
use crate::exec_loop::gateway::{
    build_claude_gateway_settings, build_codex_gateway_override, normalize_gateway_host,
    prepare_gateway_credential_isolation, resolve_provider_gateway, GatewayIsolationExtras,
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

/// A review only describes the tracked candidate that the reviewers can read.
fn matches_review_checkout(engine: &Engine, tree: &std::path::Path, candidate: &str) -> bool {
    let git = engine.workspace().git();
    git.rev_parse(tree, "HEAD")
        .is_ok_and(|head| head == candidate)
        && matches!(git.is_dirty(tree), Ok(false))
}

/// Reconstruct messages accepted before an interrupted turn ended but never
/// carried by a subsequent start. A different assignment must not receive them.
fn undelivered_messages(
    events: &[Event],
    owner: &NodePath,
    task: Option<&yunta_domain::id::TaskId>,
    role: Option<&yunta_domain::id::RunnerName>,
) -> Vec<(Digest, bool)> {
    let events = events
        .rsplit(|event| match &event.body {
            EventBody::NodeFinished { node, .. } | EventBody::NodeRouted { to: node, .. } => {
                node == owner
            }
            EventBody::DocumentAccepted {
                doc_kind: DocumentKind::Tasks | DocumentKind::Spec,
                ..
            } => task.is_some(),
            _ => false,
        })
        .next()
        .unwrap_or_default();

    // Bind ownership before processing messages. Logs without the opening role
    // still identify it in the first allocation, possibly after a message.
    let mut roles = BTreeMap::new();
    let mut not_sent = BTreeSet::new();
    for event in events {
        match &event.body {
            EventBody::SessionOpened {
                session,
                node,
                task: assignment,
                review_role,
                ..
            } if node == owner && assignment.as_ref() == task => {
                roles.insert(session, review_role.as_ref());
            }
            EventBody::TurnStarted {
                session,
                allocation: Some(a),
                ..
            } if &a.node == owner && a.task.as_ref() == task => {
                roles.insert(session, a.role.as_ref());
            }
            EventBody::TurnFinished {
                session,
                stop_reason,
                metrics: Some(metrics),
                ..
            } if stop_reason == "not_sent" => {
                if let Some(start) = metrics.start {
                    not_sent.insert((session, start));
                }
            }
            _ => {}
        }
    }

    // Preserve repeats and ordering. Only an explicit pre-dispatch refusal
    // proves that a start did not deliver its instructions.
    let mut messages = Vec::new();
    for event in events {
        match &event.body {
            EventBody::TurnStarted {
                session,
                carried_messages,
                ..
            } if roles.get(session) == Some(&role)
                && !not_sent.contains(&(session, event.seq.get())) =>
            {
                for digest in carried_messages {
                    if let Some(index) = messages.iter().position(|(d, _)| d == digest) {
                        messages.remove(index);
                    }
                }
            }
            EventBody::MessageAccepted {
                session,
                text,
                interrupt,
            } if roles.get(session) == Some(&role) => {
                messages.push((text.clone(), *interrupt));
            }
            _ => {}
        }
    }
    messages
}

/// Only a later visit of the issuing role can revise its unresolved findings.
/// The session identifier comes from the engine, never from the tool arguments.
fn review_findings(
    events: &[Event],
    owner: &NodePath,
    role: &yunta_domain::id::RunnerName,
) -> BTreeSet<yunta_domain::id::FindingId> {
    let mut senders = BTreeSet::new();
    let mut findings = BTreeSet::new();
    for event in events {
        match &event.body {
            EventBody::TurnStarted {
                session,
                allocation: Some(a),
                ..
            } if a.node == *owner && a.role.as_ref() == Some(role) => {
                senders.insert(session.as_str());
            }
            EventBody::FindingPosted { node, id, .. } if node == owner => {
                if event.actor.kind == yunta_domain::event::ActorKind::Agent
                    && senders.contains(event.actor.id.as_str())
                {
                    findings.insert(id.clone());
                } else {
                    findings.remove(id);
                }
            }
            EventBody::FindingWithdrawn { id, .. } | EventBody::FindingSettled { id, .. } => {
                findings.remove(id);
            }
            _ => {}
        }
    }
    findings
}

fn review_evidence_exists(
    engine: &Engine,
    declared: &BTreeMap<OutputName, OutputType>,
    outputs: &BTreeMap<OutputName, serde_json::Value>,
) -> bool {
    declared.iter().all(|(name, kind)| {
        let OutputType::Document(document) = kind else {
            return true;
        };
        let Some(value) = outputs.get(name) else {
            return false;
        };
        let digest = match document {
            DocumentKind::Text => value.as_str().map(|s| Digest::of_bytes(s.as_bytes())),
            DocumentKind::Questions | DocumentKind::Spec => {
                value.as_str().and_then(|s| Digest::parse(s).ok())
            }
            DocumentKind::Tasks | DocumentKind::Findings | DocumentKind::Recommendation => value
                .get("digest")
                .and_then(|d| d.as_str())
                .and_then(|s| Digest::parse(s).ok()),
        };
        digest.is_some_and(|d| {
            engine
                .blobs()
                .get(&d)
                .is_ok_and(|bytes| Digest::of_bytes(&bytes) == d)
        })
    })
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
    let active_nodes = yunta_domain::scheduler::active_walk_nodes(state, checked);
    // The proof describes the plan selected at entry, even if this visit
    // also proposes a revision. Submission order cannot change its source.
    let binding = if agent_node
        .outputs
        .values()
        .any(|kind| matches!(kind, OutputType::Document(DocumentKind::Spec)))
    {
        super::tasks::proof_plan(state, checked, &node)
            .map_err(|why| ProtocolError::invalid("proof_plan", why))?
    } else {
        agent_node.outputs.iter().find_map(|(name, ty)| {
            matches!(ty, OutputType::Document(DocumentKind::Tasks))
                .then(|| format!("nodes.{}.{name}", node.leaf()))
        })
    };
    let resolved_docs = crate::exec_loop::prompt::latest_plan_and_spec_with_digests(
        engine,
        events,
        node.parent().as_ref(),
        Some(&active_nodes),
        binding.as_deref(),
        None,
    );
    if let Some(detail) = resolved_docs.plan_error.or(resolved_docs.spec_error) {
        return Err(ProtocolError::new(
            ErrorCode::Internal,
            Some("evidence_error"),
            detail,
        ));
    }
    let launch_config = engine.run_launch_config(state)?;
    let base_commit = state.head_commit.clone();
    if !engine.claim_visit(run_id, state, &node, visit)? {
        return Ok(false);
    }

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
    let closed_task_guards = if writes_tree {
        match super::tasks::ClosedTasks::for_editor(engine, state, events, checked) {
            Ok(tasks) => tasks,
            Err(detail) => {
                engine.append_next_event(
                    run_id,
                    Actor::engine(),
                    EventBody::NodeFailed {
                        node,
                        visit,
                        failure: Failure::Infra { detail, retries: 0 },
                        retry_at: None,
                    },
                )?;
                return Ok(false);
            }
        }
    } else {
        super::tasks::ClosedTasks::default()
    };
    // Agent nodes (including `scope: tree` nodes such as `fix-findings`) never receive write
    // exemptions for `config.judges`; only planners inspect `run_approved_judge_paths` for `submit`.
    let run_approved_judge_paths = collect_approved_judge_paths(events);
    let starter_actor_kind = run_starter_actor_kind(events);
    let declared_outputs: BTreeMap<OutputName, OutputType> =
        wf_node.declared_outputs().into_iter().collect();

    // Multi-runner read-only agent node (`runners: [a, b, ...]`) launches one confined
    // session per declared runner concurrently over the shared read-only tree.
    if !writes_tree
        && agent_node
            .context
            .iter()
            .any(|read| matches!(read.kind, yunta_domain::workflow::ReadKind::Changes))
        && !matches_review_checkout(engine, &tree, &base_commit)
    {
        engine.append_next_event(
            run_id,
            Actor::engine(),
            EventBody::NodeFailed {
                node,
                visit,
                failure: Failure::Infra {
                    detail: "Review requires a clean checkout of the recorded candidate".into(),
                    retries: 0,
                },
                retry_at: None,
            },
        )?;
        return Ok(false);
    }
    if agent_node.runners.len() > 1 {
        let ensure_candidate = || -> Result<bool, ProtocolError> {
            if matches_review_checkout(engine, &tree, &base_commit) {
                return Ok(true);
            }
            engine.append_next_event(run_id,Actor::engine(),EventBody::NodeFailed {
                node:node.clone(),visit,failure:Failure::Infra{detail:"Review checkout differs from the run candidate. Restore the checkout before retrying.".into(),retries:0},
                retry_at:None
            })?;
            Ok(false)
        };
        if !ensure_candidate()? {
            return Ok(false);
        }
        let mut identities = BTreeSet::new();
        let mut pending = Vec::new();
        let seats = agent_node.review_roles();
        if seats.len() != agent_node.runners.len() {
            return Err(ProtocolError::invalid(
                "review_role",
                "Cannot assign all review roles",
            ));
        }
        for (role, profile) in seats.iter().zip(&agent_node.runners) {
            // A single resume override cannot represent several independent roles.
            let mut chain = resolve_runner_chain(&launch_config, &[], &node, Some(profile))?;
            if agent_node.independence != Independence::Session {
                let identity = chain.first().and_then(|r| match agent_node.independence {
                    Independence::Provider => {
                        r.declaration.builtin.map(|cli| cli.profile().id.to_owned())
                    }
                    Independence::Model => r.model.clone().filter(|m| !m.is_empty() && m != "auto"),
                    Independence::Session => None,
                });
                if !identity.is_some_and(|id| identities.insert(id)) {
                    engine.append_next_event(
                        run_id,
                        Actor::engine(),
                        EventBody::NodeFailed {
                            node,
                            visit,
                            failure: Failure::Guards {
                                red: vec!["Review roles require distinct, known identities".into()],
                            },
                            retry_at: None,
                        },
                    )?;
                    return Ok(false);
                }
                // A fallback may share another role's identity.
                chain.truncate(1);
            }
            pending.push((role, chain));
        }
        let knowledge = match SessionKnowledge::prepare(
            engine,
            run_id,
            state,
            &node_attributes,
            pending.iter().filter_map(|(_, chain)| chain.first()),
        ) {
            Ok(knowledge) => knowledge,
            Err(failure) => {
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
        };
        let contract = Digest::of_bytes(
            &serde_json::to_vec(&(
                &state.workflow_digest,
                &state.base_sha,
                &base_commit,
                &prompt_body,
                &context_sections,
                &state.knowledge_pins,
                &skills,
                &knowledge.markdown,
                &decision_resolutions,
                &state.config,
                &accepted_plan,
                &accepted_spec,
                carried_notes
                    .iter()
                    .map(|n| (&n.key, &n.text))
                    .collect::<Vec<_>>(),
            ))
            .map_err(|e| {
                ProtocolError::new(ErrorCode::Internal, Some("review_inputs"), e.to_string())
            })?,
        );
        let mut reports = BTreeMap::new();
        // A completed visit consumes its reports. A quota stop or an interrupted
        // attempt keeps independently judged reports on the exact same inputs.
        for event in events.iter().rev() {
            match &event.body {
                EventBody::NodeFinished { node: owner, .. } if *owner == node => break,
                EventBody::ReviewCompleted {
                    node: owner,
                    candidate,
                    contract: digest,
                    role,
                    outputs,
                    ..
                } if *owner == node
                    && candidate == &base_commit
                    && digest == &contract
                    && review_evidence_exists(engine, &declared_outputs, outputs) =>
                {
                    reports
                        .entry(role.clone())
                        .or_insert_with(|| outputs.clone());
                }
                _ => {}
            }
        }
        pending.retain(|(role, _)| !reports.contains_key(*role));
        let mut pending = pending.as_slice();
        while !pending.is_empty() {
            let snapshot = engine.fold_run_state(run_id)?;
            if snapshot.status != yunta_domain::event::RunStatus::Running {
                return Ok(true);
            }
            if !ensure_candidate()? {
                return Ok(false);
            }
            let room = super::budget::ceiling(engine, &snapshot, false)
                .map(|n| n.saturating_sub(snapshot.committed_and_reserved(&BTreeMap::new())));
            let allocation =
                super::budget::session_ceiling(&snapshot, agent_node.max_weighted_tokens);
            let slots = super::budget::review_width(room, pending.len(), allocation);
            if slots == 0 {
                engine.append_next_event(
                    run_id,
                    Actor::engine(),
                    EventBody::NodeFailed {
                        node,
                        visit,
                        failure: Failure::Cap {
                            cap: yunta_domain::event::CapKind::Tokens,
                            used: snapshot.committed_and_reserved(&BTreeMap::new()),
                            allowed: super::budget::ceiling(engine, &snapshot, false)
                                .unwrap_or_default(),
                        },
                        retry_at: None,
                    },
                )?;
                return Ok(false);
            }
            let (batch, rest) = pending.split_at(slots);
            pending = rest;
            let futs = batch.iter().map(|(runner_name, chain)| {
                let inv = SessionInvocation {
                    run_id: run_id.clone(),
                    state: state.clone(),
                    launch_config: launch_config.clone(),
                    checked: checked.clone(),
                    node: node.clone(),
                    visit,
                    node_kind: SessionNodeKind::Agent,
                    permissions: agent_node.permissions,
                    scope_patterns: scope_patterns.clone(),
                    granted_scope: granted_scope.clone(),
                    tree: tree.clone(),
                    base_commit: base_commit.clone(),
                    prior_proof_base: None,
                    runners: chain.clone(),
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
                    accepted_spec_digest: accepted_spec_digest.clone(),
                    accepted_spec_origin,
                    accepted_spec_session: accepted_spec_session.clone(),
                    accepted_spec: accepted_spec.clone(),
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
                    closed_task_guards: super::tasks::ClosedTasks::default(),
                    approved_judge_paths: BTreeSet::new(),
                    run_approved_judge_paths: run_approved_judge_paths.clone(),
                    keep_open_for_integration: false,
                    recovered_feedback: None,
                    repairing_integration: false,
                    parked_resume: None,
                    knowledge_rag: agent_node.knowledge_rag.clone(),
                    run_starter_actor_kind: starter_actor_kind,
                    node_timeout,
                    node_ask,
                    node_attributes: node_attributes.clone(),
                    allows_protected_proposal: allows_protected_proposal.clone(),
                };
                let role = (*runner_name).clone();
                let review = ReviewAssignment {
                    role: role.clone(),
                    contract: contract.clone(),
                    knowledge: Arc::clone(&knowledge),
                    verify_model: agent_node.independence == Independence::Model,
                };
                async move { (role, run_assigned_session(engine, inv, Some(review)).await) }
            });
            let outcomes = futures_util::future::join_all(futs).await;
            for (role, res) in outcomes {
                match res? {
                    VisitOutcome::Finished { outputs, .. } => {
                        reports.insert(role, outputs);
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
        }
        if !ensure_candidate()? {
            return Ok(false);
        }
        if agent_node.independence == Independence::Model {
            let mut actual = BTreeMap::new();
            let mut roles = BTreeMap::new();
            for event in engine.events_for_run(run_id)? {
                match event.body {
                    EventBody::NodeFinished { node: owner, .. } if owner == node => roles.clear(),
                    EventBody::SessionModelResolved { session, model } => {
                        actual.insert(session, model);
                    }
                    EventBody::ReviewCompleted {
                        node: owner,
                        candidate,
                        contract: digest,
                        role,
                        session,
                        ..
                    } if owner == node && candidate == base_commit && digest == contract => {
                        roles.insert(role, session);
                    }
                    _ => {}
                }
            }
            let distinct = seats
                .iter()
                .filter_map(|role| actual.get(roles.get(role)?))
                .collect::<BTreeSet<_>>();
            if distinct.len() != agent_node.runners.len() {
                engine.append_next_event(
                    run_id,
                    Actor::engine(),
                    EventBody::NodeFailed {
                        node,
                        visit,
                        failure: Failure::Guards {
                            red: vec!["Reviewers must confirm distinct models".into()],
                        },
                        retry_at: None,
                    },
                )?;
                return Ok(false);
            }
        }
        let mut merged_outputs = BTreeMap::new();
        for role in &seats {
            if let Some(outputs) = reports.remove(role) {
                merged_outputs.extend(outputs);
            }
        }
        let completed = engine.commit_review(
            run_id,
            &node,
            visit,
            &base_commit,
            None,
            vec![(
                Actor::engine(),
                EventBody::NodeFinished {
                    node: node.clone(),
                    visit,
                    outputs: merged_outputs,
                },
            )],
        )?;
        return Ok(!completed);
    }

    let runners = resolve_runner_chain(
        &launch_config,
        events,
        &node,
        agent_node
            .runner
            .as_ref()
            .or_else(|| agent_node.runners.first())
            .or(checked.workflow.defaults.runner.as_ref()),
    )?;

    let outcome = Box::pin(run_confined_session(
        engine,
        SessionInvocation {
            run_id: run_id.clone(),
            state: state.clone(),
            launch_config: launch_config.clone(),
            checked: checked.clone(),
            node: node.clone(),
            visit,
            node_kind: SessionNodeKind::Agent,
            permissions: agent_node.permissions,
            scope_patterns,
            granted_scope,
            tree: tree.clone(),
            base_commit: base_commit.clone(),
            prior_proof_base: None,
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
            recovered_feedback: None,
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

#[derive(Clone)]
pub(crate) struct SessionInvocation {
    pub(crate) run_id: RunId,
    pub(crate) state: RunState,
    /// What this invocation's launches read: the run config `state` froze and the host config
    /// resolved from the live trusted layers when the invocation was built. Not `state.config`,
    /// which holds no host value.
    pub(crate) launch_config: Config,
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
    /// A revised assignment can already be integrated into its checkout.
    /// Apply its proof against the baseline preceding that implementation.
    pub(crate) prior_proof_base: Option<String>,
    pub(crate) runners: Vec<ResolvedRunner>,
    pub(crate) prompt_body: String,
    /// A rejected recovered edit consumes the first judgment step but no model turn.
    pub(crate) recovered_feedback: Option<String>,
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
    pub(crate) closed_task_guards: super::tasks::ClosedTasks,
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

/// Live confined task session kept open across cherry-pick and integration judgment so
/// merge conflicts or integration regressions can be repaired in-session with warm context.
pub(crate) struct OpenTaskSession {
    pub(crate) inv: SessionInvocation,
    live_check_ctx: Arc<Mutex<(String, super::tasks::ClosedTasks)>>,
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
    #[cfg(unix)]
    loopback_bridges: Vec<yunta_sandbox::loopback_bridge::LoopbackBridge>,
    _tool_server: RunToolServer,
    tool_state: Arc<Mutex<SessionToolState>>,
    steer_inbox: Arc<Mutex<VecDeque<(String, Digest, bool)>>>,
    turn_ordinal: u32,
    prompt_parts: BTreeMap<String, u64>,
    attempt: u32,
    steering_turns: u32,
    session_usage: Usage,
    review_role: Option<yunta_domain::id::RunnerName>,
    session_token_cap: u64,
    requested_effort: Option<String>,
    voice_seq: u64,
    last_response_text: String,
    last_green_criteria: Vec<String>,
    last_red_criteria: Vec<String>,
    degraded_caps_logged: BTreeSet<String>,
    codex_auth_lease: Option<crate::exec_loop::codex_home::CodexAuthLease>,
    codex_cleanup_auth_path: Option<PathBuf>,
}

/// A driver returns either a workflow outcome or a request for another runner.
/// Only quota and authentication refusals allow a handover.
enum SessionExit {
    Visit(VisitOutcome),
    Handover { stop: RunStopReason, detail: String },
}

impl OpenTaskSession {
    /// Synchronizes the session invocation and live `check` tool context when a warm
    /// integration repair rebases the task onto a newer run head with updated guards.
    pub(crate) fn update_for_repair(
        &mut self,
        base_commit: String,
        closed_task_guards: super::tasks::ClosedTasks,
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
        active: &super::budget::ActiveTurn,
        weighted: u64,
    ) -> Result<Option<SessionFailureCause>, ProtocolError> {
        let global = active.report(engine, weighted)?;
        let used = self.session_usage.weighted_tokens;
        let breached = global.or_else(|| {
            (self.session_token_cap > 0 && used > self.session_token_cap)
                .then_some((used, self.session_token_cap))
        });
        Ok(
            breached.map(|(used, limit)| SessionFailureCause::CapExceeded {
                cap: if global.is_some() {
                    "tokens"
                } else {
                    "session_tokens"
                }
                .into(),
                used,
                limit,
            }),
        )
    }

    /// A warm repair belongs to this session. Only the runner chain can
    /// hand work to another provider, so a refusal here stops the run.
    pub(super) async fn repair_integration(
        &mut self,
        engine: &Engine,
        prompt: String,
    ) -> Result<VisitOutcome, ProtocolError> {
        match self.drive_turns(engine, prompt, 1).await? {
            SessionExit::Visit(outcome) => Ok(outcome),
            SessionExit::Handover { stop, .. } => Ok(VisitOutcome::Stopped(stop)),
        }
    }

    /// Drives provider turns starting from `initial_prompt` until closing judgment passes,
    /// the session parks, attempts exhaust, or a fallback-eligible failure occurs.
    async fn drive_turns(
        &mut self,
        engine: &Engine,
        initial_prompt: String,
        max_closing_attempts: u32,
    ) -> Result<SessionExit, ProtocolError> {
        let mut next_turn_prompt = initial_prompt;
        let mut local_attempts = 0u32;
        let deadline = self
            .inv
            .node_timeout
            .map(|dur| tokio::time::Instant::now() + dur);

        loop {
            // Stop immediately during graceful daemon shutdown without writing failure or stop events.
            if engine.is_shutting_down() {
                return Ok(SessionExit::Visit(VisitOutcome::Parked));
            }
            // Stop immediately if the run was externally stopped, finished, or closed.
            if let Ok(latest) = engine.fold_run_state(&self.inv.run_id) {
                if latest.status == yunta_domain::event::RunStatus::Stopped
                    || latest.status.is_final()
                {
                    return Ok(SessionExit::Visit(VisitOutcome::Parked));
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
                return Ok(SessionExit::Visit(VisitOutcome::Stopped(
                    RunStopReason::Cap {
                        cap: yunta_domain::event::CapKind::Tokens,
                    },
                )));
            }
            if self.session_token_cap > 0
                && self.session_usage.weighted_tokens >= self.session_token_cap
            {
                return Ok(SessionExit::Visit(VisitOutcome::Failed(Failure::Cap {
                    cap: yunta_domain::event::CapKind::SessionTokens,
                    used: self.session_usage.weighted_tokens,
                    allowed: self.session_token_cap,
                })));
            }
            if let Some(ref lease) = self.codex_auth_lease {
                if let Some(why) = lease.reconcile().await.degraded_detail() {
                    if self
                        .degraded_caps_logged
                        .insert(format!("codex_oauth_reconciliation:{why}"))
                    {
                        // best-effort: record pre-turn Codex OAuth reconciliation advisory once per session.
                        let _ = engine.append_next_event(
                            &self.inv.run_id,
                            Actor::engine(),
                            EventBody::CapabilityDegraded {
                                session: self.session_id.clone(),
                                capability: "codex_oauth_reconciliation".to_string(),
                                why,
                            },
                        );
                    }
                }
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
            let allocation = yunta_domain::event::TurnAllocation {
                node: self.inv.node.clone(),
                visit: self.inv.visit,
                task: self.inv.current_task.as_ref().map(|t| t.id.clone()),
                role: self.review_role.clone(),
                implementation: self.inv.node_kind == SessionNodeKind::Tasks,
                tokens: self
                    .session_token_cap
                    .saturating_sub(self.session_usage.weighted_tokens),
            };
            let mut active = match engine.budgets.begin(
                engine,
                &self.inv.run_id,
                &self.session_id,
                step,
                carried_digests,
                allocation,
            )? {
                Ok(active) => active,
                Err(failure) => return Ok(SessionExit::Visit(VisitOutcome::Failed(failure))),
            };
            let mut metrics = yunta_domain::event::TurnMetrics {
                start: Some(active.start),
                prompt_parts: std::mem::take(&mut self.prompt_parts),
                prompt_bytes: u64::try_from(turn_prompt.len()).unwrap_or(u64::MAX),
                repair: local_attempts > 0
                    || self.inv.repairing_integration
                    || self.inv.recovered_feedback.is_some(),
                requested_effort: self.requested_effort.clone(),
                ..Default::default()
            };
            let expected_turn = format!("turn-{}", self.turn_ordinal);
            let mut terminal_fail = None;
            let mut buffered = None;
            if let Err(err) = self
                .session
                .control
                .send(Turn {
                    id: expected_turn.clone(),
                    prompt: turn_prompt,
                })
                .await
            {
                if engine.is_shutting_down() {
                    return Ok(SessionExit::Visit(VisitOutcome::Parked));
                }
                let message = self
                    .redactor
                    .redact(&format!("cannot send turn to {}: {err}", self.runner_name));
                if matches!(err, yunta_providers::port::ProviderError::NotSent(_)) {
                    active.finish(
                        engine,
                        EventBody::TurnFinished {
                            session: self.session_id.clone(),
                            usage: Default::default(),
                            stop_reason: "not_sent".into(),
                            metrics: Some(metrics),
                        },
                    )?;
                    return Ok(SessionExit::Visit(VisitOutcome::Failed(Failure::Session {
                        cause: DomainSessionFailureCause::RefusedFinal { detail: message },
                    })));
                }
                // A failed acknowledgement can follow delivery. Reconcile queued counters
                // through the same path as a normal stream and retain any unresolved balance.
                terminal_fail = Some(SessionFailureCause::ProtocolError { message });
                // best-effort: the provider can already be disconnected.
                let _ = self.session.control.interrupt().await;
                buffered = Some(self.session.events.len());
            }

            let previous_turns = self.session_usage;
            let mut turn_usage = Usage::default();
            let mut counters_reported = false;
            let mut cost_reported = false;
            let mut received_total = false;
            let mut turn_stop: Option<ProviderStopReason> = None;

            loop {
                let ev = if let Some(left) = buffered.as_mut() {
                    if *left == 0 {
                        break;
                    }
                    *left -= 1;
                    let Ok(queued) = self.session.events.try_recv() else {
                        break;
                    };
                    queued
                } else {
                    tokio::select! {
                        biased;
                        Ok(()) = active.limit.changed(), if terminal_fail.is_none() => {
                            let breach = *active.limit.borrow_and_update();
                            if let Some((used, limit)) = breach {
                                terminal_fail = Some(SessionFailureCause::CapExceeded {
                                    cap: "tokens".into(), used, limit,
                                });
                                // best-effort: a sibling crosses the shared ceiling while this provider streams.
                                let _ = self.session.control.interrupt().await;
                            }
                            continue;
                        }
                        () = async {
                            match deadline {
                                Some(dl) => tokio::time::sleep_until(dl).await,
                                None => std::future::pending().await,
                            }
                        } => {
                            // best-effort: interrupt the provider at the node deadline.
                            let _ = self.session.control.interrupt().await;
                            let limit = self.inv.node_timeout.map_or(0, |d| d.as_secs());
                            terminal_fail.get_or_insert(SessionFailureCause::CapExceeded {
                                cap: "wall_time".into(), used: limit, limit,
                            });
                            break;
                        }
                        incoming = self.session.events.recv() => match incoming {
                            Some(ev) => ev,
                            None => break,
                        },
                    }
                };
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
                            yunta_providers::port::ToolPhase::Started => {
                                metrics.tool_calls = metrics.tool_calls.saturating_add(1);
                                "started"
                            }
                            yunta_providers::port::ToolPhase::Finished { is_error: true } => {
                                metrics.tool_errors = metrics.tool_errors.saturating_add(1);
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
                        cost_reported |= u.cost_usd.is_some_and(|cost| cost > 0.0);
                        counters_reported |= !u.is_zero();
                        turn_usage.saturating_add_assign(u);
                        self.session_usage.weighted_tokens = previous_turns
                            .weighted_tokens
                            .saturating_add(turn_usage.weighted_tokens);
                        let breach =
                            self.check_token_caps(engine, &active, turn_usage.weighted_tokens)?;
                        if terminal_fail.is_none() {
                            if let Some(cap_fail) = breach {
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
                                &self.inv.launch_config.host,
                                &self.provider_id,
                                Some(trimmed),
                                self.is_auto_model,
                                &[],
                            );
                            if !self.model_resolved_logged || self.recorded_model != trimmed {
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
                    SessionEvent::TurnEnded { ref turn_id, .. } if *turn_id != expected_turn => {
                        continue
                    }
                    SessionEvent::TurnEnded {
                        stop_reason,
                        usage,
                        response_text,
                        ..
                    } => {
                        // A price proves spend but cannot replace token counters, even
                        // when the transport uses zero as the default for a missing field.
                        cost_reported |= usage
                            .and_then(|u| u.cost_usd)
                            .is_some_and(|cost| cost > 0.0);
                        if let Some(u) =
                            usage.filter(|u| !u.is_zero() || (!u.uncertain && !cost_reported))
                        {
                            received_total = !u.uncertain;
                            counters_reported = true;
                            if !turn_usage.is_zero()
                                && turn_usage.to_token_totals() != u.to_token_totals()
                            {
                                metrics.provisional = Some(turn_usage.to_token_totals());
                            }
                            turn_usage = u;
                            self.session_usage = previous_turns;
                            self.session_usage.saturating_add_assign(u);
                            self.session_usage.weighted_tokens = previous_turns
                                .weighted_tokens
                                .saturating_add(u.weighted_tokens);
                        }
                        let breach =
                            self.check_token_caps(engine, &active, turn_usage.weighted_tokens)?;
                        if terminal_fail.is_none() {
                            if let Some(cap_fail) = breach {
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

            let post_turn_advisory = if let Some(ref lease) = self.codex_auth_lease {
                lease.reconcile().await.degraded_detail()
            } else {
                None
            };

            // A provider can report a refusal as a turn error before the session
            // ends. Resolve its cause before persisting the reservation outcome.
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

            let refused = matches!(
                terminal_fail,
                Some(
                    SessionFailureCause::QuotaExhausted { .. }
                        | SessionFailureCause::Limit { .. }
                        | SessionFailureCause::RefusedAuthentication { .. }
                )
            );
            // A clean end settles the observed counters even when their breakdown
            // is uncertain. An interruption needs an authoritative total.
            let confirmed = received_total
                || (counters_reported && matches!(turn_stop, Some(ProviderStopReason::EndTurn)));
            let free_refusal = refused && !cost_reported && !counters_reported;
            metrics.unsettled = !confirmed && !free_refusal;
            let unsettled = metrics.unsettled;
            metrics.uncertain = turn_usage.uncertain || !counters_reported || metrics.unsettled;
            metrics.reasoning = turn_usage.reasoning.map(|n| n.min(turn_usage.output));
            // Re-check graceful daemon shutdown right after the turn stream ends so an
            // in-flight `shutdown_async` interrupt/close never writes `TurnFinished`,
            // `NodeFailed`, `SessionLost`, or loops into a steering turn.
            if engine.is_shutting_down() {
                if let Some(ref why) = post_turn_advisory {
                    tracing::warn!(
                        "post-turn codex OAuth reconciliation advisory during shutdown: {why}"
                    );
                }
                return Ok(SessionExit::Visit(VisitOutcome::Parked));
            }

            // Re-check run status right after the turn stream ends so an external
            // `run.close` or `run.stop` never hits `RunFinalized` on `TurnFinished`,
            // never loops on `ProviderStopReason::Interrupted`, and never runs closing judgment.
            if let Ok(latest) = engine.fold_run_state(&self.inv.run_id) {
                if latest.status.is_final() {
                    if let Some(ref why) = post_turn_advisory {
                        tracing::warn!(
                            "post-turn codex OAuth reconciliation advisory on finalized run: {why}"
                        );
                    }
                    return Ok(SessionExit::Visit(VisitOutcome::Parked));
                }
                if latest.status == yunta_domain::event::RunStatus::Stopped {
                    if let Some(ref why) = post_turn_advisory {
                        tracing::warn!(
                            "post-turn codex OAuth reconciliation advisory on stopped run: {why}"
                        );
                    }
                    let stop_str = match &turn_stop {
                        Some(ProviderStopReason::EndTurn) => "end_turn".to_string(),
                        Some(ProviderStopReason::Interrupted) => "interrupted".to_string(),
                        Some(ProviderStopReason::MaxTokens) => "max_tokens".to_string(),
                        Some(ProviderStopReason::Error { message }) => format!("error: {message}"),
                        None => "ended".to_string(),
                    };
                    // best-effort: record final turn usage while run log is still non-final.
                    let _ = active.finish(
                        engine,
                        EventBody::TurnFinished {
                            session: self.session_id.clone(),
                            usage: turn_usage.to_token_totals(),
                            stop_reason: stop_str,
                            metrics: Some(metrics),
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
                    return Ok(SessionExit::Visit(VisitOutcome::Parked));
                }
            }
            if let Some(why) = post_turn_advisory {
                if self
                    .degraded_caps_logged
                    .insert(format!("codex_oauth_reconciliation:{why}"))
                {
                    // best-effort: record post-turn Codex OAuth reconciliation advisory once per session while run is live.
                    let _ = engine.append_next_event(
                        &self.inv.run_id,
                        Actor::engine(),
                        EventBody::CapabilityDegraded {
                            session: self.session_id.clone(),
                            capability: "codex_oauth_reconciliation".to_string(),
                            why,
                        },
                    );
                }
            }

            let stop_str = match &turn_stop {
                Some(ProviderStopReason::EndTurn) => "end_turn".to_string(),
                Some(ProviderStopReason::Interrupted) => "interrupted".to_string(),
                Some(ProviderStopReason::MaxTokens) => "max_tokens".to_string(),
                Some(ProviderStopReason::Error { message }) => format!("error: {message}"),
                None => "ended".to_string(),
            };
            active.finish(
                engine,
                EventBody::TurnFinished {
                    session: self.session_id.clone(),
                    usage: turn_usage.to_token_totals(),
                    stop_reason: stop_str,
                    metrics: Some(metrics),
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

            if let Some(cause) = terminal_fail {
                match cause {
                    SessionFailureCause::QuotaExhausted { message } => {
                        return Ok(SessionExit::Handover {
                            stop: RunStopReason::QuotaExhausted,
                            detail: format!("quota_exhausted: {message}"),
                        });
                    }
                    SessionFailureCause::RefusedAuthentication { message } => {
                        return Ok(SessionExit::Handover {
                            stop: RunStopReason::Authentication,
                            detail: format!("authentication: {message}"),
                        });
                    }
                    SessionFailureCause::Limit { come_back_at, .. } => {
                        let now = engine.now();
                        let ts = come_back_at
                            .as_deref()
                            .map(|s| parse_retry_after_timestamp(s, now))
                            .unwrap_or(now);
                        return Ok(SessionExit::Visit(VisitOutcome::Stopped(
                            RunStopReason::ProviderLimit { come_back_at: ts },
                        )));
                    }
                    SessionFailureCause::CapExceeded { cap, used, limit } => {
                        let kind = match cap.as_str() {
                            "session_tokens" => yunta_domain::event::CapKind::SessionTokens,
                            "wall_time" => yunta_domain::event::CapKind::WallTime,
                            "memory" => yunta_domain::event::CapKind::Memory,
                            "processes" => yunta_domain::event::CapKind::Processes,
                            "disk" => yunta_domain::event::CapKind::Disk,
                            "visits" => yunta_domain::event::CapKind::Visits,
                            "depth" => yunta_domain::event::CapKind::Depth,
                            _ => yunta_domain::event::CapKind::Tokens,
                        };
                        return Ok(SessionExit::Visit(VisitOutcome::Failed(Failure::Cap {
                            cap: kind,
                            used,
                            allowed: limit,
                        })));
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
                        return Ok(SessionExit::Visit(VisitOutcome::Failed(Failure::Session {
                            cause: domain_cause,
                        })));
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
                return Ok(SessionExit::Visit(VisitOutcome::Parked));
            }

            if unsettled
                && (matches!(turn_stop, Some(ProviderStopReason::Interrupted))
                    || self.steer_inbox.lock().is_ok_and(|q| !q.is_empty()))
            {
                return Ok(SessionExit::Visit(VisitOutcome::Failed(Failure::Infra {
                    detail: "Provider usage remains unconfirmed. The reservation and undelivered instructions are saved for retry.".into(),
                    retries: 0,
                })));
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
                return Ok(SessionExit::Visit(VisitOutcome::Failed(Failure::Session {
                    cause: DomainSessionFailureCause::RefusedFinal {
                        detail:
                            "provider turn truncated at `max_tokens` limit before completing work"
                                .to_string(),
                    },
                })));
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
                        match commit_judged_tree(engine, &self.inv) {
                            Ok(commit) => commit,
                            Err(err @ yunta_workspace::git::WorkspaceError::ConflictMarkers) => {
                                if local_attempts < max_closing_attempts {
                                    next_turn_prompt = err.to_string();
                                    continue;
                                }
                                return Ok(SessionExit::Visit(VisitOutcome::Failed(
                                    Failure::Merge {
                                        conflicts: vec![err.to_string()],
                                        broken_criteria: Vec::new(),
                                    },
                                )));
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
                    let outputs = self
                        .tool_state
                        .lock()
                        .map(|g| g.accepted_outputs.clone())
                        .unwrap_or_default();
                    return Ok(SessionExit::Visit(VisitOutcome::Finished {
                        outputs,
                        commit_sha,
                        live_session: None,
                    }));
                }
                ClosingVerdict::Retryable { feedback, failure } => {
                    if local_attempts < max_closing_attempts {
                        next_turn_prompt = feedback;
                        continue;
                    }
                    return Ok(SessionExit::Visit(VisitOutcome::Failed(failure)));
                }
                ClosingVerdict::Terminal(failure) => {
                    return Ok(SessionExit::Visit(VisitOutcome::Failed(failure)));
                }
            }
        }
    }

    /// Cleanly terminates the live provider session, proxy, and tool socket and records
    /// `EventBody::SessionClosed`.
    pub(crate) async fn close(self: Box<Self>, engine: &Engine) -> Result<(), ProtocolError> {
        self.close_with_reason(engine, "completed").await
    }

    async fn release_codex_auth(&mut self) {
        if let Some(lease) = self.codex_auth_lease.take() {
            drop(lease.release_and_sync().await);
        }
        crate::exec_loop::codex_home::CodexHomePreparation::cleanup_static_auth(
            self.codex_cleanup_auth_path.take(),
        )
        .await;
    }

    /// Releases local provider handle, egress proxy, and tool server without
    /// appending any event (used when the run has already been finalized externally).
    pub(crate) async fn teardown_without_event(mut self: Box<Self>, engine: &Engine) {
        engine.unregister_live_session(&self.session_id);
        // best-effort: close provider session process during cleanup.
        let _ = self.session.control.close().await;
        self.release_codex_auth().await;
        if let Some(p) = self.proxy.take() {
            p.close().await;
        }
        #[cfg(unix)]
        for bridge in std::mem::take(&mut self.loopback_bridges) {
            bridge.close().await;
        }
        drop(self._tool_server);
    }

    /// Terminates the live provider session with an explicit close `reason`,
    /// persisting any provider `resume_handle` learned during the session.
    pub(crate) async fn close_with_reason(
        self: Box<Self>,
        engine: &Engine,
        reason: &str,
    ) -> Result<(), ProtocolError> {
        self.close_with_evidence(engine, reason, None)
            .await
            .map(|_| ())
    }

    async fn close_with_evidence(
        mut self: Box<Self>,
        engine: &Engine,
        reason: &str,
        evidence: Option<EventBody>,
    ) -> Result<(bool, Option<yunta_sandbox::proxy::ProxyStats>), ProtocolError> {
        let resume_handle = self.session.control.resume_handle();
        engine.unregister_live_session(&self.session_id);
        // best-effort: close provider session process during cleanup.
        let _ = self.session.control.close().await;
        self.release_codex_auth().await;
        let proxy_stats = if let Some(p) = self.proxy.take() {
            Some(p.close().await)
        } else {
            None
        };
        let hosts_used: Vec<String> = proxy_stats
            .as_ref()
            .map(|stats| stats.bytes_by_host.keys().cloned().collect())
            .unwrap_or_default();
        #[cfg(unix)]
        for bridge in std::mem::take(&mut self.loopback_bridges) {
            bridge.close().await;
        }
        drop(self._tool_server);
        let mut batch = vec![(
            Actor::engine(),
            EventBody::SessionClosed {
                session: self.session_id.clone(),
                reason: reason.to_string(),
                hosts_used,
                resume_handle,
            },
        )];
        if let Some(evidence) = evidence {
            batch.push((Actor::engine(), evidence));
            if engine.commit_review(
                &self.inv.run_id,
                &self.inv.node,
                self.inv.visit,
                &self.inv.base_commit,
                Some(&self.session_id),
                batch.clone(),
            )? {
                return Ok((true, proxy_stats));
            }
            let state = engine.fold_run_state(&self.inv.run_id)?;
            if !state.status.is_final() && state.active_sessions.contains_key(&self.session_id) {
                batch.truncate(1);
                engine.append_next_events(&self.inv.run_id, batch)?;
            }
            return Ok((false, proxy_stats));
        }
        engine
            .append_next_events(&self.inv.run_id, batch)
            .map(|_| (true, proxy_stats))
    }

    /// Terminates a lost provider session cleanly and records `EventBody::SessionLost`.
    async fn close_lost(
        mut self,
        engine: &Engine,
        cause_label: String,
    ) -> Result<Option<yunta_sandbox::proxy::ProxyStats>, ProtocolError> {
        engine.unregister_live_session(&self.session_id);
        // best-effort: close provider session process during fallback handover.
        let _ = self.session.control.close().await;
        self.release_codex_auth().await;
        let proxy_stats = if let Some(p) = self.proxy.take() {
            Some(p.close().await)
        } else {
            None
        };
        #[cfg(unix)]
        for bridge in std::mem::take(&mut self.loopback_bridges) {
            bridge.close().await;
        }
        drop(self._tool_server);
        engine.append_next_event(
            &self.inv.run_id,
            Actor::engine(),
            EventBody::SessionLost {
                session: self.session_id,
                cause: cause_label,
            },
        )?;
        Ok(proxy_stats)
    }
}

/// Limit inline session failure attribution hints to the first three relevant proxy targets.
const MAX_ATTRIBUTED_PROXY_DENIALS: usize = 3;

fn normalize_host_for_attribution(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn is_private_or_loopback_host(host: &str) -> bool {
    let norm = normalize_host_for_attribution(host);
    if norm.is_empty() {
        return false;
    }
    if let Ok(ip) = norm.parse::<std::net::IpAddr>() {
        return yunta_domain::network_address::is_non_global_ip(ip)
            || yunta_domain::network_address::is_any_loopback_ip(ip)
            || yunta_domain::network_address::is_unconditionally_forbidden_ip(ip);
    }
    norm == "localhost"
        || norm.ends_with(".localhost")
        || norm.ends_with(".local")
        || norm.ends_with(".internal")
        || !norm.contains('.')
}

fn is_relevant_provider_denial(
    denial: &yunta_sandbox::proxy::ProxyDenial,
    provider_or_gateway_hosts: &BTreeSet<String>,
) -> bool {
    if denial.reason == yunta_sandbox::proxy::ProxyDenialReason::UpstreamProxyError {
        return true;
    }
    denial.host.as_deref().is_some_and(|h| {
        let norm = normalize_host_for_attribution(h);
        !norm.is_empty()
            && provider_or_gateway_hosts.iter().any(|pat| {
                pat != "*" && yunta_domain::policy::host_matches_deny_pattern(&norm, pat)
            })
    })
}

fn proxy_denial_reason_label(reason: yunta_sandbox::proxy::ProxyDenialReason) -> &'static str {
    use yunta_sandbox::proxy::ProxyDenialReason;
    match reason {
        ProxyDenialReason::HostNotAllowed => "host_not_allowed",
        ProxyDenialReason::PolicyDeniedHost => "policy_denied_host",
        ProxyDenialReason::PrivateOrLoopbackForbidden => "private_or_loopback_forbidden",
        ProxyDenialReason::NonStandardPortForbidden => "non_standard_port_forbidden",
        ProxyDenialReason::DeniedLoopbackPort => "denied_loopback_port",
        ProxyDenialReason::UpstreamProxyError => "upstream_proxy_error",
        ProxyDenialReason::UpstreamConnectFailed => "upstream_connect_failed",
        ProxyDenialReason::DnsResolutionFailed => "dns_resolution_failed",
        ProxyDenialReason::MalformedTarget => "malformed_target",
        ProxyDenialReason::AuthRequired => "auth_required",
        ProxyDenialReason::ConcurrencyLimit => "concurrency_limit",
    }
}

fn proxy_denial_fix(
    reason: yunta_sandbox::proxy::ProxyDenialReason,
    has_upstream_proxy: bool,
) -> &'static str {
    use yunta_sandbox::proxy::ProxyDenialReason;
    match reason {
        ProxyDenialReason::HostNotAllowed => {
            "add the required host to `network.hosts` or configure a gateway"
        }
        ProxyDenialReason::PolicyDeniedHost => {
            "check organization `network.hosts_deny`, or list the host in the provider's `hosts:` when it has a gateway"
        }
        ProxyDenialReason::PrivateOrLoopbackForbidden
        | ProxyDenialReason::NonStandardPortForbidden
        | ProxyDenialReason::DeniedLoopbackPort => {
            "declare the provider's `gateway` with the matching `access` mode instead of raw private or non-standard endpoints"
        }
        ProxyDenialReason::UpstreamProxyError => {
            "verify `network.upstream_proxy` reachability and credentials"
        }
        ProxyDenialReason::UpstreamConnectFailed => {
            if has_upstream_proxy {
                "verify upstream reachability through `network.upstream_proxy`"
            } else {
                "if outbound traffic requires a corporate proxy, set `network.upstream_proxy` in machine, organization, or person config"
            }
        }
        ProxyDenialReason::DnsResolutionFailed => {
            "verify host DNS resolution or configure `network.upstream_proxy` for split-horizon networks"
        }
        ProxyDenialReason::MalformedTarget
        | ProxyDenialReason::AuthRequired
        | ProxyDenialReason::ConcurrencyLimit => {
            "inspect `yunta check --config` and gateway configuration"
        }
    }
}

fn is_benign_mode_a_sentinel_line(
    line_lower: &str,
    runner_kind: yunta_providers::declaration::ProviderKind,
    load_person_config: bool,
) -> bool {
    if line_lower.contains("failed to install system skills") {
        return true;
    }
    if runner_kind == yunta_providers::declaration::ProviderKind::Codex && !load_person_config {
        const SENTINELS: &[&str] = &[
            "skills",
            "rules",
            "plugins",
            "memories",
            "agents",
            "hooks",
            ".env",
            "hooks.json",
            "agents.md",
            "agents.override.md",
            "config.toml",
        ];
        let mut rest = line_lower;
        while let Some(idx) = rest.find("/ch/") {
            let Some(after) = rest.get(idx + 4..) else {
                break;
            };
            let path_tail = after
                .split(|c: char| {
                    c.is_whitespace() || matches!(c, ':' | ',' | '"' | '\'' | ')' | ']' | '>')
                })
                .next()
                .unwrap_or("");
            let mut segs = path_tail.split('/').filter(|s| !s.is_empty());
            let first = segs.next();
            let second = segs.next();
            if first.is_some_and(|s| SENTINELS.contains(&s))
                || second.is_some_and(|s| SENTINELS.contains(&s))
            {
                return true;
            }
            rest = after;
        }
    }
    false
}

fn contains_ascii_token(haystack: &str, token: &str) -> bool {
    haystack
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|tok| tok == token)
}

fn has_provider_or_gateway_proxy_failure(
    proxy_stats: Option<&yunta_sandbox::proxy::ProxyStats>,
    provider_or_gateway_hosts: &BTreeSet<String>,
) -> bool {
    proxy_stats.is_some_and(|stats| {
        stats
            .denied_targets
            .iter()
            .any(|d| is_relevant_provider_denial(d, provider_or_gateway_hosts))
    })
}

/// Appends cumulative, actionable failure attribution hints (egress proxy denials/connect
/// failures, corporate TLS inspection, and sandbox permission errors) to `base_detail`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn attribute_session_failure(
    base_detail: &str,
    proxy_stats: Option<&yunta_sandbox::proxy::ProxyStats>,
    provider_or_gateway_hosts: &BTreeSet<String>,
    provider_id: &str,
    runner_kind: yunta_providers::declaration::ProviderKind,
    load_person_config: bool,
    has_ca_bundle: bool,
    has_upstream_proxy: bool,
    is_remote: bool,
) -> String {
    let mut hints: Vec<String> = Vec::new();

    // 1. Provider/gateway proxy denials, provider connect failures, and global upstream proxy errors.
    if let Some(stats) = proxy_stats {
        let relevant: Vec<&yunta_sandbox::proxy::ProxyDenial> = stats
            .denied_targets
            .iter()
            .filter(|d| is_relevant_provider_denial(d, provider_or_gateway_hosts))
            .take(MAX_ATTRIBUTED_PROXY_DENIALS)
            .collect();
        if let Some(first) = relevant.first() {
            let formatted: Vec<String> = relevant
                .iter()
                .map(|d| {
                    let target = match d.host.as_deref() {
                        Some(host) if is_remote && is_private_or_loopback_host(host) => {
                            "<private-endpoint>".to_string()
                        }
                        Some(host) => match d.port {
                            Some(port) => format!("{host}:{port}"),
                            None => host.to_string(),
                        },
                        None => "<unknown-target>".to_string(),
                    };
                    format!("{target} ({})", proxy_denial_reason_label(d.reason))
                })
                .collect();
            let fix = proxy_denial_fix(first.reason, has_upstream_proxy);
            hints.push(format!(
                "Egress proxy recorded: {} ({fix}).",
                formatted.join(", ")
            ));
        }
    }

    // 2. Corporate TLS inspection without a configured CA bundle.
    if !has_ca_bundle {
        let lower = base_detail.to_ascii_lowercase();
        let tls_markers = [
            "unknown issuer",
            "unable to get local issuer certificate",
            "self signed certificate",
            "self_signed_cert_in_chain",
            "certificate verify failed",
            "x509:",
        ];
        if tls_markers.iter().any(|m| lower.contains(m)) {
            hints.push(
                "Corporate TLS inspection detected without a configured root CA; set `network.ca_bundle` in machine, organization, or person config."
                    .to_string(),
            );
        }
    }

    // 3. Sandbox EPERM/EACCES matching exact closing parens while ignoring benign Mode A sentinel stderr.
    let has_sandbox_eperm = base_detail.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        if is_benign_mode_a_sentinel_line(&lower, runner_kind, load_person_config) {
            return false;
        }
        lower.contains("(os error 1)")
            || lower.contains("(os error 13)")
            || lower.contains("operation not permitted")
            || contains_ascii_token(line, "EPERM")
            || contains_ascii_token(line, "EACCES")
    });
    if has_sandbox_eperm {
        hints.push(format!(
            "Sandbox denied filesystem or IPC access; run `yunta doctor --provider {provider_id}` and `yunta check --config` to inspect confinement or `permissions.read.deny` conflicts."
        ));
    }

    if hints.is_empty() {
        base_detail.to_string()
    } else {
        format!("{base_detail}. {}", hints.join(" "))
    }
}

#[allow(clippy::too_many_arguments)]
fn enrich_session_failure_cause(
    cause: &mut DomainSessionFailureCause,
    redactor: &yunta_sandbox::env::SecretRedactor,
    proxy_stats: Option<&yunta_sandbox::proxy::ProxyStats>,
    provider_or_gateway_hosts: &BTreeSet<String>,
    provider_id: &str,
    runner_kind: yunta_providers::declaration::ProviderKind,
    load_person_config: bool,
    has_ca_bundle: bool,
    has_upstream_proxy: bool,
    is_remote: bool,
) {
    match cause {
        DomainSessionFailureCause::RefusedFinal { detail } => {
            let redacted = redactor.redact(detail);
            *detail = attribute_session_failure(
                &redacted,
                proxy_stats,
                provider_or_gateway_hosts,
                provider_id,
                runner_kind,
                load_person_config,
                has_ca_bundle,
                has_upstream_proxy,
                is_remote,
            );
        }
        DomainSessionFailureCause::Died
        | DomainSessionFailureCause::Silent
        | DomainSessionFailureCause::Unreachable
            if has_provider_or_gateway_proxy_failure(proxy_stats, provider_or_gateway_hosts) =>
        {
            let base = match cause {
                DomainSessionFailureCause::Died => "provider process exited",
                DomainSessionFailureCause::Silent => "provider stopped responding",
                DomainSessionFailureCause::Unreachable => "provider unreachable",
                _ => unreachable!(),
            };
            let detail = attribute_session_failure(
                base,
                proxy_stats,
                provider_or_gateway_hosts,
                provider_id,
                runner_kind,
                load_person_config,
                has_ca_bundle,
                has_upstream_proxy,
                is_remote,
            );
            *cause = DomainSessionFailureCause::RefusedFinal { detail };
        }
        _ => {}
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

fn commit_judged_tree(
    engine: &Engine,
    inv: &SessionInvocation,
) -> Result<Option<String>, yunta_workspace::git::WorkspaceError> {
    let ignored = yunta_sandbox::bwrap::active_markers_under(&inv.tree);
    let sha = engine.workspace().engine_commit_excluding(
        &inv.tree,
        inv.run_id.as_str(),
        inv.node.as_str(),
        &format!("yunta: complete {}", inv.node.as_str()),
        &ignored,
        inv.repairing_integration,
    )?;
    // Keep an isolated checkout on the recorded base until integration owns its commit.
    if inv.keep_open_for_integration && sha.is_some() {
        engine
            .workspace()
            .git()
            .run(&inv.tree, &["reset", "--mixed", &inv.base_commit])?;
    }
    Ok(sha)
}

/// Only an interrupted task with the same plan, base and dirty checkout can
/// bypass generation. It still runs the entire closing and integration path.
pub(super) async fn check_recovered_task(
    engine: &Engine,
    inv: &mut SessionInvocation,
    events: &[Event],
) -> Result<Option<VisitOutcome>, ProtocolError> {
    let Some(task) = &inv.current_task else {
        return Ok(None);
    };
    if inv.parked_resume.is_some()
        || !inv.carried_notes.is_empty()
        || !inv.decision_resolutions.is_empty()
        || !undelivered_messages(events, &inv.node, Some(&task.id), None).is_empty()
        || task.criteria.is_empty()
        || inv.repairing_integration
    {
        return Ok(None);
    }
    let previous = events
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, ev)| match &ev.body {
            EventBody::TaskStarted {
                task: id,
                node,
                base_commit,
                isolated,
                ..
            } if id == &task.id && node == &inv.node => Some((idx, base_commit, *isolated)),
            _ => None,
        });
    let Some((start, base, isolated)) = previous else {
        return Ok(None);
    };
    if base != &inv.base_commit || isolated != inv.keep_open_for_integration {
        return Ok(None);
    }
    let mut owner = None;
    let mut interrupted = false;
    for ev in events.iter().skip(start + 1) {
        match &ev.body {
            EventBody::SessionOpened {
                session,
                task: Some(id),
                node,
                ..
            } if id == &task.id && node == &inv.node => owner = Some(session),
            EventBody::NodeFailed { node, failure, .. } if node == &inv.node => {
                interrupted = matches!(
                    failure,
                    Failure::Cap { .. } | Failure::Infra { .. } | Failure::Interrupted { .. }
                )
            }
            EventBody::RunResumed { .. } | EventBody::RunStopped { .. } if owner.is_some() => {
                interrupted = true
            }
            EventBody::TaskClosed { task: id, node, .. } if id == &task.id && node == &inv.node => {
                return Ok(None)
            }
            _ => {}
        }
    }
    let Some(session) = owner.filter(|_| interrupted) else {
        return Ok(None);
    };
    let git = engine.workspace().git();
    if git.rev_parse(&inv.tree, "HEAD").as_ref().ok() != Some(&inv.base_commit)
        || !git.is_dirty(&inv.tree).unwrap_or(false)
    {
        return Ok(None);
    }
    let verdict = evaluate_closing_judgment(
        engine,
        inv,
        session,
        1,
        &Arc::new(Mutex::new(SessionToolState::default())),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .await?;
    if engine.is_shutting_down()
        || engine.fold_run_state(&inv.run_id)?.status != yunta_domain::event::RunStatus::Running
    {
        return Ok(Some(VisitOutcome::Parked));
    }
    match verdict {
        ClosingVerdict::Passed { needs_commit: true } => {
            let commit_sha = commit_judged_tree(engine, inv).map_err(|e| {
                ProtocolError::new(ErrorCode::Internal, Some("workspace"), e.to_string())
            })?;
            Ok(Some(VisitOutcome::Finished {
                outputs: BTreeMap::new(),
                commit_sha,
                live_session: None,
            }))
        }
        ClosingVerdict::Passed {
            needs_commit: false,
        } => Ok(None),
        ClosingVerdict::Retryable { feedback, .. } => {
            inv.recovered_feedback = Some(feedback);
            Ok(None)
        }
        ClosingVerdict::Terminal(failure) => Ok(Some(VisitOutcome::Failed(failure))),
    }
}

pub(crate) async fn run_confined_session(
    engine: &Engine,
    inv: SessionInvocation,
) -> Result<VisitOutcome, ProtocolError> {
    Box::pin(run_assigned_session(engine, inv, None)).await
}

/// A review group resolves and writes one authorized snapshot for every seat.
/// The exact bytes in the review digest also supply each role's initial prompt.
struct SessionKnowledge {
    project_id: String,
    ro_dir: PathBuf,
    markdown: String,
}

impl SessionKnowledge {
    fn prepare<'a>(
        engine: &Engine,
        run_id: &RunId,
        state: &RunState,
        attributes: &BTreeMap<String, Vec<String>>,
        primary_runners: impl Iterator<Item = &'a ResolvedRunner>,
    ) -> Result<Arc<Self>, Failure> {
        if let Some(policy) = engine.active_policy() {
            for runner in primary_runners {
                policy
                    .check_provider_and_model(runner.provider_id.as_str(), runner.model.as_deref())
                    .map_err(|(rule, msg)| Failure::Session {
                        cause: DomainSessionFailureCause::RefusedFinal {
                            detail: format!("[{rule}] {msg}"),
                        },
                    })?;
            }
        }
        let project_id = state
            .project
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "default".to_string());
        let ro_dir = engine
            .data_dir()
            .join("runs")
            .join(run_id.as_str())
            .join("ro");
        let resolved = engine
            .knowledge()
            .materialize_for_run_with_auth(
                &ro_dir,
                &KnowledgeResolveParams {
                    project_id: Some(project_id.clone()),
                    actor_groups: Vec::new(),
                    attributes: attributes.clone(),
                    budget_bytes: None,
                },
                Some(engine.workspace().git()),
                || engine.remote_git_auth(),
            )
            .map_err(|_| Failure::Infra {
                detail: "Cannot prepare the authorized knowledge for this session".into(),
                retries: 0,
            })?;
        Ok(Arc::new(Self {
            project_id,
            ro_dir,
            markdown: resolved.compiled.markdown,
        }))
    }
}

struct ReviewAssignment {
    knowledge: Arc<SessionKnowledge>,
    role: yunta_domain::id::RunnerName,
    contract: Digest,
    verify_model: bool,
}

async fn run_assigned_session(
    engine: &Engine,
    inv: SessionInvocation,
    review: Option<ReviewAssignment>,
) -> Result<VisitOutcome, ProtocolError> {
    // Streaming observations or an interrupt request cannot guarantee a hard ceiling.
    if inv.state.config.limits.strict_token_budget
        && (inv.state.effective_token_cap() > 0
            || super::budget::session_ceiling(&inv.state, inv.max_weighted_tokens).is_some()
            || super::budget::ceiling(engine, &inv.state, false).is_some())
    {
        return Ok(VisitOutcome::Failed(Failure::Infra {
            detail: "Strict weighted token limits require an enforceable provider ceiling".into(),
            retries: 0,
        }));
    }
    if let Some(failure) = engine.budgets.admission_failure(
        engine,
        &inv.run_id,
        inv.node_kind == SessionNodeKind::Tasks,
        inv.max_weighted_tokens,
        review.is_some(),
    )? {
        return Ok(VisitOutcome::Failed(failure));
    }
    let mut handover: Option<HandoverDigest> = None;
    let mut last_stop_reason = RunStopReason::QuotaExhausted;

    let knowledge = if let Some(assignment) = &review {
        Arc::clone(&assignment.knowledge)
    } else {
        match SessionKnowledge::prepare(
            engine,
            &inv.run_id,
            &inv.state,
            &inv.node_attributes,
            inv.runners.first().into_iter(),
        ) {
            Ok(knowledge) => knowledge,
            Err(failure) => return Ok(VisitOutcome::Failed(failure)),
        }
    };
    let active_policy = engine.active_policy();
    let rag_attributes: BTreeMap<String, Value> = inv
        .node_attributes
        .iter()
        .map(|(k, vals)| (k.clone(), serde_json::json!(vals)))
        .collect();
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

        let mut resolved_secrets = resolve_declared_secrets(&inv.launch_config, &inv.secrets)
            .map_err(|e| e.refusal(engine.is_remote_mode()))?;
        resolved_secrets.extend(super::confinement::resolve_provider_secrets(
            &inv.launch_config,
            &runner.provider_secrets,
        ));
        // A credential the provider's secrets declare must resolve: launching without it would
        // fail authentication with the person's login already withheld.
        if let Some((var, secret)) = yunta_domain::config::credential_secrets(
            runner.declaration.builtin,
            &runner.provider_secrets,
        )
        .find(|(var, _)| {
            resolved_secrets
                .get(*var)
                .is_none_or(|v| v.trim().is_empty())
        }) {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("provider_secret_unavailable"),
                format!(
                    "provider `{}` takes its credential `{var}` from secret `{secret}`, which is undeclared, does not resolve, or is empty",
                    runner.provider_id
                ),
            ));
        }
        engine.remember_redaction_secrets(resolved_secrets.values().cloned());
        let mut base_secret_vals = engine.collect_redaction_secrets();
        base_secret_vals.extend(resolved_secrets.values().cloned());
        let redactor =
            yunta_sandbox::env::SecretRedactor::with_patterns(base_secret_vals, redaction_patterns);

        let mut pending_native_handle: Option<String> = None;
        let mut pending_degraded: Vec<(String, String)> = Vec::new();
        let push_pending_degraded =
            |list: &mut Vec<(String, String)>, capability: &str, why: String| {
                if let Some(existing) = list.iter_mut().find(|(c, _)| c == capability) {
                    existing.1 = why;
                } else {
                    list.push((capability.to_string(), why));
                }
            };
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
                        push_pending_degraded(
                            &mut pending_degraded,
                            "resume",
                            format!(
                                "parked session `{}` recorded no resume handle; opened fresh session over intact worktree",
                                cand.session_id
                            ),
                        );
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

            let run_events = engine.events_for_run(&inv.run_id)?;
            let mut saved_instructions = VecDeque::new();
            for (digest, interrupt) in undelivered_messages(
                &run_events,
                &inv.node,
                inv.current_task.as_ref().map(|t| &t.id),
                review.as_ref().map(|a| &a.role),
            ) {
                let message = engine
                    .blobs()
                    .get(&digest)
                    .ok()
                    .filter(|bytes| Digest::of_bytes(bytes) == digest)
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .ok_or_else(|| {
                        ProtocolError::invalid(
                            "missing_instruction",
                            "Cannot recover an undelivered instruction",
                        )
                    })?;
                if !message.trim().is_empty() {
                    saved_instructions.push_back((message, digest, interrupt));
                }
            }
            let mut initial_tool_state = if inv.parked_resume.is_some() {
                super::prompt::hydrate_parked_tool_state(
                    engine.blobs().as_ref(),
                    &run_events,
                    &inv.node,
                    inv.current_task.as_ref().map(|t| &t.id),
                    &inv.declared_outputs,
                    inv.plan_self,
                    super::criterion_evidence(&run_events, &inv.checked, &inv.node).waived_proofs,
                )
            } else {
                SessionToolState::default()
            };
            if initial_tool_state.accepted_tasks.is_none() {
                if let Some((output, prior)) = super::prompt::prior_plan_output(&inv, &run_events) {
                    let value = prior.load(engine).map_err(|detail| {
                        ProtocolError::new(ErrorCode::Internal, Some("evidence_error"), detail)
                    })?;
                    initial_tool_state.published_draft =
                        Some(Arc::new(crate::tools::session_handler::PlanDraft {
                            output,
                            digest: prior.digest,
                            value,
                        }));
                }
            }
            let draft = initial_tool_state.published_draft.clone();
            initial_tool_state.independent_review = review.is_some();
            if let Some(assignment) = &review {
                initial_tool_state.posted_findings =
                    review_findings(&run_events, &inv.node, &assignment.role);
            }
            let tool_state = Arc::new(Mutex::new(initial_tool_state));
            let rt_handle = tokio::runtime::Handle::current();

            // Wire callbacks for all 17 run tools against live engine state.
            let engine_ref = engine.runtime_handle();
            let run_id_ev = inv.run_id.clone();
            let session_plan = inv.checked.clone();
            let reviewer = review.as_ref().map(|_| Actor {
                kind: yunta_domain::event::ActorKind::Agent,
                id: session_id.to_string(),
                ..Actor::engine()
            });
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
                let actor = if matches!(body, EventBody::FindingPosted { .. }) {
                    reviewer.clone().unwrap_or_else(Actor::engine)
                } else {
                    Actor::engine()
                };
                engine_ref
                    .append_next_event(&run_id_ev, actor, body)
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
            let cfg_cmd = inv.launch_config.clone();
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
            let cfg_chk = inv.launch_config.clone();
            let scope_chk = inv.scope_patterns.clone();
            let granted_scope_chk = inv.granted_scope.clone();
            let writes_chk = writes_tree;
            let task_chk = inv.current_task.clone();
            let spec_chk = inv.accepted_spec.clone();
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
                let spec_c = spec_chk.clone();
                let spec_prot_c = spec_prot_chk.clone();
                let ncrit_c = node_criteria_chk.clone();
                let approved_j_c = approved_judges_chk.clone();
                let level0_c = level0_test_paths_chk.clone();
                let st_c = Arc::clone(&state_chk);
                rt_chk.block_on(async move {
                    let (extra_scope, plan_self_tasks, submitted_spec) = st_c
                        .lock()
                        .map(|g| {
                            (
                                g.granted_extra_scope.clone(),
                                g.accepted_tasks.clone(),
                                g.accepted_spec.clone(),
                            )
                        })
                        .unwrap_or_default();
                    let effective_spec = submitted_spec.or(spec_c);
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
                        effective_spec.as_ref(),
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
                    knowledge.project_id.clone(),
                    Vec::new(),
                )
            });

            let rag_search: Option<crate::tools::session_handler::RagSearchFn> =
                has_on_demand_knowledge.then(|| {
                    let rt_for_rag = engine.runtime_handle();
                    let run_id_for_rag = inv.run_id.clone();
                    let node_for_rag = inv.node.clone();
                    let visit_for_rag = inv.visit;
                    let project_for_rag = knowledge.project_id.clone();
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
                config: inv.launch_config.clone(),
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
            // Compute denied loopback ports first; exempt ONLY the built-in gateway port when
            // built-in `yunta-server` key-through-gateway supersedes external gateways.
            let mut denied_ports = engine.denied_loopback_ports_for_run(&inv.run_id);
            let gateway_cred = engine.mint_gateway_session_token(
                &inv.run_id,
                &session_id,
                &knowledge.project_id,
                &run_starter_actor,
                runner.kind.as_str(),
                effective_gateway_cap,
                session_ttl_ms,
            );
            let mut extra_private_endpoints: Vec<(String, u16)> = Vec::new();
            let mut external_non_loopback_private_endpoints: Vec<(String, u16)> = Vec::new();
            let mut extra_public_endpoints: Vec<(String, u16)> = Vec::new();
            let mut extra_denied_hosts: BTreeSet<String> = BTreeSet::new();
            let mut session_secret_vals = engine.collect_redaction_secrets();
            session_secret_vals.extend(resolved_secrets.values().cloned());
            let mut session_gateway_label: Option<String> = None;

            if let Some((ref gw_url, _, ref jwt)) = gateway_cred {
                if let Ok(parsed) = url::Url::parse(gw_url) {
                    if let (Some(host), Some(port)) =
                        (parsed.host_str(), parsed.port_or_known_default())
                    {
                        let norm_host = normalize_gateway_host(host);
                        extra_private_endpoints.push((norm_host.clone(), port));
                        if yunta_domain::network_address::is_canonical_loopback_host(&norm_host) {
                            denied_ports.retain(|&p| p != port);
                        }
                        let origin = format!("{}://{host}:{port}", parsed.scheme());
                        session_gateway_label = Some(format!("yunta-server ({origin}, private)"));
                    }
                }
                if !jwt.is_empty() {
                    session_secret_vals.push(jwt.clone());
                }
            }

            // When the built-in gateway does not supersede, resolve any configured external
            // provider gateway.
            let external_gateway = if gateway_cred.is_none() {
                let resolved_cfg = inv
                    .launch_config
                    .host
                    .resolve_provider_config(&runner.provider_id)
                    .map_err(|err| match err {
                        yunta_domain::config::ProviderLookupError::UnknownProvider(id) => {
                            ProtocolError::invalid(
                                "unknown_provider",
                                format!("provider `{id}` is not configured and is not a built-in CLI"),
                            )
                        }
                        yunta_domain::config::ProviderLookupError::AmbiguousCliGateway {
                            cli,
                            profiles,
                        } => ProtocolError::invalid(
                            "ambiguous_cli_gateway_binding",
                            format!(
                                "built-in CLI `{cli}` has multiple gateway-bound profiles ({}); reference a profile explicitly",
                                profiles.join(", ")
                            ),
                        ),
                    })?;
                if let Some((canonical_id, pcfg)) = resolved_cfg {
                    resolve_provider_gateway(
                        canonical_id,
                        pcfg,
                        &runner.declaration,
                        &inv.launch_config,
                        active_policy.as_ref(),
                        &denied_ports,
                        engine.is_external_sandbox(),
                        engine.is_remote_mode(),
                    )
                    .await?
                } else {
                    None
                }
            } else {
                None
            };

            if let Some(ref ext_gw) = external_gateway {
                match ext_gw.access {
                    yunta_domain::config::GatewayAccess::Private => {
                        if ext_gw.parsed_url.is_loopback {
                            extra_private_endpoints
                                .push((ext_gw.parsed_url.host.clone(), ext_gw.parsed_url.port));
                        } else {
                            external_non_loopback_private_endpoints
                                .push((ext_gw.parsed_url.host.clone(), ext_gw.parsed_url.port));
                        }
                    }
                    yunta_domain::config::GatewayAccess::Public => {
                        extra_public_endpoints
                            .push((ext_gw.parsed_url.host.clone(), ext_gw.parsed_url.port));
                    }
                }
                extra_denied_hosts.extend(ext_gw.suppressed_proxy_deny_hosts.iter().cloned());
                session_gateway_label = Some(ext_gw.audit_label.clone());
            }

            // Build `effective_declaration`, strip suppressed hosts and credentials, and stage
            // session-local CA bundles BEFORE proxy bind.
            let host_home = host_home_dir();
            let mut effective_declaration = runner.declaration.clone();
            if let Some(ref ext_gw) = external_gateway {
                if !ext_gw.suppressed_builtin_hosts.is_empty() {
                    effective_declaration.hosts.retain(|h| {
                        !ext_gw
                            .suppressed_builtin_hosts
                            .contains(&normalize_gateway_host(h))
                    });
                }
            }
            // The person's login is never offered when the built-in gateway's run token or the
            // provider's own secrets are the credential.
            let credential_is_secrets = yunta_domain::config::credential_secrets(
                runner.declaration.builtin,
                &runner.provider_secrets,
            )
            .next()
            .is_some();
            let strip_keychain = gateway_cred.is_some() || credential_is_secrets;
            let isolation_extras = if strip_keychain {
                prepare_gateway_credential_isolation(
                    &mut effective_declaration,
                    &host_home,
                    &sess_dir,
                )
                .await?
            } else {
                GatewayIsolationExtras::default()
            };
            let ca_bundle = crate::trust::load_ca_bundle(
                &inv.launch_config.host,
                &host_home,
                engine.data_dir(),
                &[engine.project_root(), &inv.tree],
            )
            .map_err(|err| crate::trust::ca_bundle_refusal(&err, engine.is_remote_mode()))?;

            // Prepare isolated per-run `CODEX_HOME` (Mode A) or macOS Keychain-only compatibility
            // (Mode B) BEFORE proxy bind and confinement setup so Mode A strips host `.codex`
            // state/keychains and registers any synthesized trusted API key in the redactor.
            let mut codex_prep = if runner.kind == yunta_providers::declaration::ProviderKind::Codex
            {
                let has_gateway = gateway_cred.is_some() || external_gateway.is_some();
                // The Codex home synthesizes its own login from a trusted `OPENAI_API_KEY` when
                // no gateway is set, so only a gateway's credential withholds the home's login.
                let codex_home_strip =
                    gateway_cred.is_some() || (external_gateway.is_some() && credential_is_secrets);
                let trusted_pcfg = inv
                    .launch_config
                    .host
                    .resolve_provider_config(&runner.provider_id)
                    .ok()
                    .flatten()
                    .map(|(_, p)| p);
                let trusted_api_key = if !has_gateway && !codex_home_strip {
                    crate::exec_loop::codex_home::resolve_trusted_codex_api_key_from_session(
                        trusted_pcfg,
                        &resolved_secrets,
                    )
                } else {
                    None
                };
                if let Some(ref k) = trusted_api_key {
                    session_secret_vals.push(k.clone());
                    engine.remember_redaction_secrets([k.clone()]);
                }
                let org_denied_hosts: Vec<String> = active_policy
                    .as_ref()
                    .map(|p| p.network_hosts_deny.clone())
                    .unwrap_or_default();
                let mut allowed_exact_hosts = BTreeSet::new();
                for h in effective_declaration
                    .hosts
                    .iter()
                    .map(String::as_str)
                    .chain(inv.state.config.network_hosts.iter().map(String::as_str))
                    .chain(
                        effective_declaration
                            .builtin
                            .into_iter()
                            .flat_map(|b| b.profile().hosts.iter().copied()),
                    )
                {
                    let norm = normalize_gateway_host(h);
                    if !norm.is_empty() && !norm.contains('*') {
                        allowed_exact_hosts.insert(norm);
                    }
                }
                let bucket_parent = engine.data_dir().join("r").join(short_run).join("ch");
                let session_role = if review.is_some() { "review" } else { "worker" };
                let effective_base_url_for_bucket = gateway_cred
                    .as_ref()
                    .map(|(u, _, _)| u.as_str())
                    .or_else(|| {
                        external_gateway
                            .as_ref()
                            .map(|g| g.effective_base_url.as_str())
                    });
                let prep = match crate::exec_loop::codex_home::prepare_codex_home(
                    crate::exec_loop::codex_home::PrepareCodexHomeInput {
                        host_home: &host_home,
                        data_dir: engine.data_dir(),
                        bucket_parent_dir: &bucket_parent,
                        bucket_key: Some(crate::exec_loop::codex_home::CodexBucketKey {
                            canonical_provider_id: runner.provider_id.as_str(),
                            session_role,
                            node_path: inv.node.as_str(),
                            task_id: inv.current_task.as_ref().map(|t| t.id.as_str()),
                            review_role: review.as_ref().map(|r| r.role.as_str()),
                            strip_keychain: codex_home_strip,
                            effective_base_url: effective_base_url_for_bucket,
                        }),
                        run_id: Some(inv.run_id.clone()),
                        config: &inv.launch_config,
                        org_denied_hosts: &org_denied_hosts,
                        allowed_exact_hosts: &allowed_exact_hosts,
                        load_person_config: inv.load_person_config,
                        model_is_auto: runner.model.is_none(),
                        has_gateway,
                        strip_keychain: codex_home_strip,
                        trusted_api_key,
                        allow_writeback: true,
                        is_remote: engine.is_remote_mode(),
                        pool_registry: Some(engine.codex_auth_pools()),
                    },
                )
                .await
                {
                    Ok(p) => p,
                    Err(crate::exec_loop::codex_home::CodexHomeError::HostAuthDenied(detail)) => {
                        drop(tool_server);
                        return Ok(VisitOutcome::Failed(Failure::Session {
                            cause: DomainSessionFailureCause::RefusedFinal { detail },
                        }));
                    }
                    Err(crate::exec_loop::codex_home::CodexHomeError::Internal(err)) => {
                        drop(tool_server);
                        return Err(err);
                    }
                };
                if prep.mode == crate::exec_loop::codex_home::CodexIsolationMode::ModeA {
                    effective_declaration
                        .state
                        .retain(|s| s != ".codex" && !s.starts_with(".codex/"));
                    effective_declaration.readable.retain(|s| {
                        s != ".codex"
                            && !s.starts_with(".codex/")
                            && s != "Library/Keychains"
                            && s != "Library/Preferences/com.apple.security.plist"
                    });
                }
                for (cap, why) in &prep.degraded_events {
                    push_pending_degraded(&mut pending_degraded, cap, why.clone());
                }
                Some(prep)
            } else {
                None
            };
            let mut codex_auth_lease = codex_prep.as_mut().and_then(|p| p.auth_lease.take());
            let mut codex_cleanup_auth_path =
                codex_prep.as_mut().and_then(|p| p.cleanup_auth_path.take());
            let codex_pre_mcp_overrides = codex_prep
                .as_ref()
                .map(|p| p.pre_mcp_overrides.clone())
                .unwrap_or_default();

            let proxy = match bind_session_proxy_with_gateway_extras(
                &sess_dir,
                super::confinement::proxy_password()?,
                Some(&effective_declaration),
                inv.network.as_ref(),
                &inv.launch_config,
                &inv.mcp_hosts,
                &SessionProxyGatewayExtras {
                    extra_private_endpoints: &extra_private_endpoints,
                    external_non_loopback_private_endpoints:
                        &external_non_loopback_private_endpoints,
                    extra_public_endpoints: &extra_public_endpoints,
                    extra_denied_hosts: &extra_denied_hosts,
                    denied_loopback_ports: &denied_ports,
                },
                engine.is_external_sandbox(),
                active_policy.as_ref(),
            )
            .await
            {
                Ok(p) => p,
                Err(e) => {
                    if let Some(lease) = codex_auth_lease.take() {
                        drop(lease.release_and_sync().await);
                    }
                    crate::exec_loop::codex_home::CodexHomePreparation::cleanup_static_auth(
                        codex_cleanup_auth_path.take(),
                    )
                    .await;
                    drop(tool_server);
                    return Err(ProtocolError::new(ErrorCode::Internal, Some("proxy"), e));
                }
            };
            session_secret_vals.extend(proxy.iter().flat_map(EgressProxy::redaction_values));
            let session_redactor = yunta_sandbox::env::SecretRedactor::with_patterns(
                session_secret_vals,
                redaction_patterns,
            );
            let proxy_ep = proxy.as_ref().map(|p| p.endpoint().clone());
            let mut provider_or_gateway_hosts: BTreeSet<String> = effective_declaration
                .hosts
                .iter()
                .map(|h| normalize_host_for_attribution(h))
                .filter(|h| !h.is_empty())
                .collect();
            if let Some(builtin) = effective_declaration.builtin {
                for h in builtin.profile().hosts {
                    let norm = normalize_host_for_attribution(h);
                    if !norm.is_empty() {
                        provider_or_gateway_hosts.insert(norm);
                    }
                }
            }
            if let Some(ref ext_gw) = external_gateway {
                let norm = normalize_host_for_attribution(&ext_gw.parsed_url.host);
                if !norm.is_empty() {
                    provider_or_gateway_hosts.insert(norm);
                }
            }
            if let Some((ref gw_url, _, _)) = gateway_cred {
                if let Ok(parsed) = url::Url::parse(gw_url) {
                    if let Some(host) = parsed.host_str() {
                        let norm = normalize_host_for_attribution(host);
                        if !norm.is_empty() {
                            provider_or_gateway_hosts.insert(norm);
                        }
                    }
                }
            }
            for (h, _) in extra_private_endpoints
                .iter()
                .chain(external_non_loopback_private_endpoints.iter())
                .chain(extra_public_endpoints.iter())
            {
                let norm = normalize_host_for_attribution(h);
                if !norm.is_empty() {
                    provider_or_gateway_hosts.insert(norm);
                }
            }
            let has_ca_bundle = ca_bundle.has_extra_roots();
            let has_upstream_proxy = inv.launch_config.host.upstream_proxy.is_some();

            // Bind pinned loopback gateway endpoint (and host-side LoopbackBridge on Linux bwrap).
            let mut pinned_loopback: Vec<yunta_sandbox::confinement::PinnedLoopbackEndpoint> =
                Vec::new();
            #[cfg(target_os = "linux")]
            let mut loopback_bridges: Vec<
                yunta_sandbox::loopback_bridge::LoopbackBridge,
            > = Vec::new();
            #[cfg(all(unix, not(target_os = "linux")))]
            let loopback_bridges: Vec<yunta_sandbox::loopback_bridge::LoopbackBridge> = Vec::new();
            if let Some(ref ext_gw) = external_gateway {
                if ext_gw.parsed_url.is_loopback {
                    #[cfg(target_os = "linux")]
                    {
                        if engine.is_external_sandbox() {
                            pinned_loopback.push(
                                yunta_sandbox::confinement::PinnedLoopbackEndpoint {
                                    port: ext_gw.parsed_url.port,
                                    socket_path: None,
                                },
                            );
                        } else {
                            match yunta_sandbox::loopback_bridge::LoopbackBridge::bind(
                                &sess_dir,
                                ext_gw.parsed_url.port,
                                ext_gw.loopback_targets.clone(),
                                &denied_ports,
                                None,
                            ) {
                                Ok(bridge) => {
                                    pinned_loopback.push(
                                        yunta_sandbox::confinement::PinnedLoopbackEndpoint {
                                            port: ext_gw.parsed_url.port,
                                            socket_path: Some(bridge.socket_path().to_path_buf()),
                                        },
                                    );
                                    loopback_bridges.push(bridge);
                                }
                                Err(err) => {
                                    if let Some(lease) = codex_auth_lease.take() {
                                        drop(lease.release_and_sync().await);
                                    }
                                    crate::exec_loop::codex_home::CodexHomePreparation::cleanup_static_auth(
                                        codex_cleanup_auth_path.take(),
                                    )
                                    .await;
                                    if let Some(p) = proxy {
                                        p.close().await;
                                    }
                                    for b in loopback_bridges {
                                        b.close().await;
                                    }
                                    drop(tool_server);
                                    return Err(ProtocolError::new(
                                        ErrorCode::Internal,
                                        Some("gateway_bridge"),
                                        err.to_string(),
                                    ));
                                }
                            }
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        pinned_loopback.push(yunta_sandbox::confinement::PinnedLoopbackEndpoint {
                            port: ext_gw.parsed_url.port,
                            socket_path: None,
                        });
                    }
                }
            }

            // Build `Confinement`, applying gateway endpoints, CA bundles, isolation extras, and
            // driver-level settings.
            let helper_bin = super::confinement::resolve_helper_binary();
            let built = build_session_confinement(&SessionConfinementInput {
                tree: &inv.tree,
                project_root: engine.project_root(),
                data_dir: engine.data_dir(),
                session_dir: &sess_dir,
                knowledge_ro_dir: &knowledge.ro_dir,
                session_mark: session_id.as_str(),
                step_id: Some(&format!("{}@{}", inv.node, inv.visit)),
                writable_tree: writes_tree,
                approved_judge_paths: &inv.approved_judge_paths,
                spec_protected_files: &inv.spec_protected_files,
                declaration: &effective_declaration,
                config: &inv.launch_config,
                provider_env: &runner.provider_env,
                secrets: &resolved_secrets,
                proxy: proxy_ep.as_ref(),
                mcp_socket: Some(tool_server.socket_path()),
                external_sandbox: engine.is_external_sandbox(),
                helper_binary: helper_bin.clone(),
                program_override: runner.program_override.as_deref(),
                load_person_config: inv.load_person_config,
            })
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("sandbox"), e.to_string()));
            let built = match built {
                Ok(mut c) => ca_bundle
                    .stage(&sess_dir, &mut c)
                    .await
                    .map(|()| c)
                    .map_err(|err| crate::trust::ca_bundle_refusal(&err, engine.is_remote_mode())),
                Err(err) => Err(err),
            };
            let mut confinement = match built {
                Ok(c) => c,
                Err(err) => {
                    if let Some(lease) = codex_auth_lease.take() {
                        drop(lease.release_and_sync().await);
                    }
                    crate::exec_loop::codex_home::CodexHomePreparation::cleanup_static_auth(
                        codex_cleanup_auth_path.take(),
                    )
                    .await;
                    if let Some(p) = proxy {
                        p.close().await;
                    }
                    #[cfg(unix)]
                    for b in loopback_bridges {
                        b.close().await;
                    }
                    drop(tool_server);
                    return Err(err);
                }
            };

            confinement
                .unreadable
                .extend(isolation_extras.extra_unreadable);
            confinement
                .protected
                .extend(isolation_extras.extra_protected);
            confinement
                .readonly_file_overlays
                .extend(isolation_extras.readonly_file_overlays);
            if let Some(ref prep) = codex_prep {
                prep.apply_to_session_confinement(&mut confinement, &host_home, &inv.launch_config);
            }

            let mut claude_gateway = None;
            let mut codex_gateway = None;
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
                        claude_gateway = Some(build_claude_gateway_settings(
                            "ANTHROPIC_BASE_URL",
                            gw_base,
                            Some(("ANTHROPIC_AUTH_TOKEN", jwt.as_str())),
                        ));
                    }
                    yunta_providers::declaration::ProviderKind::Codex => {
                        let codex_base = format!(
                            "{gw_base}{}",
                            yunta_domain::config::CODEX_DEFAULT_GATEWAY_PATH
                        );
                        confinement
                            .env
                            .insert("OPENAI_BASE_URL".to_string(), codex_base.clone());
                        confinement
                            .env
                            .insert("OPENAI_API_KEY".to_string(), jwt.clone());
                        codex_gateway = Some(build_codex_gateway_override(
                            runner.provider_id.as_str(),
                            false,
                            &codex_base,
                            Some("OPENAI_API_KEY".to_string()),
                        ));
                    }
                    yunta_providers::declaration::ProviderKind::Acp => {
                        let acp_base = format!(
                            "{gw_base}{}",
                            yunta_domain::config::CODEX_DEFAULT_GATEWAY_PATH
                        );
                        confinement
                            .env
                            .insert("OPENAI_BASE_URL".to_string(), acp_base);
                        confinement
                            .env
                            .insert("OPENAI_API_KEY".to_string(), jwt.clone());
                    }
                }
            } else if let Some(ref ext_gw) = external_gateway {
                if let Some(ref base_env) = ext_gw.base_url_env {
                    confinement
                        .env
                        .insert(base_env.clone(), ext_gw.effective_base_url.clone());
                }
                // The credential, if the provider's secrets carry one, is already in the
                // session environment under its variable.
                let credential = yunta_domain::config::credential_secrets(
                    runner.declaration.builtin,
                    &runner.provider_secrets,
                )
                .find_map(|(var, _)| resolved_secrets.get(var).map(|v| (var, v.as_str())));
                match runner.kind {
                    yunta_providers::declaration::ProviderKind::Claude => {
                        let base_env = ext_gw
                            .base_url_env
                            .as_deref()
                            .unwrap_or("ANTHROPIC_BASE_URL");
                        claude_gateway = Some(build_claude_gateway_settings(
                            base_env,
                            &ext_gw.effective_base_url,
                            credential,
                        ));
                    }
                    yunta_providers::declaration::ProviderKind::Codex => {
                        codex_gateway = Some(build_codex_gateway_override(
                            runner.provider_id.as_str(),
                            true,
                            &ext_gw.effective_base_url,
                            credential.map(|(var, _)| var.to_string()),
                        ));
                    }
                    yunta_providers::declaration::ProviderKind::Acp => {}
                }
            }

            let (run_env_eps, run_env_vars) = engine.active_run_env_bindings(&inv.run_id);
            super::confinement::apply_env_endpoints(&mut confinement, &run_env_eps, &run_env_vars);
            confinement.denied_loopback_ports = denied_ports;
            confinement.pinned_loopback = pinned_loopback;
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
            let requested_effort = super::prompt::task_effort(
                runner,
                inv.current_task.as_ref(),
                inv.repairing_integration || inv.recovered_feedback.is_some() || handover.is_some(),
            );
            let session_spec = SessionSpec {
                session_id: session_id.to_string(),
                step_id: Some(format!("{}@{}", inv.node, inv.visit)),
                provider: effective_declaration.clone(),
                program_override: runner.program_override.clone(),
                extra_args: runner.extra_args.clone(),
                model: runner.model.clone(),
                effort: requested_effort.clone(),
                system_prompt: Some(build_system_rules(&offered_specs)),
                tree: inv.tree.clone(),
                session_dir: sess_dir.clone(),
                confinement,
                mcp_socket: Some(tool_server.socket_path().to_path_buf()),
                yunta_binary: helper_bin,
                skills: inv.skills.clone(),
                load_person_config: inv.load_person_config,
                claude_gateway,
                codex_gateway,
                codex_pre_mcp_overrides,
                resume_handle: resume_handle.clone(),
                policy: Arc::clone(&policy) as Arc<dyn PolicyBroker>,
                redactor: session_redactor.clone(),
            };

            let session = match driver.open(session_spec).await {
                Ok(s) if attempted_native_resume && !s.capabilities.resume => {
                    // best-effort: close session that does not support resume before fresh fallback.
                    let _ = s.control.close().await;
                    if let Some(lease) = codex_auth_lease.take() {
                        drop(lease.release_and_sync().await);
                    }
                    crate::exec_loop::codex_home::CodexHomePreparation::cleanup_static_auth(
                        codex_cleanup_auth_path.take(),
                    )
                    .await;
                    if let Some(p) = proxy {
                        p.close().await;
                    }
                    #[cfg(unix)]
                    for b in loopback_bridges {
                        b.close().await;
                    }
                    drop(tool_server);
                    push_pending_degraded(
                        &mut pending_degraded,
                        "resume",
                        format!(
                            "provider `{}` does not advertise resume capability; opened fresh session over intact worktree",
                            runner.name
                        ),
                    );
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
                    if let Some(lease) = codex_auth_lease.take() {
                        drop(lease.release_and_sync().await);
                    }
                    crate::exec_loop::codex_home::CodexHomePreparation::cleanup_static_auth(
                        codex_cleanup_auth_path.take(),
                    )
                    .await;
                    if let Some(p) = proxy {
                        p.close().await;
                    }
                    #[cfg(unix)]
                    for b in loopback_bridges {
                        b.close().await;
                    }
                    drop(tool_server);
                    push_pending_degraded(
                        &mut pending_degraded,
                        "resume",
                        format!(
                            "native resume failed for `{}`: {err}; opened fresh session over intact worktree",
                            runner.name
                        ),
                    );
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
                    if let Some(lease) = codex_auth_lease.take() {
                        drop(lease.release_and_sync().await);
                    }
                    crate::exec_loop::codex_home::CodexHomePreparation::cleanup_static_auth(
                        codex_cleanup_auth_path.take(),
                    )
                    .await;
                    let proxy_stats = if let Some(p) = proxy {
                        Some(p.close().await)
                    } else {
                        None
                    };
                    #[cfg(unix)]
                    for b in loopback_bridges {
                        b.close().await;
                    }
                    drop(tool_server);
                    if engine.is_shutting_down() {
                        return Ok(VisitOutcome::Parked);
                    }
                    let raw_detail = session_redactor
                        .redact(&format!("failed to open `{}` session: {err}", runner.name));
                    let detail = attribute_session_failure(
                        &raw_detail,
                        proxy_stats.as_ref(),
                        &provider_or_gateway_hosts,
                        runner.provider_id.as_str(),
                        runner.kind,
                        inv.load_person_config,
                        has_ca_bundle,
                        has_upstream_proxy,
                        engine.is_remote_mode(),
                    );
                    return Ok(VisitOutcome::Failed(Failure::Session {
                        cause: DomainSessionFailureCause::RefusedFinal { detail },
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
                &inv.launch_config.host,
                &runner.provider_id,
                initial_resolved_model.as_deref(),
                runner.model.is_none(),
                &observed_available_models,
            );
            let opened_model = initial_resolved_model
                .clone()
                .or_else(|| runner.model.clone())
                .unwrap_or_else(|| "auto".to_string());
            let mut opening = vec![(
                Actor::engine(),
                EventBody::SessionOpened {
                    task: inv.current_task.as_ref().map(|t| t.id.clone()),
                    review_role: review.as_ref().map(|r| r.role.clone()),
                    session: session_id.clone(),
                    node: inv.node.clone(),
                    visit: inv.visit,
                    provider: runner.provider_id.clone(),
                    model: opened_model.clone(),
                    requested_model: runner.model.clone(),
                    runner_name: yunta_domain::id::RunnerName::parse(&runner.name).ok(),
                    resume_handle: opened_handle,
                    gateway: session_gateway_label,
                },
            )];
            if let Some(model) = initial_resolved_model.as_ref() {
                opening.push((
                    Actor::engine(),
                    EventBody::SessionModelResolved {
                        session: session_id.clone(),
                        model: model.clone(),
                    },
                ));
            }
            // Install the inbox before subscribers can see the opening event.
            let steer_inbox = Arc::new(Mutex::new(saved_instructions));
            engine.register_live_session(
                session_id.clone(),
                LiveSessionHandle {
                    run_id: inv.run_id.clone(),
                    control: Arc::clone(&session.control),
                    steer_inbox: Arc::clone(&steer_inbox),
                },
            );

            if let Err(err) = engine.append_next_events(&inv.run_id, opening) {
                engine.unregister_live_session(&session_id);
                // best-effort: close newly opened provider session before unwinding.
                let _ = session.control.close().await;
                if let Some(lease) = codex_auth_lease.take() {
                    drop(lease.release_and_sync().await);
                }
                crate::exec_loop::codex_home::CodexHomePreparation::cleanup_static_auth(
                    codex_cleanup_auth_path.take(),
                )
                .await;
                if let Some(p) = proxy {
                    p.close().await;
                }
                #[cfg(unix)]
                for b in loopback_bridges {
                    b.close().await;
                }
                drop(tool_server);
                if engine.is_shutting_down() || err.rule.as_deref() == Some("daemon_shutting_down")
                {
                    return Ok(VisitOutcome::Parked);
                }
                return Err(err);
            }
            let mut degraded_caps_logged = BTreeSet::new();
            for (capability, why) in std::mem::take(&mut pending_degraded) {
                if !degraded_caps_logged.insert(capability.clone()) {
                    continue;
                }
                if let Err(err) = engine.append_next_event(
                    &inv.run_id,
                    Actor::engine(),
                    EventBody::CapabilityDegraded {
                        session: session_id.clone(),
                        capability,
                        why,
                    },
                ) {
                    engine.unregister_live_session(&session_id);
                    // best-effort: close newly opened provider session before unwinding.
                    let _ = session.control.close().await;
                    if let Some(lease) = codex_auth_lease.take() {
                        drop(lease.release_and_sync().await);
                    }
                    crate::exec_loop::codex_home::CodexHomePreparation::cleanup_static_auth(
                        codex_cleanup_auth_path.take(),
                    )
                    .await;
                    if let Some(p) = proxy {
                        p.close().await;
                    }
                    #[cfg(unix)]
                    for b in loopback_bridges {
                        b.close().await;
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

            let (initial_prompt, prompt_parts) = if attempted_native_resume {
                (build_parked_resume_turn_prompt(&inv), BTreeMap::new())
            } else {
                // Build immutable-first KV-cache-ordered prompt (system rules are sent once via
                // `SessionSpec.system_prompt` above).
                build_compiled_visit_prompt(
                    &inv,
                    draft.as_deref(),
                    &knowledge.markdown,
                    handover.as_ref(),
                )
            };

            let session_token_cap =
                super::budget::session_ceiling(&inv.state, inv.max_weighted_tokens)
                    .unwrap_or_default();
            // Keep one owner across provider handoff, integration and cleanup.
            // Moving this state by value expands every suspended close path.
            let mut open = Box::new(OpenTaskSession {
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
                #[cfg(unix)]
                loopback_bridges,
                _tool_server: tool_server,
                tool_state,
                steer_inbox,
                turn_ordinal: 0,
                prompt_parts,
                attempt: u32::from(inv.recovered_feedback.is_some()),
                steering_turns: 0,
                session_usage: Usage::default(),
                session_token_cap,
                review_role: review.as_ref().map(|r| r.role.clone()),
                requested_effort,
                voice_seq: 0,
                last_response_text: String::new(),
                last_green_criteria: Vec::new(),
                last_red_criteria: Vec::new(),
                degraded_caps_logged,
                codex_auth_lease,
                codex_cleanup_auth_path,
            });

            let exit =
                match Box::pin(open.drive_turns(engine, initial_prompt, inv.max_attempts)).await {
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

            let session_result = match exit {
                SessionExit::Visit(outcome) => outcome,
                SessionExit::Handover { stop, detail } => {
                    last_stop_reason = stop;
                    handover = Some(build_handover_digest(
                        engine,
                        &open.inv,
                        &runner.name,
                        &detail,
                        &open.last_green_criteria,
                        &open.last_red_criteria,
                        &open.last_response_text,
                    ));
                    open.close_lost(engine, detail).await?;
                    break;
                }
            };

            // If native resume failed immediately on turn 1 before any progress (for example,
            // a CLI rejected `--resume <handle>`), degrade cleanly and retry as a fresh session
            // over the intact worktree with all resolved decision answers intact.
            if attempted_native_resume
                && open.turn_ordinal == 1
                && open.attempt == 0
                && matches!(
                    session_result,
                    VisitOutcome::Failed(Failure::Session { .. })
                )
            {
                let err_detail = match &session_result {
                    VisitOutcome::Failed(Failure::Session { cause }) => match cause {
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
                push_pending_degraded(
                    &mut pending_degraded,
                    "resume",
                    format!(
                        "native resume failed on first turn for `{}` ({err_detail}); opened fresh session over intact worktree",
                        runner.name
                    ),
                );
                open.close_lost(engine, format!("native_resume_failed: {err_detail}"))
                    .await?;
                continue;
            }

            if open.inv.keep_open_for_integration {
                if let VisitOutcome::Finished {
                    outputs,
                    commit_sha,
                    ..
                } = session_result
                {
                    return Ok(VisitOutcome::Finished {
                        outputs,
                        commit_sha,
                        live_session: Some(open),
                    });
                }
            }

            let close_reason = if matches!(session_result, VisitOutcome::Parked) {
                "parked"
            } else {
                "completed"
            };
            let evidence = if let (Some(review), VisitOutcome::Finished { outputs, .. }) =
                (&review, &session_result)
            {
                if !matches_review_checkout(engine, &open.inv.tree, &open.inv.base_commit)
                    || !review_evidence_exists(engine, &open.inv.declared_outputs, outputs)
                {
                    open.close_with_reason(engine, "candidate_changed").await?;
                    return Ok(VisitOutcome::Failed(Failure::Infra {
                        detail: "Review candidate or evidence changed".into(),
                        retries: 0,
                    }));
                }
                let confirmed = runner.model.as_deref().is_some_and(|expected| {
                    runner
                        .declaration
                        .builtin
                        .map_or(expected == open.recorded_model, |cli| {
                            cli.profile().confirms_model(expected, &open.recorded_model)
                        })
                });
                if review.verify_model && (!open.model_resolved_logged || !confirmed) {
                    open.close_with_reason(engine, "identity_unconfirmed")
                        .await?;
                    return Ok(VisitOutcome::Failed(Failure::Guards {
                        red: vec!["The provider did not confirm the required review model".into()],
                    }));
                }
                Some(EventBody::ReviewCompleted {
                    node: open.inv.node.clone(),
                    visit: open.inv.visit,
                    role: review.role.clone(),
                    session: open.session_id.clone(),
                    candidate: open.inv.base_commit.clone(),
                    contract: review.contract.clone(),
                    outputs: outputs.clone(),
                })
            } else {
                None
            };
            let session_redactor = open.redactor.clone();
            let (committed, proxy_stats) = open
                .close_with_evidence(engine, close_reason, evidence)
                .await?;
            if !committed {
                return Ok(VisitOutcome::Parked);
            }
            let mut session_result = session_result;
            if let VisitOutcome::Failed(Failure::Session { ref mut cause }) = session_result {
                enrich_session_failure_cause(
                    cause,
                    &session_redactor,
                    proxy_stats.as_ref(),
                    &provider_or_gateway_hosts,
                    runner.provider_id.as_str(),
                    runner.kind,
                    inv.load_person_config,
                    has_ca_bundle,
                    has_upstream_proxy,
                    engine.is_remote_mode(),
                );
            }

            return Ok(session_result);
        }
    }

    // All runners in the fallback chain exhausted with quota/auth errors: keep worktree intact.
    Ok(VisitOutcome::Stopped(last_stop_reason))
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::document::{FindingLocation, FindingSeverity};
    use yunta_domain::event::{ActorKind, TurnAllocation};
    use yunta_domain::id::{FindingId, RunnerName, Seq, Timestamp};

    #[test]
    fn only_the_issuing_role_inherits_messages_and_open_findings() {
        let node = NodePath::example();
        let owner = RunnerName::parse("first").unwrap();
        let other = RunnerName::parse("second").unwrap();
        let session = SessionId::from_parts(1, 1);
        let sibling = SessionId::from_parts(1, 2);
        let message = Digest::example();
        let finding = FindingId::example();
        let event = |seq, actor, body| Event {
            run: RunId::example(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(1),
            actor,
            body,
        };
        let start = |seq, session, role, carried_messages| {
            event(
                seq,
                Actor::engine(),
                EventBody::TurnStarted {
                    session,
                    step: StepId::derive(&node, 1, None, StepKind::Turn, seq as u32),
                    allocation: Some(TurnAllocation {
                        node: node.clone(),
                        visit: 1,
                        task: None,
                        role: Some(role),
                        implementation: false,
                        tokens: 100,
                    }),
                    carried_messages,
                },
            )
        };
        let mut events = vec![
            start(1, session.clone(), owner.clone(), vec![]),
            event(
                2,
                Actor::engine(),
                EventBody::MessageAccepted {
                    session: session.clone(),
                    text: message.clone(),
                    interrupt: true,
                },
            ),
            event(
                3,
                Actor {
                    kind: ActorKind::Agent,
                    id: session.as_str().into(),
                    ..Actor::engine()
                },
                EventBody::FindingPosted {
                    id: finding.clone(),
                    node: node.clone(),
                    severity: FindingSeverity::Major,
                    title: "Missing check".into(),
                    location: FindingLocation::Tree {
                        path: "app.txt".into(),
                        line: None,
                    },
                },
            ),
            start(4, sibling, other.clone(), vec![message.clone()]),
        ];
        assert!(undelivered_messages(&events, &node, None, Some(&other)).is_empty());
        assert!(review_findings(&events, &node, &other).is_empty());
        assert_eq!(
            undelivered_messages(&events, &node, None, Some(&owner)),
            [(message.clone(), true)]
        );
        assert_eq!(
            review_findings(&events, &node, &owner),
            BTreeSet::from([finding.clone()])
        );
        events.push(start(
            5,
            SessionId::from_parts(1, 3),
            owner.clone(),
            vec![message.clone()],
        ));
        events.push(event(
            6,
            Actor::engine(),
            EventBody::TurnFinished {
                session: SessionId::from_parts(1, 3),
                usage: Default::default(),
                stop_reason: "not_sent".into(),
                metrics: Some(yunta_domain::event::TurnMetrics {
                    start: Some(5),
                    ..Default::default()
                }),
            },
        ));
        assert_eq!(
            undelivered_messages(&events, &node, None, Some(&owner)),
            [(message.clone(), true)]
        );
        assert!(undelivered_messages(&events, &node, None, Some(&other)).is_empty());
        events.push(start(
            7,
            SessionId::from_parts(1, 4),
            owner.clone(),
            vec![message],
        ));
        events.push(event(
            8,
            Actor::engine(),
            EventBody::FindingSettled {
                id: finding,
                how: "fixed".into(),
            },
        ));
        assert!(undelivered_messages(&events, &node, None, Some(&owner)).is_empty());
        assert!(review_findings(&events, &node, &owner).is_empty());

        // An instruction can arrive between publication and the first dispatch.
        let opened = event(
            1,
            Actor::engine(),
            EventBody::SessionOpened {
                session: session.clone(),
                node: node.clone(),
                task: None,
                visit: 1,
                provider: yunta_domain::id::ProviderId::example(),
                model: "test".into(),
                resume_handle: None,
                requested_model: None,
                review_role: Some(owner.clone()),
                runner_name: Some(owner.clone()),
                gateway: None,
            },
        );
        let instruction = Digest::example();
        let mut first = vec![
            opened,
            event(
                2,
                Actor::engine(),
                EventBody::MessageAccepted {
                    session: session.clone(),
                    text: instruction.clone(),
                    interrupt: true,
                },
            ),
        ];
        assert_eq!(
            undelivered_messages(&first, &node, None, Some(&owner)),
            [(instruction.clone(), true)]
        );
        assert!(undelivered_messages(&first, &node, None, Some(&other)).is_empty());
        // The allocation also recovers ownership for a log without an opening role.
        if let EventBody::SessionOpened { review_role, .. } = &mut first[0].body {
            *review_role = None;
        }
        first.push(start(
            3,
            session.clone(),
            owner.clone(),
            vec![instruction.clone()],
        ));
        first.push(event(
            4,
            Actor::engine(),
            EventBody::TurnFinished {
                session,
                usage: Default::default(),
                stop_reason: "not_sent".into(),
                metrics: Some(yunta_domain::event::TurnMetrics {
                    start: Some(3),
                    ..Default::default()
                }),
            },
        ));
        assert_eq!(
            undelivered_messages(&first, &node, None, Some(&owner)),
            [(instruction.clone(), true)]
        );
        assert!(undelivered_messages(&first, &node, None, Some(&other)).is_empty());
        first.push(start(
            5,
            SessionId::from_parts(1, 5),
            owner.clone(),
            vec![instruction],
        ));
        assert!(undelivered_messages(&first, &node, None, Some(&owner)).is_empty());
    }

    #[test]
    fn attribute_session_failure_handles_proxy_tls_sandbox_and_third_party_non_promotion() {
        use yunta_providers::declaration::ProviderKind;
        use yunta_sandbox::proxy::{ProxyDenial, ProxyDenialReason, ProxyStats};

        let provider_hosts = BTreeSet::from(["api.openai.com".into(), "gw.corp.internal".into()]);
        let redactor = yunta_sandbox::env::SecretRedactor::new(["sk-top-secret".into()]);

        // 1. Unrelated third-party curl HostNotAllowed or UpstreamConnectFailed does NOT promote Died.
        let third_party_stats = ProxyStats {
            bytes_by_host: BTreeMap::new(),
            denied_requests: 1,
            denied_targets: vec![
                ProxyDenial {
                    host: Some("random-third-party.example".into()),
                    port: Some(443),
                    reason: ProxyDenialReason::HostNotAllowed,
                },
                ProxyDenial {
                    host: Some("down-third-party.example".into()),
                    port: Some(443),
                    reason: ProxyDenialReason::UpstreamConnectFailed,
                },
            ],
        };
        let mut died = DomainSessionFailureCause::Died;
        enrich_session_failure_cause(
            &mut died,
            &redactor,
            Some(&third_party_stats),
            &provider_hosts,
            "codex",
            ProviderKind::Codex,
            false,
            false,
            false,
            false,
        );
        assert_eq!(died, DomainSessionFailureCause::Died);

        // 2. Provider host UpstreamConnectFailed promotes Died -> RefusedFinal and suggests upstream_proxy.
        let provider_down = ProxyStats {
            bytes_by_host: BTreeMap::new(),
            denied_requests: 0,
            denied_targets: vec![ProxyDenial {
                host: Some("api.openai.com".into()),
                port: Some(443),
                reason: ProxyDenialReason::UpstreamConnectFailed,
            }],
        };
        let mut silent = DomainSessionFailureCause::Silent;
        enrich_session_failure_cause(
            &mut silent,
            &redactor,
            Some(&provider_down),
            &provider_hosts,
            "codex",
            ProviderKind::Codex,
            false,
            false,
            false,
            false,
        );
        match silent {
            DomainSessionFailureCause::RefusedFinal { detail } => {
                assert!(detail.contains("api.openai.com:443 (upstream_connect_failed)"));
                assert!(detail.contains("network.upstream_proxy"));
            }
            other => panic!("expected RefusedFinal promotion, got {other:?}"),
        }

        // 3. Global UpstreamProxyError promotes Unreachable -> RefusedFinal and redacts private host remotely.
        let upstream_err = ProxyStats {
            bytes_by_host: BTreeMap::new(),
            denied_requests: 0,
            denied_targets: vec![ProxyDenial {
                host: Some("gw.corp.internal".into()),
                port: Some(8443),
                reason: ProxyDenialReason::UpstreamProxyError,
            }],
        };
        let mut unreachable = DomainSessionFailureCause::Unreachable;
        enrich_session_failure_cause(
            &mut unreachable,
            &redactor,
            Some(&upstream_err),
            &provider_hosts,
            "codex",
            ProviderKind::Codex,
            false,
            false,
            true,
            true,
        );
        match unreachable {
            DomainSessionFailureCause::RefusedFinal { detail } => {
                assert!(detail.contains("<private-endpoint> (upstream_proxy_error)"));
                assert!(!detail.contains("gw.corp.internal"));
                assert!(!detail.contains("8443"));
            }
            other => panic!("expected RefusedFinal promotion, got {other:?}"),
        }

        // 4. Linux network errors `(os error 111)` and benign Mode A sentinel stderr do NOT trigger
        //    sandbox EPERM attribution, while real `(os error 1)` + TLS issuer error DO cumulatively.
        let conn_refused = attribute_session_failure(
            "Connection refused (os error 111)",
            None,
            &provider_hosts,
            "codex",
            ProviderKind::Codex,
            false,
            true,
            false,
            false,
        );
        assert!(
            !conn_refused.contains("Sandbox denied"),
            "os error 111 must not trigger EPERM hint: {conn_refused}"
        );

        let benign_mode_a = attribute_session_failure(
            "ERROR codex_core::skills: failed to install system skills: Permission denied (os error 13)",
            None,
            &provider_hosts,
            "codex",
            ProviderKind::Codex,
            false,
            true,
            false,
            false,
        );
        assert!(
            !benign_mode_a.contains("Sandbox denied"),
            "benign Mode A skills stderr must not trigger EPERM hint: {benign_mode_a}"
        );

        let cumulative = attribute_session_failure(
            "x509: certificate signed by unknown issuer; failed reading config: Operation not permitted (os error 1)",
            Some(&provider_down),
            &provider_hosts,
            "codex",
            ProviderKind::Codex,
            false,
            false,
            false,
            false,
        );
        assert!(cumulative.contains("Egress proxy recorded:"));
        assert!(cumulative.contains("network.ca_bundle"));
        assert!(cumulative.contains("Sandbox denied filesystem or IPC access"));
        assert!(cumulative.contains("yunta doctor --provider codex"));

        // 5. Wildcard provider hosts match denied subdomains, and non-sentinel `/ch/<hash>/auth.json`
        //    paths are NOT hidden even when a sentinel word like `rules` appears elsewhere on the line.
        let wildcard_hosts = BTreeSet::from(["*.openai.com".to_string()]);
        let mut wildcard_died = DomainSessionFailureCause::Died;
        enrich_session_failure_cause(
            &mut wildcard_died,
            &redactor,
            Some(&provider_down),
            &wildcard_hosts,
            "codex",
            ProviderKind::Codex,
            false,
            false,
            false,
            false,
        );
        assert!(matches!(
            wildcard_died,
            DomainSessionFailureCause::RefusedFinal { .. }
        ));

        let real_ch_auth_eperm = attribute_session_failure(
            "failed reading /tmp/yunta/r/01abc/ch/deadbeef0123/auth.json under sandbox rules: Permission denied (os error 13)",
            None,
            &provider_hosts,
            "codex",
            ProviderKind::Codex,
            false,
            true,
            false,
            false,
        );
        assert!(
            real_ch_auth_eperm.contains("Sandbox denied filesystem or IPC access"),
            "non-sentinel path under /ch/ must still trigger sandbox EPERM hint: {real_ch_auth_eperm}"
        );

        let benign_ch_sentinel = attribute_session_failure(
            "cannot open /tmp/yunta/r/01abc/ch/deadbeef0123/rules/local.toml: Operation not permitted (os error 1)",
            None,
            &provider_hosts,
            "codex",
            ProviderKind::Codex,
            false,
            true,
            false,
            false,
        );
        assert!(
            !benign_ch_sentinel.contains("Sandbox denied"),
            "exact Mode A sentinel path under /ch/<hash>/rules must remain ignored: {benign_ch_sentinel}"
        );
    }
}
