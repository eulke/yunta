//! Live closing judgment, synchronous criterion evaluation (`red-at-base`,
//! `spec-red`, `finding-fails-now`), live `check` execution, and findings projection.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use yunta_contract::tools::SessionNodeKind;
use yunta_domain::check::CheckedWorkflow;
use yunta_domain::config::Config;
use yunta_domain::document::{
    FindingSeverity, SpecDocument, TaskCriterion, TaskItem, TasksDocument,
};
use yunta_domain::event::{
    Actor, CapKind, CriterionJudgment, CriterionPhase, CriterionVerdict, EventBody, Failure,
    NoteKey,
};
use yunta_domain::expr::{eval_expr, expr_calls_open, ExprValue};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{CommandName, NodePath, RunId, SessionId, StepId, StepKind};
use yunta_domain::scheduler::value_env_for_node;
use yunta_domain::workflow::{NodeCriterion, PermissionsMode};
use yunta_exec::command::{run_confined_command, ExecError};
use yunta_exec::judge::{
    judge_phase, CheckSpec, CheckStatus, JudgeOptions, JudgmentPhase, JudgmentReport,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_store::traits::BlobStore;

use crate::engine::Engine;
use crate::exec_loop::confinement::{
    build_command_confinement, exemptible_protected_patterns,
    hard_unconditional_protected_patterns, prepare_command_spec_runtime, CommandConfinementInput,
};
use crate::exec_loop::judge::evaluate_gone_criterion;
use crate::exec_loop::prompt::collect_note_answers_from_log;
use crate::exec_loop::session::SessionInvocation;
use crate::exec_loop::{
    collect_accepted_contested_criteria, effective_inline_limit, is_non_contestable_criterion,
    next_temp_nonce, short_run_id, EngineRuntimeHandle, MAX_STORED_OUTPUT_BYTES,
};
use crate::notes::unanswered_notes_for_session;
use crate::tools::session_handler::{CommandEvalOutcome, CommandEvalTarget, SessionToolState};
use crate::tools::validate::{
    detect_added_silencers, is_hard_protected_path, path_in_scope_list, path_matches_pattern_list,
};

/// Inconclusive checks require an infrastructure decision, never code repair.
pub(super) fn inconclusive_check(v: &yunta_exec::judge::CheckVerdict) -> Option<Failure> {
    (v.status == CheckStatus::NoResult).then(|| Failure::Infra {
        detail: format!(
            "{}: {}",
            v.id,
            v.cause.as_deref().unwrap_or(&v.distilled_output)
        ),
        retries: v.infra_retries,
    })
}

pub(crate) enum ClosingVerdict {
    Passed {
        /// `true` when the worktree had changes (or check commands ran) so `engine_commit` should run.
        needs_commit: bool,
    },
    Retryable {
        feedback: String,
        failure: Failure,
    },
    Terminal(Failure),
}

/// Runs a judgment phase over `specs`, isolating any check backed by a named `commands.<name>`
/// that declares `network` or `secrets` into its own confinement and egress proxy while keeping
/// the single-batch fast path when no check requires extra network or secret bindings.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn judge_specs_with_command_specs(
    engine: &Engine,
    phase: JudgmentPhase,
    specs: &[CheckSpec],
    tree: &Path,
    sess_dir: &Path,
    session_mark: &str,
    step_id: Option<&str>,
    config: &Config,
    env_bindings: Option<&(
        Vec<yunta_sandbox::confinement::EnvEndpoint>,
        BTreeMap<String, String>,
    )>,
    timeout: Duration,
    clone_ms: u64,
) -> Result<JudgmentReport, ProtocolError> {
    let active_policy = engine.active_policy();
    let live_upstream_proxy = engine.load_config().upstream_proxy;
    let base_secrets = engine.collect_redaction_secrets();
    let res = judge_specs_core(
        phase,
        specs,
        tree,
        engine.project_root(),
        engine.data_dir(),
        sess_dir,
        session_mark,
        step_id,
        config,
        live_upstream_proxy,
        engine.is_external_sandbox(),
        active_policy.as_ref(),
        base_secrets,
        env_bindings,
        timeout,
        clone_ms,
    )
    .await
    .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("judge"), e))?;
    Ok(res)
}

#[allow(clippy::too_many_arguments)]
async fn judge_specs_core(
    phase: JudgmentPhase,
    specs: &[CheckSpec],
    tree: &Path,
    project_root: &Path,
    data_dir: &Path,
    sess_dir: &Path,
    session_mark: &str,
    step_id: Option<&str>,
    config: &Config,
    live_upstream_proxy: Option<String>,
    external_sandbox: bool,
    active_policy: Option<&yunta_domain::policy::OrgPolicy>,
    existing_redaction_secrets: Vec<String>,
    env_bindings: Option<&(
        Vec<yunta_sandbox::confinement::EnvEndpoint>,
        BTreeMap<String, String>,
    )>,
    timeout: Duration,
    clone_ms: u64,
) -> Result<JudgmentReport, String> {
    let any_privileged = specs.iter().any(|s| {
        s.command_name
            .as_deref()
            .and_then(|n| CommandName::parse(n).ok())
            .and_then(|cn| config.commands.get(&cn))
            .is_some_and(|c| !c.network.is_empty() || !c.secrets.is_empty())
    });
    let redaction_patterns = active_policy.map_or(&[][..], |p| p.redaction_patterns.as_slice());
    let helper = crate::exec_loop::confinement::resolve_helper_binary();

    if !any_privileged {
        let mut conf = build_command_confinement(&CommandConfinementInput {
            tree,
            project_root,
            data_dir,
            session_dir: sess_dir,
            session_mark,
            step_id,
            writable_tree: true,
            config,
            secrets: &BTreeMap::new(),
            proxy: None,
            external_sandbox,
            helper_binary: helper,
        })
        .map_err(|e| e.to_string())?;
        if let Some((eps, vars)) = env_bindings {
            super::confinement::apply_env_endpoints(&mut conf, eps, vars);
        }
        let redactor = yunta_sandbox::env::SecretRedactor::with_patterns(
            existing_redaction_secrets,
            redaction_patterns,
        );
        return judge_phase(
            phase,
            specs,
            &conf,
            &JudgeOptions {
                session_mark,
                timeout,
                inline_limit: effective_inline_limit(config),
                redactor: &redactor,
                clone_ms,
            },
        )
        .await
        .map_err(|e| e.to_string());
    }

    let live_upstream_proxy = &live_upstream_proxy;
    let existing_redaction_secrets = &existing_redaction_secrets;
    let helper = &helper;
    yunta_exec::judge::judge_phase_with(phase, specs, clone_ms, |idx, spec| async move {
        let cmd_spec = spec
            .command_name
            .as_deref()
            .and_then(|n| CommandName::parse(n).ok())
            .and_then(|cn| config.commands.get(&cn));
        let spec_dir = sess_dir.join(format!("s{idx}"));
        let spec_mark = format!("{session_mark}-{idx}");
        let runtime = prepare_command_spec_runtime(
            &spec_dir,
            spec_mark.clone(),
            cmd_spec,
            config,
            live_upstream_proxy.clone(),
            external_sandbox,
            active_policy,
            existing_redaction_secrets.clone(),
        )
        .await?;
        let mut conf = build_command_confinement(&CommandConfinementInput {
            tree,
            project_root,
            data_dir,
            session_dir: &spec_dir,
            session_mark: &spec_mark,
            step_id,
            writable_tree: true,
            config,
            secrets: &runtime.secrets,
            proxy: runtime.proxy.as_ref().map(|p| p.endpoint()),
            external_sandbox,
            helper_binary: helper.clone(),
        })
        .map_err(|e| e.to_string())?;
        if let Some((eps, vars)) = env_bindings {
            super::confinement::apply_env_endpoints(&mut conf, eps, vars);
        }
        let result = yunta_exec::judge::judge_check(
            idx,
            spec,
            &conf,
            &JudgeOptions {
                session_mark: &spec_mark,
                timeout,
                inline_limit: effective_inline_limit(config),
                redactor: &runtime.redactor,
                clone_ms,
            },
        )
        .await;
        drop(runtime.proxy);
        result.map_err(|e| e.to_string())
    })
    .await
}

fn dir_size_bytes_bounded(root: &Path, limit: u64) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.file_name().and_then(|n| n.to_str()) == Some(".git") {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
                if total > limit {
                    return total;
                }
            }
        }
    }
    total
}

/// Computes the effective write scope for closing judgment and live `check`, preserving
/// prior `ScopeDecided` grants and mid-session `request_scope` grants while clamping every
/// pattern under Adoption Level 0 (`repro_only`) to `workspace.test_paths`.
pub(crate) fn effective_session_scope(
    plan_self: bool,
    scope_patterns: &[String],
    granted_scope: &[String],
    accepted_plan_self: Option<&TasksDocument>,
    extra_scope: &[String],
    level0_test_paths: Option<&[String]>,
) -> Vec<String> {
    let mut effective_scope = if plan_self {
        if let Some(plan) = accepted_plan_self {
            plan.tasks.iter().flat_map(|t| t.scope.clone()).collect()
        } else {
            scope_patterns.to_vec()
        }
    } else {
        scope_patterns.to_vec()
    };
    effective_scope.extend(granted_scope.iter().cloned());
    effective_scope.extend(extra_scope.iter().cloned());
    if let Some(test_paths) = level0_test_paths {
        effective_scope
            .retain(|pat| crate::tools::validate::scope_pattern_contained_in(pat, test_paths));
    }
    effective_scope
}

pub(crate) async fn evaluate_closing_judgment(
    engine: &Engine,
    inv: &SessionInvocation,
    session_id: &SessionId,
    attempt: u32,
    tool_state: &Arc<Mutex<SessionToolState>>,
    last_green: &mut Vec<String>,
    last_red: &mut Vec<String>,
) -> Result<ClosingVerdict, ProtocolError> {
    // 1. Check carried person notes (`RuleId::NotesOwed`).
    if !inv.carried_notes.is_empty() {
        let carried_keys: Vec<NoteKey> = inv.carried_notes.iter().map(|n| n.key.clone()).collect();
        let answers = collect_note_answers_from_log(engine, &inv.run_id);
        let unanswered = unanswered_notes_for_session(&carried_keys, &answers, session_id);
        if !unanswered.is_empty() {
            let list = inv
                .carried_notes
                .iter()
                .filter(|n| unanswered.contains(&n.key))
                .map(|n| format!("- Note #{} on `{}`: {}", n.index, n.part, n.text))
                .collect::<Vec<_>>()
                .join("\n");
            return Ok(ClosingVerdict::Retryable {
                feedback: format!(
                    "Closing judgment refused (`notes-owed`): answer every carried person note via `answer_note` before ending your turn:\n{list}"
                ),
                failure: Failure::Notes { unanswered },
            });
        }
    }

    // 2. Check all declared outputs were submitted.
    let accepted_outputs = tool_state
        .lock()
        .map(|g| g.accepted_outputs.clone())
        .unwrap_or_default();
    let mut missing_outputs = Vec::new();
    for out_name in inv.declared_outputs.keys() {
        if !accepted_outputs.contains_key(out_name) {
            missing_outputs.push(out_name.clone());
        }
    }
    if let Some(first_missing) = missing_outputs.first() {
        let names = missing_outputs
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(ClosingVerdict::Retryable {
            feedback: format!(
                "Closing judgment refused (`shape`): you did not call `submit` for declared outputs: {names}. Submit each output now."
            ),
            failure: Failure::Document {
                output: first_missing.clone(),
                problems: vec![format!("declared output `{first_missing}` was not submitted")],
            },
        });
    }

    // 3. For writer nodes: audit worktree changes against scope, protected paths, and silencers.
    let writes_tree =
        inv.permissions == PermissionsMode::Edit || inv.node_kind == SessionNodeKind::Tasks;
    let mut tree_had_changes = false;
    if writes_tree {
        let (extra_scope, accepted_plan_self) = tool_state
            .lock()
            .map(|g| (g.granted_extra_scope.clone(), g.accepted_tasks.clone()))
            .unwrap_or_default();
        let level0_test_paths = (inv.state.effective_level == Some(0))
            .then_some(inv.state.config.workspace.test_paths.as_slice());
        let effective_scope = effective_session_scope(
            inv.plan_self,
            &inv.scope_patterns,
            &inv.granted_scope,
            accepted_plan_self.as_ref(),
            &extra_scope,
            level0_test_paths,
        );

        if let Some(audited) = audit_tree_against_policy(
            engine.workspace(),
            &inv.tree,
            &inv.base_commit,
            &inv.state.config,
            &effective_scope,
            level0_test_paths,
            inv.current_task.as_ref(),
            inv.accepted_spec.as_ref(),
            &inv.spec_protected_files,
            &inv.approved_judge_paths,
        )
        .await
        {
            let AuditedTree {
                changed,
                out_of_scope,
                touched_protected,
                silencers,
            } = audited;
            tree_had_changes = !changed.is_empty();

            engine.append_next_event(
                &inv.run_id,
                Actor::engine(),
                EventBody::TreeAudited {
                    node: inv.node.clone(),
                    changed_paths: changed,
                    out_of_scope: out_of_scope.clone(),
                    silencers: silencers.clone(),
                },
            )?;

            if !touched_protected.is_empty() {
                return Ok(ClosingVerdict::Retryable {
                    feedback: format!(
                        "Closing judgment refused (`protected-paths`): revert modifications to protected paths: {}",
                        touched_protected.join(", ")
                    ),
                    failure: Failure::Protected {
                        paths: touched_protected
                            .into_iter()
                            .map(|p| (p, "protected path".to_string()))
                            .collect(),
                    },
                });
            }
            if !out_of_scope.is_empty() {
                return Ok(ClosingVerdict::Retryable {
                    feedback: format!(
                        "Closing judgment refused (`scope-allowed`): edits outside scope: {}. Revert them or call `request_scope`.",
                        out_of_scope.join(", ")
                    ),
                    failure: Failure::Scope {
                        paths: out_of_scope,
                    },
                });
            }
            if !silencers.is_empty() {
                return Ok(ClosingVerdict::Retryable {
                    feedback: format!(
                        "Closing judgment refused (`silencers-forbidden`): remove disallowed silencers: {}",
                        silencers.join("; ")
                    ),
                    failure: Failure::Silenced { lines: silencers },
                });
            }
        }
    }

    // 4. Evaluate command criteria (task criteria, plan: self submitted tasks, node criteria,
    //    previously closed tasks as guards, and project guards), respecting accepted contested
    //    deviations (`ContestResolved { accepted_criterion: Some(..) }`).
    let run_events = engine.events_for_run(&inv.run_id).unwrap_or_default();
    let accepted_contested = collect_accepted_contested_criteria(&run_events);
    let contest_scope = inv.node.parent();
    let mut specs = Vec::new();
    let mut gone_checks = Vec::new();
    let mut guard_gone_checks = Vec::new();
    let mut proof_checks: Vec<(CheckSpec, Vec<String>)> = Vec::new();
    if let Some(task) = &inv.current_task {
        specs.extend(task_check_specs(
            task,
            &inv.state.config,
            inv.accepted_spec.as_ref(),
        ));
        gone_checks.extend(task_gone_specs(task));
        proof_checks.extend(task_proof_specs(
            task,
            &inv.state.config,
            inv.accepted_spec.as_ref(),
        ));
    } else if inv.plan_self {
        if let Some(plan) = tool_state
            .lock()
            .ok()
            .and_then(|g| g.accepted_tasks.clone())
        {
            for t in &plan.tasks {
                specs.extend(task_check_specs(
                    t,
                    &inv.state.config,
                    inv.accepted_spec.as_ref(),
                ));
                gone_checks.extend(task_gone_specs(t));
                proof_checks.extend(task_proof_specs(
                    t,
                    &inv.state.config,
                    inv.accepted_spec.as_ref(),
                ));
            }
        }
    }
    for (idx, nc) in inv.node_criteria.iter().enumerate() {
        match nc {
            NodeCriterion::Cmd { cmd, proves, .. } => specs.push(CheckSpec {
                id: format!("{}:c{}", inv.node, idx + 1),
                proves: proves.clone(),
                command: cmd.clone(),
                is_guard: false,
                is_compile_fast_fail: false,
                has_proof_files: false,
                ..CheckSpec::default()
            }),
            NodeCriterion::Run { run, proves, .. } => {
                if let Some(def) = inv.state.config.commands.get(run) {
                    specs.push(CheckSpec {
                        id: format!("{}:c{}", inv.node, idx + 1),
                        proves: proves.clone(),
                        command: def.cmd.clone(),
                        is_guard: false,
                        is_compile_fast_fail: false,
                        has_proof_files: false,
                        report_junit: def.report
                            == yunta_domain::config::CommandReportFormat::JunitXml,
                        flake_sensitive: def.flake_sensitive,
                        repeatable: def.repeatable,
                        environment: def.environment.as_ref().map(|e| e.as_str().to_string()),
                        command_name: Some(run.as_str().to_string()),
                    });
                }
            }
            NodeCriterion::Expect { .. } => {}
        }
    }
    let (
        submitted_plan_digest,
        submitted_plan_origin,
        submitted_spec_digest,
        submitted_spec_origin,
    ) = tool_state
        .lock()
        .map(|g| {
            (
                g.accepted_tasks_digest.clone(),
                g.accepted_tasks_origin,
                g.accepted_spec_digest.clone(),
                g.accepted_spec_origin,
            )
        })
        .unwrap_or_default();
    let latest_submitted_origin =
        |dk: yunta_domain::document::DocumentKind, d: &yunta_domain::id::Digest| -> Option<u64> {
            run_events.iter().rev().find_map(|ev| match &ev.body {
                EventBody::DocumentAccepted {
                    node,
                    doc_kind,
                    digest,
                    origin_seq,
                    ..
                } if node == &inv.node && *doc_kind == dk && digest == d => {
                    Some(origin_seq.unwrap_or(ev.seq.get()))
                }
                _ => None,
            })
        };
    let (bound_plan_digest, bound_plan_origin) = match submitted_plan_digest {
        Some(d) => {
            let orig = submitted_plan_origin.or_else(|| {
                latest_submitted_origin(yunta_domain::document::DocumentKind::Tasks, &d)
            });
            (Some(d), orig)
        }
        None => (inv.accepted_plan_digest.clone(), inv.accepted_plan_origin),
    };
    let (bound_spec_digest, bound_spec_origin) = match submitted_spec_digest {
        Some(d) => {
            let orig = submitted_spec_origin.or_else(|| {
                latest_submitted_origin(yunta_domain::document::DocumentKind::Spec, &d)
            });
            (Some(d), orig)
        }
        None => (inv.accepted_spec_digest.clone(), inv.accepted_spec_origin),
    };

    if writes_tree {
        for guard in &inv.closed_task_guards {
            for mut spec in task_check_specs(&guard.task, &inv.state.config, guard.spec.as_ref()) {
                if !is_non_contestable_criterion(&spec.id, spec.is_guard)
                    && accepted_contested.is_accepted_for_plan(
                        guard.plan_digest.as_ref(),
                        guard.plan_origin,
                        guard.spec_digest.as_ref(),
                        guard.spec_origin,
                        guard.scope.as_ref(),
                        &spec.id,
                    )
                {
                    continue;
                }
                spec.is_guard = true;
                specs.push(spec);
            }
            for g in task_gone_specs(&guard.task) {
                if !accepted_contested.is_accepted_for_plan(
                    guard.plan_digest.as_ref(),
                    guard.plan_origin,
                    None,
                    None,
                    guard.scope.as_ref(),
                    &g.0,
                ) {
                    guard_gone_checks.push(g);
                }
            }
        }
        for g in &inv.state.config.guards {
            if let Some(def) = inv.state.config.commands.get(g) {
                specs.push(CheckSpec {
                    id: format!("guard:{g}"),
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
    }

    // 4a. Run `proof` phase (`JudgmentPhase::Proof`) for task criteria before closing:
    //     non-guard criteria with `proof` files must give `red` on `base` + only those proof files,
    //     while `proof: []` and `gone` criteria record `Skipped` explicitly.
    if !proof_checks.is_empty() || !gone_checks.is_empty() {
        let proof_step = StepId::derive(
            &inv.node,
            inv.visit,
            inv.current_task.as_ref().map(|t| &t.id),
            StepKind::Judge,
            attempt.saturating_mul(2).saturating_sub(1),
        );
        engine.append_next_event(
            &inv.run_id,
            Actor::engine(),
            EventBody::JudgmentStarted {
                step: proof_step.clone(),
                node: inv.node.clone(),
                task: inv.current_task.as_ref().map(|t| t.id.clone()),
                phase: CriterionPhase::Proof,
            },
        )?;

        let mut inconclusive = None;
        let mut proof_results = Vec::new();
        let mut proof_failures = Vec::new();
        let mut proof_feedback = Vec::new();
        let short_run = short_run_id(&inv.run_id);
        let has_git = inv.tree.join(".git").exists() && !inv.base_commit.is_empty();

        for (spec, proof_files) in proof_checks {
            if inconclusive.is_some() {
                break;
            }
            if !is_non_contestable_criterion(&spec.id, spec.is_guard)
                && accepted_contested.is_accepted_for_plan(
                    bound_plan_digest.as_ref(),
                    bound_plan_origin,
                    bound_spec_digest.as_ref(),
                    bound_spec_origin,
                    contest_scope.as_ref(),
                    &spec.id,
                )
            {
                proof_results.push(CriterionJudgment {
                    name: spec.id,
                    verdict: CriterionVerdict::Skipped {
                        reason: "accepted contested deviation".to_string(),
                    },
                    output: None,
                    duration_ms: 0,
                    reused: false,
                    phase: CriterionPhase::Proof,
                    red_on_base: false,
                });
                continue;
            }
            if proof_files.is_empty() {
                proof_results.push(CriterionJudgment {
                    name: spec.id,
                    verdict: CriterionVerdict::Skipped {
                        reason: "proof: [] (self-contained criterion)".to_string(),
                    },
                    output: None,
                    duration_ms: 0,
                    reused: false,
                    phase: CriterionPhase::Proof,
                    red_on_base: true,
                });
                continue;
            }
            if !has_git {
                proof_results.push(CriterionJudgment {
                    name: spec.id,
                    verdict: CriterionVerdict::Skipped {
                        reason: "proof phase requires a git repository".to_string(),
                    },
                    output: None,
                    duration_ms: 0,
                    reused: false,
                    phase: CriterionPhase::Proof,
                    red_on_base: true,
                });
                continue;
            }

            let nonce = next_temp_nonce();
            let jt = engine
                .workspace()
                .prepare_proof_tree(
                    &format!("proof-{short_run}-{nonce}"),
                    &inv.base_commit,
                    None,
                    Some(&inv.tree),
                    &proof_files,
                    &[],
                    &inv.state.config.workspace.warm,
                )
                .map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("workspace"), e.to_string())
                })?;

            let sess_dir = engine
                .data_dir()
                .join("r")
                .join(short_run)
                .join(format!("proof-judge-{}-{nonce}", inv.visit));
            let env_bindings = engine.active_run_env_bindings(&inv.run_id);
            let judge_res = judge_specs_with_command_specs(
                engine,
                JudgmentPhase::Proof,
                std::slice::from_ref(&spec),
                &jt.path,
                &sess_dir,
                &format!("pf-{short_run}-{nonce}"),
                Some(proof_step.as_str()),
                &inv.state.config,
                Some(&env_bindings),
                inv.state.config.limits.judgment_timeout(),
                u64::try_from(jt.clone_duration.as_millis()).unwrap_or(0),
            )
            .await;

            // best-effort: always remove temporary proof judgment tree.
            let _ = engine.workspace().remove_tree(&jt.path);
            let report = judge_res?;

            for v in report.verdicts {
                let out_digest = if v.full_output.is_empty() {
                    None
                } else {
                    engine
                        .blobs()
                        .put(v.full_output.as_bytes(), MAX_STORED_OUTPUT_BYTES)
                        .ok()
                };
                match v.status {
                    CheckStatus::Red => {
                        proof_results.push(CriterionJudgment {
                            name: v.id,
                            verdict: CriterionVerdict::Red {
                                exit_code: v.exit_code.unwrap_or(1),
                            },
                            output: out_digest,
                            duration_ms: v.duration_ms,
                            reused: false,
                            phase: CriterionPhase::Proof,
                            red_on_base: true,
                        });
                    }
                    CheckStatus::Green => {
                        proof_failures.push(v.id.clone());
                        proof_feedback.push(format!(
                            "- PROOF FAILED `{}` ({}): criterion passed on base with only its proof files applied (proof files alone must fail on base)",
                            v.id, v.proves
                        ));
                        proof_results.push(CriterionJudgment {
                            name: v.id,
                            verdict: CriterionVerdict::Green,
                            output: out_digest,
                            duration_ms: v.duration_ms,
                            reused: false,
                            phase: CriterionPhase::Proof,
                            red_on_base: false,
                        });
                    }
                    CheckStatus::NoResult => {
                        inconclusive = inconclusive.or_else(|| inconclusive_check(&v));
                        let cause = v.cause.unwrap_or(v.distilled_output);
                        proof_results.push(CriterionJudgment {
                            name: v.id,
                            verdict: CriterionVerdict::NoResult { cause },
                            output: out_digest,
                            duration_ms: v.duration_ms,
                            reused: false,
                            phase: CriterionPhase::Proof,
                            red_on_base: false,
                        });
                    }
                    CheckStatus::Skipped => {
                        proof_results.push(CriterionJudgment {
                            name: v.id,
                            verdict: CriterionVerdict::Skipped {
                                reason: v.distilled_output,
                            },
                            output: out_digest,
                            duration_ms: v.duration_ms,
                            reused: false,
                            phase: CriterionPhase::Proof,
                            red_on_base: true,
                        });
                    }
                }
            }
        }

        for (id, _, _, _) in &gone_checks {
            proof_results.push(CriterionJudgment {
                name: id.clone(),
                verdict: CriterionVerdict::Skipped {
                    reason: "gone criterion".to_string(),
                },
                output: None,
                duration_ms: 0,
                reused: false,
                phase: CriterionPhase::Proof,
                red_on_base: true,
            });
        }

        engine.append_next_event(
            &inv.run_id,
            Actor::engine(),
            EventBody::CriteriaJudged {
                step: proof_step,
                node: inv.node.clone(),
                task: inv.current_task.as_ref().map(|t| t.id.clone()),
                results: proof_results,
            },
        )?;

        if let Some(failure) = inconclusive {
            return Ok(ClosingVerdict::Terminal(failure));
        }
        if !proof_failures.is_empty() {
            return Ok(ClosingVerdict::Retryable {
                feedback: format!(
                    "Closing judgment refused (`proof`): proof files alone must fail on the base commit:\n{}",
                    proof_feedback.join("\n")
                ),
                failure: Failure::Criteria {
                    red: proof_failures,
                },
            });
        }
    }

    last_green.clear();
    last_red.clear();
    let had_specs = !specs.is_empty();
    if had_specs || !gone_checks.is_empty() || !guard_gone_checks.is_empty() {
        let step = StepId::derive(
            &inv.node,
            inv.visit,
            inv.current_task.as_ref().map(|t| &t.id),
            StepKind::Judge,
            attempt.saturating_mul(2),
        );
        engine.append_next_event(
            &inv.run_id,
            Actor::engine(),
            EventBody::JudgmentStarted {
                step: step.clone(),
                node: inv.node.clone(),
                task: inv.current_task.as_ref().map(|t| t.id.clone()),
                phase: CriterionPhase::Head,
            },
        )?;

        let mut results = Vec::new();
        let mut inconclusive = None;
        let mut red_criteria = Vec::new();
        let mut red_guards = Vec::new();
        let mut feedback_lines = Vec::new();

        let mut runnable_specs = Vec::new();
        for spec in specs {
            if !is_non_contestable_criterion(&spec.id, spec.is_guard)
                && accepted_contested.is_accepted_for_plan(
                    bound_plan_digest.as_ref(),
                    bound_plan_origin,
                    bound_spec_digest.as_ref(),
                    bound_spec_origin,
                    contest_scope.as_ref(),
                    &spec.id,
                )
            {
                results.push(CriterionJudgment {
                    name: spec.id,
                    verdict: CriterionVerdict::Skipped {
                        reason: "accepted contested deviation".to_string(),
                    },
                    output: None,
                    duration_ms: 0,
                    reused: false,
                    phase: CriterionPhase::Head,
                    red_on_base: false,
                });
            } else {
                runnable_specs.push(spec);
            }
        }

        if !runnable_specs.is_empty() {
            let nonce = next_temp_nonce();
            let sess_dir = engine
                .data_dir()
                .join("r")
                .join(short_run_id(&inv.run_id))
                .join(format!("close-judge-{}-{nonce}", inv.visit));
            let env_bindings = engine.active_run_env_bindings(&inv.run_id);
            let report = judge_specs_with_command_specs(
                engine,
                JudgmentPhase::Work,
                &runnable_specs,
                &inv.tree,
                &sess_dir,
                &format!("cj-{}-{}-{nonce}", inv.run_id, inv.visit),
                Some(step.as_str()),
                &inv.state.config,
                Some(&env_bindings),
                inv.state.config.limits.judgment_timeout(),
                0,
            )
            .await?;

            for v in report.verdicts {
                let out_digest = if v.full_output.is_empty() {
                    None
                } else {
                    engine
                        .blobs()
                        .put(v.full_output.as_bytes(), MAX_STORED_OUTPUT_BYTES)
                        .ok()
                };
                match v.status {
                    CheckStatus::Green => {
                        last_green.push(format!("{}: {}", v.id, v.proves));
                        results.push(CriterionJudgment {
                            name: v.id,
                            verdict: CriterionVerdict::Green,
                            output: out_digest,
                            duration_ms: v.duration_ms,
                            reused: false,
                            phase: CriterionPhase::Head,
                            red_on_base: !v.is_guard,
                        });
                    }
                    CheckStatus::Red => {
                        last_red.push(format!("{}: {}", v.id, v.proves));
                        feedback_lines.push(format!(
                            "- RED `{}` ({}): {}",
                            v.id, v.proves, v.distilled_output
                        ));
                        if v.is_guard {
                            red_guards.push(v.id.clone());
                        } else {
                            red_criteria.push(v.id.clone());
                        }
                        results.push(CriterionJudgment {
                            name: v.id,
                            verdict: CriterionVerdict::Red {
                                exit_code: v.exit_code.unwrap_or(1),
                            },
                            output: out_digest,
                            duration_ms: v.duration_ms,
                            reused: false,
                            phase: CriterionPhase::Head,
                            red_on_base: !v.is_guard,
                        });
                    }
                    CheckStatus::NoResult => {
                        inconclusive = inconclusive.or_else(|| inconclusive_check(&v));
                        let cause = v.cause.unwrap_or(v.distilled_output);
                        results.push(CriterionJudgment {
                            name: v.id,
                            verdict: CriterionVerdict::NoResult { cause },
                            output: out_digest,
                            duration_ms: v.duration_ms,
                            reused: false,
                            phase: CriterionPhase::Head,
                            red_on_base: !v.is_guard,
                        });
                    }
                    CheckStatus::Skipped => {
                        results.push(CriterionJudgment {
                            name: v.id,
                            verdict: CriterionVerdict::Skipped {
                                reason: v.distilled_output,
                            },
                            output: out_digest,
                            duration_ms: v.duration_ms,
                            reused: false,
                            phase: CriterionPhase::Head,
                            red_on_base: !v.is_guard,
                        });
                    }
                }
            }
        }

        for (id, needle, glob_pat, proves) in gone_checks {
            if accepted_contested.is_accepted_for_plan(
                bound_plan_digest.as_ref(),
                bound_plan_origin,
                None,
                None,
                contest_scope.as_ref(),
                &id,
            ) {
                results.push(CriterionJudgment {
                    name: id,
                    verdict: CriterionVerdict::Skipped {
                        reason: "accepted contested deviation".to_string(),
                    },
                    output: None,
                    duration_ms: 0,
                    reused: false,
                    phase: CriterionPhase::Head,
                    red_on_base: false,
                });
                continue;
            }
            if evaluate_gone_criterion(&inv.tree, &needle, &glob_pat) {
                last_red.push(format!("{id}: {proves}"));
                red_criteria.push(id.clone());
                feedback_lines.push(format!(
                    "- RED `{id}`: `{needle}` still present in `{glob_pat}`"
                ));
                results.push(CriterionJudgment {
                    name: id,
                    verdict: CriterionVerdict::Red { exit_code: 1 },
                    output: None,
                    duration_ms: 0,
                    reused: false,
                    phase: CriterionPhase::Head,
                    red_on_base: true,
                });
            } else {
                last_green.push(format!("{id}: {proves}"));
                results.push(CriterionJudgment {
                    name: id,
                    verdict: CriterionVerdict::Green,
                    output: None,
                    duration_ms: 0,
                    reused: false,
                    phase: CriterionPhase::Head,
                    red_on_base: true,
                });
            }
        }
        for (id, needle, glob_pat, proves) in guard_gone_checks {
            if evaluate_gone_criterion(&inv.tree, &needle, &glob_pat) {
                last_red.push(format!("{id}: {proves}"));
                red_guards.push(id.clone());
                feedback_lines.push(format!(
                    "- RED GUARD `{id}`: `{needle}` reintroduced in `{glob_pat}`"
                ));
                results.push(CriterionJudgment {
                    name: id,
                    verdict: CriterionVerdict::Red { exit_code: 1 },
                    output: None,
                    duration_ms: 0,
                    reused: false,
                    phase: CriterionPhase::Head,
                    red_on_base: false,
                });
            } else {
                last_green.push(format!("{id}: {proves}"));
                results.push(CriterionJudgment {
                    name: id,
                    verdict: CriterionVerdict::Green,
                    output: None,
                    duration_ms: 0,
                    reused: false,
                    phase: CriterionPhase::Head,
                    red_on_base: false,
                });
            }
        }

        engine.append_next_event(
            &inv.run_id,
            Actor::engine(),
            EventBody::CriteriaJudged {
                step,
                node: inv.node.clone(),
                task: inv.current_task.as_ref().map(|t| t.id.clone()),
                results,
            },
        )?;

        if let Some(failure) = inconclusive {
            return Ok(ClosingVerdict::Terminal(failure));
        }
        if !red_guards.is_empty() {
            return Ok(ClosingVerdict::Retryable {
                feedback: format!(
                    "Closing judgment failed (`guards`). Fix the failing guards and end your turn:\n{}",
                    feedback_lines.join("\n")
                ),
                failure: Failure::Guards { red: red_guards },
            });
        }
        if !red_criteria.is_empty() {
            return Ok(ClosingVerdict::Retryable {
                feedback: format!(
                    "Closing judgment failed (`criteria`). Fix the failing criteria and end your turn:\n{}",
                    feedback_lines.join("\n")
                ),
                failure: Failure::Criteria { red: red_criteria },
            });
        }
    }

    // 4b. Enforce configured `limits.disk` ceiling over the working tree before accepting close.
    if let Some(max_disk) = inv.state.config.limits.disk.filter(|b| b.0 > 0) {
        let tree_for_size = inv.tree.clone();
        let limit_bytes = max_disk.0;
        let used_bytes = tokio::task::spawn_blocking(move || {
            dir_size_bytes_bounded(&tree_for_size, limit_bytes)
        })
        .await
        .unwrap_or(0);
        if used_bytes > limit_bytes {
            return Ok(ClosingVerdict::Terminal(Failure::Cap {
                cap: CapKind::Disk,
                used: used_bytes,
                allowed: limit_bytes,
            }));
        }
    }

    // 5. Evaluate `expect` criteria (such as `open("major") == 0` on review nodes) against live folded state.
    let fresh_events = engine.events_for_run(&inv.run_id)?;
    let mut fresh_state = RunState::default();
    for ev in &fresh_events {
        fresh_state = fold(fresh_state, ev);
    }
    let scoped_state = inv
        .node
        .parent()
        .and_then(|cp| {
            fresh_state
                .active_calls
                .get(&cp)
                .map(|f| yunta_domain::scheduler::project_call_state(&fresh_state, &cp, f))
        })
        .unwrap_or(fresh_state);
    let node_id = Some(inv.node.leaf());
    let env = value_env_for_node(&scoped_state, &inv.checked, node_id.as_ref());
    for nc in &inv.node_criteria {
        if let NodeCriterion::Expect { expr, raw, .. } = nc {
            let passed = matches!(eval_expr(expr, &env), Ok(Some(ExprValue::Bool(true))));
            if !passed {
                if expr_calls_open(expr) {
                    let sev = if scoped_state
                        .open_findings
                        .values()
                        .any(|s| *s == FindingSeverity::Blocking)
                    {
                        FindingSeverity::Blocking
                    } else {
                        FindingSeverity::Major
                    };
                    let open_count = u32::try_from(scoped_state.open_findings.len()).unwrap_or(1);
                    return Ok(ClosingVerdict::Terminal(Failure::Findings {
                        severity: sev,
                        open_count,
                    }));
                }
                return Ok(ClosingVerdict::Retryable {
                    feedback: format!("Expect criterion `{raw}` evaluated false."),
                    failure: Failure::Criteria {
                        red: vec![raw.clone()],
                    },
                });
            }
        }
    }

    Ok(ClosingVerdict::Passed {
        needs_commit: tree_had_changes || had_specs,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn eval_criterion_command(
    engine: &EngineRuntimeHandle,
    run_id: &RunId,
    config: &Config,
    current_tree: &Path,
    base_sha: &str,
    cmd: &str,
    command_name: Option<&CommandName>,
    target: CommandEvalTarget,
) -> Result<CommandEvalOutcome, String> {
    let short_run = short_run_id(run_id);
    let nonce = next_temp_nonce();
    let has_git = engine.project_root.join(".git").exists();
    let (eval_tree, mut temp_judgment_tree, temp_fallback_dir) = match target {
        CommandEvalTarget::CurrentTree => (current_tree.to_path_buf(), None, None),
        CommandEvalTarget::Base if !has_git => (current_tree.to_path_buf(), None, None),
        CommandEvalTarget::Base => {
            // Never link build caches from an untrusted session worktree into a base judgment tree.
            let jt = engine
                .workspace
                .prepare_judgment_tree_with_warm(
                    &format!("base-{short_run}-{nonce}"),
                    base_sha,
                    &config.workspace.warm,
                    None,
                )
                .map_err(|e| format!("cannot prepare base judgment tree: {e}"))?;
            let p = jt.path.clone();
            (p, Some(jt), None)
        }
        CommandEvalTarget::ProofOverBase { files } if !has_git => {
            let dir = engine
                .data_dir
                .join("r")
                .join(short_run)
                .join(format!("proof-fallback-{nonce}"));
            tokio::fs::create_dir_all(&dir)
                .await
                .map_err(|e| format!("cannot create proof directory: {e}"))?;
            for (rel, content) in &files {
                let dst = dir.join(rel);
                if let Some(parent) = dst.parent() {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .map_err(|e| format!("cannot create proof parent directory: {e}"))?;
                }
                tokio::fs::write(&dst, content)
                    .await
                    .map_err(|e| format!("cannot write proof file `{rel}`: {e}"))?;
            }
            (dir.clone(), None, Some(dir))
        }
        CommandEvalTarget::ProofOverBase { files } => {
            let jt = engine
                .workspace
                .prepare_proof_tree(
                    &format!("proof-{short_run}-{nonce}"),
                    base_sha,
                    None,
                    None,
                    &[],
                    &files,
                    &config.workspace.warm,
                )
                .map_err(|e| format!("cannot prepare proof judgment tree: {e}"))?;
            let p = jt.path.clone();
            (p, Some(jt), None)
        }
    };

    let sess_dir = engine
        .data_dir
        .join("r")
        .join(short_run)
        .join(format!("tool-eval-{nonce}"));
    let active_policy = engine.active_policy.lock().ok().and_then(|g| g.clone());
    let cmd_spec = command_name.and_then(|cn| config.commands.get(cn));
    let mut existing_secrets: Vec<String> = engine
        .cached_resolved_secrets
        .lock()
        .map(|g| g.iter().cloned().collect())
        .unwrap_or_default();
    if let Some(hook) = engine
        .extra_redaction_secrets
        .lock()
        .ok()
        .and_then(|g| g.clone())
    {
        existing_secrets.extend(hook());
    }
    let spec_runtime = match prepare_command_spec_runtime(
        &sess_dir,
        format!("eval-{short_run}-{nonce}"),
        cmd_spec,
        config,
        config.upstream_proxy.clone(),
        engine.external_sandbox,
        active_policy.as_ref(),
        existing_secrets,
    )
    .await
    {
        Ok(rt) => rt,
        Err(e) => {
            if let Some(jt) = temp_judgment_tree.take() {
                // best-effort: clean up temporary judgment tree after runtime setup error.
                let _ = engine.workspace.remove_tree(&jt.path);
                drop(jt);
            }
            if let Some(tmp_dir) = temp_fallback_dir {
                // best-effort: clean up temporary non-git proof directory after runtime setup error.
                let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
            }
            return Err(format!("cannot prepare command runtime: {e}"));
        }
    };
    let conf = match build_command_confinement(&CommandConfinementInput {
        tree: &eval_tree,
        project_root: &engine.project_root,
        data_dir: &engine.data_dir,
        session_dir: &sess_dir,
        session_mark: &format!("eval-{short_run}-{nonce}"),
        step_id: Some("tool-eval"),
        writable_tree: true,
        config,
        secrets: &spec_runtime.secrets,
        proxy: spec_runtime.proxy.as_ref().map(|p| p.endpoint()),
        external_sandbox: engine.external_sandbox,
        helper_binary: crate::exec_loop::confinement::resolve_helper_binary(),
    }) {
        Ok(c) => c,
        Err(e) => {
            drop(spec_runtime.proxy);
            if let Some(jt) = temp_judgment_tree.take() {
                // best-effort: clean up temporary judgment tree after confinement error.
                let _ = engine.workspace.remove_tree(&jt.path);
                drop(jt);
            }
            if let Some(tmp_dir) = temp_fallback_dir {
                // best-effort: clean up temporary non-git proof directory after confinement error.
                let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
            }
            return Err(format!("cannot build confinement: {e}"));
        }
    };

    let res = run_confined_command(
        &conf,
        cmd,
        &format!("eval-{short_run}-{nonce}"),
        config.limits.judgment_timeout(),
        effective_inline_limit(config),
        &spec_runtime.redactor,
    )
    .await;
    drop(spec_runtime.proxy);

    if let Some(jt) = temp_judgment_tree.take() {
        // best-effort: clean up temporary judgment tree while still holding its lease.
        let _ = engine.workspace.remove_tree(&jt.path);
        drop(jt);
    }
    if let Some(tmp_dir) = temp_fallback_dir {
        // best-effort: clean up temporary non-git proof directory after criterion evaluation.
        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    }

    match res {
        Ok(outcome) => {
            let combined = format!("{}\n{}", outcome.stdout, outcome.stderr);
            let put_res = engine
                .blobs
                .put(combined.as_bytes(), MAX_STORED_OUTPUT_BYTES);
            let output_digest = put_res.ok();
            Ok(CommandEvalOutcome {
                passed: outcome.passed,
                exit_code: outcome.exit_code,
                distilled: if outcome.exit_code.is_none() {
                    "command terminated without an exit code".into()
                } else {
                    outcome.distilled
                },
                output_digest,
            })
        }
        Err(ExecError::TimedOut { secs }) => Ok(CommandEvalOutcome {
            passed: false,
            exit_code: None,
            distilled: yunta_exec::judge::timeout_message(secs),
            output_digest: None,
        }),
        Err(ExecError::Sandbox(err)) => Ok(CommandEvalOutcome {
            passed: false,
            exit_code: None,
            distilled: format!("sandbox refused command: {err}"),
            output_digest: None,
        }),
        Err(other) => Err(other.to_string()),
    }
}

struct AuditedTree {
    changed: Vec<String>,
    out_of_scope: Vec<String>,
    touched_protected: Vec<String>,
    silencers: Vec<String>,
}

/// Shared tree-audit helper used by both closing judgment and the live `check` tool.
#[allow(clippy::too_many_arguments)]
async fn audit_tree_against_policy(
    workspace: &yunta_workspace::manager::WorkspaceManager,
    tree: &Path,
    base_commit: &str,
    config: &Config,
    scope: &[String],
    level0_test_paths: Option<&[String]>,
    current_task: Option<&TaskItem>,
    accepted_spec: Option<&SpecDocument>,
    spec_protected_files: &[PathBuf],
    approved_judge_paths: &BTreeSet<String>,
) -> Option<AuditedTree> {
    let (unchanged_spec_files, tampered_spec_files) =
        classify_spec_files(tree, current_task, accepted_spec).await;

    let mut uncond_patterns = hard_unconditional_protected_patterns(config);
    for sp in spec_protected_files {
        if let Ok(rel) = sp.strip_prefix(tree) {
            uncond_patterns.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    if spec_protected_files.is_empty() {
        if let (Some(task), Some(spec)) = (current_task, accepted_spec) {
            if let Some(ts) = spec.tasks.get(&task.id) {
                for f in &ts.files {
                    uncond_patterns.push(f.path.clone());
                }
            }
        }
    }
    let mut audit_patterns = uncond_patterns.clone();
    audit_patterns.extend(exemptible_protected_patterns(config));
    let approved_list: Vec<String> = approved_judge_paths.iter().cloned().collect();
    let ignored_markers = yunta_sandbox::bwrap::active_markers_under(tree);
    let audit = workspace
        .audit_tree_excluding(tree, base_commit, &audit_patterns, &ignored_markers, false)
        .ok()?;

    let mut touched_protected: Vec<String> = audit
        .touched_protected
        .into_iter()
        .filter(|p| {
            if unchanged_spec_files.contains(p) {
                return false;
            }
            let is_unconditional =
                is_hard_protected_path(p) || path_matches_pattern_list(p, &uncond_patterns);
            if is_unconditional {
                return true;
            }
            !path_matches_pattern_list(p, &approved_list)
        })
        .collect();
    for tampered in tampered_spec_files {
        if !touched_protected.contains(&tampered) {
            touched_protected.push(tampered);
        }
    }
    let changed: Vec<String> = audit
        .modified_files
        .iter()
        .chain(audit.untracked_files.iter())
        .cloned()
        .collect();
    let out_of_scope: Vec<String> = changed
        .iter()
        .filter(|p| {
            if unchanged_spec_files.contains(p.as_str()) {
                return false;
            }
            let in_session_scope = path_in_scope_list(p, scope);
            let in_level0_ceiling = level0_test_paths.is_none_or(|tp| path_in_scope_list(p, tp));
            !in_session_scope || !in_level0_ceiling
        })
        .cloned()
        .collect();

    let mut diff_text = workspace
        .git()
        .diff_unified(tree, base_commit, None)
        .unwrap_or_default();
    // Untracked newly created files are omitted by `git diff`, so synthesize added lines
    // for every new text file (excluding unchanged engine-materialized spec proofs).
    for rel in &audit.untracked_files {
        if unchanged_spec_files.contains(rel.as_str()) {
            continue;
        }
        let tree_owned = tree.to_path_buf();
        let rel_owned = rel.clone();
        if let Ok(Ok(text)) = tokio::task::spawn_blocking(move || {
            crate::workflows::read_confined_text_file_prefix(
                &tree_owned,
                &rel_owned,
                crate::workflows::MAX_CONFINED_TEXT_FILE_BYTES,
            )
        })
        .await
        {
            diff_text.push_str(&format!("\n+++ b/{rel}\n"));
            for line in text.lines() {
                diff_text.push('+');
                diff_text.push_str(line);
                diff_text.push('\n');
            }
        }
    }
    let silencers = detect_added_silencers(&diff_text, &config.silencers);

    Some(AuditedTree {
        changed,
        out_of_scope,
        touched_protected,
        silencers,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_live_check(
    engine: &EngineRuntimeHandle,
    run_id: &RunId,
    checked: &CheckedWorkflow,
    node: &NodePath,
    config: &Config,
    tree: &Path,
    base_commit: &str,
    scope: &[String],
    level0_test_paths: Option<&[String]>,
    writes_tree: bool,
    current_task: Option<&TaskItem>,
    plan_self_tasks: Option<&TasksDocument>,
    plan_digest: Option<&yunta_domain::id::Digest>,
    plan_origin: Option<u64>,
    accepted_spec: Option<&SpecDocument>,
    spec_digest: Option<&yunta_domain::id::Digest>,
    spec_origin: Option<u64>,
    closed_task_guards: &[super::session::ClosedTaskGuard],
    spec_protected_files: &[PathBuf],
    node_criteria: &[NodeCriterion],
    approved_judge_paths: &BTreeSet<String>,
    filter: Option<&str>,
) -> Result<Value, String> {
    let run_events = engine.events_for_run(run_id).unwrap_or_default();
    let accepted_contested = collect_accepted_contested_criteria(&run_events);
    let contest_scope = node.parent();
    let mut specs = Vec::new();
    let mut gone_checks = Vec::new();
    let mut guard_gone_checks = Vec::new();
    let mut expect_checks = Vec::new();
    if let Some(t) = current_task {
        specs.extend(task_check_specs(t, config, accepted_spec));
        gone_checks.extend(task_gone_specs(t));
    } else if let Some(plan) = plan_self_tasks {
        for t in &plan.tasks {
            specs.extend(task_check_specs(t, config, accepted_spec));
            gone_checks.extend(task_gone_specs(t));
        }
    }
    for (idx, nc) in node_criteria.iter().enumerate() {
        match nc {
            NodeCriterion::Cmd { cmd, proves, .. } => specs.push(CheckSpec {
                id: format!("{node}:c{}", idx + 1),
                proves: proves.clone(),
                command: cmd.clone(),
                is_guard: false,
                is_compile_fast_fail: false,
                has_proof_files: false,
                ..CheckSpec::default()
            }),
            NodeCriterion::Run { run, proves, .. } => {
                if let Some(def) = config.commands.get(run) {
                    specs.push(CheckSpec {
                        id: format!("{node}:c{}", idx + 1),
                        proves: proves.clone(),
                        command: def.cmd.clone(),
                        is_guard: false,
                        is_compile_fast_fail: false,
                        has_proof_files: false,
                        report_junit: def.report
                            == yunta_domain::config::CommandReportFormat::JunitXml,
                        flake_sensitive: def.flake_sensitive,
                        repeatable: def.repeatable,
                        environment: def.environment.as_ref().map(|e| e.as_str().to_string()),
                        command_name: Some(run.as_str().to_string()),
                    });
                }
            }
            NodeCriterion::Expect {
                expr, raw, proves, ..
            } => {
                expect_checks.push((
                    format!("{node}:c{}", idx + 1),
                    expr.clone(),
                    raw.clone(),
                    proves.clone(),
                ));
            }
        }
    }
    if writes_tree {
        for guard in closed_task_guards {
            for mut spec in task_check_specs(&guard.task, config, guard.spec.as_ref()) {
                if !is_non_contestable_criterion(&spec.id, spec.is_guard)
                    && accepted_contested.is_accepted_for_plan(
                        guard.plan_digest.as_ref(),
                        guard.plan_origin,
                        guard.spec_digest.as_ref(),
                        guard.spec_origin,
                        guard.scope.as_ref(),
                        &spec.id,
                    )
                {
                    continue;
                }
                spec.is_guard = true;
                specs.push(spec);
            }
            for g in task_gone_specs(&guard.task) {
                if !accepted_contested.is_accepted_for_plan(
                    guard.plan_digest.as_ref(),
                    guard.plan_origin,
                    None,
                    None,
                    guard.scope.as_ref(),
                    &g.0,
                ) {
                    guard_gone_checks.push(g);
                }
            }
        }
        for g in &config.guards {
            if let Some(def) = config.commands.get(g) {
                specs.push(CheckSpec {
                    id: format!("guard:{g}"),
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
    }
    specs.retain(|s| {
        is_non_contestable_criterion(&s.id, s.is_guard)
            || !accepted_contested.is_accepted_for_plan(
                plan_digest,
                plan_origin,
                spec_digest,
                spec_origin,
                contest_scope.as_ref(),
                &s.id,
            )
    });
    gone_checks.retain(|(id, _, _, _)| {
        !accepted_contested.is_accepted_for_plan(
            plan_digest,
            plan_origin,
            None,
            None,
            contest_scope.as_ref(),
            id,
        )
    });
    // Inherited closed-task `gone` guards were already filtered against their own plan bindings;
    // append them after current-task filtering so another plan's waiver can never suppress them.
    gone_checks.extend(guard_gone_checks);
    expect_checks.retain(|(id, _, _, _)| {
        !accepted_contested.is_accepted_for_plan(
            plan_digest,
            plan_origin,
            spec_digest,
            spec_origin,
            contest_scope.as_ref(),
            id,
        )
    });
    if let Some(f) = filter {
        specs.retain(|s| s.id == f || s.proves.contains(f));
        gone_checks.retain(|(id, _, _, proves)| id == f || proves.contains(f));
        expect_checks
            .retain(|(id, _, raw, proves)| id == f || proves.contains(f) || raw.contains(f));
    }

    let AuditedTree {
        out_of_scope,
        touched_protected,
        silencers,
        ..
    } = if writes_tree {
        audit_tree_against_policy(
            &engine.workspace,
            tree,
            base_commit,
            config,
            scope,
            level0_test_paths,
            current_task,
            accepted_spec,
            spec_protected_files,
            approved_judge_paths,
        )
        .await
        .unwrap_or(AuditedTree {
            changed: Vec::new(),
            out_of_scope: Vec::new(),
            touched_protected: Vec::new(),
            silencers: Vec::new(),
        })
    } else {
        AuditedTree {
            changed: Vec::new(),
            out_of_scope: Vec::new(),
            touched_protected: Vec::new(),
            silencers: Vec::new(),
        }
    };

    let mut verdicts = Vec::new();
    let mut passed =
        out_of_scope.is_empty() && touched_protected.is_empty() && silencers.is_empty();
    if !specs.is_empty() {
        let short_run = short_run_id(run_id);
        let nonce = next_temp_nonce();
        let sess_dir = engine
            .data_dir
            .join("r")
            .join(short_run)
            .join(format!("live-check-{nonce}"));
        let active_policy = engine.active_policy.lock().ok().and_then(|g| g.clone());
        let mut existing_secrets: Vec<String> = engine
            .cached_resolved_secrets
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default();
        if let Some(hook) = engine
            .extra_redaction_secrets
            .lock()
            .ok()
            .and_then(|g| g.clone())
        {
            existing_secrets.extend(hook());
        }
        let env_bindings = engine.active_run_env_bindings(run_id);
        let report = judge_specs_core(
            JudgmentPhase::Work,
            &specs,
            tree,
            &engine.project_root,
            &engine.data_dir,
            &sess_dir,
            &format!("chk-{short_run}-{nonce}"),
            Some("check"),
            config,
            config.upstream_proxy.clone(),
            engine.external_sandbox,
            active_policy.as_ref(),
            existing_secrets,
            Some(&env_bindings),
            config.limits.judgment_timeout(),
            0,
        )
        .await?;
        passed = passed && report.passed;
        for v in report.verdicts {
            verdicts.push(json!({
                "id": v.id,
                "proves": v.proves,
                "status": v.status,
                "output": v.distilled_output,
            }));
        }
    }
    if !expect_checks.is_empty() {
        let mut fresh_state = RunState::default();
        for ev in &run_events {
            fresh_state = fold(fresh_state, ev);
        }
        let scoped_state = node
            .parent()
            .and_then(|cp| {
                fresh_state
                    .active_calls
                    .get(&cp)
                    .map(|f| yunta_domain::scheduler::project_call_state(&fresh_state, &cp, f))
            })
            .unwrap_or(fresh_state);
        let node_id = Some(node.leaf());
        let env = value_env_for_node(&scoped_state, checked, node_id.as_ref());
        for (id, expr, raw, proves) in expect_checks {
            let ok = matches!(eval_expr(&expr, &env), Ok(Some(ExprValue::Bool(true))));
            if ok {
                verdicts.push(json!({
                    "id": id,
                    "proves": proves,
                    "status": CheckStatus::Green,
                    "output": "",
                }));
            } else {
                passed = false;
                verdicts.push(json!({
                    "id": id,
                    "proves": proves,
                    "status": CheckStatus::Red,
                    "output": format!("Expect criterion `{raw}` evaluated false"),
                }));
            }
        }
    }
    for (id, needle, glob_pat, proves) in gone_checks {
        if evaluate_gone_criterion(tree, &needle, &glob_pat) {
            passed = false;
            verdicts.push(json!({
                "id": id,
                "proves": proves,
                "status": CheckStatus::Red,
                "output": format!("`{needle}` still present in `{glob_pat}`"),
            }));
        } else {
            verdicts.push(json!({
                "id": id,
                "proves": proves,
                "status": CheckStatus::Green,
                "output": "",
            }));
        }
    }

    Ok(json!({
        "passed": passed,
        "verdicts": verdicts,
        "out_of_scope": out_of_scope,
        "touched_protected": touched_protected,
        "silencers": silencers,
    }))
}

pub(crate) fn task_check_specs(
    task: &TaskItem,
    config: &Config,
    accepted_spec: Option<&SpecDocument>,
) -> Vec<CheckSpec> {
    let mut specs = Vec::new();
    for (idx, c) in task.criteria.iter().enumerate() {
        match c {
            TaskCriterion::Cmd {
                cmd,
                proves,
                proof,
                guard,
                ..
            } => specs.push(CheckSpec {
                id: format!("task:{}:c{}", task.id, idx + 1),
                proves: proves.clone(),
                command: cmd.clone(),
                is_guard: *guard,
                is_compile_fast_fail: false,
                has_proof_files: !proof.is_empty(),
                ..CheckSpec::default()
            }),
            TaskCriterion::Run {
                run,
                proves,
                proof,
                guard,
                ..
            } => {
                if let Some(def) = config.commands.get(run) {
                    specs.push(CheckSpec {
                        id: format!("task:{}:c{}", task.id, idx + 1),
                        proves: proves.clone(),
                        command: def.cmd.clone(),
                        is_guard: *guard,
                        is_compile_fast_fail: false,
                        has_proof_files: !proof.is_empty(),
                        report_junit: def.report
                            == yunta_domain::config::CommandReportFormat::JunitXml,
                        flake_sensitive: def.flake_sensitive,
                        repeatable: def.repeatable,
                        environment: def.environment.as_ref().map(|e| e.as_str().to_string()),
                        command_name: Some(run.as_str().to_string()),
                    });
                }
            }
            TaskCriterion::Gone { .. } => {}
        }
    }
    if let Some(spec) = accepted_spec {
        if let Some(tspec) = spec.tasks.get(&task.id) {
            for (idx, t) in tspec.tests.iter().enumerate() {
                specs.push(CheckSpec {
                    id: format!("spec:{}:t{}", task.id, idx + 1),
                    proves: t.proves.clone(),
                    command: t.cmd.clone(),
                    is_guard: false,
                    is_compile_fast_fail: false,
                    has_proof_files: !tspec.files.is_empty(),
                    ..CheckSpec::default()
                });
            }
        }
    }
    specs
}

/// Classifies engine-materialized `spec` proof files for `current_task` into unchanged files
/// (matching the accepted [`SpecDocument`] byte-for-byte, exempt from self-blocking protected/scope
/// audits) and tampered or missing files (which must fail with `Failure::Protected`).
async fn classify_spec_files(
    tree: &Path,
    current_task: Option<&TaskItem>,
    accepted_spec: Option<&SpecDocument>,
) -> (BTreeSet<String>, Vec<String>) {
    let mut unchanged = BTreeSet::new();
    let mut tampered = Vec::new();
    if let (Some(task), Some(spec)) = (current_task, accepted_spec) {
        if let Some(tspec) = spec.tasks.get(&task.id) {
            for f in &tspec.files {
                let rel = f.path.trim().trim_start_matches("./").replace('\\', "/");
                let tree_owned = tree.to_path_buf();
                let rel_owned = rel.clone();
                let read_res = tokio::task::spawn_blocking(move || {
                    crate::workflows::read_confined_text_file(&tree_owned, &rel_owned)
                })
                .await;
                match read_res {
                    Ok(Ok(actual)) if actual == f.content => {
                        unchanged.insert(rel);
                    }
                    _ => {
                        tampered.push(rel);
                    }
                }
            }
        }
    }
    (unchanged, tampered)
}

fn task_proof_specs(
    task: &TaskItem,
    config: &Config,
    accepted_spec: Option<&SpecDocument>,
) -> Vec<(CheckSpec, Vec<String>)> {
    let mut out = Vec::new();
    for (idx, c) in task.criteria.iter().enumerate() {
        match c {
            TaskCriterion::Cmd {
                cmd,
                proves,
                proof,
                guard,
                ..
            } if !*guard => out.push((
                CheckSpec {
                    id: format!("task:{}:c{}", task.id, idx + 1),
                    proves: proves.clone(),
                    command: cmd.clone(),
                    is_guard: false,
                    is_compile_fast_fail: false,
                    has_proof_files: !proof.is_empty(),
                    ..CheckSpec::default()
                },
                proof.clone(),
            )),
            TaskCriterion::Run {
                run,
                proves,
                proof,
                guard,
                ..
            } if !*guard => {
                if let Some(def) = config.commands.get(run) {
                    out.push((
                        CheckSpec {
                            id: format!("task:{}:c{}", task.id, idx + 1),
                            proves: proves.clone(),
                            command: def.cmd.clone(),
                            is_guard: false,
                            is_compile_fast_fail: false,
                            has_proof_files: !proof.is_empty(),
                            report_junit: def.report
                                == yunta_domain::config::CommandReportFormat::JunitXml,
                            flake_sensitive: def.flake_sensitive,
                            repeatable: def.repeatable,
                            environment: def.environment.as_ref().map(|e| e.as_str().to_string()),
                            command_name: Some(run.as_str().to_string()),
                        },
                        proof.clone(),
                    ));
                }
            }
            _ => {}
        }
    }
    if let Some(spec) = accepted_spec {
        if let Some(tspec) = spec.tasks.get(&task.id) {
            let files: Vec<String> = tspec.files.iter().map(|f| f.path.clone()).collect();
            for (idx, t) in tspec.tests.iter().enumerate() {
                out.push((
                    CheckSpec {
                        id: format!("spec:{}:t{}", task.id, idx + 1),
                        proves: t.proves.clone(),
                        command: t.cmd.clone(),
                        is_guard: false,
                        is_compile_fast_fail: false,
                        has_proof_files: !files.is_empty(),
                        ..CheckSpec::default()
                    },
                    files.clone(),
                ));
            }
        }
    }
    out
}

pub(crate) fn task_gone_specs(task: &TaskItem) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    for (idx, c) in task.criteria.iter().enumerate() {
        if let TaskCriterion::Gone {
            gone,
            in_glob,
            proves,
        } = c
        {
            out.push((
                format!("task:{}:gone{}", task.id, idx + 1),
                gone.clone(),
                in_glob.clone(),
                proves.clone(),
            ));
        }
    }
    out
}

pub(crate) fn collect_findings_json(
    engine: &EngineRuntimeHandle,
    run_id: &RunId,
    include_closed: bool,
) -> Vec<Value> {
    let Ok(events) = engine.events_for_run(run_id) else {
        return Vec::new();
    };
    let mut map: BTreeMap<String, Value> = BTreeMap::new();
    for ev in &events {
        match &ev.body {
            EventBody::FindingPosted {
                id,
                node,
                severity,
                title,
                location,
            } => {
                map.insert(
                    id.to_string(),
                    json!({
                        "id": id.as_str(),
                        "node": node.as_str(),
                        "severity": severity,
                        "title": title,
                        "location": location,
                        "detail": "",
                        "status": "open",
                    }),
                );
            }
            EventBody::FindingUpdated { id, detail } => {
                if let Some(entry) = map.get_mut(id.as_str()) {
                    entry["detail"] = json!(detail);
                }
            }
            EventBody::FindingWithdrawn { id, reason } => {
                if let Some(entry) = map.get_mut(id.as_str()) {
                    entry["status"] = json!("withdrawn");
                    entry["reason"] = json!(reason);
                }
            }
            EventBody::FindingSettled { id, how } => {
                if let Some(entry) = map.get_mut(id.as_str()) {
                    entry["status"] = json!("settled");
                    entry["how"] = json!(how);
                }
            }
            _ => {}
        }
    }
    map.into_values()
        .filter(|v| include_closed || v.get("status").and_then(Value::as_str) == Some("open"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn audit_tree_enforces_level0_nonrecursive_test_paths_ceiling() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let trees = tmp.path().join("trees");
        std::fs::create_dir_all(repo.join("tests/sub")).unwrap();
        std::fs::write(repo.join("tests/repro.rs"), "// base\n").unwrap();
        std::fs::write(repo.join("tests/sub/deep.rs"), "// base\n").unwrap();
        let git = yunta_workspace::git::HermeticGit::new(tmp.path().join("scratch")).unwrap();
        git.run(&repo, &["init", "-b", "main"]).unwrap();
        git.commit_all(&repo, "init").unwrap();
        let base_commit = git.run(&repo, &["rev-parse", "HEAD"]).unwrap();
        let base_commit = base_commit.stdout.trim().to_string();

        // Agent edits both `tests/repro.rs` (allowed by `tests/*`) and `tests/sub/deep.rs`
        // (matched by literal directory prefix `tests/sub`, but OUTSIDE non-recursive `tests/*`).
        std::fs::write(repo.join("tests/repro.rs"), "// updated\n").unwrap();
        std::fs::write(repo.join("tests/sub/deep.rs"), "// escaped\n").unwrap();

        let ws = yunta_workspace::manager::WorkspaceManager::new(repo.clone(), trees).unwrap();
        let cfg = Config::default();
        let session_scope = vec!["tests/repro.rs".to_string(), "tests/sub".to_string()];
        let level0_test_paths = vec!["tests/*".to_string()];

        let audited = audit_tree_against_policy(
            &ws,
            &repo,
            &base_commit,
            &cfg,
            &session_scope,
            Some(&level0_test_paths),
            None,
            None,
            &[],
            &BTreeSet::new(),
        )
        .await
        .expect("audit should succeed");
        assert!(
            audited.out_of_scope.iter().any(|p| p == "tests/sub/deep.rs"),
            "non-recursive Level 0 test_paths `tests/*` must reject `tests/sub/deep.rs` even when session scope includes literal `tests/sub`: {:?}",
            audited.out_of_scope
        );
        assert!(
            !audited.out_of_scope.iter().any(|p| p == "tests/repro.rs"),
            "`tests/repro.rs` must remain permitted under `tests/*`: {:?}",
            audited.out_of_scope
        );
    }
}
