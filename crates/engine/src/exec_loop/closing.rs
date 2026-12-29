//! Live closing judgment, confined criterion evaluation (`red-at-base`,
//! `spec-red`, `finding-fails-now`), live `check` execution, and findings projection.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use yunta_contract::tools::SessionNodeKind;
use yunta_domain::check::CheckedWorkflow;
use yunta_domain::config::{Config, RunConfig};
use yunta_domain::document::{FindingSeverity, SpecDocument, TaskCriterion};
use yunta_domain::event::{
    Actor, CapKind, CriterionJudgment, CriterionPhase, CriterionVerdict, EventBody, Failure,
    InfraCause, LimitStop, NoteKey,
};
use yunta_domain::expr::{eval_expr, expr_calls_open, ExprValue};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{CommandName, NodePath, RunId, SessionId, StepId, StepKind};
use yunta_domain::launch::LaunchIssue;
use yunta_domain::outside_plan::OutsideRecord;
use yunta_domain::path_pattern::path_matches_pattern_list;
use yunta_domain::plan::{PlanDocument, PlanStep};
use yunta_domain::protected::{is_closed_to_all, is_rule_of_a_run};
use yunta_domain::scheduler::value_env_for_node;
use yunta_domain::workflow::{NodeCriterion, PermissionsMode};
use yunta_exec::command::{run_confined_command, ExecError};
use yunta_exec::judge::{
    judge_phase, CheckSpec, CheckStatus, JudgeOptions, JudgmentPhase, JudgmentReport,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_sandbox::process::ProcessMark;
use yunta_store::traits::BlobStore;
use yunta_workspace::manager::prepare_proof_without_git;

use crate::engine::Engine;
use crate::exec_loop::confinement::{
    build_command_confinement, exemptible_protected_patterns,
    hard_unconditional_protected_patterns, prepare_command_spec_runtime, CommandConfinementInput,
};
use crate::exec_loop::judge::evaluate_gone_criterion;
use crate::exec_loop::prompt::collect_note_answers_from_log;
use crate::exec_loop::session::SessionInvocation;
use crate::exec_loop::{
    criterion_evidence, effective_inline_limit, is_non_contestable_criterion, next_temp_nonce,
    short_run_id, EngineRuntimeHandle, MAX_STORED_OUTPUT_BYTES,
};
use crate::notes::unanswered_notes_for_session;
use crate::outside::{Outside, Owed};
use crate::owed_tests::{self, Reviewer};
use crate::refusal::LaunchFailure;
use crate::tools::session_handler::{CommandEvalOutcome, CommandEvalTarget, SessionToolState};
use crate::tools::validate::detect_added_silencers;

/// Inconclusive checks require an infrastructure decision, never code repair.
pub(super) fn inconclusive_check(v: &yunta_exec::judge::CheckVerdict) -> Option<Failure> {
    (v.status == CheckStatus::NoResult).then(|| Failure::Infra {
        cause: InfraCause::CheckUnavailable {
            detail: format!(
                "{}: {}",
                v.id,
                v.cause.as_deref().unwrap_or(&v.distilled_output)
            ),
        },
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
/// the single-batch fast path when no check requires extra network or secret bindings. A check
/// whose launch is refused (a secret with no value, the trust store) stops the phase with
/// [`LaunchFailure::Refused`], which the caller turns into the failure of its step.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn judge_specs_with_command_specs(
    engine: &Engine,
    phase: JudgmentPhase,
    specs: &[CheckSpec],
    tree: &Path,
    sess_dir: &Path,
    process_mark: &ProcessMark,
    step_id: Option<&str>,
    config: &Config,
    env_bindings: Option<&(
        Vec<yunta_sandbox::confinement::EnvEndpoint>,
        BTreeMap<String, String>,
    )>,
    timeout: Duration,
    clone_ms: u64,
) -> Result<JudgmentReport, LaunchFailure> {
    let active_policy = engine.active_policy();
    let base_secrets = engine.collect_redaction_secrets();
    Box::pin(judge_specs_core(
        phase,
        specs,
        tree,
        engine.workspace(),
        engine.data_dir(),
        engine.host_paths(),
        sess_dir,
        process_mark,
        step_id,
        config,
        engine.is_external_sandbox(),
        active_policy.as_ref(),
        base_secrets,
        env_bindings,
        timeout,
        clone_ms,
    ))
    .await
}

/// The engine's own error while running a judgment: the run stops on it.
fn judge_fault(err: impl std::fmt::Display) -> LaunchFailure {
    LaunchFailure::Engine(ProtocolError::new(
        ErrorCode::Internal,
        Some("judge"),
        err.to_string(),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn judge_specs_core(
    phase: JudgmentPhase,
    specs: &[CheckSpec],
    tree: &Path,
    workspace: &yunta_workspace::manager::WorktreeManager,
    data_dir: &Path,
    host_paths: &yunta_sandbox::host_paths::HostPaths,
    sess_dir: &Path,
    process_mark: &ProcessMark,
    step_id: Option<&str>,
    config: &Config,
    external_sandbox: bool,
    active_policy: Option<&yunta_domain::policy::OrgPolicy>,
    existing_redaction_secrets: Vec<String>,
    env_bindings: Option<&(
        Vec<yunta_sandbox::confinement::EnvEndpoint>,
        BTreeMap<String, String>,
    )>,
    timeout: Duration,
    clone_ms: u64,
) -> Result<JudgmentReport, LaunchFailure> {
    let any_privileged = specs.iter().any(|s| {
        s.command_name
            .as_deref()
            .and_then(|n| CommandName::parse(n).ok())
            .and_then(|cn| config.run.commands.get(&cn))
            .is_some_and(|c| c.network.is_some() || !c.secrets.is_empty())
    });
    let redaction_patterns = active_policy.map_or(&[][..], |p| p.redaction_patterns.as_slice());
    let helper = crate::exec_loop::confinement::resolve_helper_binary();
    let project_root = workspace.repo_root();

    if !any_privileged {
        let mut conf = build_command_confinement(&CommandConfinementInput {
            tree,
            project_root,
            git_folder: workspace.git_folder(),
            data_dir,
            session_dir: sess_dir,
            process_mark,
            step_id,
            writable_tree: true,
            scope: &[],
            config,
            secrets: &BTreeMap::new(),
            proxy: None,
            localhost: super::confinement::network_of_step(None, &config.run, active_policy)
                .localhost,
            external_sandbox,
            helper_binary: helper,
            host_paths,
        })
        .map_err(judge_fault)?;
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
                process_mark,
                timeout,
                inline_limit: effective_inline_limit(&config.run),
                redactor: &redactor,
                proxy: None,
                clone_ms,
            },
        )
        .await
        .map_err(judge_fault);
    }

    let existing_redaction_secrets = &existing_redaction_secrets;
    let helper = &helper;
    yunta_exec::judge::judge_phase_with(phase, specs, clone_ms, |idx, spec| async move {
        let cmd_spec = spec
            .command_name
            .as_deref()
            .and_then(|n| CommandName::parse(n).ok())
            .and_then(|cn| config.run.commands.get(&cn));
        let spec_dir = sess_dir.join(format!("s{idx}"));
        let spec_mark = process_mark.within(idx);
        let runtime = prepare_command_spec_runtime(
            &spec_dir,
            tree,
            project_root,
            data_dir,
            host_paths,
            cmd_spec,
            config,
            external_sandbox,
            active_policy,
            existing_redaction_secrets.clone(),
        )
        .await?;
        let mut conf = build_command_confinement(&CommandConfinementInput {
            tree,
            project_root,
            git_folder: workspace.git_folder(),
            data_dir,
            session_dir: &spec_dir,
            process_mark: &spec_mark,
            step_id,
            writable_tree: true,
            scope: &[],
            config,
            secrets: &runtime.secrets,
            proxy: runtime.proxy.as_ref().map(|p| p.endpoint()),
            localhost: runtime.localhost,
            external_sandbox,
            helper_binary: helper.clone(),
            host_paths,
        })
        .map_err(judge_fault)?;
        runtime
            .ca_bundle
            .stage(&spec_dir, &mut conf)
            .await
            .map_err(|issue| LaunchFailure::Refused(issue.into()))?;
        if let Some((eps, vars)) = env_bindings {
            super::confinement::apply_env_endpoints(&mut conf, eps, vars);
        }
        let result = yunta_exec::judge::judge_check(
            idx,
            spec,
            &conf,
            &JudgeOptions {
                process_mark: &spec_mark,
                timeout,
                inline_limit: effective_inline_limit(&config.run),
                redactor: &runtime.redactor,
                proxy: runtime.proxy.as_ref(),
                clone_ms,
            },
        )
        .await;
        drop(runtime.proxy);
        result.map_err(judge_fault)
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

/// What the tree of a session has changed so far, against what its step may change. `None` where
/// Git cannot tell.
async fn audit_of_session(
    engine: &Engine,
    inv: &SessionInvocation,
    tool_state: &Arc<Mutex<SessionToolState>>,
) -> Option<AuditedTree> {
    let own_plan = tool_state
        .lock()
        .ok()
        .and_then(|g| g.accepted_tasks.clone());
    let outside = inv.outside.with_its_plan(own_plan.as_ref());
    let events = engine.events_for_run(&inv.run_id).ok()?;
    audit_tree_against_policy(
        engine.workspace(),
        &inv.tree,
        &inv.base_commit,
        &inv.state.config,
        &outside,
        &OutsideRecord::of(&events, &outside.asker),
        inv.repairing_integration,
        inv.current_task.as_ref(),
        inv.accepted_spec.as_ref(),
        &inv.spec_protected_files,
        &inv.closed_task_guards,
        &inv.approved_judge_paths,
    )
    .await
}

fn checkout_not_inspected() -> ClosingVerdict {
    ClosingVerdict::Terminal(Failure::Infra {
        cause: InfraCause::CheckUnavailable {
            detail: "Cannot inspect the task checkout before judgment".into(),
        },
        retries: 0,
    })
}

fn protected_failure(paths: Vec<String>) -> Failure {
    let paths = paths.into_iter();
    Failure::Protected {
        paths: paths.map(|p| (p, "protected path".to_string())).collect(),
    }
}

fn owes_for_files(owed: &Owed) -> ClosingVerdict {
    ClosingVerdict::Retryable {
        feedback: format!(
            "Closing judgment refused (`scope-allowed`): {}",
            owed.says()
        ),
        failure: Failure::Scope {
            paths: owed.files(),
        },
    }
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

    // Check the answers a review owes for the tests from before the run (`RuleId::TestsOwed`).
    if !inv.owed_tests.is_empty() {
        let events = engine.events_for_run(&inv.run_id)?;
        let reviewer = Reviewer::of(session_id, &inv.node, &events);
        let owed = reviewer.owes(&inv.owed_tests, &events);
        if !owed.is_empty() {
            return Ok(ClosingVerdict::Retryable {
                feedback: format!(
                    "Closing judgment refused (`tests-owed`): say via `answer_test` whether each of these tests from before the run had to change, before ending your turn:\n{}",
                    owed_tests::listed(&owed)
                ),
                failure: Failure::TestsOwed {
                    paths: owed.into_iter().map(|test| test.path).collect(),
                },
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

    // The run builds this plan. Each step is judged where it is built, and nothing is built yet.
    let handed_over = inv.plan_self
        && tool_state.lock().is_ok_and(|tools| {
            let own = tools.accepted_tasks.as_ref();
            own.is_some_and(PlanDocument::has_a_stop)
        });
    if handed_over {
        return Ok(ClosingVerdict::Passed {
            needs_commit: false,
        });
    }

    // 3. For writer nodes: audit worktree changes against scope, protected paths, and silencers.
    let writes_tree =
        inv.permissions == PermissionsMode::Edit || inv.node_kind == SessionNodeKind::Tasks;
    let is_audited = writes_tree && has_checkout(&inv.tree, &inv.base_commit);
    let mut tree_had_changes = false;
    if is_audited {
        if let Some(audited) = audit_of_session(engine, inv, tool_state).await {
            let AuditedTree {
                changed,
                owed,
                touched_protected,
                silencers,
            } = audited;
            tree_had_changes = !changed.is_empty();

            engine.append_next_event(
                &inv.run_id,
                Actor::engine(),
                EventBody::TreeAudited {
                    node: inv.node.clone(),
                    task: inv.current_task.as_ref().map(|task| task.id.clone()),
                    changed_paths: changed,
                    out_of_scope: owed.files(),
                    silencers: silencers.clone(),
                },
            )?;

            if !touched_protected.is_empty() {
                return Ok(ClosingVerdict::Retryable {
                    feedback: format!(
                        "Closing judgment refused (`protected-paths`): revert modifications to protected paths: {}",
                        touched_protected.join(", ")
                    ),
                    failure: protected_failure(touched_protected),
                });
            }
            if !owed.is_empty() {
                return Ok(owes_for_files(&owed));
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
        } else {
            return Ok(checkout_not_inspected());
        }
    }

    // 4. Evaluate command criteria (task criteria, plan: self submitted tasks, node criteria,
    //    previously closed tasks as guards, and project guards), respecting accepted contested
    //    deviations (`ContestResolved { accepted_criterion: Some(..) }`).
    let events = engine.events_for_run(&inv.run_id)?;
    let evidence = criterion_evidence(&events, &inv.checked, &inv.node);
    let accepted_contested = evidence.waived;
    let waived_proofs = evidence.waived_proofs;
    let mut proven_on_base = BTreeSet::new();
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
            for t in &plan.steps {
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
                requires_base_proof: false,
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
                        requires_base_proof: false,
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
    if writes_tree {
        inv.closed_task_guards.append_guards(
            &inv.state.config,
            inv.accepted_spec.as_ref(),
            &accepted_contested,
            &mut specs,
            &mut guard_gone_checks,
        );
        for g in &inv.state.config.guards {
            if let Some(def) = inv.state.config.commands.get(g) {
                specs.push(CheckSpec {
                    id: format!("guard:{g}"),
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
    }

    // 4a. Run `proof` phase (`JudgmentPhase::Proof`) for task criteria before closing:
    //     specification tests and criteria with proof files must fail on the base.
    //     Task criteria with an empty proof list and absence checks record a skip.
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
        let mut refused = None;
        let mut proof_results = Vec::new();
        let mut proof_failures = Vec::new();
        let mut proof_feedback = Vec::new();
        let proof_base = inv.prior_proof_base.as_deref().unwrap_or(&inv.base_commit);
        let base = ProofBase {
            run_id: &inv.run_id,
            config: &inv.launch_config,
            commit: proof_base,
            candidate: &inv.tree,
        };

        for (spec, proof_files) in proof_checks {
            if inconclusive.is_some() {
                break;
            }
            if !is_non_contestable_criterion(&spec.id, spec.is_guard)
                && waived_proofs.contains(&spec.id)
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
            if !spec.requires_base_proof {
                proof_results.push(CriterionJudgment {
                    name: spec.id,
                    verdict: CriterionVerdict::Skipped {
                        reason: "proof: [] (self-contained criterion)".to_string(),
                    },
                    output: None,
                    duration_ms: 0,
                    reused: false,
                    phase: CriterionPhase::Proof,
                    red_on_base: false,
                });
                continue;
            }
            let report =
                match Box::pin(base.check(engine, &spec, &proof_files, Some(&proof_step))).await {
                    Ok(report) => report,
                    Err(ProofError::Refused(issue)) => {
                        proof_results.push(CriterionJudgment {
                            name: spec.id,
                            verdict: CriterionVerdict::NoResult {
                                cause: format!("the proof could not launch: {}", issue.code()),
                            },
                            output: None,
                            duration_ms: 0,
                            reused: false,
                            phase: CriterionPhase::Proof,
                            red_on_base: false,
                        });
                        refused = Some(issue);
                        break;
                    }
                    Err(err) => {
                        let cause = err.to_string();
                        if matches!(
                            err,
                            ProofError::Checkout(
                                yunta_workspace::git::WorkspaceError::InvalidProofSource(_)
                            )
                        ) {
                            proof_feedback.push(format!("- {}: {cause}", spec.id));
                            proof_failures.push(spec.id.clone());
                        } else {
                            inconclusive = Some(Failure::Infra {
                                cause: InfraCause::CheckUnavailable {
                                    detail: cause.clone(),
                                },
                                retries: 0,
                            });
                        }
                        proof_results.push(CriterionJudgment {
                            name: spec.id,
                            verdict: CriterionVerdict::NoResult { cause },
                            output: None,
                            duration_ms: 0,
                            reused: false,
                            phase: CriterionPhase::Proof,
                            red_on_base: false,
                        });
                        // Preserve the first inconclusive proof and its recovery action.
                        break;
                    }
                };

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
                        proven_on_base.insert(v.id.clone());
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
                            red_on_base: false,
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

        if let Some(issue) = refused {
            return Ok(ClosingVerdict::Terminal(Failure::LaunchRefused {
                issues: vec![issue],
            }));
        }
        if let Some(failure) = inconclusive {
            return Ok(ClosingVerdict::Terminal(failure));
        }
        if !proof_failures.is_empty() {
            return Ok(ClosingVerdict::Retryable {
                feedback: format!(
                    "Closing judgment refused (`proof`): provide each proof file and verify that the check fails on the base commit.\n{}",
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
                && accepted_contested.contains(&spec.id)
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
            let sess_dir = ScratchDir(
                engine
                    .data_dir()
                    .join("r")
                    .join(short_run_id(&inv.run_id))
                    .join(format!("close-judge-{}-{nonce}", inv.visit)),
            );
            let env_bindings = engine.active_run_env_bindings(&inv.run_id);
            let report = match judge_specs_with_command_specs(
                engine,
                JudgmentPhase::Work,
                &runnable_specs,
                &inv.tree,
                sess_dir.path(),
                &ProcessMark::new(
                    engine.data_dir(),
                    &format!("cj-{}-{}-{nonce}", inv.run_id, inv.visit),
                ),
                Some(step.as_str()),
                &inv.launch_config,
                Some(&env_bindings),
                inv.state.config.limits.judgment_timeout(),
                0,
            )
            .await
            {
                Ok(report) => report,
                Err(LaunchFailure::Refused(issue)) => {
                    return Ok(ClosingVerdict::Terminal(Failure::LaunchRefused {
                        issues: vec![issue],
                    }))
                }
                Err(LaunchFailure::Engine(err)) => return Err(err),
            };

            for v in report.verdicts {
                let out_digest = if v.full_output.is_empty() {
                    None
                } else {
                    engine
                        .blobs()
                        .put(v.full_output.as_bytes(), MAX_STORED_OUTPUT_BYTES)
                        .ok()
                };
                let red_on_base = proven_on_base.contains(&v.id);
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
                            red_on_base,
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
                            red_on_base,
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
                            red_on_base,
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
                            red_on_base,
                        });
                    }
                }
            }
        }

        for (id, needle, glob_pat, proves) in gone_checks {
            if accepted_contested.contains(&id) {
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

        // The commit takes what the checks wrote too.
        if is_audited && had_specs {
            let audited = audit_of_session(engine, inv, tool_state).await;
            let Some(AuditedTree {
                owed,
                touched_protected,
                ..
            }) = audited
            else {
                return Ok(checkout_not_inspected());
            };
            if !touched_protected.is_empty() {
                return Ok(ClosingVerdict::Retryable {
                    feedback: format!(
                        "Closing judgment refused (`protected-paths`): the checks changed protected paths: {}. Revert them, and make the checks leave them as they are.",
                        touched_protected.join(", ")
                    ),
                    failure: protected_failure(touched_protected),
                });
            }
            if !owed.is_empty() {
                return Ok(owes_for_files(&owed));
            }
        }
    }

    // 4b. Enforce the disk ceiling over the working tree before accepting close.
    if let Some(limit_bytes) =
        super::budget::disk_ceiling(&inv.state, &super::budget::frame_node(&inv.node))
    {
        let tree_for_size = inv.tree.clone();
        let used_bytes = tokio::task::spawn_blocking(move || {
            dir_size_bytes_bounded(&tree_for_size, limit_bytes)
        })
        .await
        .unwrap_or(0);
        if used_bytes > limit_bytes {
            let stop = LimitStop::at(CapKind::Disk, used_bytes, limit_bytes);
            return Ok(ClosingVerdict::Terminal(Failure::Cap(stop)));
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

/// Scratch can contain read-only tools. Remove it after the child and proxy, even on cancellation.
#[derive(Debug)]
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        // best-effort: a busy file must not replace the verdict or the setup error.
        let _ = yunta_blocking::run(|| yunta_sandbox::tools_home::remove_all(self.path()));
    }
}

/// Every command gets a fresh checkout. Only compiler intermediates survive between
/// plain Cargo commands at the same commit, until the plan check ends.
#[derive(Default, Debug)]
pub struct BaseChecks {
    cargo: Option<CargoBuild>,
}

#[derive(Debug)]
struct CargoBuild {
    commit: String,
    // Cargo can bake the checkout path into a binary, so reuse its name across clean checkouts.
    checkout: u64,
    dir: ScratchDir,
}

impl BaseChecks {
    fn take_build(&mut self, root: &Path, commit: &str, nonce: u64) -> Option<CargoBuild> {
        if let Some(build) = self.cargo.take().filter(|build| build.commit == commit) {
            return Some(build);
        }
        // Caching is optional. A read-only or full cache parent leaves the command unchanged.
        std::fs::create_dir_all(root).ok()?;
        let dir = tempfile::Builder::new()
            .prefix("tool-build-")
            .tempdir_in(root)
            .ok()?;
        Some(CargoBuild {
            commit: commit.to_owned(),
            checkout: nonce,
            dir: ScratchDir(dir.keep()),
        })
    }
}

fn plain_cargo_check(cmd: &str) -> bool {
    let Ok(parsed) = yunta_domain::shell::parse_shell_command(cmd) else {
        return false;
    };
    let Some(simple) = parsed.as_single_safe_simple() else {
        return false;
    };
    let [program, subcommand, ..] = simple.argv.as_slice() else {
        return false;
    };
    !simple.has_expansion
        && program == "cargo"
        && matches!(
            subcommand.as_str(),
            "test" | "check" | "build" | "clippy" | "nextest" | "xtask"
        )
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
    target: CommandEvalTarget<'_>,
) -> Result<CommandEvalOutcome, String> {
    let short_run = short_run_id(run_id);
    let nonce = next_temp_nonce();
    let has_git = has_checkout(&engine.project_root, base_sha);
    let cmd_spec = command_name.and_then(|cn| config.run.commands.get(cn));
    let workspace = &engine.workspace;
    let warm = &config.run.workspace.warm;
    let root = engine.data_dir.join("r").join(short_run);
    let checkout;
    let mut cargo = None;
    let fallback;
    let eval_tree: &Path = match target {
        CommandEvalTarget::CurrentTree => current_tree,
        CommandEvalTarget::Base(batch) => {
            if warm.is_empty()
                && cmd_spec.is_none_or(|spec| {
                    spec.secrets.is_empty() && spec.network.is_none() && spec.environment.is_none()
                })
                && plain_cargo_check(cmd)
            {
                // The call owns the build until the child exits. Cancellation drops it.
                cargo = batch
                    .take_build(&root, base_sha, nonce)
                    .map(|build| (batch, build));
            }
            let id = cargo.as_ref().map_or(nonce, |(_, build)| build.checkout);
            let tree = workspace
                .prepare_judgment_tree_with_warm(
                    &format!("base-{short_run}-{id}"),
                    base_sha,
                    warm,
                    None,
                )
                .map_err(|e| format!("cannot prepare base judgment tree: {e}"))?;
            checkout = workspace.temporary(tree);
            &checkout.path
        }
        CommandEvalTarget::ProofOverBase { files } if !has_git => {
            fallback = yunta_blocking::run(|| prepare_proof_without_git(&root, &files))
                .map_err(|e| format!("cannot prepare proof directory: {e}"))?;
            fallback.path()
        }
        CommandEvalTarget::ProofOverBase { files } => {
            let tree = workspace
                .prepare_proof_tree(
                    &format!("proof-{short_run}-{nonce}"),
                    base_sha,
                    None,
                    None,
                    &[],
                    &files,
                    warm,
                )
                .map_err(|e| format!("cannot prepare proof judgment tree: {e}"))?;
            checkout = workspace.temporary(tree);
            &checkout.path
        }
    };

    let sess_dir = ScratchDir(root.join(format!("tool-eval-{nonce}")));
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
    let process_mark = ProcessMark::new(&engine.data_dir, &format!("eval-{short_run}-{nonce}"));
    let spec_runtime = prepare_command_spec_runtime(
        sess_dir.path(),
        eval_tree,
        &engine.project_root,
        &engine.data_dir,
        &engine.host_paths,
        cmd_spec,
        config,
        engine.external_sandbox,
        active_policy.as_ref(),
        existing_secrets,
    )
    .await
    .map_err(|failure| {
        format!(
            "cannot prepare command runtime: {}",
            failure.into_text(engine.is_remote_mode())
        )
    })?;
    let mut conf = build_command_confinement(&CommandConfinementInput {
        tree: eval_tree,
        project_root: &engine.project_root,
        git_folder: engine.workspace.git_folder(),
        data_dir: &engine.data_dir,
        session_dir: sess_dir.path(),
        process_mark: &process_mark,
        step_id: Some("tool-eval"),
        writable_tree: true,
        scope: &[],
        config,
        secrets: &spec_runtime.secrets,
        proxy: spec_runtime.proxy.as_ref().map(|p| p.endpoint()),
        localhost: spec_runtime.localhost,
        external_sandbox: engine.external_sandbox,
        helper_binary: crate::exec_loop::confinement::resolve_helper_binary(),
        host_paths: &engine.host_paths,
    })
    .map_err(|e| format!("cannot build confinement: {e}"))?;
    if let Some((_, build)) = &cargo {
        if let std::collections::btree_map::Entry::Vacant(entry) =
            conf.env.entry("CARGO_BUILD_BUILD_DIR".into())
        {
            let dir = build.dir.path();
            entry.insert(dir.display().to_string());
            conf.readable.push(dir.to_owned());
            conf.writable.push(dir.to_owned());
        }
    }
    spec_runtime
        .ca_bundle
        .stage(sess_dir.path(), &mut conf)
        .await
        .map_err(|issue| {
            format!(
                "cannot build confinement: {}",
                LaunchFailure::Refused(issue.into()).into_text(engine.is_remote_mode())
            )
        })?;
    let res = run_confined_command(
        &conf,
        cmd,
        &process_mark,
        config.run.limits.judgment_timeout(),
        effective_inline_limit(&config.run),
        &spec_runtime.redactor,
        spec_runtime.proxy.as_ref(),
    )
    .await;
    drop(spec_runtime.proxy);

    match res {
        Ok(outcome) => {
            if let Some((batch, build)) = cargo {
                batch.cargo = Some(build);
            }
            let put_res = engine
                .blobs
                .put(outcome.full_output().as_bytes(), MAX_STORED_OUTPUT_BYTES);
            let output_digest = put_res.ok();
            let unavailable = yunta_exec::judge::unavailable_command(outcome.exit_code);
            Ok(CommandEvalOutcome {
                passed: outcome.passed,
                exit_code: outcome.exit_code.filter(|_| unavailable.is_none()),
                distilled: if let Some(reason) = unavailable {
                    reason
                } else if outcome.exit_code.is_none() {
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
    /// What it changed outside the plan and cannot leave as it is.
    owed: Owed,
    touched_protected: Vec<String>,
    silencers: Vec<String>,
}

/// Projects outside Git use a null base. A missing checkout with a real base
/// still requires an audit and must fail if that audit cannot run.
pub(super) fn has_checkout(tree: &Path, base: &str) -> bool {
    base.bytes().any(|b| b != b'0') || tree.join(".git").exists()
}

/// Shared tree-audit helper used by both closing judgment and the live `check` tool.
#[allow(clippy::too_many_arguments)]
async fn audit_tree_against_policy(
    workspace: &yunta_workspace::manager::WorktreeManager,
    tree: &Path,
    base_commit: &str,
    config: &RunConfig,
    outside: &Outside,
    record: &OutsideRecord,
    repairs: bool,
    current_task: Option<&PlanStep>,
    accepted_spec: Option<&SpecDocument>,
    spec_protected_files: &[PathBuf],
    closed_tasks: &super::tasks::ClosedTasks,
    approved_judge_paths: &BTreeSet<String>,
) -> Option<AuditedTree> {
    let (unchanged_spec_files, mut tampered_spec_files) =
        classify_spec_files(tree, current_task, accepted_spec).await;
    if let Some(path) = closed_tasks.changed_proof(tree, accepted_spec) {
        tampered_spec_files.push(path);
    }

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

    let changed: Vec<String> = audit
        .modified_files
        .iter()
        .chain(audit.untracked_files.iter())
        .cloned()
        .collect();
    let mut touched_protected: Vec<String> = changed
        .iter()
        .filter(|p| {
            if unchanged_spec_files.contains(p.as_str()) {
                return false;
            }
            // Only a scope that a person wrote gives a step the instructions of a folder.
            let is_given = !outside.scope.needs_leave_for(p);
            if is_rule_of_a_run(p) || (is_closed_to_all(p) && !is_given) {
                return true;
            }
            audit.touched_protected.contains(p)
                && (is_closed_to_all(p)
                    || path_matches_pattern_list(p, &uncond_patterns)
                    || !path_matches_pattern_list(p, &approved_list))
        })
        .cloned()
        .collect();
    for tampered in tampered_spec_files {
        if !touched_protected.contains(&tampered) {
            touched_protected.push(tampered);
        }
    }
    // Nobody can say yes to a protected file, so it owes no reason: it goes back.
    let may_stay = changed.iter().filter(|file| {
        !unchanged_spec_files.contains(file.as_str()) && !touched_protected.contains(file)
    });
    let may_stay: Vec<String> = may_stay.cloned().collect();
    let owed = outside.owes(&may_stay, record, tree, repairs);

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
        owed,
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
    outside: &Outside,
    repairs: bool,
    writes_tree: bool,
    current_task: Option<&PlanStep>,
    plan_self_tasks: Option<&PlanDocument>,
    accepted_spec: Option<&SpecDocument>,
    closed_task_guards: &super::tasks::ClosedTasks,
    spec_protected_files: &[PathBuf],
    node_criteria: &[NodeCriterion],
    approved_judge_paths: &BTreeSet<String>,
    filter: Option<&str>,
) -> Result<Value, String> {
    let run_events = engine.events_for_run(run_id).unwrap_or_default();
    let accepted_contested = criterion_evidence(&run_events, checked, node).waived;
    let mut specs = Vec::new();
    let mut gone_checks = Vec::new();
    let mut expect_checks = Vec::new();
    if let Some(t) = current_task {
        specs.extend(task_check_specs(t, &config.run, accepted_spec));
        gone_checks.extend(task_gone_specs(t));
    } else if let Some(plan) = plan_self_tasks {
        for t in &plan.steps {
            specs.extend(task_check_specs(t, &config.run, accepted_spec));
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
                requires_base_proof: false,
                ..CheckSpec::default()
            }),
            NodeCriterion::Run { run, proves, .. } => {
                if let Some(def) = config.run.commands.get(run) {
                    specs.push(CheckSpec {
                        id: format!("{node}:c{}", idx + 1),
                        proves: proves.clone(),
                        command: def.cmd.clone(),
                        is_guard: false,
                        is_compile_fast_fail: false,
                        requires_base_proof: false,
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
        for g in &config.run.guards {
            if let Some(def) = config.run.commands.get(g) {
                specs.push(CheckSpec {
                    id: format!("guard:{g}"),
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
    }
    specs.retain(|s| {
        is_non_contestable_criterion(&s.id, s.is_guard) || !accepted_contested.contains(&s.id)
    });
    gone_checks.retain(|(id, _, _, _)| !accepted_contested.contains(id));
    expect_checks.retain(|(id, _, _, _)| !accepted_contested.contains(id));
    if writes_tree {
        closed_task_guards.append_guards(
            &config.run,
            accepted_spec,
            &accepted_contested,
            &mut specs,
            &mut gone_checks,
        );
    }
    if let Some(f) = filter {
        specs.retain(|s| s.id == f || s.proves.contains(f));
        gone_checks.retain(|(id, _, _, proves)| id == f || proves.contains(f));
        expect_checks
            .retain(|(id, _, raw, proves)| id == f || proves.contains(f) || raw.contains(f));
    }

    let AuditedTree {
        owed,
        touched_protected,
        silencers,
        ..
    } = if writes_tree && has_checkout(tree, base_commit) {
        let outside = outside.with_its_plan(plan_self_tasks);
        audit_tree_against_policy(
            &engine.workspace,
            tree,
            base_commit,
            &config.run,
            &outside,
            &OutsideRecord::of(&run_events, &outside.asker),
            repairs,
            current_task,
            accepted_spec,
            spec_protected_files,
            closed_task_guards,
            approved_judge_paths,
        )
        .await
        .ok_or_else(|| "Cannot inspect the checkout for a live check".to_string())?
    } else {
        AuditedTree {
            changed: Vec::new(),
            owed: Owed::default(),
            touched_protected: Vec::new(),
            silencers: Vec::new(),
        }
    };

    let mut verdicts = Vec::new();
    let mut passed = owed.is_empty() && touched_protected.is_empty() && silencers.is_empty();
    if !specs.is_empty() && touched_protected.is_empty() {
        let short_run = short_run_id(run_id);
        let nonce = next_temp_nonce();
        let sess_dir = ScratchDir(
            engine
                .data_dir
                .join("r")
                .join(short_run)
                .join(format!("live-check-{nonce}")),
        );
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
            &engine.workspace,
            &engine.data_dir,
            &engine.host_paths,
            sess_dir.path(),
            &ProcessMark::new(&engine.data_dir, &format!("chk-{short_run}-{nonce}")),
            Some("check"),
            config,
            engine.external_sandbox,
            active_policy.as_ref(),
            existing_secrets,
            Some(&env_bindings),
            config.run.limits.judgment_timeout(),
            0,
        )
        .await
        .map_err(|failure| failure.into_text(engine.is_remote_mode()))?;
        passed = passed && report.passed;
        for v in report.verdicts {
            verdicts.push(json!({
                "id": v.id,
                "proves": v.proves,
                "status": v.status,
                "cause": v.cause,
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
        "out_of_scope": owed.files(),
        "outside_plan": owed.says(),
        "touched_protected": touched_protected,
        "silencers": silencers,
    }))
}

/// A proof runs against its base with only the declared files from the candidate.
/// Task sessions use their assigned environment. Delivery and queue checks get
/// fresh environments independent of both the writer and candidate judgment.
pub(crate) struct ProofBase<'a> {
    pub run_id: &'a RunId,
    pub config: &'a Config,
    pub commit: &'a str,
    pub candidate: &'a Path,
}

#[derive(Debug, thiserror::Error)]
enum ProofError {
    #[error("A base proof requires a Git checkout")]
    MissingCheckout,
    #[error(transparent)]
    Checkout(#[from] yunta_workspace::git::WorkspaceError),
    #[error("{}", .0.problem)]
    Check(#[from] ProtocolError),
    /// The proof's launch was refused before it started: its step fails with the issue, so no
    /// caller shows this as text.
    #[error("the proof could not launch: {}", .0.code())]
    Refused(LaunchIssue),
}

impl From<LaunchFailure> for ProofError {
    fn from(failure: LaunchFailure) -> Self {
        match failure {
            LaunchFailure::Refused(issue) => Self::Refused(issue),
            LaunchFailure::Engine(err) => Self::Check(err),
        }
    }
}

/// Why a pending proof does not hold on the base.
pub(crate) enum UnprovenProof {
    /// The base verdict does not prove the change, or the check could not run there.
    Unproven(String),
    /// The check's launch was refused before it started.
    Refused(LaunchIssue),
}

impl ProofBase<'_> {
    async fn check(
        &self,
        engine: &Engine,
        spec: &CheckSpec,
        files: &[String],
        task_step: Option<&StepId>,
    ) -> Result<JudgmentReport, ProofError> {
        if self.commit.is_empty() || !self.candidate.join(".git").exists() {
            return Err(ProofError::MissingCheckout);
        }
        let nonce = next_temp_nonce();
        let short = short_run_id(self.run_id);
        let jt = engine.workspace().prepare_proof_tree(
            &format!("proof-{short}-{nonce}"),
            self.commit,
            None,
            Some(self.candidate),
            files,
            &[],
            &self.config.run.workspace.warm,
        )?;
        let jt = engine.workspace().temporary(jt);
        let result = async {
            let lease = match (task_step, spec.environment.as_deref()) {
                (None, Some(name)) => {
                    let name = yunta_domain::id::EnvName::parse(name).map_err(|err| {
                        tracing::warn!(%name, error = %err, "invalid environment name in proof check");
                        LaunchFailure::Engine(
                            ProtocolError::invalid("environment", "the environment name is invalid")
                                .with_fix("Use a valid environment name in the check configuration."),
                        )
                    })?;
                    Some(
                        Box::pin(crate::environments::provision_virgin_envs_for_delivery(
                            engine,
                            self.run_id,
                            self.config,
                            &[name],
                            &jt.path,
                            nonce,
                        ))
                        .await?,
                    )
                }
                _ => None,
            };
            let bindings = match &lease {
                Some(l) => Some((l.sandbox_endpoints.clone(), l.env_vars.clone())),
                None => task_step.map(|_| engine.active_run_env_bindings(self.run_id)),
            };
            let sess_dir = ScratchDir(
                engine
                    .data_dir()
                    .join("r")
                    .join(short)
                    .join(format!("proof-judge-{nonce}")),
            );
            let report = Box::pin(judge_specs_with_command_specs(
                engine,
                JudgmentPhase::Proof,
                std::slice::from_ref(spec),
                &jt.path,
                sess_dir.path(),
                &ProcessMark::new(engine.data_dir(), &format!("pf-{short}-{nonce}")),
                task_step.map(StepId::as_str),
                self.config,
                bindings.as_ref(),
                self.config.run.limits.judgment_timeout(),
                u64::try_from(jt.clone_duration.as_millis()).unwrap_or(0),
            ))
            .await;
            if let Some(lease) = lease {
                crate::environments::release_virgin_envs(engine, &lease.stack_ids).await;
            }
            report
        }
        .await;
        result.map_err(ProofError::from)
    }

    /// An approved proposal implemented outside a task session has no closing
    /// judgment. Only a conclusive failure on the overlaid base supplies proof.
    pub(crate) async fn verify_pending(
        &self,
        engine: &Engine,
        pending: &[(CheckSpec, Vec<String>)],
    ) -> Result<(), UnprovenProof> {
        for (spec, files) in pending {
            let report = match self.check(engine, spec, files, None).await {
                Ok(report) => report,
                Err(ProofError::Refused(issue)) => return Err(UnprovenProof::Refused(issue)),
                Err(err) => {
                    return Err(UnprovenProof::Unproven(format!(
                        "Cannot check {} on the base: {err}",
                        spec.id
                    )))
                }
            };
            match report.verdicts.as_slice() {
                [v] if v.status == CheckStatus::Red => {}
                [v] if v.status == CheckStatus::Green => return Err(UnprovenProof::Unproven(format!(
                    "{} passes on the base with its proof files. The proof must distinguish the change.",spec.id))),
                [v] => return Err(UnprovenProof::Unproven(format!("{} has no base verdict: {}",spec.id, v.cause.as_deref().unwrap_or(&v.distilled_output)))),
                _ => return Err(UnprovenProof::Unproven(format!("Missing base verdict for {}",spec.id))),
            }
        }
        Ok(())
    }
}

/// The review and both judgments address the same command by the same ID.
pub(crate) fn proof_checks<'a>(
    task: &'a yunta_domain::id::TaskId,
    proof: &'a yunta_domain::document::TaskSpec,
) -> impl Iterator<Item = CheckSpec> + 'a {
    proof
        .tests
        .iter()
        .enumerate()
        .map(move |(index, test)| CheckSpec {
            id: format!("spec:{task}:t{}", index + 1),
            proves: test.proves.clone(),
            command: test.cmd.clone(),
            is_guard: false,
            is_compile_fast_fail: false,
            requires_base_proof: true,
            ..CheckSpec::default()
        })
}

pub(crate) fn task_check_specs(
    task: &PlanStep,
    config: &RunConfig,
    accepted_spec: Option<&SpecDocument>,
) -> Vec<CheckSpec> {
    task_checks_with_files(task, config, accepted_spec)
        .into_iter()
        .map(|(s, _)| s)
        .collect()
}

fn task_proof_specs(
    task: &PlanStep,
    config: &RunConfig,
    accepted_spec: Option<&SpecDocument>,
) -> Vec<(CheckSpec, Vec<String>)> {
    task_checks_with_files(task, config, accepted_spec)
        .into_iter()
        .filter(|(s, _)| !s.is_guard)
        .collect()
}

pub(super) fn task_checks_with_files(
    task: &PlanStep,
    config: &RunConfig,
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
            } => out.push((
                CheckSpec {
                    id: format!("task:{}:c{}", task.id, idx + 1),
                    proves: proves.clone(),
                    command: cmd.clone(),
                    is_guard: *guard,
                    is_compile_fast_fail: false,
                    requires_base_proof: !proof.is_empty(),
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
            } => {
                if let Some(def) = config.commands.get(run) {
                    out.push((
                        CheckSpec {
                            id: format!("task:{}:c{}", task.id, idx + 1),
                            proves: proves.clone(),
                            command: def.cmd.clone(),
                            is_guard: *guard,
                            is_compile_fast_fail: false,
                            requires_base_proof: !proof.is_empty(),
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
            out.extend(proof_checks(&task.id, tspec).map(|check| (check, files.clone())));
        }
    }
    out
}

/// Classifies engine-materialized `spec` proof files for `current_task` into unchanged files
/// (matching the accepted [`SpecDocument`] byte-for-byte, exempt from self-blocking protected/scope
/// audits) and tampered or missing files (which must fail with `Failure::Protected`).
async fn classify_spec_files(
    tree: &Path,
    current_task: Option<&PlanStep>,
    accepted_spec: Option<&SpecDocument>,
) -> (BTreeSet<String>, Vec<String>) {
    let mut unchanged = BTreeSet::new();
    let mut tampered = Vec::new();
    if let (Some(task), Some(spec)) = (current_task, accepted_spec) {
        if let Some(tspec) = spec.tasks.get(&task.id) {
            for f in &tspec.files {
                let rel = f.path.clone();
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

pub(crate) fn task_gone_specs(task: &PlanStep) -> Vec<(String, String, String, String)> {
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
    use yunta_domain::outside_plan::{AskedUnder, Asker, Leeway, StepScope};

    use super::*;

    /// A repository with one commit of these files, and what audits it.
    struct Audited {
        _tmp: tempfile::TempDir,
        repo: PathBuf,
        base_commit: String,
        workspace: yunta_workspace::manager::WorktreeManager,
    }

    impl Audited {
        fn new(files: &[&str]) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().join("repo");
            std::fs::create_dir(&repo).unwrap();
            let path_var = yunta_testkit::host::path_var();
            let git = yunta_workspace::git::HermeticGit::new(tmp.path().join("scratch"), &path_var)
                .unwrap();
            git.run(&repo, &["init", "-b", "main"]).unwrap();
            let mut audited = Self {
                repo: repo.clone(),
                base_commit: String::new(),
                workspace: yunta_workspace::manager::WorktreeManager::new(
                    repo.clone(),
                    tmp.path().join("trees"),
                    &path_var,
                )
                .unwrap(),
                _tmp: tmp,
            };
            audited.write(files, "// base\n");
            git.commit_all(&repo, "init").unwrap();
            let head = git.run(&repo, &["rev-parse", "HEAD"]).unwrap();
            audited.base_commit = head.stdout.trim().to_string();
            audited
        }

        fn write(&self, files: &[&str], text: &str) {
            for file in files {
                let path = self.repo.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
        }

        async fn audit(&self, scope: StepScope) -> AuditedTree {
            let outside = Outside {
                asker: Asker {
                    node: NodePath::parse("build").unwrap(),
                    task: None,
                    plan: AskedUnder::Accepted(None),
                },
                scope,
                leeway: Leeway::default(),
            };
            audit_tree_against_policy(
                &self.workspace,
                &self.repo,
                &self.base_commit,
                &Config::default().run,
                &outside,
                &OutsideRecord::default(),
                false,
                None,
                None,
                &[],
                &Default::default(),
                &BTreeSet::new(),
            )
            .await
            .expect("audit should succeed")
        }
    }

    fn owned(places: &[&str]) -> Vec<String> {
        places.iter().map(ToString::to_string).collect()
    }

    #[tokio::test]
    async fn audit_tree_enforces_level0_nonrecursive_test_paths_ceiling() {
        let files = ["tests/repro.rs", "tests/sub/deep.rs"];
        let tree = Audited::new(&files);
        // Agent edits both `tests/repro.rs` (allowed by `tests/*`) and `tests/sub/deep.rs`
        // (matched by literal directory prefix `tests/sub`, but OUTSIDE non-recursive `tests/*`).
        tree.write(&files, "// updated\n");

        let scope = StepScope::of_the_workflow(&owned(&["tests/repro.rs", "tests/sub"]), None);
        let audited = tree.audit(scope.only_in(Some(owned(&["tests/*"])))).await;
        assert_eq!(
            audited.owed.shut_out,
            ["tests/sub/deep.rs"],
            "non-recursive Level 0 test_paths `tests/*` must reject `tests/sub/deep.rs` even when session scope includes literal `tests/sub`, and permit `tests/repro.rs`: {:?}",
            audited.owed
        );
        assert_eq!(audited.owed.files(), ["tests/sub/deep.rs"]);
    }

    /// The box closes the settings of tools at the root of the tree, and the audit finds the rest:
    /// a person opens the folders inside it too, and a Mac finds them in any letter case. The scope
    /// of a step about them opens them. A wide one leaves them as any other file it does not name:
    /// the step says why, or puts them back.
    /// Reached by: `crates/domain/src/protected.rs`
    #[tokio::test]
    async fn an_audit_finds_the_settings_of_tools_that_no_scope_names() {
        let tree = Audited::new(&["web/.vscode/tasks.json", "web/main.ts"]);
        let changed = ["web/.vscode/tasks.json", "web/main.ts", "web/.Envrc"];
        tree.write(&changed, "// updated\n");

        let wide = StepScope::of_the_workflow(&owned(&["**"]), None);
        let wide = tree.audit(wide).await;
        assert_eq!(wide.owed.unsaid, ["web/.vscode/tasks.json", "web/.Envrc"]);
        assert_eq!(wide.touched_protected, [""; 0]);
        let about_them = owned(&["web/**", "web/.vscode/**", "web/.Envrc"]);
        let named = tree
            .audit(StepScope::of_the_workflow(&about_them, None))
            .await;
        assert!(named.owed.is_empty(), "{:?}", named.owed);
        assert_eq!(named.touched_protected, [""; 0]);
    }

    #[cfg(unix)]
    mod criteria {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncReadExt;
        use tokio::net::unix::pipe;
        use tokio::time::timeout;

        struct Checks {
            runtime: EngineRuntimeHandle,
            config: Config,
            base: String,
            _tmp: tempfile::TempDir,
        }

        impl Checks {
            fn new(cargo: &str) -> Self {
                let tree = Audited::new(&["tracked"]);
                tree.write(&["Cargo.toml"], "[workspace]\n");
                tree.write(&[".gitignore"], "target/\n*.tmp\n");
                let base = tree
                    .workspace
                    .git()
                    .commit_all(&tree.repo, "Cargo project")
                    .unwrap()
                    .unwrap();
                let root = tree._tmp.path();
                let host = yunta_testkit::host::host_paths(root.join("home"));
                let stub = host.home.join(".local/bin/cargo");
                std::fs::write(&stub, format!("#!/bin/sh\nset -eu\n{cargo}\n")).unwrap();
                std::fs::set_permissions(stub, std::fs::Permissions::from_mode(0o700)).unwrap();
                let engine = Engine::open(
                    tree.repo,
                    root.join("person"),
                    root.join("data"),
                    Arc::new(yunta_forge::port::InMemoryForge::new()),
                    Arc::new(|| yunta_domain::id::Timestamp::from_millis(1_750_000_000_000)),
                    true,
                    host,
                )
                .unwrap();
                Self {
                    runtime: engine.runtime_handle(),
                    config: Config::default(),
                    base,
                    _tmp: tree._tmp,
                }
            }

            async fn run(&self, cmd: &str, target: CommandEvalTarget<'_>) {
                let result = eval_criterion_command(
                    &self.runtime,
                    &RunId::example(),
                    &self.config,
                    &self.runtime.project_root,
                    &self.base,
                    cmd,
                    None,
                    target,
                )
                .await
                .unwrap();
                assert!(result.passed, "{cmd}: {result:?}");
            }

            fn has_scratch(&self, prefix: &str) -> bool {
                let root = self
                    .runtime
                    .data_dir
                    .join("r")
                    .join(short_run_id(&RunId::example()));
                std::fs::read_dir(root).unwrap().any(|entry| {
                    entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(prefix)
                })
            }
        }

        /// Every criterion starts with a fresh tree. Cargo alone shares its intermediate files
        /// across commands in one batch, never the final artifacts or an unrelated target file.
        /// Reached by: `crates/workspace/src/manager.rs`, `crates/domain/src/shell.rs`
        #[tokio::test]
        async fn only_cargo_checks_in_one_batch_share_compiler_intermediates() {
            let mut checks = Checks::new(
                r#"
case "$1" in
    build)
        test ! -e target
        if [ -n "${CARGO_BUILD_BUILD_DIR:-}" ]; then
            test ! -e "$CARGO_BUILD_BUILD_DIR/artifact"
            touch "$CARGO_BUILD_BUILD_DIR/artifact"
            mkdir "$CARGO_BUILD_BUILD_DIR/readonly"
            touch "$CARGO_BUILD_BUILD_DIR/readonly/file"
            chmod a-w "$CARGO_BUILD_BUILD_DIR/readonly"
        fi
        mkdir -p target/debug sub/target
        touch target/debug/artifact target/web-dist sub/target/artifact marker.tmp untracked
        echo dirty > tracked
        git init -q nested
        ;;
    check)
        test -f proof
        test -z "${CARGO_BUILD_BUILD_DIR:-}"
        test ! -e target
        mkdir target
        touch target/proof
        ;;
    xtask)
        test ! -e target
        test -f "$CARGO_BUILD_BUILD_DIR/artifact"
        test "$(cat tracked)" = "// base"
        for file in marker.tmp untracked sub/target nested proof target/proof; do
            test ! -e "$file"
        done
        ;;
esac"#,
            );
            let mut batch = BaseChecks::default();
            checks
                .run("cargo build", CommandEvalTarget::Base(&mut batch))
                .await;
            checks
                .run(
                    "cargo check",
                    CommandEvalTarget::ProofOverBase {
                        files: vec![("proof".into(), "test".into())],
                    },
                )
                .await;
            checks
                .run("test ! -e target", CommandEvalTarget::Base(&mut batch))
                .await;
            checks
                .run("cargo build && true", CommandEvalTarget::Base(&mut batch))
                .await;
            checks
                .run("cargo xtask quick", CommandEvalTarget::Base(&mut batch))
                .await;
            checks
                .run(
                    "cargo build",
                    CommandEvalTarget::Base(&mut BaseChecks::default()),
                )
                .await;
            checks.config.run.workspace.warm.push("target".into());
            checks
                .run("cargo build", CommandEvalTarget::Base(&mut batch))
                .await;
            assert!(!checks.has_scratch("tool-eval-"));
            assert!(checks.has_scratch("tool-build-"));
            drop(batch);
            assert!(!checks.has_scratch("tool-build-"));
            assert!(checks.runtime.workspace.list_trees().unwrap().is_empty());
        }

        /// The child keeps a pipe open until it exits. Cancelling its check closes the pipe,
        /// removes scratch and releases the checkout even while the batch still exists.
        /// Reached by: `crates/exec/src/command.rs`, `crates/sandbox/src/process.rs`, `crates/workspace/src/manager.rs`
        #[tokio::test]
        async fn cancelling_a_check_stops_the_child_and_discards_its_partial_build() {
            let checks = Checks::new(
                r#"
if [ "$1" = build ]; then touch "$CARGO_BUILD_BUILD_DIR/artifact"; exit 0; fi
test -f "$CARGO_BUILD_BUILD_DIR/artifact"
exec 3>"$HOME/ready"
printf R >&3
exec cat "$HOME/hold""#,
            );
            let home = &checks.runtime.host_paths.home;
            let ready = home.join("ready");
            for fifo in [&ready, &home.join("hold")] {
                nix::unistd::mkfifo(fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
            }
            let mut reader = pipe::OpenOptions::new().open_receiver(&ready).unwrap();
            // Prevent EOF before the child opens its end.
            let sender = pipe::OpenOptions::new().open_sender(&ready).unwrap();
            let mut batch = BaseChecks::default();
            checks
                .run("cargo build", CommandEvalTarget::Base(&mut batch))
                .await;
            let mut check = Box::pin(checks.run("cargo test", CommandEvalTarget::Base(&mut batch)));
            let limit = Duration::from_secs(10);
            tokio::select! {
                () = &mut check => panic!("command exits before cancellation"),
                byte = timeout(limit, reader.read_u8()) => assert_eq!(byte.unwrap().unwrap(), b'R'),
            }
            assert!(checks.has_scratch("tool-eval-"));
            assert_eq!(checks.runtime.workspace.list_trees().unwrap().len(), 1);
            drop(sender);
            drop(check);
            assert_eq!(
                timeout(limit, reader.read(&mut [0]))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
            assert!(!checks.has_scratch("tool-eval-"));
            assert!(!checks.has_scratch("tool-build-"));
            assert!(checks.runtime.workspace.list_trees().unwrap().is_empty());
        }
    }
}
