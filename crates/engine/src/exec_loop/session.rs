//! Real `Step::RunAgent` execution loop and core confined session driver:
//! per-session proxy & 17-tool Unix server, live provider streaming, token cap
//! enforcement, handover down the runner chain when a session is lost to a cause that hands over
//! (its account, its model or its request refused), and closing judgment. When every runner of
//! the chain was refused, the visit fails with the last refusal and its failure decision asks the
//! person.
//!
//! A CLI can move a session to another model by itself. When `SessionPolicy` turns that model
//! down, the session takes nothing of it and ends, and the next one of the chain goes on.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use yunta_contract::rules::{refusal, RuleId};
use yunta_contract::session::contract;
use yunta_contract::tools::{tools_for_session, RunTool, SessionNodeKind, SessionToolContext};
use yunta_domain::check::CheckedWorkflow;
use yunta_domain::config::{Config, LoadsPolicy};
use yunta_domain::document::{DocumentKind, SpecDocument};
use yunta_domain::event::{
    Actor, CapKind, Event, EventBody, Failure, InfraCause, LimitStop,
    SessionFailureCause as DomainSessionFailureCause, StopReason as RunStopReason,
};
use yunta_domain::fold::RunState;
use yunta_domain::id::{
    Digest, GateId, NodePath, OptionId, OutputName, RunId, RunnerName, SessionId, StepId, StepKind,
};
use yunta_domain::launch::{CredentialSource, LaunchIssue};
use yunta_domain::network::NetworkSpec;
use yunta_domain::outside_plan::OutsideRecord;
use yunta_domain::plan::difference::ChangedTest;
use yunta_domain::plan::{PlanDocument, PlanStep};
use yunta_domain::protected::OpenedSettings;
use yunta_domain::session_model::SessionModel;
use yunta_domain::spend::{Spend, SpendLimit, Used};
use yunta_domain::workflow::{Independence, NodeCriterion, NodeKind, OutputType, PermissionsMode};
use yunta_exec::prompt::HandoverDigest;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::KnowledgeResolveParams;
use yunta_protocol::views::VoiceMessage;
use yunta_providers::launch::{
    derive_launch, normalize_host, LaunchSite, ProviderIssue, ProviderRequest, ResolvedProvider,
    RunToken, StateAccess,
};
use yunta_providers::port::{
    DefaultPolicyBroker, ModelReport, ModelUsage, PermissionDecision, PolicyBroker, Session,
    SessionEnd, SessionEvent, SessionFailureCause, SessionSpec, StopReason as ProviderStopReason,
    Turn, WhenFlagged,
};
use yunta_providers::skills::SkillSpec;
use yunta_sandbox::hardlink::verify_no_hardlink_aliases;
use yunta_sandbox::process::ProcessMark;
use yunta_sandbox::proxy::EgressProxy;
use yunta_store::traits::BlobStore;

use crate::engine::Engine;
use crate::exec_loop::closing::{
    collect_findings_json, eval_criterion_command, evaluate_closing_judgment, run_live_check,
    ClosingVerdict,
};
use crate::exec_loop::confinement::{
    bind_provider_network, build_session_box, exemptible_protected_patterns,
    expand_protected_paths_with_judges, hard_unconditional_protected_patterns,
    resolve_declared_secrets, unconditional_protected_patterns, ProviderNetwork, SessionBoxInput,
};
use crate::exec_loop::cut::{CutSession, Next};
use crate::exec_loop::judge::{emit_run_stopped, ensure_run_tree_leased};
use crate::exec_loop::prompt::{
    build_box_rules, build_compiled_visit_prompt, build_handover_digest, build_resumed_turn_prompt,
    collect_carried_notes, collect_recommended_gate_menus, collect_resolved_parked_context,
    line_of_the_step, load_and_render_prompt, load_node_skills, resolve_context_reads,
    resolve_line, resolve_scope_patterns, ResolvedRunner,
};
use crate::exec_loop::session_policy::{SessionPolicy, TurnedDown};
use crate::exec_loop::witness::{CertificateCheck, LoginChange, LoginWatch};
use crate::exec_loop::{
    collect_approved_judge_paths, compute_run_changed_paths, effective_inline_limit,
    next_temp_nonce, short_run_id, LiveSessionHandle, MAX_STORED_OUTPUT_BYTES,
};
use crate::gap::Gap;
use crate::model_picks::Reviewers;
use crate::model_views::{asked_model, reviews_done, reviews_of, Reviews, UNSAID};
use crate::outside::{Assignment, Outside, PlanInForce};
use crate::owed_tests::Reviewer;
use crate::quotas::Payer;
use crate::reach::Place;
use crate::refusal::LaunchFailure;
use crate::session_links::{SessionLinks, Work};
use crate::tools::session_handler::{
    CarriedNoteInfo, CommandEvalTarget, SessionRunToolHandler, SessionToolRuntime, SessionToolState,
};
use crate::tools::validate::PlanGoes;
use crate::tools::RunToolServer;
use crate::turn_spend::{Told, TurnSpend};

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

/// The turns of `events`, by session and start, that never left for their CLI, so that what they
/// carried was not told to anybody.
fn turns_not_sent(events: &[Event]) -> BTreeSet<(&SessionId, u64)> {
    let not_sent = events.iter().filter_map(|event| match &event.body {
        EventBody::TurnFinished {
            session,
            stop_reason,
            metrics: Some(metrics),
            ..
        } if stop_reason == "not_sent" => Some((session, metrics.start?)),
        _ => None,
    });
    not_sent.collect()
}

/// What the person said to `last` and to the sessions it goes on from while they worked, in the
/// order they were told it. An instruction no turn carried is not here: the next one gets it as
/// its own.
fn told_until(events: &[Event], last: &SessionId) -> Vec<Digest> {
    let sessions = SessionLinks::of(events).up_to(last);
    let not_sent = turns_not_sent(events);
    let told = events.iter().filter_map(|event| match &event.body {
        EventBody::TurnStarted {
            session,
            carried_messages,
            ..
        } if sessions.contains(&session) && !not_sent.contains(&(session, event.seq.get())) => {
            Some(carried_messages)
        }
        _ => None,
    });
    told.flatten().cloned().collect()
}

/// A headline fits in three 80-column lines for a typical provider message.
const MAX_SESSION_HEADLINE_CHARS: usize = 240;

fn summarize_session_error(raw: &str) -> String {
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first_line.chars().count() <= MAX_SESSION_HEADLINE_CHARS {
        return first_line.to_string();
    }
    let prefix: String = first_line
        .chars()
        .take(MAX_SESSION_HEADLINE_CHARS.saturating_sub(1))
        .collect();
    format!("{}…", prefix.trim_end())
}

/// The text of the instruction `digest` that a person gave a session.
fn instruction(engine: &Engine, digest: &Digest) -> Result<String, ProtocolError> {
    let bytes = engine.blobs().get(digest).ok();
    bytes
        .filter(|bytes| Digest::of_bytes(bytes) == *digest)
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(|| {
            ProtocolError::invalid(
                "missing_instruction",
                "Cannot recover an instruction a person gave a session",
            )
        })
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
    let not_sent = turns_not_sent(events);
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
                ..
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
            "adoption level 0 requires non-empty `workspace.test_paths`",
        )
        .with_fix("Configure `workspace.test_paths` in `.yunta/config.yaml` before running."));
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
    let unread = resolved_docs.plan_error.as_ref();
    if let Some(detail) = unread.or(resolved_docs.spec_error.as_ref()) {
        return Err(ProtocolError::new(
            ErrorCode::Internal,
            Some("evidence_error"),
            detail,
        ));
    }
    let base_commit = state.head_commit.clone();
    if !engine.claim_visit(run_id, state, &node, visit, None)? {
        return Ok(false);
    }
    let launch_config = match engine.run_launch_config(state) {
        Ok(config) => config,
        Err(err) => return fail_visit_on_host_config(engine, run_id, node, visit, err),
    };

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
                        cause: DomainSessionFailureCause::PromptRenderFailed { detail },
                    },
                },
            )?;
            return Ok(false);
        }
    };
    let node_timeout = super::budget::node_deadline(
        state,
        &super::budget::frame_node(&node),
        wf_node.common.timeout,
    );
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
    let mut outputs = agent_node.outputs.values();
    let makes_a_plan =
        outputs.any(|kind| matches!(kind, OutputType::Document(DocumentKind::Tasks)));
    let plan = (!makes_a_plan)
        .then(|| PlanInForce::find(&resolved_docs, &checked.workflow, &node, events))
        .flatten();
    let assignment = Assignment {
        state,
        workflow: &checked.workflow,
        node: &node,
        tree: &tree,
    };
    let outside = assignment.of_the_workflow(engine, &scope_patterns, plan)?;
    let decision_resolutions = collect_resolved_parked_context(
        engine,
        events,
        &node,
        None,
        resolved_docs.plan_origin,
        &BTreeMap::new(),
    );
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
    let changed_tests = if wf_node.is_a_review() {
        engine.changed_tests(run_id)?
    } else {
        Vec::new()
    };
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
    let loads = crate::reach::loads(wf_node, &checked.workflow.defaults, &state.config);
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
                        failure: Failure::Infra {
                            cause: InfraCause::WorkspacePrepFailed { detail },
                            retries: 0,
                        },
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
                    cause: InfraCause::CheckoutMismatch {
                        detail: "Review requires a clean checkout of the recorded candidate".into(),
                    },
                    retries: 0,
                },
            },
        )?;
        return Ok(false);
    }
    if agent_node.runners.len() > 1 {
        let ensure_candidate = || -> Result<bool, ProtocolError> {
            if matches_review_checkout(engine, &tree, &base_commit) {
                return Ok(true);
            }
            engine.append_next_event(
                run_id,
                Actor::engine(),
                EventBody::NodeFailed {
                    node: node.clone(),
                    visit,
                    failure: Failure::Infra {
                        cause: InfraCause::CheckoutMismatch {
                            detail: "Review checkout differs from the run candidate. Restore the checkout before retrying.".into(),
                        },
                        retries: 0,
                    },
                },
            )?;
            Ok(false)
        };
        if !ensure_candidate()? {
            return Ok(false);
        }
        let (workflow, taken) = (&checked.workflow, &state.taken_seats);
        let place = crate::reach::place(node.clone(), wf_node, workflow, &state.config, taken);
        let is_whole = |place: &Place| place.seats.len() == agent_node.runners.len();
        let Some(mut place) = place.filter(is_whole) else {
            return Err(ProtocolError::invalid(
                "review_role",
                "Cannot assign all review roles",
            ));
        };
        let mut pending = Vec::new();
        for seat in &place.seats {
            let line = place.line(&launch_config, &state.models, seat);
            let chain = resolve_line(&line, &launch_config)?;
            let work = Work {
                step: &node,
                task: None,
                role: Some(&seat.role),
            };
            let cut = CutSession::find(events, work, &chain);
            pending.push((seat.role.clone(), chain, cut));
        }
        place.reviewed = reviews_done(events, state, &node, place.distinct).models();
        let to_launch = (pending.iter()).filter(|(role, ..)| !place.reviewed.contains_key(role));
        let knowledge = match SessionKnowledge::prepare(
            engine,
            run_id,
            state,
            &node_attributes,
            to_launch.filter_map(|(_, chain, cut)| chain.get(cut.as_ref().map_or(0, |cut| cut.at))),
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
                changed_tests
                    .iter()
                    .map(|test| (&test.path, &test.holds))
                    .collect::<Vec<_>>(),
            ))
            .map_err(|e| {
                ProtocolError::new(ErrorCode::Internal, Some("review_inputs"), e.to_string())
            })?,
        );
        // A completed visit consumes its reports. A failed or interrupted one keeps
        // independently judged reports on the exact same inputs.
        let reviews_that_count = |events| {
            let mut reviews = reviews_of(events, &node, Some(visit));
            reviews.retain(|review| {
                review.candidate == base_commit
                    && *review.contract == contract
                    && review_evidence_exists(engine, &declared_outputs, review.outputs)
            });
            Reviews::that_count(reviews, place.distinct)
        };
        let counted = reviews_that_count(events).counted.into_iter();
        let mut reports: BTreeMap<_, _> = counted
            .map(|review| (review.role.clone(), review.outputs.clone()))
            .collect();
        pending.retain(|(role, ..)| !reports.contains_key(role));
        // A review made on other inputs is made again, with the model its reviewer has now.
        place.reviewed.retain(|role, _| reports.contains_key(role));
        let reviewers = Reviewers::of(&place, &launch_config, &state.models);
        if let Some(problem) = reviewers.and_then(|them| them.alike(&launch_config.host)) {
            engine.append_next_event(
                run_id,
                Actor::engine(),
                EventBody::NodeFailed {
                    node,
                    visit,
                    failure: Failure::Independence {
                        reason: problem.message,
                    },
                },
            )?;
            return Ok(false);
        }
        let mut pending = pending.as_slice();
        while !pending.is_empty() {
            let snapshot = engine.fold_run_state(run_id)?;
            if snapshot.asks_about_the_run() || !snapshot.works_at(&node, visit) {
                return Ok(true);
            }
            if !ensure_candidate()? {
                return Ok(false);
            }
            let room = (engine.budgets).room(engine, run_id, false, &node, agent_node.limit)?;
            if let Some(failure) = room.refusal(true) {
                engine.append_next_event(
                    run_id,
                    Actor::engine(),
                    EventBody::NodeFailed {
                        node,
                        visit,
                        failure,
                    },
                )?;
                return Ok(false);
            }
            let (batch, rest) = pending.split_at(room.whole_slots(pending.len()));
            pending = rest;
            let futs = batch.iter().map(|(role, chain, cut)| {
                let inv = SessionInvocation {
                    run_id: run_id.clone(),
                    state: state.clone(),
                    launch_config: launch_config.clone(),
                    checked: checked.clone(),
                    node: node.clone(),
                    visit,
                    node_kind: SessionNodeKind::Agent,
                    permissions: agent_node.permissions,
                    outside: outside.clone(),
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
                    owed_tests: Reviewer {
                        node: node.clone(),
                        role: Some(role.clone()),
                    }
                    .owes(&changed_tests, events),
                    max_attempts: agent_node.attempts.max(1),
                    network: agent_node.network.clone(),
                    secrets: secrets.clone(),
                    mcp_hosts: mcp_hosts.clone(),
                    skills: skills.clone(),
                    loads,
                    limit: agent_node.limit,
                    spec_protected_files: Vec::new(),
                    closed_task_guards: super::tasks::ClosedTasks::default(),
                    approved_judge_paths: BTreeSet::new(),
                    run_approved_judge_paths: run_approved_judge_paths.clone(),
                    keep_open_for_integration: false,
                    recovered_feedback: None,
                    repairing_integration: false,
                    called_off: None,
                    cut: cut.clone(),
                    knowledge_rag: agent_node.knowledge_rag.clone(),
                    run_starter_actor_kind: starter_actor_kind,
                    node_timeout,
                    node_attributes: node_attributes.clone(),
                    allows_protected_proposal: allows_protected_proposal.clone(),
                };
                let role = role.clone();
                let review = ReviewAssignment {
                    role: role.clone(),
                    contract: contract.clone(),
                    knowledge: Arc::clone(&knowledge),
                    verify_model: agent_node.independence == Independence::Model,
                };
                async move { (role, run_assigned_session(engine, inv, Some(review)).await) }
            });
            let outcomes = futures_util::future::join_all(futs).await;
            let (mut waits, mut failed) = (false, None);
            for (role, res) in outcomes {
                match res? {
                    VisitOutcome::Finished { outputs, .. } => {
                        reports.insert(role, outputs);
                    }
                    VisitOutcome::Parked => waits = true,
                    VisitOutcome::Stopped(reason) => {
                        emit_run_stopped(engine, run_id, reason)?;
                        return Ok(true);
                    }
                    VisitOutcome::Failed(failure) => failed = failed.or(Some(failure)),
                }
            }
            // Every reviewer reads the answer, so the step goes on with all of them once it is
            // there, whatever became of one meanwhile.
            if waits {
                return Ok(true);
            }
            if let Some(failure) = failed {
                let failure = engine.budgets.once_all_ended(engine, run_id, failure)?;
                engine.append_next_event(
                    run_id,
                    Actor::engine(),
                    EventBody::NodeFailed {
                        node,
                        visit,
                        failure,
                    },
                )?;
                return Ok(false);
            }
        }
        if !ensure_candidate()? {
            return Ok(false);
        }
        // The model a review started on is not always the one that finished it.
        if let Some(alike) = reviews_that_count(&engine.events_for_run(run_id)?).alike {
            engine.append_next_event(
                run_id,
                Actor::engine(),
                EventBody::NodeFailed {
                    node,
                    visit,
                    failure: Failure::Independence { reason: alike },
                },
            )?;
            return Ok(false);
        }
        let mut merged_outputs = BTreeMap::new();
        for seat in &place.seats {
            if let Some(outputs) = reports.remove(&seat.role) {
                merged_outputs.extend(outputs);
            }
        }
        let completed = engine.commit_review(
            run_id,
            &node,
            visit,
            &base_commit,
            None,
            &[(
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

    let runners = line_of_the_step(&launch_config, state, &node, wf_node, &checked.workflow)?;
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
            node_kind: SessionNodeKind::Agent,
            permissions: agent_node.permissions,
            outside,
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
            owed_tests: Reviewer {
                node: node.clone(),
                role: None,
            }
            .owes(&changed_tests, events),
            max_attempts: agent_node.attempts.max(1),
            network: agent_node.network.clone(),
            secrets,
            mcp_hosts,
            skills,
            loads,
            limit: agent_node.limit,
            spec_protected_files: Vec::new(),
            closed_task_guards,
            approved_judge_paths: BTreeSet::new(),
            run_approved_judge_paths,
            keep_open_for_integration: false,
            recovered_feedback: None,
            repairing_integration: false,
            called_off: None,
            cut,
            knowledge_rag: agent_node.knowledge_rag.clone(),
            run_starter_actor_kind: starter_actor_kind,
            node_timeout,
            node_attributes,
            allows_protected_proposal,
        },
    ))
    .await?;

    match outcome {
        VisitOutcome::Finished {
            outputs,
            commit_sha,
            ..
        } => {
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
    /// What it may write, and what it owes for the rest. What it was let into is in the log.
    pub(crate) outside: Outside,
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
    pub(crate) current_task: Option<PlanStep>,
    pub(crate) accepted_plan: Option<PlanDocument>,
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
    /// The tests from before the run that this review answers for.
    pub(crate) owed_tests: Vec<ChangedTest>,
    pub(crate) max_attempts: u32,
    pub(crate) network: Option<NetworkSpec>,
    pub(crate) secrets: Vec<yunta_domain::id::SecretName>,
    pub(crate) mcp_hosts: Vec<String>,
    pub(crate) skills: Vec<SkillSpec>,
    /// The `loads:` the step asks for; `providers.<id>.loads` replaces it for that provider.
    pub(crate) loads: LoadsPolicy,
    /// What one session of the step may use, by the step itself.
    pub(crate) limit: SpendLimit,
    pub(crate) spec_protected_files: Vec<PathBuf>,
    pub(crate) closed_task_guards: super::tasks::ClosedTasks,
    /// Exact judge paths permitted for writes during this session (empty for non-task agent nodes).
    pub(crate) approved_judge_paths: BTreeSet<String>,
    /// Run-level judge paths already approved via `JudgeChange` (used by planners during `submit`).
    pub(crate) run_approved_judge_paths: BTreeSet<String>,
    pub(crate) keep_open_for_integration: bool,
    pub(crate) repairing_integration: bool,
    /// Turns true when nothing of the visit may go on, also what other sessions do beside this
    /// one. Absent for a session that has nobody beside it.
    pub(crate) called_off: Option<tokio::sync::watch::Receiver<bool>>,
    /// The session whose work this visit goes on with. Absent when it begins the work.
    pub(crate) cut: Option<CutSession>,
    pub(crate) knowledge_rag: Vec<yunta_domain::id::SourceId>,
    pub(crate) run_starter_actor_kind: yunta_domain::event::ActorKind,
    pub(crate) node_timeout: Option<Duration>,
    pub(crate) node_attributes: BTreeMap<String, Vec<String>>,
    pub(crate) allows_protected_proposal: Vec<String>,
}

impl SessionInvocation {
    fn is_called_off(&self) -> bool {
        self.called_off.as_ref().is_some_and(|off| *off.borrow())
    }
}

/// Waits until `off` says that the session was called off, for ever when nobody can.
async fn until_called_off(off: Option<&mut tokio::sync::watch::Receiver<bool>>) {
    if let Some(off) = off {
        if off.wait_for(|off| *off).await.is_ok() {
            return;
        }
    }
    std::future::pending().await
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
    runner_name: RunnerName,
    provider_id: yunta_domain::id::ProviderId,
    /// Whether the model it says is the one its provider runs by default in this run.
    runs_the_default: bool,
    model: SessionModel,
    policy: Arc<SessionPolicy>,
    writes_tree: bool,
    redactor: yunta_sandbox::env::SecretRedactor,
    session: Session,
    payer: Payer,
    /// Owned for as long as the process lives, so ending the process hands back what they find.
    checks: SessionChecks,
    proxy: Option<EgressProxy>,
    #[cfg(unix)]
    loopback_bridges: Vec<yunta_sandbox::loopback_bridge::LoopbackBridge>,
    tool_server: RunToolServer,
    tool_state: Arc<Mutex<SessionToolState>>,
    steer_inbox: Arc<Mutex<VecDeque<(String, Digest, bool)>>>,
    turn_ordinal: u32,
    prompt_parts: BTreeMap<String, u64>,
    attempt: u32,
    steering_turns: u32,
    /// What its turns that ended used.
    used: Used,
    review_role: Option<yunta_domain::id::RunnerName>,
    requested_effort: Option<String>,
    voice_seq: u64,
    voice: crate::voice::Voice,
    /// When what the session said and nobody wrote is due in the store.
    voice_due: Option<tokio::time::Instant>,
    last_response_text: String,
    last_green_criteria: Vec<String>,
    last_red_criteria: Vec<String>,
    degraded_caps_logged: BTreeSet<String>,
}

/// How the turns of a session ended: with an outcome of the visit, or with its work for the next
/// one of the line.
enum SessionExit {
    Visit(VisitOutcome),
    /// The session cannot go on, for a `cause` that hands its work over
    /// ([`DomainSessionFailureCause::hands_over`]). The visit fails with it when nobody of the
    /// line is left.
    Handover {
        cause: DomainSessionFailureCause,
        detail: String,
    },
    /// The session failed and neither the CLI's protocol nor Yunta named why: the process died,
    /// went silent, or reported an error Yunta does not classify. What Yunta reads itself may
    /// still name a cause before the failure is recorded.
    Unexplained(DomainSessionFailureCause),
}

impl SessionExit {
    /// The runner would meet again a model that its CLI moved to, so only the next one of the line
    /// can go on. Its own is what the step asks for, so the visit fails when that one is forbidden,
    /// as it does when it cannot open its first session.
    fn turned_down(TurnedDown { cause, detail, .. }: TurnedDown) -> Self {
        if cause.hands_over() {
            Self::Handover { cause, detail }
        } else {
            Self::Visit(VisitOutcome::Failed(Failure::Session { cause }))
        }
    }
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

    /// Publishes what the turn under way used so far, and answers why it has to stop, when that
    /// passes a limit of the run or of this session.
    fn passes_a_limit(
        &self,
        engine: &Engine,
        active: &super::budget::ActiveTurn,
        turn: &TurnSpend,
    ) -> Result<Option<SessionFailureCause>, ProtocolError> {
        let (node, own) = (&self.inv.node, self.inv.limit);
        let passed = active.report(engine, turn.spent(), node, own, self.used)?;
        Ok(passed.map(SessionFailureCause::CapExceeded))
    }

    /// The model the session runs, by the ID its provider gives it. `None` while nobody said
    /// which one it is.
    fn runs(&self) -> Option<&str> {
        Some(self.model.now().id.as_str()).filter(|id| *id != UNSAID)
    }

    /// The project whose organization counts what the run uses.
    fn spend_project(&self) -> &str {
        let project = self.inv.state.project.as_ref();
        project.map_or("default", yunta_domain::id::ProjectId::as_str)
    }

    fn turn_finished(
        &self,
        spent: Spend,
        stop: Option<&ProviderStopReason>,
        metrics: yunta_domain::event::TurnMetrics,
    ) -> EventBody {
        EventBody::TurnFinished {
            session: self.session_id.clone(),
            spent,
            stop_reason: how_it_stopped(stop),
            metrics: Some(metrics),
        }
    }

    /// Takes in what the CLI says of its model, and gives back the one that the policy of the
    /// session, by its `decision`, turned down. The log keeps what the CLI said of any other, and
    /// whatever asks what this session runs reads it from there on.
    fn hears_model(
        &mut self,
        engine: &Engine,
        report: ModelReport,
        decision: &PermissionDecision,
    ) -> Result<Option<TurnedDown>, ProtocolError> {
        if let PermissionDecision::Deny { .. } = decision {
            return Ok(self.policy.turned_down());
        }
        let said = self.policy.said_of(self.model.own(), report);
        if self.model.is_news(&said) {
            engine.append_next_event(
                &self.inv.run_id,
                Actor::engine(),
                EventBody::SessionModelResolved {
                    session: self.session_id.clone(),
                    said: said.clone(),
                },
            )?;
            self.model.hears(&said);
            self.observe_model(engine, true, &[]);
        }
        Ok(None)
    }

    /// Keeps among what the provider runs the model of this session, once its CLI `named` it,
    /// and the `available` ones it may switch to. A stand-in is not what the provider runs by
    /// default.
    fn observe_model(&self, engine: &Engine, named: bool, available: &[String]) {
        let runs_its_own = named && self.model.stand_in().is_none();
        engine.record_observed_provider_models(
            &self.inv.launch_config.host,
            &self.provider_id,
            runs_its_own.then_some(self.model.own().id.as_str()),
            self.runs_the_default,
            available,
        );
    }

    /// Whether it left the person a decision that whoever goes on with its work starts with.
    fn asked_the_person(&self) -> bool {
        let tools = self.tool_state.lock();
        tools.is_ok_and(|tools| tools.parked_decision.is_some())
    }

    /// A warm repair belongs to this session. Only the runner chain can hand work to another
    /// provider, so a refusal here fails the visit with the account's cause.
    pub(super) async fn repair_integration(
        &mut self,
        engine: &Engine,
        prompt: String,
    ) -> Result<VisitOutcome, ProtocolError> {
        let (outcome, unexplained) = match self.drive_turns(engine, prompt, 1).await? {
            SessionExit::Visit(outcome) => (outcome, false),
            SessionExit::Handover { cause, .. } => {
                (VisitOutcome::Failed(Failure::Session { cause }), false)
            }
            SessionExit::Unexplained(cause) => {
                (VisitOutcome::Failed(Failure::Session { cause }), true)
            }
        };
        Ok(self.checked_turn(outcome, unexplained).await)
    }

    /// `outcome` of turns that ended while the process stays open, checked as the end of a
    /// process is: the process may already have replaced the login's account, or failed against
    /// a certificate, and integration would otherwise keep driving it.
    async fn checked_turn(&self, outcome: VisitOutcome, unexplained: bool) -> VisitOutcome {
        let proxy_stats = self.proxy.as_ref().map(EgressProxy::stats);
        self.checks
            .settle(
                outcome,
                unexplained,
                &self.redactor,
                proxy_stats.as_ref(),
                self.checks.login_changed(),
            )
            .await
    }

    fn say(&mut self, engine: &Engine, frame: VoiceMessage) {
        self.voice.hear(&engine.store_arc(), frame.clone());
        engine.emit_voice(frame);
        self.await_the_next_write(self.voice_due);
    }

    fn keep_unwritten_voice(&mut self, engine: &Engine) {
        self.voice.write(&engine.store_arc());
        self.await_the_next_write(None);
    }

    /// What waits is written `due`, or a second from now when nothing was due.
    fn await_the_next_write(&mut self, due: Option<tokio::time::Instant>) {
        let in_a_second = || tokio::time::Instant::now() + crate::voice::KEEP_EVERY;
        let waits = self.voice.has_unwritten();
        self.voice_due = waits.then(|| due.unwrap_or_else(in_a_second));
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
            if engine.is_shutting_down() || self.inv.is_called_off() {
                return Ok(SessionExit::Visit(VisitOutcome::Parked));
            }
            // Stop immediately if the run was externally stopped, finished, or closed.
            let latest = engine.fold_run_state(&self.inv.run_id)?;
            if latest.status == yunta_domain::event::RunStatus::Stopped || latest.status.is_final()
            {
                return Ok(SessionExit::Visit(VisitOutcome::Parked));
            }
            if let Some(model) = self.policy.turned_down() {
                return Ok(SessionExit::turned_down(model));
            }
            if let Some(limit) =
                engine.project_limit_reached(&self.inv.run_id, self.spend_project())?
            {
                return Ok(SessionExit::Visit(VisitOutcome::Stopped(
                    RunStopReason::ProjectLimit(limit),
                )));
            }
            let limit = latest.session_limit(&self.inv.node, self.inv.limit);
            if let Some(reached) = limit.reached(&self.used) {
                let cap = CapKind::of_session(reached.measure);
                let stop = LimitStop::at(cap, reached.used, reached.allowed);
                return Ok(SessionExit::Visit(VisitOutcome::Failed(Failure::Cap(stop))));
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
                reserved: limit.left(&self.used),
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
            let mut turned_down: Option<TurnedDown> = None;
            let mut failed_before_turned_down = false;
            let mut last_words = String::new();
            let mut terminal_fail = None;
            // Interrupted because what it said so far passed a limit. What its CLI counts as it
            // ends says whether it did.
            let mut is_cut = false;
            let mut buffered = None;
            let mut told_to_end = false;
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
                            spent: Spend::default(),
                            stop_reason: "not_sent".into(),
                            metrics: Some(metrics),
                        },
                    )?;
                    return Ok(SessionExit::Unexplained(
                        DomainSessionFailureCause::RefusedFinal {
                            detail: summarize_session_error(&message),
                        },
                    ));
                }
                // A failed acknowledgement can follow delivery. Reconcile queued counters
                // through the same path as a normal stream and retain any unresolved balance.
                terminal_fail = Some(SessionFailureCause::ProtocolError { message });
                // best-effort: the provider can already be disconnected.
                let _ = self.session.control.interrupt().await;
                buffered = Some(self.session.events.len());
            }

            let mut turn = TurnSpend::default();
            let mut turn_stop: Option<ProviderStopReason> = None;
            let mut tools = super::tool_calls::LiveTools::default();
            let mut stream_error = None;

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
                        Ok(()) = active.limit.changed(), if !is_cut && terminal_fail.is_none() => {
                            is_cut = active.limit.borrow_and_update().is_some();
                            if is_cut {
                                // best-effort: a sibling crosses the shared ceiling while this provider streams.
                                let _ = self.session.control.interrupt().await;
                            }
                            continue;
                        }
                        () = until_called_off(self.inv.called_off.as_mut()), if !told_to_end => {
                            told_to_end = true;
                            // best-effort: the turn ends by itself when the provider does not hear it.
                            let _ = self.session.control.interrupt().await;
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
                            let limit = self
                                .inv
                                .node_timeout
                                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                            let stop = LimitStop::at(CapKind::WallTime, limit, limit);
                            terminal_fail.get_or_insert(SessionFailureCause::CapExceeded(stop));
                            break;
                        }
                        () = async {
                            match self.voice_due {
                                Some(due) => tokio::time::sleep_until(due).await,
                                None => std::future::pending().await,
                            }
                        } => {
                            self.keep_unwritten_voice(engine);
                            continue;
                        }
                        incoming = self.session.events.recv() => match incoming {
                            Some(ev) => ev,
                            None => break,
                        },
                    }
                };
                self.payer.hears(engine, &ev);
                // A CLI writes on until the interrupt reaches it.
                let is_of_the_end = matches!(
                    ev,
                    SessionEvent::Usage(_)
                        | SessionEvent::TurnEnded { .. }
                        | SessionEvent::Ended(_)
                );
                if turned_down.is_some() && !is_of_the_end {
                    continue;
                }
                match ev {
                    SessionEvent::Voice { delta } => {
                        self.voice_seq = self.voice_seq.saturating_add(1);
                        let frame = VoiceMessage {
                            run_id: self.inv.run_id.clone(),
                            session_id: self.session_id.clone(),
                            seq: self.voice_seq,
                            first_seq: self.voice_seq,
                            at: engine.now(),
                            tool_call: None,
                            turn: Some(self.turn_ordinal),
                            kind: "voice".to_string(),
                            text: self.redactor.redact(&delta),
                            stand_in: self.model.stand_in_view().map(Box::new),
                        };
                        self.say(engine, frame);
                    }
                    SessionEvent::ToolActivity {
                        call_id,
                        tool,
                        phase,
                        details,
                    } => {
                        self.voice_seq = self.voice_seq.saturating_add(1);
                        let update = tools.observe(
                            self.voice_seq,
                            call_id,
                            &tool,
                            phase,
                            *details,
                            self.model.stand_in_view(),
                            &self.redactor,
                            &mut metrics,
                            tokio::time::Instant::now(),
                        );
                        let frame = update.frame(
                            &self.inv.run_id,
                            &self.session_id,
                            self.turn_ordinal,
                            self.voice_seq,
                            engine.now(),
                        );
                        self.say(engine, frame);
                    }
                    SessionEvent::Usage(request) => {
                        let changed = turn.hears(request, self.runs(), &engine.pricing());
                        let passed = match self.passes_a_limit(engine, &active, &turn) {
                            Ok(passed) => passed,
                            Err(err) => {
                                stream_error = Some(err);
                                break;
                            }
                        };
                        if passed.is_some() && !is_cut && terminal_fail.is_none() {
                            is_cut = true;
                            // best-effort: signal interrupt to provider when a limit is passed.
                            let _ = self.session.control.interrupt().await;
                        }
                        if changed {
                            engine.publish_run_view(&self.inv.run_id);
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
                    SessionEvent::Model { report, decision } => {
                        match self.hears_model(engine, report, &decision) {
                            Ok(heard) => turned_down = heard,
                            Err(err) => {
                                stream_error = Some(err);
                                break;
                            }
                        }
                        if turned_down.is_some() {
                            failed_before_turned_down = is_cut || terminal_fail.is_some();
                            // best-effort: end a turn that nothing more is taken of.
                            let _ = self.session.control.interrupt().await;
                        }
                    }
                    // The payer heard the last two.
                    SessionEvent::Notice { .. }
                    | SessionEvent::Permission { .. }
                    | SessionEvent::Quota(_)
                    | SessionEvent::PaysWithAKey => {}
                    SessionEvent::TurnEnded { ref turn_id, .. } if *turn_id != expected_turn => {
                        continue
                    }
                    SessionEvent::TurnEnded {
                        stop_reason,
                        usage,
                        response_text,
                        ..
                    } => {
                        if let Some(usage) = usage {
                            turn.ends(usage, self.runs(), &engine.pricing());
                        }
                        last_words = response_text;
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

            for update in tools.unfinished() {
                self.voice_seq = self.voice_seq.saturating_add(1);
                let frame = update.frame(
                    &self.inv.run_id,
                    &self.session_id,
                    self.turn_ordinal,
                    self.voice_seq,
                    engine.now(),
                );
                self.say(engine, frame);
            }
            // Whatever ended the turn, before anything below returns.
            self.keep_unwritten_voice(engine);
            if let Some(err) = stream_error {
                return Err(err);
            }

            // By what its CLI counted in the end: whoever is asked for more has to cover all of it.
            let passed = self.passes_a_limit(engine, &active, &turn)?;
            // A limit stops what comes next. A turn that ended by itself is done and paid, so its
            // work is judged, and the next one finds no room to start.
            let is_done =
                matches!(turn_stop, Some(ProviderStopReason::EndTurn)) && turned_down.is_none();
            if let Some(passed) = passed.filter(|_| !is_done) {
                if is_cut {
                    terminal_fail = Some(passed);
                } else {
                    terminal_fail.get_or_insert(passed);
                }
            }
            // A cut that no limit needed is no failure, and a model turned down after it still is.
            failed_before_turned_down &= terminal_fail.is_some();
            if let Some(ProviderStopReason::Failed(cause)) = &turn_stop {
                if cause.is_refusal() {
                    // It says more than how the process ended.
                    terminal_fail.get_or_insert_with(|| cause.clone());
                } else if is_cut {
                    // Some CLIs call an error what the interrupt did.
                    turn_stop = Some(ProviderStopReason::Interrupted);
                }
            }

            // What waits behind the end of the turn can still name its model, or how the process
            // ended. Both are read before the turn and its reservation are recorded.
            let mut late_reports = Vec::new();
            while let Ok(buffered) = self.session.events.try_recv() {
                self.payer.hears(engine, &buffered);
                match buffered {
                    SessionEvent::Ended(SessionEnd::Failed(cause)) => {
                        terminal_fail.get_or_insert(cause);
                        break;
                    }
                    SessionEvent::Model { report, decision } => {
                        late_reports.push((report, decision));
                    }
                    _ => {}
                }
            }
            if terminal_fail.is_none() {
                if let Some(ProviderStopReason::Failed(cause)) = &turn_stop {
                    terminal_fail = Some(cause.clone());
                } else if turn_stop.is_none() {
                    terminal_fail = Some(SessionFailureCause::Died {
                        exit_code: None,
                        stderr_tail: "provider session ended before completing turn".to_string(),
                    });
                }
            }

            match (&terminal_fail, &turn_stop) {
                (Some(SessionFailureCause::QuotaExhausted { .. }), _) => {
                    engine.quota_notices.exhausted(
                        engine.project_root(),
                        &self.inv.launch_config.host,
                        &self.provider_id,
                        engine.now(),
                    );
                }
                (None, Some(ProviderStopReason::EndTurn)) => {
                    engine.quota_notices.succeeded(
                        engine.project_root(),
                        &self.inv.launch_config.host,
                        &self.provider_id,
                    );
                }
                _ => {}
            }

            let refused = (terminal_fail.as_ref()).is_some_and(SessionFailureCause::is_refusal);
            let spent = turn.spent();
            // A clean end settles what the requests said even when the CLI does not vouch for the
            // whole. An interruption needs a count of all of it.
            let confirmed = match turn.told() {
                Told::Whole => true,
                Told::Part => matches!(turn_stop, Some(ProviderStopReason::EndTurn)),
                Told::Nothing => false,
            };
            let free_refusal = refused && turn.told() == Told::Nothing && spent.is_empty();
            metrics.unsettled = !confirmed && !free_refusal;
            let unsettled = metrics.unsettled;
            metrics.uncertain = turn.is_uncertain() || metrics.unsettled;
            metrics.reasoning = turn.reasoning();
            metrics.billing = self.payer.billing(engine);
            // Re-check graceful daemon shutdown right after the turn stream ends so an
            // in-flight `let_go_of_the_runs` interrupt/close never writes `NodeFailed` or
            // `SessionLost`, or loops into a steering turn. What the turn used is written: the CLI
            // that counted it is gone, and the next one may count from zero.
            if engine.is_shutting_down() {
                if !spent.is_empty() {
                    let used = spent.used();
                    let ended = self.turn_finished(spent, turn_stop.as_ref(), metrics);
                    active.finish_as_the_daemon_stops(engine, ended)?;
                    engine.record_turn_spend(&self.inv.run_id, self.spend_project(), used);
                }
                return Ok(SessionExit::Visit(VisitOutcome::Parked));
            }

            // Re-check run status right after the turn stream ends so an external
            // `run.close` or `run.stop` never hits `RunFinalized` on `TurnFinished`,
            // never loops on `ProviderStopReason::Interrupted`, and never runs closing judgment.
            if let Ok(latest) = engine.fold_run_state(&self.inv.run_id) {
                if latest.status.is_final() {
                    return Ok(SessionExit::Visit(VisitOutcome::Parked));
                }
                if latest.status == yunta_domain::event::RunStatus::Stopped {
                    for (report, decision) in late_reports {
                        // best-effort: a closing run can refuse one more event.
                        let _ = self.hears_model(engine, report, &decision);
                    }
                    let used = spent.used();
                    let ended = self.turn_finished(spent, turn_stop.as_ref(), metrics);
                    // best-effort: record final turn usage while run log is still non-final.
                    let _ = active.finish(engine, ended);
                    engine.record_turn_spend(&self.inv.run_id, self.spend_project(), used);
                    return Ok(SessionExit::Visit(VisitOutcome::Parked));
                }
            }
            for (report, decision) in late_reports {
                if turned_down.is_some() {
                    break;
                }
                turned_down = self.hears_model(engine, report, &decision)?;
                failed_before_turned_down = terminal_fail.is_some();
            }
            if turned_down.is_none() && !last_words.is_empty() {
                self.last_response_text = last_words;
            }
            let used = spent.used();
            let ended = self.turn_finished(spent, turn_stop.as_ref(), metrics);
            active.finish(engine, ended)?;
            self.used = self.used.plus(used);
            engine.record_turn_spend(&self.inv.run_id, self.spend_project(), used);
            // The step goes on from here in another visit, and what this turn came to is no
            // verdict about it.
            if self.inv.is_called_off() {
                return Ok(SessionExit::Visit(VisitOutcome::Parked));
            }

            if let Some(turned_down) = turned_down.filter(|_| !failed_before_turned_down) {
                return Ok(SessionExit::turned_down(turned_down));
            }
            if let Some(cause) = terminal_fail {
                match cause {
                    SessionFailureCause::QuotaExhausted { message } => {
                        return Ok(SessionExit::Handover {
                            cause: DomainSessionFailureCause::QuotaExhausted,
                            detail: format!("quota_exhausted: {message}"),
                        });
                    }
                    SessionFailureCause::RefusedAuthentication { message } => {
                        return Ok(SessionExit::Handover {
                            cause: DomainSessionFailureCause::RefusedAuthentication,
                            detail: format!("authentication: {message}"),
                        });
                    }
                    SessionFailureCause::RefusedModel { message } => {
                        return Ok(SessionExit::Handover {
                            cause: DomainSessionFailureCause::RefusedModel,
                            detail: format!("refused_model: {message}"),
                        });
                    }
                    SessionFailureCause::FlaggedRequest { message } => {
                        return Ok(SessionExit::Handover {
                            cause: DomainSessionFailureCause::FlaggedRequest,
                            detail: format!("flagged_request: {message}"),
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
                    SessionFailureCause::CapExceeded(stop) => {
                        return Ok(SessionExit::Visit(VisitOutcome::Failed(Failure::Cap(stop))));
                    }
                    other => {
                        let domain_cause = match other {
                            SessionFailureCause::Silent => DomainSessionFailureCause::Silent,
                            SessionFailureCause::Died {
                                exit_code,
                                stderr_tail,
                            } => {
                                if !stderr_tail.trim().is_empty() {
                                    let redacted_tail = self.redactor.redact(&stderr_tail);
                                    tracing::warn!(
                                        run_id = %self.inv.run_id,
                                        session_id = %self.session_id,
                                        exit_code = ?exit_code,
                                        stderr_tail = %redacted_tail,
                                        "provider session exited with stderr"
                                    );
                                }
                                if exit_code.is_some() || !stderr_tail.trim().is_empty() {
                                    DomainSessionFailureCause::ProcessExited { exit_code }
                                } else {
                                    DomainSessionFailureCause::Died
                                }
                            }
                            SessionFailureCause::ProtocolError { message } => {
                                DomainSessionFailureCause::RefusedFinal {
                                    detail: summarize_session_error(&message),
                                }
                            }
                            _ => DomainSessionFailureCause::Died,
                        };
                        return Ok(SessionExit::Unexplained(domain_cause));
                    }
                }
            }

            if self.asked_the_person() {
                return Ok(SessionExit::Visit(VisitOutcome::Parked));
            }

            if unsettled
                && (matches!(turn_stop, Some(ProviderStopReason::Interrupted))
                    || self.steer_inbox.lock().is_ok_and(|q| !q.is_empty()))
            {
                return Ok(SessionExit::Visit(VisitOutcome::Failed(Failure::Infra {
                    cause: InfraCause::UsageUnconfirmed {
                        detail: "Provider usage remains unconfirmed".into(),
                    },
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
                    next_turn_prompt = if is_cut {
                        "Your previous turn was cut short. Go on from where it stopped and complete the visit."
                    } else {
                        "Your previous turn was interrupted. Wait for or follow updated instructions and complete the visit."
                    }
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
                    cause: DomainSessionFailureCause::TurnTruncated,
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
            if self.inv.is_called_off() {
                return Ok(SessionExit::Visit(VisitOutcome::Parked));
            }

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
    pub(crate) async fn close(
        self: Box<Self>,
        engine: &Engine,
    ) -> Result<ProcessEnd, ProtocolError> {
        self.close_with_reason(engine, "completed").await
    }

    /// Releases local provider handle, egress proxy, and tool server without
    /// appending any event (used when the run has already been finalized externally).
    pub(crate) async fn teardown_without_event(mut self: Box<Self>, engine: &Engine) -> ProcessEnd {
        engine.unregister_live_session(&self.session_id);
        // best-effort: close provider session process during cleanup.
        let _ = self.session.control.close().await;
        let proxy_stats = match self.proxy.take() {
            Some(p) => Some(p.close().await),
            None => None,
        };
        #[cfg(unix)]
        for bridge in std::mem::take(&mut self.loopback_bridges) {
            bridge.close().await;
        }
        drop(self.tool_server);
        self.checks.ended(self.redactor, proxy_stats)
    }

    /// Terminates the live provider session with an explicit close `reason`,
    /// persisting any provider `resume_handle` learned during the session.
    pub(crate) async fn close_with_reason(
        self: Box<Self>,
        engine: &Engine,
        reason: &str,
    ) -> Result<ProcessEnd, ProtocolError> {
        self.close_with_evidence(engine, reason, None)
            .await
            .map(|(_, end)| end)
    }

    async fn close_with_evidence(
        mut self: Box<Self>,
        engine: &Engine,
        reason: &str,
        evidence: Option<EventBody>,
    ) -> Result<(bool, ProcessEnd), ProtocolError> {
        let resume_handle = self.session.control.resume_handle();
        engine.unregister_live_session(&self.session_id);
        // best-effort: close provider session process during cleanup.
        let _ = self.session.control.close().await;
        let proxy_stats = match self.proxy.take() {
            Some(p) => Some(p.close().await),
            None => None,
        };
        let hosts_used: Vec<String> = proxy_stats
            .as_ref()
            .map(|stats| stats.bytes_by_host.keys().cloned().collect())
            .unwrap_or_default();
        #[cfg(unix)]
        for bridge in std::mem::take(&mut self.loopback_bridges) {
            bridge.close().await;
        }
        drop(self.tool_server);
        let end = self.checks.ended(self.redactor, proxy_stats);
        let closed = EventBody::SessionClosed {
            session: self.session_id.clone(),
            reason: reason.to_string(),
            hosts_used,
            resume_handle,
        };
        match record_close(engine, &self.inv, &self.session_id, closed, evidence) {
            Ok(committed) => Ok((committed, end)),
            Err(err) => {
                // The checks ran: the error must not carry a replaced login away unrecorded.
                record_login_change(engine, &self.inv, end.into_login_change());
                Err(err)
            }
        }
    }

    /// Terminates a lost provider session cleanly and records `EventBody::SessionLost`.
    pub(super) async fn close_lost(
        mut self: Box<Self>,
        engine: &Engine,
        cause_label: String,
        refusal: Option<DomainSessionFailureCause>,
    ) -> Result<ProcessEnd, ProtocolError> {
        engine.unregister_live_session(&self.session_id);
        // best-effort: close provider session process during fallback handover.
        let _ = self.session.control.close().await;
        let proxy_stats = match self.proxy.take() {
            Some(p) => Some(p.close().await),
            None => None,
        };
        #[cfg(unix)]
        for bridge in std::mem::take(&mut self.loopback_bridges) {
            bridge.close().await;
        }
        drop(self.tool_server);
        let end = self.checks.ended(self.redactor, proxy_stats);
        if let Err(err) = engine.append_next_event(
            &self.inv.run_id,
            Actor::engine(),
            EventBody::SessionLost {
                session: self.session_id,
                cause: cause_label,
                refusal,
            },
        ) {
            // The checks ran: the error must not carry a replaced login away unrecorded.
            record_login_change(engine, &self.inv, end.into_login_change());
            return Err(err);
        }
        Ok(end)
    }
}

/// How a turn stopped, as the log keeps it. `stop` is `None` when the process ended first.
fn how_it_stopped(stop: Option<&ProviderStopReason>) -> String {
    match stop {
        Some(ProviderStopReason::EndTurn) => "end_turn".to_string(),
        Some(ProviderStopReason::Interrupted) => "interrupted".to_string(),
        Some(ProviderStopReason::MaxTokens) => "max_tokens".to_string(),
        Some(ProviderStopReason::Failed(cause)) => format!("error: {}", cause.message()),
        None => "ended".to_string(),
    }
}

/// What a session answers to besides the CLI's own account of it, for as long as its process
/// lives: the login watch, the certificate check, and what naming a failure from the egress
/// proxy's record needs.
pub(crate) struct SessionChecks {
    login: Option<LoginWatch>,
    certificate: CertificateCheck,
    provider_or_gateway_hosts: BTreeSet<String>,
    has_upstream_proxy: bool,
    is_remote: bool,
}

impl SessionChecks {
    /// The change when the login file names another account than before the process started,
    /// read now.
    fn login_changed(&self) -> Option<LoginChange> {
        self.login.as_ref().and_then(LoginWatch::changed)
    }

    /// What the checks find once the process is gone. The login is read now, before anything
    /// else can launch on it.
    fn ended(
        self,
        redactor: yunta_sandbox::env::SecretRedactor,
        proxy_stats: Option<yunta_sandbox::proxy::ProxyStats>,
    ) -> ProcessEnd {
        let login_changed = self.login_changed();
        ProcessEnd {
            checks: self,
            redactor,
            proxy_stats,
            login_changed,
        }
    }

    /// `outcome` as Yunta settles it after turns or a process ended. A changed login account
    /// (`login_changed`) replaces any outcome. A session failure neither the CLI's protocol nor
    /// Yunta named (`unexplained`) is named by what the proxy recorded against the provider's
    /// hosts or, when it recorded nothing, by a handshake that finds a model host whose issuer
    /// the session's roots lack; one the CLI named gets the proxy's record. When neither knows,
    /// the CLI's text stays as the CLI wrote it.
    async fn settle(
        &self,
        mut outcome: VisitOutcome,
        unexplained: bool,
        redactor: &yunta_sandbox::env::SecretRedactor,
        proxy_stats: Option<&yunta_sandbox::proxy::ProxyStats>,
        login_changed: Option<LoginChange>,
    ) -> VisitOutcome {
        if let Some(change) = login_changed {
            return VisitOutcome::Failed(change.into_failure());
        }
        if let VisitOutcome::Failed(Failure::Session { cause }) = &mut outcome {
            if unexplained
                && !has_provider_or_gateway_proxy_failure(
                    proxy_stats,
                    &self.provider_or_gateway_hosts,
                )
            {
                if let Some(untrusted) = self.certificate.untrusted_host(proxy_stats).await {
                    *cause = untrusted;
                    return outcome;
                }
            }
            enrich_session_failure_cause(
                cause,
                redactor,
                proxy_stats,
                &self.provider_or_gateway_hosts,
                self.has_upstream_proxy,
                self.is_remote,
            );
        }
        outcome
    }
}

/// What a session's checks found once its process was gone. Every method that ends the process
/// returns one, or records its login change itself when it fails after the checks ran, so no
/// caller ends a session without the login watch's answer. Not the visit's outcome: a caller
/// that decides one passes it through [`Self::settle`]; a caller that stops the run or returns
/// an error takes [`Self::into_login_change`] and records it as the node's failure first.
#[must_use = "a login account the session replaced fails the visit through `settle`, or `into_login_change` hands it to the caller to record as the node's failure, best effort, before the run stops or an error returns"]
pub(crate) struct ProcessEnd {
    checks: SessionChecks,
    redactor: yunta_sandbox::env::SecretRedactor,
    proxy_stats: Option<yunta_sandbox::proxy::ProxyStats>,
    login_changed: Option<LoginChange>,
}

impl ProcessEnd {
    /// The visit's outcome once the process is gone; see [`SessionChecks::settle`].
    pub(crate) async fn settle(self, outcome: VisitOutcome, unexplained: bool) -> VisitOutcome {
        self.checks
            .settle(
                outcome,
                unexplained,
                &self.redactor,
                self.proxy_stats.as_ref(),
                self.login_changed,
            )
            .await
    }

    /// The change when the process replaced the login's account.
    pub(crate) fn into_login_change(self) -> Option<LoginChange> {
        self.login_changed
    }
}

/// Records `closed` for `session`, with the review's `evidence` when there is one: `true` when
/// the evidence committed, or when there was none and the close was recorded. Evidence whose
/// candidate, owner or visit moved on is dropped, and only the close is recorded, while the run
/// still holds the session.
fn record_close(
    engine: &Engine,
    inv: &SessionInvocation,
    session: &SessionId,
    closed: EventBody,
    evidence: Option<EventBody>,
) -> Result<bool, ProtocolError> {
    let Some(evidence) = evidence else {
        return engine
            .append_next_events(&inv.run_id, vec![(Actor::engine(), closed)])
            .map(|_| true);
    };
    let batch = vec![
        (Actor::engine(), closed.clone()),
        (Actor::engine(), evidence),
    ];
    if engine.commit_review(
        &inv.run_id,
        &inv.node,
        inv.visit,
        &inv.base_commit,
        Some(session),
        &batch,
    )? {
        return Ok(true);
    }
    let state = engine.fold_run_state(&inv.run_id)?;
    if !state.status.is_final() && state.active_sessions.contains_key(session) {
        engine.append_next_events(&inv.run_id, vec![(Actor::engine(), closed)])?;
    }
    Ok(false)
}

/// Records a login account a session replaced as the visit's failure, for a path that returns
/// without deciding the visit (an engine error, a stopped or finished run, a shutdown). The
/// write passes the shutdown gate, so a restarted daemon finds the node failed; only a run
/// already final or a store that refuses the write leaves the change unrecorded.
fn record_login_change(engine: &Engine, inv: &SessionInvocation, change: Option<LoginChange>) {
    if let Some(change) = change {
        // best-effort: a final run refuses every event of this visit.
        let _ = engine.append_login_change(&inv.run_id, &inv.node, inv.visit, change);
    }
}

/// Limit inline session failure attribution hints to the first three relevant proxy targets.
const MAX_ATTRIBUTED_PROXY_DENIALS: usize = 3;

fn is_private_or_loopback_host(host: &str) -> bool {
    let norm = normalize_host(host);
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
        let norm = normalize_host(h);
        !norm.is_empty()
            && provider_or_gateway_hosts.iter().any(|pat| {
                pat != "*" && yunta_domain::policy::host_matches_deny_pattern(&norm, pat)
            })
    })
}

/// The words a failure names a proxy denial's reason with.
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

/// The fix a failure gives for a proxy denial of `reason`; the probe's helper step gives the same.
pub(crate) fn proxy_denial_fix(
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

/// One denial the egress proxy recorded, as a failure names it: its target, a private or
/// loopback host hidden from a remote reader, and the reason's words. The probe's helper step
/// names a denial the same way.
pub(crate) fn proxy_denial_words(
    denial: &yunta_sandbox::proxy::ProxyDenial,
    is_remote: bool,
) -> String {
    let target = match denial.host.as_deref() {
        Some(host) if is_remote && is_private_or_loopback_host(host) => {
            "<private-endpoint>".to_string()
        }
        Some(host) => match denial.port {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        },
        None => "<unknown-target>".to_string(),
    };
    format!("{target} ({})", proxy_denial_reason_label(denial.reason))
}

/// Appends to `base_detail` what the egress proxy recorded against the provider's or gateway's
/// hosts (a denial, a failed connection, or an upstream proxy error) with its fix. The proxy's
/// typed denial is the only source: the CLI's text decides nothing.
pub(crate) fn attribute_session_failure(
    base_detail: &str,
    proxy_stats: Option<&yunta_sandbox::proxy::ProxyStats>,
    provider_or_gateway_hosts: &BTreeSet<String>,
    has_upstream_proxy: bool,
    is_remote: bool,
) -> String {
    let Some(stats) = proxy_stats else {
        return base_detail.to_string();
    };
    let relevant: Vec<&yunta_sandbox::proxy::ProxyDenial> = stats
        .denied_targets
        .iter()
        .filter(|d| is_relevant_provider_denial(d, provider_or_gateway_hosts))
        .take(MAX_ATTRIBUTED_PROXY_DENIALS)
        .collect();
    let Some(first) = relevant.first() else {
        return base_detail.to_string();
    };
    let formatted: Vec<String> = relevant
        .iter()
        .map(|d| proxy_denial_words(d, is_remote))
        .collect();
    let fix = proxy_denial_fix(first.reason, has_upstream_proxy);
    format!(
        "{base_detail}. Egress proxy recorded: {} ({fix}).",
        formatted.join(", ")
    )
}

/// The proxy's account of a failed session, written into its cause: the detail of a
/// `RefusedFinal`, and a `Died`, `Silent` or `Unreachable` the proxy explains, which becomes a
/// `RefusedFinal` naming what the proxy recorded.
fn enrich_session_failure_cause(
    cause: &mut DomainSessionFailureCause,
    redactor: &yunta_sandbox::env::SecretRedactor,
    proxy_stats: Option<&yunta_sandbox::proxy::ProxyStats>,
    provider_or_gateway_hosts: &BTreeSet<String>,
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
                has_upstream_proxy,
                is_remote,
            );
        }
        DomainSessionFailureCause::Died
        | DomainSessionFailureCause::Silent
        | DomainSessionFailureCause::Unreachable
        | DomainSessionFailureCause::ProcessExited { .. }
            if has_provider_or_gateway_proxy_failure(proxy_stats, provider_or_gateway_hosts) =>
        {
            let detail = attribute_session_failure(
                &cause.message(is_remote),
                proxy_stats,
                provider_or_gateway_hosts,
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
        /// The session, still open, only when the invocation keeps it open for integration
        /// (`keep_open_for_integration`); every other invocation closes it before it returns.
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

/// Only an interrupted task with the same plan and base can bypass generation, when its agent had
/// said that it was done or left edits that pass every check. It still runs the entire closing and
/// integration path. What a session left there that ended because its CLI moved to a model the
/// organization does not allow, or on a flagged request, is for another model to close.
pub(super) async fn check_recovered_task(
    engine: &Engine,
    inv: &mut SessionInvocation,
    events: &[Event],
) -> Result<Option<VisitOutcome>, ProtocolError> {
    let Some(task) = &inv.current_task else {
        return Ok(None);
    };
    if inv.cut.as_ref().is_some_and(|cut| cut.answered)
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
    // The engine looks at the tree once the last turn of the agent ends well.
    let mut was_done = false;
    for ev in events.iter().skip(start + 1) {
        match &ev.body {
            EventBody::SessionOpened {
                session,
                task: Some(id),
                node,
                ..
            } if id == &task.id && node == &inv.node => {
                owner = Some(session);
                was_done = false;
            }
            EventBody::TurnStarted { session, .. } if owner == Some(session) => was_done = false,
            EventBody::TreeAudited {
                node,
                task: Some(id),
                ..
            } if id == &task.id && node == &inv.node => was_done = owner.is_some(),
            EventBody::SessionLost {
                session,
                refusal:
                    Some(
                        DomainSessionFailureCause::DisallowedModel { .. }
                        | DomainSessionFailureCause::FlaggedRequest,
                    ),
                ..
            } if owner == Some(session) => owner = None,
            EventBody::NodeFailed { node, failure, .. } if node == &inv.node => {
                interrupted = matches!(
                    failure,
                    Failure::Cap(_) | Failure::Infra { .. } | Failure::Interrupted { .. }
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
        || !(was_done || git.is_dirty(&inv.tree).unwrap_or(false))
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
    let goes_on = engine
        .fold_run_state(&inv.run_id)?
        .works_at(&inv.node, inv.visit);
    if engine.is_shutting_down() || inv.is_called_off() || !goes_on {
        return Ok(Some(VisitOutcome::Parked));
    }
    match verdict {
        ClosingVerdict::Passed { needs_commit } => {
            let commit_sha = match needs_commit {
                true => commit_judged_tree(engine, inv).map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("workspace"), e.to_string())
                })?,
                false => None,
            };
            Ok(Some(VisitOutcome::Finished {
                outputs: BTreeMap::new(),
                commit_sha,
                live_session: None,
            }))
        }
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
    registry: Arc<crate::knowledge::KnowledgeRegistry>,
    sources: Option<Vec<String>>,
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
                    .check_provider_and_model(
                        runner.provider_id.as_str(),
                        runner.declaration.builtin,
                        runner.model.as_deref(),
                    )
                    .map_err(|(rule, msg)| Failure::Session {
                        cause: DomainSessionFailureCause::PolicyRefused {
                            rule: rule.to_string(),
                            detail: msg,
                        },
                    })?;
            }
        }
        let project_id = state
            .target
            .as_ref()
            .map(|t| t.project_id.clone())
            .or_else(|| state.project.as_ref().map(ToString::to_string))
            .unwrap_or_else(|| "default".to_string());
        let sources = state
            .target
            .as_ref()
            .and_then(|t| t.workspace.as_deref())
            .map(|id| engine.store_arc().workspace_knowledge(id, &project_id))
            .transpose()
            .map_err(|_| Failure::Infra {
                cause: InfraCause::WorkspacePrepFailed {
                    detail: "Cannot resolve workspace sources".into(),
                },
                retries: 0,
            })?;
        let registry = if let Some(ids) = &sources {
            Arc::new(
                engine
                    .knowledge()
                    .scoped(|id| ids.iter().any(|s| s == id))
                    .map_err(|_| Failure::Infra {
                        cause: InfraCause::WorkspacePrepFailed {
                            detail: "Cannot prepare workspace sources".into(),
                        },
                        retries: 0,
                    })?,
            )
        } else {
            Arc::clone(engine.knowledge())
        };
        let ro_dir = engine
            .data_dir()
            .join("runs")
            .join(run_id.as_str())
            .join("ro");
        let resolved = registry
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
                cause: InfraCause::WorkspacePrepFailed {
                    detail: "Cannot prepare the authorized knowledge for this session".into(),
                },
                retries: 0,
            })?;
        Ok(Arc::new(Self {
            registry,
            sources,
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

/// Resolves the launch value of `runner`'s provider for one session: the checks, the gateway
/// URL's host source when the provider names one, then the provider. The outer error is the
/// engine's own; the inner one is every issue that stops the provider on this machine.
async fn resolve_session_provider(
    engine: &Engine,
    inv: &SessionInvocation,
    runner: &ResolvedRunner,
    policy: Option<&yunta_domain::policy::OrgPolicy>,
    ca_bundle: yunta_sandbox::ca_bundle::CaBundle,
    remote: bool,
) -> Result<Result<ResolvedProvider, Vec<ProviderIssue>>, ProtocolError> {
    let Some(backend) = yunta_domain::launch::SandboxBackend::on_host(engine.is_external_sandbox())
    else {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("sandbox_unavailable"),
            "this platform has no sandbox a session can run under",
        ));
    };
    let denied_loopback_ports = engine.denied_loopback_ports_for_run(&inv.run_id);
    let builtin_gateway = engine.builtin_gateway();
    let request = ProviderRequest {
        provider: &runner.provider_id,
        config: &inv.launch_config,
        loads: inv.loads,
        state_access: StateAccess::ReadWrite,
        host_paths: engine.host_paths(),
        data_dir: engine.data_dir(),
        backend,
        remote,
        policy,
        denied_loopback_ports: &denied_loopback_ports,
        builtin_gateway: builtin_gateway.as_ref(),
        ca_bundle,
    };
    Ok(super::gateway::resolve_reading_gateway_source(&request).await)
}

/// Records the failure of a visit whose host config does not resolve, or returns the engine's
/// own error. `Ok(false)`: the visit failed and the run goes on to its failure route.
pub(super) fn fail_visit_on_host_config(
    engine: &Engine,
    run_id: &RunId,
    node: NodePath,
    visit: u32,
    err: crate::engine::HostConfigError,
) -> Result<bool, ProtocolError> {
    let crate::engine::HostConfigError::Layer { layer, .. } = err else {
        return Err(err.into());
    };
    engine.append_next_event(
        run_id,
        Actor::engine(),
        EventBody::NodeFailed {
            node,
            visit,
            failure: Failure::LaunchRefused {
                issues: vec![layer.into()],
            },
        },
    )?;
    Ok(false)
}

/// The directory of one provider conversation: `r/<run>/c/<session that opened it>` under the
/// data directory. A native resume names the conversation by its handle, so it finds the session
/// that first recorded that handle for the same provider and reuses that session's directory,
/// and with it the CLI home built there; a fresh session starts its own.
/// Not the session directory: that one is per session, short enough for its sockets, and holds
/// no state a resume reads.
fn conversation_dir(
    data_dir: &std::path::Path,
    run_id: &RunId,
    events: &[Event],
    provider: &yunta_domain::id::ProviderId,
    resume: Option<(&str, &SessionId)>,
    session_id: &SessionId,
) -> PathBuf {
    let origin = resume.map_or(session_id, |(handle, parked)| {
        let mut held = sessions_of_conversation(events, provider, handle);
        held.next().unwrap_or(parked)
    });
    data_dir
        .join("r")
        .join(short_run_id(run_id))
        .join("c")
        .join(origin.as_str())
}

/// The sessions that recorded `handle` for `provider`, in log order and each time they did: opened
/// with it, or closed with it after opening on that provider. They held one conversation.
fn sessions_of_conversation<'a>(
    events: &'a [Event],
    provider: &'a yunta_domain::id::ProviderId,
    handle: &'a str,
) -> impl Iterator<Item = &'a SessionId> {
    let mut opened_on: BTreeMap<&SessionId, &yunta_domain::id::ProviderId> = BTreeMap::new();
    events.iter().filter_map(move |event| match &event.body {
        EventBody::SessionOpened {
            session,
            provider: opened,
            resume_handle,
            ..
        } => {
            opened_on.insert(session, opened);
            (opened == provider && resume_handle.as_deref() == Some(handle)).then_some(session)
        }
        EventBody::SessionClosed {
            session,
            resume_handle,
            ..
        } => (resume_handle.as_deref() == Some(handle)
            && opened_on.get(session) == Some(&provider))
        .then_some(session),
        _ => None,
    })
}

/// What the log counted of the conversation `handle` of `provider`, by model, whichever sessions
/// of the run held it. The turns that lost their CLI count too: the conversation has what they
/// used, and a reader of the run counts it already. Each amount is the one the run counted, an
/// estimate included, so a CLI that says what the whole conversation cost is charged for the rest.
fn already_counted(
    events: &[Event],
    provider: &yunta_domain::id::ProviderId,
    handle: &str,
) -> Vec<ModelUsage> {
    let state = events
        .iter()
        .fold(RunState::default(), yunta_domain::fold::fold);
    let held: BTreeSet<&SessionId> = sessions_of_conversation(events, provider, handle).collect();
    let mut counted: Vec<ModelUsage> = Vec::new();
    for session in held {
        let ended = state.sessions.get(session).map(|it| &it.spent);
        let lost = state.partial_usage.get(session);
        for entry in ended.into_iter().chain(lost).flatten() {
            let amount = entry.amount().unwrap_or_default();
            match counted.iter_mut().find(|it| it.model == entry.model) {
                Some(known) => {
                    known.tokens = known.tokens.plus(entry.tokens);
                    known.reported = known.reported.map(|sum| sum.saturating_add(amount));
                }
                None => counted.push(ModelUsage {
                    model: entry.model.clone(),
                    tokens: entry.tokens,
                    reported: Some(amount),
                }),
            }
        }
    }
    counted
}

async fn run_assigned_session(
    engine: &Engine,
    inv: SessionInvocation,
    review: Option<ReviewAssignment>,
) -> Result<VisitOutcome, ProtocolError> {
    // Streaming observations or an interrupt request cannot guarantee a hard ceiling.
    if inv.state.config.limits.strict_budget
        && !(super::budget::run_limit(engine, &inv.state).is_none()
            && inv.state.config.limits.session.is_none()
            && inv.limit.is_none())
    {
        return Ok(VisitOutcome::Failed(Failure::Infra {
            cause: InfraCause::BudgetUnavailable {
                detail: super::budget::NO_EXACT_LIMIT.into(),
            },
            retries: 0,
        }));
    }
    if let Some(failure) = engine.budgets.admission_failure(
        engine,
        &inv.run_id,
        inv.node_kind == SessionNodeKind::Tasks,
        &inv.node,
        inv.limit,
    )? {
        return Ok(VisitOutcome::Failed(failure));
    }
    let cut = inv.cut.as_ref();
    let mut handover: Option<HandoverDigest> = None;
    let mut last_refusal: Option<DomainSessionFailureCause> = None;
    if let Some(CutSession {
        runner,
        next: Next::After { cause, detail },
        ..
    }) = cut
    {
        last_refusal = Some(cause.clone());
        let digest = build_handover_digest(engine, &inv, runner, detail, &[], &[], "");
        handover = Some(digest);
    }
    let mut goes_on_from = cut.map(|cut| cut.session.clone());
    let start = cut.map_or(0, |cut| cut.at);

    let knowledge = if let Some(assignment) = &review {
        Arc::clone(&assignment.knowledge)
    } else {
        match SessionKnowledge::prepare(
            engine,
            &inv.run_id,
            &inv.state,
            &inv.node_attributes,
            inv.runners.get(start).into_iter(),
        ) {
            Ok(knowledge) => knowledge,
            Err(failure) => return Ok(VisitOutcome::Failed(failure)),
        }
    };
    let rag_attributes: BTreeMap<String, Value> = inv
        .node_attributes
        .iter()
        .map(|(k, vals)| (k.clone(), serde_json::json!(vals)))
        .collect();
    let has_on_demand_knowledge = knowledge
        .registry
        .sources()
        .is_ok_and(|sources| !sources.is_empty())
        || (!inv.knowledge_rag.is_empty() && engine.rag().sources().is_ok_and(|s| !s.is_empty()));

    for (runner_idx, runner) in inv.runners.iter().enumerate().skip(start) {
        // Authoritative fail-closed organization policy enforcement right before opening
        // every provider session (primary, fallback hops, and `run.resume --runner` overrides).
        // Read for each one: an organization can change it while the one before works.
        let active_policy = engine.active_policy();
        let redaction_patterns = active_policy
            .as_ref()
            .map_or(&[][..], |p| p.redaction_patterns.as_slice());
        if let Some(pol) = active_policy.as_ref() {
            if let Err((rule, msg)) = pol.check_provider_and_model(
                runner.provider_id.as_str(),
                runner.declaration.builtin,
                runner.model.as_deref(),
            ) {
                return Ok(VisitOutcome::Failed(Failure::Session {
                    cause: DomainSessionFailureCause::PolicyRefused {
                        rule: rule.to_string(),
                        detail: msg,
                    },
                }));
            }
        }

        // Every issue that stops the launch is gathered before the visit fails, so the person
        // repairs them all before the retry.
        let remote = inv.state.remote_caller || engine.is_remote_mode();
        let mut issues: Vec<LaunchIssue> = Vec::new();
        let mut resolved_secrets =
            resolve_declared_secrets(&inv.launch_config, engine.host_paths(), &inv.secrets)
                .unwrap_or_else(|issue| {
                    issues.push(issue.into());
                    BTreeMap::new()
                });
        let ca_bundle = crate::trust::load_ca_bundle(
            &inv.launch_config.host,
            engine.host_paths(),
            engine.data_dir(),
            &[engine.project_root(), &inv.tree],
        )
        .unwrap_or_else(|issue| {
            issues.push(issue.into());
            yunta_sandbox::ca_bundle::CaBundle::default()
        });
        let resolved = match resolve_session_provider(
            engine,
            &inv,
            runner,
            active_policy.as_ref(),
            ca_bundle.clone(),
            remote,
        )
        .await?
        {
            Ok(resolved) => match super::confinement::resolve_provider_secrets(
                &inv.launch_config,
                engine.host_paths(),
                &resolved.secrets,
            ) {
                Ok(values) => {
                    resolved_secrets.extend(values);
                    Some(resolved)
                }
                Err(issue) => {
                    issues.push(issue.into());
                    None
                }
            },
            Err(provider) => {
                issues.extend(provider.into_iter().map(LaunchIssue::from));
                None
            }
        };
        // A refused launch ends the visit at once: the runners after this one in the fallback
        // chain are not tried, because what stops the launch is this machine's.
        let Some(resolved) = resolved.filter(|_| issues.is_empty()) else {
            return Ok(VisitOutcome::Failed(Failure::LaunchRefused { issues }));
        };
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
        if let Some(cut) = cut.filter(|_| runner_idx == start && handover.is_none()) {
            // A reviewer starts another conversation: what the one before read can be of other
            // inputs than the ones its review is counted on.
            let is_a_review = review.is_some();
            let why = match &cut.next {
                Next::Same { handle } => {
                    pending_native_handle = handle.clone().filter(|_| !is_a_review);
                    if handle.is_none() && !is_a_review {
                        push_pending_degraded(
                            &mut pending_degraded,
                            "resume",
                            format!(
                                "session `{}` recorded no resume handle; opened fresh session over intact worktree",
                                cut.session
                            ),
                        );
                    }
                    "its conversation does not go on"
                }
                Next::Rebound => "the runner's configuration changed",
                Next::Other | Next::After { .. } => "another runner goes on",
            };
            if pending_native_handle.is_none() {
                handover = Some(build_handover_digest(
                    engine,
                    &inv,
                    &cut.runner,
                    why,
                    &[],
                    &[],
                    "",
                ));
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

            let writes_a_plan = inv
                .declared_outputs
                .values()
                .any(|t| *t == OutputType::Document(DocumentKind::Tasks));
            let plan_goes = if inv.plan_self {
                PlanGoes::StepByStep
            } else if writes_a_plan {
                engine.where_a_plan_goes(&inv.run_id, &inv.node, &inv.checked)
            } else {
                PlanGoes::Nowhere
            };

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
                owes_tests: !inv.owed_tests.is_empty(),
                has_on_demand_knowledge,
                is_planner: writes_a_plan || inv.plan_self,
                plans_for_one_agent: plan_goes == PlanGoes::ToOneAgent,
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

            let writes_tree =
                inv.permissions == PermissionsMode::Edit || inv.node_kind == SessionNodeKind::Tasks;
            let run_events = engine.events_for_run(&inv.run_id)?;
            let let_in = OutsideRecord::of(&run_events, &inv.outside.asker).let_in();
            let (scope, names) = if writes_tree {
                let now = inv.outside.scope.let_into(let_in.clone());
                (now.writes(), now.let_in())
            } else {
                Default::default()
            };
            let opened = [scope.as_slice(), &names].concat();
            // Build live policy broker: hard unconditional roots + `org_paths_deny` + `spec` files
            // are never exempt; `config.judges` and project-only `paths_deny` exempt ONLY the exact
            // human-approved `approved_judge_paths`.
            let mut uncond_patterns = hard_unconditional_protected_patterns(&inv.state.config);
            let exemptible_patterns = exemptible_protected_patterns(&inv.state.config);
            let spec_rel_paths = crate::outside::within(&inv.tree, &inv.spec_protected_files);
            uncond_patterns.extend(spec_rel_paths.iter().cloned());
            // The box does not change once the session is open, so it has open from the start what
            // the step can take later by itself.
            let mut scope_of_the_box = opened.clone();
            if writes_tree {
                scope_of_the_box.extend(inv.outside.leeway.goes_on_in());
            }
            let mut protected_paths = expand_protected_paths_with_judges(
                &inv.tree,
                &inv.state.config,
                &scope_of_the_box,
                &inv.approved_judge_paths,
            );
            for sp in &inv.spec_protected_files {
                protected_paths.push(sp.clone());
            }
            verify_no_hardlink_aliases(&protected_paths).map_err(|err| {
                ProtocolError::refused("protected_hardlink_alias", err.to_string())
            })?;

            let approved_judge_list: Vec<String> =
                inv.approved_judge_paths.iter().cloned().collect();
            let policy = Arc::new(
                DefaultPolicyBroker::new(inv.tree.clone(), &scope, protected_paths, true)
                    .with_protected_patterns(&uncond_patterns)
                    .and_then(|b| b.with_judge_patterns(&exemptible_patterns, &approved_judge_list))
                    .map(|b| {
                        b.with_command_policy(
                            &inv.state.config.permissions.commands_allow,
                            &inv.state.config.permissions.commands_deny,
                        )
                    })
                    .and_then(|b| b.let_into(&names, || Ok(true)).map(|_| b))
                    .map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("policy"), e.to_string())
                    })?,
            );

            let mut saved_instructions = VecDeque::new();
            for (digest, interrupt) in undelivered_messages(
                &run_events,
                &inv.node,
                inv.current_task.as_ref().map(|t| &t.id),
                review.as_ref().map(|a| &a.role),
            ) {
                let message = instruction(engine, &digest)?;
                if !message.trim().is_empty() {
                    saved_instructions.push_back((message, digest, interrupt));
                }
            }
            if let (Some(digest), Some(session)) = (&mut handover, &goes_on_from) {
                let told = told_until(&run_events, session);
                let told = told.iter().map(|digest| instruction(engine, digest));
                digest.person_said = told.collect::<Result<_, _>>()?;
            }
            let is_same_work = cut.is_some_and(|cut| !matches!(cut.next, Next::After { .. }));
            let mut initial_tool_state = if is_same_work && review.is_none() {
                super::prompt::hydrate_tool_state(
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

            // Wire the callbacks of the run tools against live engine state.
            let engine_ref = engine.runtime_handle();
            let run_id_ev = inv.run_id.clone();
            let session_plan = inv.checked.clone();
            let reviewer = review.as_ref().map(|_| Actor {
                kind: yunta_domain::event::ActorKind::Agent,
                id: session_id.to_string(),
                ..Actor::engine()
            });
            // Of several reviewers, the log says which one posted a finding.
            let signs = move |body: &EventBody| match body {
                EventBody::FindingPosted { .. } => reviewer.clone().unwrap_or_else(Actor::engine),
                _ => Actor::engine(),
            };
            let signs_together = signs.clone();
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
                    .append_next_event(&run_id_ev, signs(&body), body)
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

            let engine_log = engine.runtime_handle();
            let run_id_log = inv.run_id.clone();
            let read_log = Arc::new(move || {
                let events = engine_log.events_for_run(&run_id_log);
                events.map_err(|e| e.to_string())
            });

            let engine_take = engine.runtime_handle();
            let run_id_take = inv.run_id.clone();
            let policy_take = Arc::clone(&policy);
            let append_together = Arc::new(
                move |seen: u64, places: &[String], bodies: Vec<EventBody>| {
                    engine_take.gaps.pass(Gap::BeforeTaken);
                    let bodies = bodies.into_iter();
                    let batch = bodies.map(|body| (signs_together(&body), body)).collect();
                    let record = || {
                        let appended = engine_take.append_right_after(&run_id_take, seen, batch);
                        appended.map_err(|e| e.to_string())
                    };
                    let taken = policy_take.let_into(places, record);
                    taken.map_err(|e| e.to_string())
                },
            );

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
            let outside_chk = inv.outside.clone();
            let repairs_chk = inv.repairing_integration;
            let writes_chk = writes_tree;
            let task_chk = inv.current_task.clone();
            let spec_chk = inv.accepted_spec.clone();
            let spec_prot_chk = inv.spec_protected_files.clone();
            let node_criteria_chk = inv.node_criteria.clone();
            let approved_judges_chk = inv.approved_judge_paths.clone();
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
                let outside_c = outside_chk.clone();
                let task_c = task_chk.clone();
                let spec_c = spec_chk.clone();
                let spec_prot_c = spec_prot_chk.clone();
                let ncrit_c = node_criteria_chk.clone();
                let approved_j_c = approved_judges_chk.clone();
                let st_c = Arc::clone(&state_chk);
                rt_chk.block_on(async move {
                    let (plan_self_tasks, submitted_spec) = st_c
                        .lock()
                        .map(|g| (g.accepted_tasks.clone(), g.accepted_spec.clone()))
                        .unwrap_or_default();
                    let effective_spec = submitted_spec.or(spec_c);
                    let res = run_live_check(
                        &engine_c,
                        &run_id_c,
                        &checked_c,
                        &node_c,
                        &cfg_c,
                        &tree_c,
                        &base_c,
                        &outside_c,
                        repairs_chk,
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
                    Arc::clone(&knowledge.registry),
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
                        .filter(|s|knowledge.sources.as_ref().is_none_or(|ids|ids.iter().any(|id|id==s.as_str())))
                        .map(|s| s.as_str().to_string())
                        .collect();
                    let network = inv.network.as_ref();
                    let network_is_none = network.is_some_and(NetworkSpec::is_none);
                    let node_is_edit = writes_tree
                        || !inv.secrets.is_empty()
                        || network.is_some_and(NetworkSpec::reaches_hosts);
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
                                why: e.into_inner().problem,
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

            let changed_files = {
                let git = engine.workspace().git().clone();
                let (tree, base) = (inv.tree.clone(), inv.base_commit.clone());
                Arc::new(move || super::compute_run_changed_paths_with_git(&git, &tree, &base))
                    as crate::tools::session_handler::ChangedFilesFn
            };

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
                owed_tests: inv.owed_tests.clone(),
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
                plan_goes,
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
                outside: inv.outside.clone(),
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
                read_log,
                append_together,
                changed_files,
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

            // A run token is minted for a session whose credential is the built-in gateway's.
            let run_token = if resolved.credential == CredentialSource::RunToken {
                let run_starter_actor = run_events
                    .iter()
                    .find_map(|ev| {
                        matches!(ev.body, EventBody::RunCreated { .. }).then(|| ev.actor.id.clone())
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
                engine
                    .mint_gateway_session_token(&crate::engine::GatewayTokenRequest {
                        run: &inv.run_id,
                        provider: &runner.provider_id,
                        cli: runner.declaration.builtin,
                        project: &knowledge.project_id,
                        actor: &run_starter_actor,
                        max_tokens: {
                            let run = engine.fold_run_state(&inv.run_id)?;
                            super::budget::run_limit(engine, &run).tokens
                        },
                        ttl_ms: session_ttl_ms,
                    })
                    .map(|(_, header, token)| RunToken { header, token })
            } else {
                None
            };
            let mut session_secret_vals = engine.collect_redaction_secrets();
            session_secret_vals.extend(resolved_secrets.values().cloned());
            if let Some(token) = &run_token {
                session_secret_vals.push(token.token.clone());
            }
            let session_launch = resolved.session_launch(&inv.launch_config.host);

            // The proxy opens what the launch value names for this provider: its hosts, and
            // its gateway by exact host and port.
            let egress = resolved.egress();
            let host_paths = engine.host_paths();
            let network = match bind_provider_network(
                &sess_dir,
                &resolved.network(),
                inv.network.as_ref(),
                &inv.launch_config,
                &inv.mcp_hosts,
                engine.is_external_sandbox(),
                active_policy.as_ref(),
            )
            .await
            {
                Ok(network) => network,
                Err(LaunchFailure::Refused(issue)) => {
                    drop(tool_server);
                    return Ok(VisitOutcome::Failed(Failure::LaunchRefused {
                        issues: vec![issue],
                    }));
                }
                Err(LaunchFailure::Engine(err)) => {
                    drop(tool_server);
                    return Err(err);
                }
            };
            let ProviderNetwork {
                proxy,
                pinned_loopback,
                #[cfg(unix)]
                loopback_bridges,
            } = network;
            session_secret_vals.extend(proxy.iter().flat_map(EgressProxy::redaction_values));
            let session_redactor = yunta_sandbox::env::SecretRedactor::with_patterns(
                session_secret_vals,
                redaction_patterns,
            );
            let proxy_ep = proxy.as_ref().map(|p| p.endpoint().clone());
            let reached = super::confinement::network_of_step(
                inv.network.as_ref(),
                &inv.launch_config.run,
                active_policy.as_ref(),
            );
            // Read before anything launches: the login watch keeps the account the login file
            // names now.
            let checks = SessionChecks {
                login: LoginWatch::before(&resolved),
                certificate: CertificateCheck::new(&resolved),
                provider_or_gateway_hosts: egress
                    .hosts
                    .iter()
                    .chain(egress.denied_hosts.iter())
                    .chain(egress.gateway.iter().map(|gateway| &gateway.host))
                    .map(|h| normalize_host(h))
                    .filter(|h| !h.is_empty())
                    .collect(),
                has_upstream_proxy: inv.launch_config.host.upstream_proxy.is_some(),
                is_remote: engine.is_remote_mode(),
            };

            // The box holds the tree, the session and the run's environment; the launch value
            // adds the provider to it.
            let helper_bin = super::confinement::resolve_helper_binary();
            let process_mark = ProcessMark::new(engine.data_dir(), session_id.as_str());
            let built = build_session_box(&SessionBoxInput {
                tree: &inv.tree,
                project_root: engine.project_root(),
                git_folder: engine.workspace().git_folder(),
                data_dir: engine.data_dir(),
                session_dir: &sess_dir,
                knowledge_ro_dir: &knowledge.ro_dir,
                process_mark: &process_mark,
                step_id: Some(&format!("{}@{}", inv.node, inv.visit)),
                writable_tree: writes_tree,
                scope: &scope_of_the_box,
                approved_judge_paths: &inv.approved_judge_paths,
                spec_protected_files: &inv.spec_protected_files,
                config: &inv.launch_config,
                provider_env: &resolved.env,
                secrets: &resolved_secrets,
                proxy: proxy_ep.as_ref(),
                mcp_socket: Some(tool_server.socket_path()),
                external_sandbox: engine.is_external_sandbox(),
                helper_binary: helper_bin.clone(),
                host_paths,
            })
            .map_err(|e| {
                LaunchFailure::Engine(ProtocolError::new(
                    ErrorCode::Internal,
                    Some("sandbox"),
                    e.to_string(),
                ))
            });
            let built = match built {
                Ok(mut c) => ca_bundle
                    .stage(&sess_dir, &mut c)
                    .await
                    .map(|()| c)
                    .map_err(|issue| LaunchFailure::Refused(issue.into())),
                Err(err) => Err(err),
            };
            let launch = built.and_then(|mut session_box| {
                super::budget::raise_session_limits(
                    &mut session_box.limits,
                    &inv.state,
                    &super::budget::frame_node(&inv.node),
                );
                let (run_env_eps, run_env_vars) = engine.active_run_env_bindings(&inv.run_id);
                super::confinement::apply_env_endpoints(
                    &mut session_box,
                    &run_env_eps,
                    &run_env_vars,
                );
                session_box.pinned_loopback = pinned_loopback;
                session_box.loopback_ipc = reached.localhost;
                if let Some(home) = &mut session_box.tools_home {
                    home.downloads = reached.reaches_hosts();
                }
                let conversation_dir = conversation_dir(
                    engine.data_dir(),
                    &inv.run_id,
                    &run_events,
                    &runner.provider_id,
                    resume_handle.as_deref().zip(cut.map(|cut| &cut.session)),
                    &session_id,
                );
                derive_launch(
                    &resolved,
                    LaunchSite {
                        confinement: session_box,
                        conversation_dir: &conversation_dir,
                        run_token: run_token.as_ref(),
                    },
                )
                .map_err(|issue| LaunchFailure::Refused(issue.into()))
            });
            let launch = match launch {
                Ok(launch) => launch,
                Err(failure) => {
                    if let Some(p) = proxy {
                        p.close().await;
                    }
                    #[cfg(unix)]
                    for b in loopback_bridges {
                        b.close().await;
                    }
                    drop(tool_server);
                    return match failure {
                        LaunchFailure::Refused(issue) => {
                            Ok(VisitOutcome::Failed(Failure::LaunchRefused {
                                issues: vec![issue],
                            }))
                        }
                        LaunchFailure::Engine(err) => Err(err),
                    };
                }
            };
            #[cfg(target_os = "linux")]
            if !engine.is_external_sandbox() {
                let decl_for_dirs = resolved.declaration.clone();
                let home_for_dirs = host_paths.home.clone();
                // best-effort: pre-create declared provider state directories before bwrap launch.
                let _ = tokio::task::spawn_blocking(move || {
                    super::confinement::ensure_provider_state_dirs(&home_for_dirs, &decl_for_dirs);
                })
                .await;
            }

            let driver = (engine.provider_factory())(runner.kind);
            let requested_effort = super::prompt::task_effort(
                runner,
                inv.current_task.as_ref(),
                inv.repairing_integration || inv.recovered_feedback.is_some() || handover.is_some(),
            );
            let when_flagged = if runner_idx + 1 < inv.runners.len() {
                WhenFlagged::HandsOver
            } else {
                WhenFlagged::CliChooses
            };
            let model = runner.model.clone().unwrap_or_else(|| UNSAID.to_owned());
            let model_name = engine.name_of_asked_model(&inv.launch_config, runner);
            let asked = asked_model(
                &runner.provider_id,
                runner.declaration.builtin,
                &model,
                model_name.as_deref(),
                requested_effort.clone(),
            );
            let offered = engine.offered_models(&inv.launch_config);
            let policy = Arc::new(SessionPolicy::new(
                Arc::clone(&policy),
                tool_server.gate(),
                asked.clone(),
                offered.of(&inv.launch_config.host, &runner.provider_id),
                engine.runtime_handle().active_policy,
                when_flagged,
            ));
            let mut system_rules = contract(&tool_ctx, &inv.declared_outputs);
            system_rules.push_str(&build_box_rules(
                resolved.backend,
                &launch.confinement,
                &reached,
                &unconditional_protected_patterns(&inv.launch_config.run),
                &OpenedSettings::by(&opened).closed_at_the_root(),
            ));
            let session_spec = SessionSpec {
                when_flagged,
                process_mark,
                step_id: Some(format!("{}@{}", inv.node, inv.visit)),
                provider: resolved.clone(),
                launch,
                model: runner.model.clone(),
                effort: requested_effort.clone(),
                system_prompt: Some(system_rules),
                tree: inv.tree.clone(),
                session_dir: sess_dir.clone(),
                mcp_socket: Some(tool_server.socket_path().to_path_buf()),
                yunta_binary: helper_bin,
                skills: inv.skills.clone(),
                reading_tools: Vec::new(),
                already_counted: resume_handle
                    .as_deref()
                    .map(|handle| already_counted(&run_events, &runner.provider_id, handle))
                    .unwrap_or_default(),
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
                    #[cfg(unix)]
                    for b in loopback_bridges {
                        b.close().await;
                    }
                    drop(tool_server);
                    if let Some(change) = checks.login_changed() {
                        return Ok(VisitOutcome::Failed(change.into_failure()));
                    }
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
                        runner.name.as_str(),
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
                    #[cfg(unix)]
                    for b in loopback_bridges {
                        b.close().await;
                    }
                    drop(tool_server);
                    if let Some(change) = checks.login_changed() {
                        return Ok(VisitOutcome::Failed(change.into_failure()));
                    }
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
                        runner.name.as_str(),
                        &format!("native resume failed: {err}"),
                        &[],
                        &[],
                        "",
                    ));
                    continue;
                }
                Err(err) => {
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
                    let end = checks.ended(session_redactor, proxy_stats);
                    if engine.is_shutting_down() {
                        record_login_change(engine, &inv, end.into_login_change());
                        return Ok(VisitOutcome::Parked);
                    }
                    let cause = match err {
                        yunta_providers::port::ProviderError::Sandbox(sandbox_err) => {
                            DomainSessionFailureCause::SandboxRefused {
                                detail: summarize_session_error(&sandbox_err.to_string()),
                            }
                        }
                        yunta_providers::port::ProviderError::Io(_) => {
                            DomainSessionFailureCause::ProcessSpawnFailed
                        }
                        yunta_providers::port::ProviderError::Protocol(ref msg)
                            if msg.contains("timed out") =>
                        {
                            DomainSessionFailureCause::StartupTimeout
                        }
                        other => DomainSessionFailureCause::RefusedFinal {
                            detail: format!(
                                "failed to open `{}` session: {}",
                                runner.name,
                                summarize_session_error(&other.to_string())
                            ),
                        },
                    };
                    let failed = VisitOutcome::Failed(Failure::Session { cause });
                    return Ok(end.settle(failed, true).await);
                }
            };

            let opened_handle = session
                .control
                .resume_handle()
                .or(resume_handle)
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty());
            let mut opening = vec![EventBody::SessionOpened {
                goes_on_from: goes_on_from.clone(),
                task: inv.current_task.as_ref().map(|t| t.id.clone()),
                review_role: review.as_ref().map(|r| r.role.clone()),
                session: session_id.clone(),
                node: inv.node.clone(),
                visit: inv.visit,
                provider: runner.provider_id.clone(),
                model,
                model_name,
                cli: runner.declaration.builtin,
                effort: requested_effort.clone(),
                runner_name: Some(runner.name.clone()),
                resume_handle: opened_handle,
                launch: session_launch,
            }];
            let mut model = SessionModel::asked(asked);
            let opened_with = session.control.opened_with();
            let goes_on =
                |report: &ModelReport| policy.authorize_model(report) == PermissionDecision::Allow;
            if let Some(report) = opened_with.filter(goes_on) {
                let said = policy.said_of(model.own(), report);
                model.hears(&said);
                opening.push(EventBody::SessionModelResolved {
                    session: session_id.clone(),
                    said,
                });
            }
            let observed_available_models = session.control.observed_available_models();
            let handshake_named_it = opening.len() > 1;
            let opening = opening.into_iter().map(|body| (Actor::engine(), body));
            let opening = opening.collect();
            // Install the inbox before subscribers can see the opening event.
            let steer_inbox = Arc::new(Mutex::new(saved_instructions));
            let voice = crate::voice::Voice::new(session_redactor.clone());
            engine.register_live_session(
                session_id.clone(),
                LiveSessionHandle {
                    run_id: inv.run_id.clone(),
                    control: Arc::clone(&session.control),
                    steer_inbox: Arc::clone(&steer_inbox),
                    voice: voice.clone(),
                },
            );

            if let Err(err) = engine.append_next_events(&inv.run_id, opening) {
                engine.unregister_live_session(&session_id);
                // best-effort: close newly opened provider session before unwinding.
                let _ = session.control.close().await;
                if let Some(p) = proxy {
                    p.close().await;
                }
                #[cfg(unix)]
                for b in loopback_bridges {
                    b.close().await;
                }
                drop(tool_server);
                record_login_change(engine, &inv, checks.login_changed());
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
                    if let Some(p) = proxy {
                        p.close().await;
                    }
                    #[cfg(unix)]
                    for b in loopback_bridges {
                        b.close().await;
                    }
                    drop(tool_server);
                    record_login_change(engine, &inv, checks.login_changed());
                    if engine.is_shutting_down()
                        || err.rule.as_deref() == Some("daemon_shutting_down")
                    {
                        return Ok(VisitOutcome::Parked);
                    }
                    return Err(err);
                }
            }

            goes_on_from = Some(session_id.clone());
            let (initial_prompt, prompt_parts) = if attempted_native_resume {
                let answered = cut.is_some_and(|cut| cut.answered);
                (build_resumed_turn_prompt(&inv, answered), BTreeMap::new())
            } else {
                // Build immutable-first KV-cache-ordered prompt (system rules are sent once via
                // `SessionSpec.system_prompt` above).
                build_compiled_visit_prompt(
                    &inv,
                    &runner.name,
                    draft.as_deref(),
                    &knowledge.markdown,
                    handover.as_ref(),
                    &let_in,
                )
            };

            // Keep one owner across provider handoff, integration and cleanup.
            // Moving this state by value expands every suspended close path.
            let mut open = Box::new(OpenTaskSession {
                inv: inv.clone(),
                live_check_ctx,
                session_id,
                runner_name: runner.name.clone(),
                provider_id: runner.provider_id.clone(),
                runs_the_default: runner.model.is_none()
                    && inv.loads == inv.state.config.default_loads,
                model,
                policy,
                writes_tree,
                voice,
                voice_due: None,
                redactor: session_redactor,
                session,
                payer: engine.payer_of(&inv.launch_config.host, &resolved),
                checks,
                proxy,
                #[cfg(unix)]
                loopback_bridges,
                tool_server,
                tool_state,
                steer_inbox,
                turn_ordinal: 0,
                prompt_parts,
                attempt: u32::from(inv.recovered_feedback.is_some()),
                steering_turns: 0,
                used: Used::default(),
                review_role: review.as_ref().map(|r| r.role.clone()),
                requested_effort,
                voice_seq: 0,
                last_response_text: String::new(),
                last_green_criteria: Vec::new(),
                last_red_criteria: Vec::new(),
                degraded_caps_logged,
            });

            open.observe_model(engine, handshake_named_it, &observed_available_models);

            let exit =
                match Box::pin(open.drive_turns(engine, initial_prompt, inv.max_attempts)).await {
                    Ok(res) => res,
                    Err(err) => {
                        // Always unregister the live session and close provider/proxy/tool resources
                        // before unwinding so neither shutdown nor store/judgment errors leak child
                        // processes or stale `live_sessions` entries.
                        let end = open.teardown_without_event(engine).await;
                        record_login_change(engine, &inv, end.into_login_change());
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
                let end = open.teardown_without_event(engine).await;
                record_login_change(engine, &inv, end.into_login_change());
                return Ok(VisitOutcome::Parked);
            }

            // If an operator stopped or closed the run while this session was live,
            // exit cleanly without triggering native-resume retry or fallback runners.
            if let Ok(latest) = engine.fold_run_state(&inv.run_id) {
                if latest.status.is_final() {
                    let end = open.teardown_without_event(engine).await;
                    record_login_change(engine, &inv, end.into_login_change());
                    return Ok(VisitOutcome::Parked);
                }
                if latest.status == yunta_domain::event::RunStatus::Stopped {
                    // best-effort: release proxy, tool server, and provider handle after external stop.
                    if let Ok(end) = open.close_with_reason(engine, "run_stopped").await {
                        record_login_change(engine, &inv, end.into_login_change());
                    }
                    return Ok(VisitOutcome::Parked);
                }
            }

            let (mut session_result, unexplained) = match exit {
                SessionExit::Visit(outcome) => (outcome, false),
                SessionExit::Unexplained(cause) => {
                    (VisitOutcome::Failed(Failure::Session { cause }), true)
                }
                SessionExit::Handover { cause, detail } => {
                    last_refusal = Some(cause.clone());
                    handover = Some(build_handover_digest(
                        engine,
                        &open.inv,
                        runner.name.as_str(),
                        &detail,
                        &open.last_green_criteria,
                        &open.last_red_criteria,
                        &open.last_response_text,
                    ));
                    let asked_the_person = open.asked_the_person();
                    if let Some(change) = open
                        .close_lost(engine, detail, Some(cause))
                        .await?
                        .into_login_change()
                    {
                        return Ok(VisitOutcome::Failed(change.into_failure()));
                    }
                    if asked_the_person {
                        // The visit after the answer goes on with the next one of the line.
                        return Ok(VisitOutcome::Parked);
                    }
                    break;
                }
            };

            // If native resume failed immediately on turn 1 before any progress (for example,
            // a CLI rejected `--resume <handle>`), degrade cleanly and retry as a fresh session
            // over the intact worktree with all resolved decision answers intact.
            if attempted_native_resume && unexplained && open.turn_ordinal == 1 && open.attempt == 0
            {
                let err_detail = match &session_result {
                    VisitOutcome::Failed(Failure::Session { cause }) => cause.message(false),
                    _ => "resume turn failed".to_string(),
                };
                handover = Some(build_handover_digest(
                    engine,
                    &open.inv,
                    runner.name.as_str(),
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
                let end = open
                    .close_lost(engine, format!("native_resume_failed: {err_detail}"), None)
                    .await?;
                if let Some(change) = end.into_login_change() {
                    return Ok(VisitOutcome::Failed(change.into_failure()));
                }
                continue;
            }

            // A session integration keeps open hands back a live process, so its turn is checked
            // now; any other outcome ends the process below and is checked there.
            if open.inv.keep_open_for_integration
                && matches!(session_result, VisitOutcome::Finished { .. })
            {
                session_result = open.checked_turn(session_result, false).await;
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
                    let end = open.close_with_reason(engine, "candidate_changed").await?;
                    let failed = VisitOutcome::Failed(Failure::Infra {
                        cause: InfraCause::CheckoutMismatch {
                            detail: "Review candidate or evidence changed".into(),
                        },
                        retries: 0,
                    });
                    return Ok(end.settle(failed, false).await);
                }
                if review.verify_model && !open.model.is_named() {
                    let end = open
                        .close_with_reason(engine, "identity_unconfirmed")
                        .await?;
                    let failed = VisitOutcome::Failed(Failure::Independence {
                        reason: format!(
                            "Yunta cannot tell which model {} ran on, and this step asks for \
                             different models.",
                            review.role
                        ),
                    });
                    return Ok(end.settle(failed, false).await);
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
            let (committed, end) = open
                .close_with_evidence(engine, close_reason, evidence)
                .await?;
            let decided = if committed {
                session_result
            } else {
                VisitOutcome::Parked
            };
            return Ok(end.settle(decided, unexplained).await);
        }
    }

    // The account of every runner in the chain refused the session: the visit fails with the
    // last refusal over an intact worktree, and its decision asks the person.
    Ok(VisitOutcome::Failed(match last_refusal {
        Some(cause) => Failure::Session { cause },
        None => Failure::Infra {
            cause: InfraCause::RunnerMissing,
            retries: 0,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::document::{FindingLocation, FindingSeverity};
    use yunta_domain::event::{ActorKind, TurnAllocation};
    use yunta_domain::id::{FindingId, Seq, Timestamp};

    /// A native resume finds the session that first recorded its handle for the same provider,
    /// whether that session was opened with the handle or learned it before it closed; a handle
    /// another provider recorded is not that conversation.
    #[test]
    fn a_resume_finds_the_session_that_first_recorded_its_handle_on_its_provider() {
        let codex = yunta_domain::id::ProviderId::parse("codex").unwrap();
        let claude = yunta_domain::id::ProviderId::parse("claude").unwrap();
        let first = SessionId::from_parts(1, 1);
        let second = SessionId::from_parts(1, 2);
        let resumed = SessionId::from_parts(1, 3);
        let other = SessionId::from_parts(1, 4);
        let event = |seq, body| Event {
            run: RunId::example(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(1),
            actor: Actor::engine(),
            body,
        };
        let opened = |seq,
                      session: &SessionId,
                      provider: &yunta_domain::id::ProviderId,
                      handle: Option<&str>| {
            event(
                seq,
                EventBody::SessionOpened {
                    goes_on_from: None,
                    session: session.clone(),
                    task: None,
                    node: NodePath::example(),
                    visit: 1,
                    provider: provider.clone(),
                    model: "auto".into(),
                    resume_handle: handle.map(str::to_string),
                    model_name: None,
                    cli: None,
                    effort: None,
                    review_role: None,
                    runner_name: None,
                    launch: yunta_domain::launch::SessionLaunch::example(),
                },
            )
        };
        let closed = |seq, session: &SessionId, handle: &str| {
            event(
                seq,
                EventBody::SessionClosed {
                    session: session.clone(),
                    reason: "parked".into(),
                    hosts_used: Vec::new(),
                    resume_handle: Some(handle.into()),
                },
            )
        };
        let events = vec![
            opened(1, &other, &claude, Some("late")),
            opened(2, &first, &codex, Some("thread-a")),
            opened(3, &second, &codex, None),
            closed(4, &second, "late"),
            opened(5, &resumed, &codex, Some("thread-a")),
        ];

        let held = |provider, handle| -> Vec<_> {
            sessions_of_conversation(&events, provider, handle).collect()
        };
        assert_eq!(held(&codex, "thread-a"), [&first, &resumed]);
        assert_eq!(held(&codex, "late"), [&second]);
        assert_eq!(held(&claude, "late"), [&other]);
        assert!(held(&codex, "unknown").is_empty());
        let data_dir = std::path::Path::new("/data");
        let fresh = SessionId::from_parts(1, 9);
        assert_eq!(
            conversation_dir(
                data_dir,
                &RunId::example(),
                &events,
                &codex,
                Some(("thread-a", &resumed)),
                &fresh,
            ),
            conversation_dir(data_dir, &RunId::example(), &events, &codex, None, &first),
        );
        assert_ne!(
            conversation_dir(data_dir, &RunId::example(), &events, &codex, None, &fresh),
            conversation_dir(data_dir, &RunId::example(), &events, &codex, None, &first),
        );
    }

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
                        reserved: SpendLimit::NONE,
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
                    idempotency_key: None,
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
                spent: Default::default(),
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
                goes_on_from: None,
                session: session.clone(),
                node: node.clone(),
                task: None,
                visit: 1,
                provider: yunta_domain::id::ProviderId::example(),
                model: "test".into(),
                resume_handle: None,
                model_name: None,
                cli: None,
                effort: None,
                review_role: Some(owner.clone()),
                runner_name: Some(owner.clone()),
                launch: yunta_domain::launch::SessionLaunch::example(),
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
                    idempotency_key: None,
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
                spent: Default::default(),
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

    /// The proxy's typed denials against the provider's or gateway's hosts are the only thing
    /// written into a failed session's cause; a third party's denial promotes nothing, and a
    /// remote reader never sees a private endpoint.
    #[test]
    fn a_failed_session_cause_names_what_the_proxy_recorded_against_the_provider() {
        use yunta_sandbox::proxy::{ProxyDenial, ProxyDenialReason, ProxyStats};

        let provider_hosts = BTreeSet::from(["api.openai.com".into(), "gw.corp.internal".into()]);
        let redactor = yunta_sandbox::env::SecretRedactor::new(["sk-top-secret".into()]);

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
            false,
            false,
        );
        assert_eq!(died, DomainSessionFailureCause::Died);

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
            false,
            false,
        );
        match silent {
            DomainSessionFailureCause::RefusedFinal { detail } => {
                assert!(
                    detail.starts_with("the provider stopped responding. "),
                    "{detail}"
                );
                assert!(detail.contains("api.openai.com:443 (upstream_connect_failed)"));
                assert!(detail.contains("network.upstream_proxy"));
            }
            other => panic!("expected RefusedFinal promotion, got {other:?}"),
        }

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

        let wildcard_hosts = BTreeSet::from(["*.openai.com".to_string()]);
        let mut wildcard_died = DomainSessionFailureCause::Died;
        enrich_session_failure_cause(
            &mut wildcard_died,
            &redactor,
            Some(&provider_down),
            &wildcard_hosts,
            false,
            false,
        );
        assert!(matches!(
            wildcard_died,
            DomainSessionFailureCause::RefusedFinal { .. }
        ));

        let mut exited = DomainSessionFailureCause::ProcessExited { exit_code: Some(1) };
        enrich_session_failure_cause(
            &mut exited,
            &redactor,
            Some(&provider_down),
            &provider_hosts,
            false,
            false,
        );
        match exited {
            DomainSessionFailureCause::RefusedFinal { detail } => {
                assert!(
                    detail.starts_with("the provider process exited unexpectedly (code 1). "),
                    "{detail}"
                );
                assert!(detail.contains("api.openai.com:443 (upstream_connect_failed)"));
                assert!(detail.contains("network.upstream_proxy"));
            }
            other => panic!("expected RefusedFinal attribution for ProcessExited, got {other:?}"),
        }
    }

    /// No fragment of a CLI's text decides a cause: an error that mentions a certificate, a
    /// permission or an `EPERM` keeps its text as it is, with no hint appended, and its secrets
    /// redacted.
    #[test]
    fn a_cli_text_that_mentions_a_certificate_or_a_permission_attributes_nothing() {
        let provider_hosts = BTreeSet::from(["api.openai.com".to_string()]);
        let redactor = yunta_sandbox::env::SecretRedactor::new(["sk-top-secret".into()]);
        for text in [
            "x509: certificate signed by unknown issuer",
            "unable to get local issuer certificate (self signed certificate in chain)",
            "certificate verify failed: SELF_SIGNED_CERT_IN_CHAIN",
            "failed reading config: Operation not permitted (os error 1)",
            "open auth.json: Permission denied (os error 13)",
            "spawn failed: EPERM; retry with EACCES",
        ] {
            let mut cause = DomainSessionFailureCause::RefusedFinal {
                detail: format!("{text} sk-top-secret"),
            };
            enrich_session_failure_cause(
                &mut cause,
                &redactor,
                None,
                &provider_hosts,
                false,
                false,
            );
            let DomainSessionFailureCause::RefusedFinal { detail } = cause else {
                panic!("the cause changed kind for {text:?}");
            };
            assert!(detail.starts_with(text), "{detail}");
            assert!(!detail.contains("sk-top-secret"), "{detail}");
            assert!(!detail.contains("network.ca_bundle"), "{detail}");
            assert!(!detail.contains("yunta doctor"), "{detail}");
        }
    }
}
