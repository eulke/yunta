//! Real step executors for tree leasing/release, confined commands, 4-phase delivery
//! judgment, gate opening with diff snapshots, pull requests, and verifiable receipts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use globset::GlobBuilder;
use yunta_domain::check::CheckedWorkflow;
use yunta_domain::config::ReadMode;
use yunta_domain::document::{
    AcceptedDeviation, DocumentKind, FindingsDocument, QuestionsDocument, Receipt, ReceiptSession,
    SpecDocument, TasksDocument,
};
use yunta_domain::event::{
    Actor, CriterionJudgment, CriterionPhase, CriterionVerdict, DecisionKind, DecisionOption,
    DecisionResolutionHow, Event, EventBody, Failure, ReadBinding, RunOutcome, StopReason,
};
use yunta_domain::fold::RunState;
use yunta_domain::id::{
    Digest, NodeId, NodePath, OptionId, OutputName, RunId, Seq, SessionId, StepId, StepKind,
    Timestamp,
};
use yunta_domain::launch::LaunchIssue;
use yunta_domain::meter::Meter;
use yunta_domain::naming::{
    resolve_workspace_names, BranchNamingConfig, NamingContext, WorkspaceNamingConfig,
    WorkspaceVarSpec, WorktreeNamingConfig,
};
use yunta_domain::relay::conversations;
use yunta_domain::spend::Prices;
use yunta_domain::workflow::{NetworkSpec, NodeKind, OutputType, ReadKind};
use yunta_exec::command::run_confined_command;
use yunta_exec::judge::{CheckSpec, CheckStatus, CheckVerdict, JudgmentPhase};
use yunta_forge::port::{CommitCheckSpec, PullRequestSpec};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::usage::amount_alone;
use yunta_sandbox::ca_bundle::CaBundle;
use yunta_sandbox::process::ProcessMark;
use yunta_sandbox::proxy::EgressProxy;
use yunta_store::traits::BlobStore;
use yunta_workspace::lease::LeaseKind;

use crate::engine::Engine;
use crate::exec_loop::confinement::{
    bind_session_proxy_with_policy, build_command_confinement, resolve_declared_secrets,
    unconditional_protected_patterns, CommandConfinementInput, ProxyBindError,
};
use crate::exec_loop::prompt::resolve_scope_patterns;
use crate::exec_loop::{
    compute_run_changed_paths_with_git, effective_inline_limit, is_non_contestable_criterion,
    next_temp_nonce, short_run_id, DEFAULT_CMD_TIMEOUT_SECS, MAX_STORED_OUTPUT_BYTES,
};
use crate::model_views::{models_run, sessions_that_went_on};
use crate::refusal::LaunchFailure;
use crate::tools::validate::path_in_scope_list;
use crate::workflows::sha256_hex;

/// Ensures a run has an active leased worktree (creating one under `worktrees_root` when
/// the project is a git repository) before an agent, tasks, or command node runs.
///
/// When `writable` is `true` and only a `Shared` read lease is currently held, upgrades
/// cleanly by releasing the shared lease(s) before acquiring an `Exclusive` writer lease.
pub fn ensure_run_tree_leased(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    node: &NodePath,
    writable: bool,
) -> Result<(), ProtocolError> {
    if engine.run_worktree_path(run_id).is_some() && !state.active_leases.is_empty() {
        let has_live_lease = if writable {
            engine.has_exclusive_lease(run_id)
        } else {
            engine.has_active_lease(run_id)
        };
        if has_live_lease {
            return Ok(());
        }
        execute_release_tree(engine, run_id, state)?;
    }
    if !engine.project_root().join(".git").exists() {
        return Ok(());
    }
    execute_lease_tree(engine, run_id, state, node, writable)
}

/// Executes `Step::LeaseTree`: prepares a real named worktree (and branch) under
/// `worktrees_root`, acquires the lease in [`yunta_workspace::manager::WorktreeManager::leases`],
/// and appends `TreeLeased` + `BranchBound`.
pub fn execute_lease_tree(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    node: &NodePath,
    writable: bool,
) -> Result<(), ProtocolError> {
    let lid = engine.next_lease_id();
    let existing_tree = engine.run_worktree_path(run_id);

    let (tree_path, newly_bound_branch) = if let Some(path) = existing_tree.filter(|p| p.is_dir()) {
        (path, None)
    } else {
        let project_slug = engine
            .project_root()
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("repo")
            .to_string();
        let workflow_name = state
            .workflow
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "run".to_string());
        let naming_vars: BTreeMap<String, WorkspaceVarSpec> = state
            .config
            .workspace
            .vars
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    WorkspaceVarSpec {
                        from: None,
                        map: BTreeMap::new(),
                        default: Some(v.clone()),
                        expr: None,
                    },
                )
            })
            .collect();
        let naming_cfg = WorkspaceNamingConfig {
            vars: naming_vars,
            branch: BranchNamingConfig {
                template: state.config.workspace.branch_template.clone(),
                edit_template: Some(state.config.workspace.edit_branch_template.clone()),
                ..BranchNamingConfig::default()
            },
            worktree: WorktreeNamingConfig {
                rel_path: state.config.workspace.worktree_template.clone(),
                ..WorktreeNamingConfig::default()
            },
        };
        let naming_ctx = NamingContext {
            project_slug,
            workflow_name,
            run_id: run_id.to_string(),
            edit_id: None,
            work_item_key: state.inputs.get("work_item_id").cloned(),
            work_item_title: state
                .inputs
                .get("work_item_title")
                .or_else(|| state.inputs.get("request"))
                .cloned(),
            work_item_issue_type: state.inputs.get("issue_type").cloned(),
        };
        let local_branches: BTreeSet<String> = engine
            .workspace()
            .local_branches()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let resolved =
            resolve_workspace_names(&naming_cfg, &naming_ctx, &local_branches, &BTreeSet::new())
                .map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("naming"), e.to_string())
                })?;

        let commit = if state.head_commit.is_empty() {
            state.base_sha.as_str()
        } else {
            state.head_commit.as_str()
        };
        let (prepared, bound_branch) = if engine.project_root().join(".git").exists() {
            let p = engine
                .workspace()
                .prepare_named_run_tree(
                    &resolved.worktree_rel_path,
                    commit,
                    Some(&resolved.branch_name),
                )
                .map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("workspace"), e.to_string())
                })?;
            engine.register_run_worktree(run_id, p.clone(), resolved.branch_name.clone());
            (p, Some(resolved.branch_name))
        } else {
            let p = engine.project_root().to_path_buf();
            engine.register_run_worktree(run_id, p.clone(), resolved.branch_name.clone());
            (p, Some(resolved.branch_name))
        };
        (prepared, bound_branch)
    };

    let lease_kind = if writable {
        LeaseKind::Exclusive
    } else {
        LeaseKind::Shared
    };
    let lease_guard = engine
        .workspace()
        .leases()
        .acquire(
            tree_path.clone(),
            lid.clone(),
            format!("{run_id}:{}", node.as_str()),
            lease_kind,
        )
        .map_err(|e| ProtocolError::new(ErrorCode::Conflict, Some("lease"), e.to_string()))?;
    engine.store_active_lease(run_id, lid.clone(), lease_guard, writable);

    if let Some(branch_name) = newly_bound_branch {
        engine.append_next_event(
            run_id,
            Actor::engine(),
            EventBody::BranchBound {
                branch_name,
                remote: state.config.forge.remote.clone(),
            },
        )?;
    }

    engine.append_next_event(
        run_id,
        Actor::engine(),
        EventBody::TreeLeased {
            lease_id: lid,
            tree: tree_path.to_string_lossy().into_owned(),
            commit: state.head_commit.clone(),
            writable,
            warm: !state.config.workspace.warm.is_empty(),
        },
    )
}

/// Executes `Step::ReleaseTree`: drops active [`yunta_workspace::lease::TreeLease`] guards
/// and emits `TreeReleased`.
pub fn execute_release_tree(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
) -> Result<(), ProtocolError> {
    let tree_label = engine
        .run_worktree_path(run_id)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("run-{run_id}"));
    for lid in state.active_leases.clone() {
        engine.release_active_lease(run_id, &lid);
        engine.append_next_event(
            run_id,
            Actor::engine(),
            EventBody::TreeReleased {
                lease_id: lid,
                tree: tree_label.clone(),
            },
        )?;
    }
    Ok(())
}

/// Executes `Step::RunCommand` inside real OS confinement with `.git`/`.yunta`/`$HOME`
/// isolation and records exact exit code and stored output digest on failure.
pub async fn execute_run_command(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    checked: &CheckedWorkflow,
    step: &StepId,
    node: NodePath,
    visit: u32,
) -> Result<(), ProtocolError> {
    let base_commit = state.head_commit.clone();

    let wf_node = checked.workflow.nodes.get(&node.leaf());
    let cmd_node = wf_node.and_then(|n| match &n.kind {
        NodeKind::Command(c) => Some(c),
        _ => None,
    });

    let cmd_def = cmd_node
        .and_then(|c| c.run.as_ref())
        .and_then(|(_, cmd_name)| state.config.commands.get(cmd_name));
    let cmd_str = cmd_node
        .and_then(|c| {
            if let Some((_, script)) = &c.script {
                Some(script.clone())
            } else {
                cmd_def.map(|def| def.cmd.clone())
            }
        })
        .unwrap_or_else(|| "true".to_string());

    let writable =
        cmd_node.is_some_and(|c| c.permissions == yunta_domain::workflow::PermissionsMode::Edit);
    ensure_run_tree_leased(engine, run_id, state, &node, writable)?;
    let tree = engine.resolve_tree_for_run(run_id);

    let (context_sections, read_bindings) =
        if let Some(cnode) = cmd_node.filter(|c| !c.context.is_empty()) {
            let events = engine.events_for_run(run_id)?;
            let sections = crate::exec_loop::prompt::resolve_context_reads(
                engine,
                run_id,
                state,
                &events,
                checked,
                &tree,
                &cnode.context,
                None,
            )
            .await;
            let bindings = collect_command_read_bindings(state, checked, &cnode.context);
            (sections, bindings)
        } else {
            (String::new(), Vec::new())
        };

    engine.append_next_event(
        run_id,
        Actor::engine(),
        EventBody::NodeStarted {
            node: node.clone(),
            visit,
            base_commit,
            reads: read_bindings,
            owed_by_route: None,
            run_changed_digest: None,
        },
    )?;
    let merged_network = match (
        cmd_node.and_then(|c| c.network.as_ref()),
        cmd_def.map(|d| d.network.as_slice()).unwrap_or(&[]),
    ) {
        (Some(NetworkSpec::None), _) => Some(NetworkSpec::None),
        (Some(NetworkSpec::Open), _) => Some(NetworkSpec::Open),
        (Some(NetworkSpec::Hosts(node_hosts)), def_hosts) => {
            if def_hosts
                .iter()
                .any(|h| h.trim().eq_ignore_ascii_case("open"))
            {
                Some(NetworkSpec::Open)
            } else {
                let mut combined = node_hosts.clone();
                for h in def_hosts {
                    if !combined.contains(h) {
                        combined.push(h.clone());
                    }
                }
                Some(NetworkSpec::Hosts(combined))
            }
        }
        (None, def_hosts) if !def_hosts.is_empty() => {
            if def_hosts
                .iter()
                .any(|h| h.trim().eq_ignore_ascii_case("open"))
            {
                Some(NetworkSpec::Open)
            } else {
                Some(NetworkSpec::Hosts(def_hosts.to_vec()))
            }
        }
        (None, _) => None,
    };
    let mut merged_secrets = cmd_node.map(|c| c.secrets.clone()).unwrap_or_default();
    if let Some(def) = cmd_def {
        for s in &def.secrets {
            if !merged_secrets.contains(s) {
                merged_secrets.push(s.clone());
            }
        }
    }
    let active_policy = engine.active_policy();
    let redaction_patterns = active_policy
        .as_ref()
        .map_or(&[][..], |p| p.redaction_patterns.as_slice());
    // An issue that stops the command before it starts fails the visit, and the step's failure
    // decision shows each issue with its fix.
    let refused = |issues: Vec<LaunchIssue>| {
        engine.append_next_event(
            run_id,
            Actor::engine(),
            EventBody::NodeFailed {
                node: node.clone(),
                visit,
                failure: Failure::LaunchRefused { issues },
                retry_at: None,
            },
        )
    };
    let launch_config = match engine.run_launch_config(state) {
        Ok(config) => config,
        Err(crate::engine::HostConfigError::Layer { layer, .. }) => {
            return refused(vec![layer.into()])
        }
        Err(err) => return Err(err.into()),
    };
    let mut issues: Vec<LaunchIssue> = Vec::new();
    let secrets = resolve_declared_secrets(&launch_config, engine.host_paths(), &merged_secrets)
        .unwrap_or_else(|issue| {
            issues.push(issue.into());
            BTreeMap::new()
        });
    let ca_bundle = if matches!(
        merged_network,
        Some(NetworkSpec::Open | NetworkSpec::Hosts(_))
    ) {
        crate::trust::load_ca_bundle(
            &launch_config.host,
            engine.host_paths(),
            engine.data_dir(),
            &[engine.project_root(), &tree],
        )
        .unwrap_or_else(|issue| {
            issues.push(issue.into());
            CaBundle::default()
        })
    } else {
        CaBundle::default()
    };
    if !issues.is_empty() {
        return refused(issues);
    }
    engine.remember_redaction_secrets(secrets.values().cloned());
    let mut redaction_vals = engine.collect_redaction_secrets();
    redaction_vals.extend(secrets.values().cloned());

    let timeout = wf_node
        .and_then(|n| n.common.timeout)
        .map(|d| Duration::from_secs(d.0.max(1)))
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_CMD_TIMEOUT_SECS));

    let cmd_nonce = next_temp_nonce();
    let sess_dir = engine
        .data_dir()
        .join("r")
        .join(short_run_id(run_id))
        .join(format!(
            "cmd-{}-{visit}-{cmd_nonce}",
            sanitize_dir_token(node.as_str())
        ));
    tokio::fs::create_dir_all(&sess_dir)
        .await
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;

    let proxy = match bind_session_proxy_with_policy(
        &sess_dir,
        super::confinement::proxy_password()?,
        None,
        merged_network.as_ref(),
        &launch_config,
        &[],
        engine.is_external_sandbox(),
        active_policy.as_ref(),
    )
    .await
    {
        Ok(proxy) => proxy,
        Err(ProxyBindError::Refused(issue)) => {
            // best-effort: the command never ran, so its fresh directory holds nothing.
            let _ = tokio::fs::remove_dir_all(&sess_dir).await;
            return refused(vec![issue.into()]);
        }
        Err(ProxyBindError::Bind(detail)) => {
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("proxy"),
                detail,
            ))
        }
    };
    let proxy_credentials: Vec<_> = proxy
        .iter()
        .flat_map(EgressProxy::redaction_values)
        .collect();
    redaction_vals.extend(proxy_credentials.iter().cloned());
    let redactor =
        yunta_sandbox::env::SecretRedactor::with_patterns(redaction_vals, redaction_patterns);
    let proxy_ep = proxy.as_ref().map(|p| p.endpoint().clone());

    let run_res: Result<_, LaunchFailure> = async {
        let run_changed_before = if writable && tree.join(".git").exists() {
            let git = engine.workspace().git().clone();
            let tree_for_git = tree.clone();
            let base_for_git = state.base_sha.clone();
            tokio::task::spawn_blocking(move || {
                compute_run_changed_paths_with_git(&git, &tree_for_git, &base_for_git)
            })
            .await
            .unwrap_or_default()
        } else {
            Vec::new()
        };
        let helper = super::confinement::resolve_helper_binary();
        // Several commands in one run can share a visit number.
        let process_mark = ProcessMark::new(
            engine.data_dir(),
            &format!("cmd-{run_id}-{visit}-{}", next_temp_nonce()),
        );
        let mut conf = build_command_confinement(&CommandConfinementInput {
            tree: &tree,
            project_root: engine.project_root(),
            data_dir: engine.data_dir(),
            session_dir: &sess_dir,
            process_mark: &process_mark,
            step_id: Some(step.as_str()),
            writable_tree: writable,
            config: &launch_config,
            secrets: &secrets,
            proxy: proxy_ep.as_ref(),
            external_sandbox: engine.is_external_sandbox(),
            helper_binary: helper,
            host_paths: engine.host_paths(),
        })
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("sandbox"), e.to_string()))?;
        let (run_env_eps, run_env_vars) = engine.active_run_env_bindings(run_id);
        super::confinement::apply_env_endpoints(&mut conf, &run_env_eps, &run_env_vars);
        ca_bundle
            .stage(&sess_dir, &mut conf)
            .await
            .map_err(|issue| LaunchFailure::Refused(issue.into()))?;

        if !context_sections.is_empty() {
            let ctx_path = sess_dir.join("context.md");
            tokio::fs::write(&ctx_path, context_sections.as_bytes())
                .await
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
            #[cfg(unix)]
            {
                use std::fs::Permissions;
                use std::os::unix::fs::PermissionsExt;
                // best-effort: mark materialized command context file read-only inside session dir.
                let _ = tokio::fs::set_permissions(&ctx_path, Permissions::from_mode(0o444)).await;
            }
            conf.protected.push(ctx_path.clone());
            conf.env
                .insert("YUNTA_CONTEXT".to_string(), ctx_path.display().to_string());
        }

        let declared_outputs: BTreeMap<OutputName, OutputType> = cmd_node
            .map(|c| c.outputs.iter().map(|(k, v)| (k.clone(), *v)).collect())
            .unwrap_or_default();
        let outputs_path = if declared_outputs.is_empty() {
            None
        } else {
            // Drop the scratch file on success, rejection, command failure or timeout.
            let p = tempfile::TempPath::try_from_path(sess_dir.join("outputs.json")).map_err(
                |err| ProtocolError::new(ErrorCode::Internal, Some("io"), err.to_string()),
            )?;
            conf.env
                .insert("YUNTA_OUTPUTS".to_string(), p.display().to_string());
            Some(p)
        };

        let outcome = run_confined_command(
            &conf,
            &cmd_str,
            &process_mark,
            timeout,
            effective_inline_limit(&state.config),
            &redactor,
        )
        .await
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("exec"), e.to_string()))?;

        Ok((run_changed_before, declared_outputs, outputs_path, outcome))
    }
    .await;

    if let Some(p) = proxy {
        p.close().await;
    }

    let (run_changed_before, declared_outputs, outputs_path, outcome) = match run_res {
        Ok(ran) => ran,
        Err(LaunchFailure::Refused(issue)) => return refused(vec![issue]),
        Err(LaunchFailure::Engine(err)) => return Err(err),
    };

    let combined = format!("{}\n{}", outcome.stdout, outcome.stderr);
    let put_res = engine
        .blobs()
        .put(combined.as_bytes(), MAX_STORED_OUTPUT_BYTES);
    let output_digest = put_res.ok();

    if outcome.passed {
        if writable && tree.join(".git").exists() {
            let scope_patterns = if state.effective_level == Some(0) {
                if state.config.workspace.test_paths.is_empty() {
                    return Err(ProtocolError::refused(
                        "adoption_level_0_test_paths_required",
                        "Adoption Level 0 (repro_only) requires non-empty `workspace.test_paths`",
                    ));
                }
                state.config.workspace.test_paths.clone()
            } else {
                resolve_scope_patterns(
                    cmd_node.and_then(|c| c.scope.as_ref().map(|(_, s)| s)),
                    &state.config,
                    &run_changed_before,
                )
            };
            let mut protected_patterns = unconditional_protected_patterns(&state.config);
            protected_patterns.extend(state.config.judges.iter().cloned());
            let ignored_markers = yunta_sandbox::bwrap::active_markers_under(&tree);
            if let Ok(audit) = engine.workspace().audit_tree_excluding(
                &tree,
                &state.head_commit,
                &protected_patterns,
                &ignored_markers,
                false,
            ) {
                let changed: Vec<String> = audit
                    .modified_files
                    .iter()
                    .chain(audit.untracked_files.iter())
                    .cloned()
                    .collect();
                let out_of_scope: Vec<String> = changed
                    .iter()
                    .filter(|p| !path_in_scope_list(p, &scope_patterns))
                    .cloned()
                    .collect();
                engine.append_next_event(
                    run_id,
                    Actor::engine(),
                    EventBody::TreeAudited {
                        node: node.clone(),
                        changed_paths: changed,
                        out_of_scope: out_of_scope.clone(),
                        silencers: Vec::new(),
                    },
                )?;
                if !audit.touched_protected.is_empty() {
                    return engine.append_next_event(
                        run_id,
                        Actor::engine(),
                        EventBody::NodeFailed {
                            node,
                            visit,
                            failure: Failure::Protected {
                                paths: audit
                                    .touched_protected
                                    .into_iter()
                                    .map(|p| (p, "protected path".to_string()))
                                    .collect(),
                            },
                            retry_at: None,
                        },
                    );
                }
                if !out_of_scope.is_empty() {
                    return engine.append_next_event(
                        run_id,
                        Actor::engine(),
                        EventBody::NodeFailed {
                            node,
                            visit,
                            failure: Failure::Scope {
                                paths: out_of_scope,
                            },
                            retry_at: None,
                        },
                    );
                }
            }
            let ignored_markers = yunta_sandbox::bwrap::active_markers_under(&tree);
            if let Some(sha) = engine
                .workspace()
                .engine_commit_excluding(
                    &tree,
                    run_id.as_str(),
                    node.as_str(),
                    &format!("yunta: command {}", node.as_str()),
                    &ignored_markers,
                    false,
                )
                .map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("workspace"), e.to_string())
                })?
            {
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
        }
        let validated_outputs = if let Some(ref out_path) = outputs_path {
            match load_and_validate_command_outputs(
                engine,
                run_id,
                &node,
                visit,
                out_path,
                &declared_outputs,
                &proxy_credentials,
            ) {
                Ok(map) => map,
                Err(detail) => {
                    let output = declared_outputs
                        .keys()
                        .next()
                        .cloned()
                        .unwrap_or_else(OutputName::example);
                    return engine.append_next_event(
                        run_id,
                        Actor::engine(),
                        EventBody::NodeFailed {
                            node,
                            visit,
                            failure: Failure::Document {
                                output,
                                problems: vec![detail],
                            },
                            retry_at: None,
                        },
                    );
                }
            }
        } else {
            BTreeMap::new()
        };
        engine.append_next_event(
            run_id,
            Actor::engine(),
            EventBody::NodeFinished {
                node,
                visit,
                outputs: validated_outputs,
            },
        )
    } else {
        engine.append_next_event(
            run_id,
            Actor::engine(),
            EventBody::NodeFailed {
                node,
                visit,
                failure: Failure::Command {
                    exit_code: outcome.exit_code,
                    output: output_digest,
                },
                retry_at: None,
            },
        )
    }
}

/// Parameters for [`execute_open_gate`].
pub struct OpenGateRequest<'a> {
    pub run_id: &'a RunId,
    pub state: &'a RunState,
    pub actor: &'a Actor,
    pub node: NodePath,
    pub visit: u32,
    pub menu: Vec<DecisionOption>,
    pub expires_at: Option<Timestamp>,
    pub auto_answer: Option<(OptionId, DecisionResolutionHow)>,
    pub discarded_auto: Option<String>,
    pub allowed_approvers: Option<Vec<String>>,
}

/// Builds the deterministic event sequence for opening a gate node (and resolving/finishing it
/// inline when `auto_answer` applies). Returns `(events, waited)` where `waited` is `true` when
/// the run must pause for a decision.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_open_gate_events(
    dec_id: yunta_domain::id::DecisionId,
    actor: &Actor,
    node: NodePath,
    visit: u32,
    base_commit: String,
    diff_digest: Option<Digest>,
    menu: Vec<DecisionOption>,
    expires_at: Option<Timestamp>,
    auto_answer: Option<(OptionId, DecisionResolutionHow)>,
    discarded_auto: Option<String>,
    allowed_approvers: Option<Vec<String>>,
) -> (Vec<(Actor, EventBody)>, bool) {
    let mut batch = Vec::with_capacity(if auto_answer.is_some() { 4 } else { 2 });
    batch.push((
        Actor::engine(),
        EventBody::NodeStarted {
            node: node.clone(),
            visit,
            base_commit: base_commit.clone(),
            reads: Vec::new(),
            owed_by_route: None,
            run_changed_digest: diff_digest,
        },
    ));
    batch.push((
        Actor::engine(),
        EventBody::DecisionOpened {
            decision: dec_id.clone(),
            decision_kind: DecisionKind::Gate,
            node: node.clone(),
            menu,
            commit: Some(base_commit),
            expires_at,
            parked_session: None,
            discarded_auto,
            allowed_approvers,
        },
    ));
    let waited = if let Some((opt, how)) = auto_answer {
        batch.push((
            actor.clone(),
            EventBody::DecisionResolved {
                decision: dec_id,
                option: opt,
                text: None,
                checked_revision: None,
                how,
            },
        ));
        batch.push((
            Actor::engine(),
            EventBody::NodeFinished {
                node,
                visit,
                outputs: BTreeMap::new(),
            },
        ));
        false
    } else {
        true
    };
    (batch, waited)
}

/// Executes `Step::OpenGate`, capturing and storing the unified diff snapshot for
/// `changes:<path>` line notes before opening the gate decision.
pub fn execute_open_gate(engine: &Engine, req: OpenGateRequest<'_>) -> Result<bool, ProtocolError> {
    let OpenGateRequest {
        run_id,
        state,
        actor,
        node,
        visit,
        menu,
        expires_at,
        auto_answer,
        discarded_auto,
        allowed_approvers,
    } = req;
    let base_commit = state.head_commit.clone();
    let diff_digest = if state.last_seq > 1 || state.has_changes() {
        let worktree = engine.run_worktree_path(run_id);
        let tree = worktree.as_deref().unwrap_or_else(|| engine.project_root());
        if (state.has_changes() || worktree.is_some())
            && tree.is_dir()
            && tree.join(".git").exists()
            && !state.base_sha.is_empty()
        {
            engine
                .workspace()
                .git()
                .diff_unified(tree, &state.base_sha, Some(&state.head_commit))
                .ok()
                .filter(|d| !d.trim().is_empty())
                .and_then(|unified| {
                    engine
                        .blobs()
                        .put(unified.as_bytes(), MAX_STORED_OUTPUT_BYTES)
                        .ok()
                })
        } else {
            None
        }
    } else {
        None
    };

    let dec_id = engine.next_decision_id();
    let (batch, waited) = build_open_gate_events(
        dec_id,
        actor,
        node,
        visit,
        base_commit,
        diff_digest,
        menu,
        expires_at,
        auto_answer,
        discarded_auto,
        allowed_approvers,
    );
    engine.append_next_events(run_id, batch)?;
    Ok(waited)
}

/// Produces a short, path-safe directory token without `/` separators so deeply nested
/// `call` paths never create unintended subdirectories or exceed Unix socket `SUN_LEN`.
fn sanitize_dir_token(raw: &str) -> String {
    /// Maximum readable prefix length kept before appending a short digest suffix.
    const MAX_PREFIX_LEN: usize = 16;
    if !raw.contains('/') && raw.len() <= MAX_PREFIX_LEN {
        return raw.to_string();
    }
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(MAX_PREFIX_LEN)
        .collect();
    let digest = Digest::of_bytes(raw.as_bytes());
    let short_hash = digest
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(digest.as_str());
    format!("{clean}-{}", &short_hash[..short_hash.len().min(8)])
}

/// Parameters for [`execute_delivery_judge`].
pub struct DeliveryJudgeRequest<'a> {
    pub run_id: &'a RunId,
    pub state: &'a RunState,
    pub events: &'a [Event],
    pub checked: &'a CheckedWorkflow,
    /// Enclosing call path when judging inside an active `kind: call` invocation (`None` at root).
    pub call_path: Option<&'a NodePath>,
    /// Additional enclosing or completed call workflows (`(scope_label, workflow)`) whose
    /// invariants must also hold on delivery/publication (root uses `""`, calls use their path).
    pub extra_invariant_plans: &'a [(String, yunta_domain::workflow::Workflow)],
    /// True when this judgment covers all enclosing workflows' invariants (always true at root
    /// and on child `pull_request` delivery points).
    pub includes_enclosing_invariants: bool,
    pub step: StepId,
    pub commit: String,
    pub delivery_point: String,
}

/// Executes `Step::DeliveryJudge` in a clean judgment tree checked out at `commit`,
/// running real workflow invariants, project guards, and closed task/spec criteria
/// inside real OS confinement (never faking green).
pub async fn execute_delivery_judge(
    engine: &Engine,
    req: DeliveryJudgeRequest<'_>,
) -> Result<bool, ProtocolError> {
    let DeliveryJudgeRequest {
        run_id,
        state,
        events,
        checked,
        call_path,
        extra_invariant_plans,
        includes_enclosing_invariants,
        step,
        commit,
        delivery_point,
    } = req;
    let DeliveryChecks {
        specs,
        tasks:
            super::tasks::TaskChecks {
                proofs,
                pending_proofs,
                gone: gone_criteria,
                waived: accepted_contested,
                red_on_base: mut prior_red_on_base,
                specs: task_specs,
            },
        missing,
    } = collect_delivery_checks(
        engine,
        state,
        events,
        checked,
        &step,
        &delivery_point,
        call_path,
        includes_enclosing_invariants,
        extra_invariant_plans,
    );
    let dp_token = sanitize_dir_token(&delivery_point);
    let refused = RefusedDelivery {
        engine,
        run_id,
        state,
        delivery_point: &delivery_point,
        call_path,
    };
    let launch_config = match engine.run_launch_config(state) {
        Ok(config) => config,
        Err(err) => return refused.fail(err.into()),
    };

    let nonce = next_temp_nonce();
    // Prepare clean judgment tree at `commit` (linking warm caches ONLY from trusted base repo,
    // never from an untrusted session worktree) when inside a git repo. Keep `delivery_jt` alive
    // until cleanup so its exclusive `TreeLease` protects the worktree from concurrent GC.
    let (judge_tree_path, clone_ms, mut delivery_jt) = if engine
        .project_root()
        .join(".git")
        .exists()
    {
        let label = format!("{}-{dp_token}-{nonce}", short_run_id(run_id));
        let jt = engine
            .workspace()
            .prepare_judgment_tree_with_warm(&label, &commit, &state.config.workspace.warm, None)
            .map_err(|e| {
                ProtocolError::new(ErrorCode::Internal, Some("workspace"), e.to_string())
            })?;
        let path = jt.path.clone();
        let ms = u64::try_from(jt.clone_duration.as_millis()).unwrap_or(0);
        (path, ms, Some(jt))
    } else {
        (engine.resolve_tree_for_run(run_id), 0, None)
    };

    let missing = missing.or_else(|| {
        proofs.changed(&judge_tree_path).map(|path| {
            format!(
                "Proof file differs from the accepted specification: {}",
                path.escape_debug()
            )
        })
    });
    let missing = if missing.is_none() && !pending_proofs.is_empty() {
        let base = super::closing::ProofBase {
            run_id,
            config: &launch_config,
            commit: &state.base_sha,
            candidate: &judge_tree_path,
        };
        match Box::pin(base.verify_pending(engine, &pending_proofs)).await {
            Ok(()) => {
                prior_red_on_base.extend(pending_proofs.into_iter().map(|(spec, _)| spec.id));
                None
            }
            Err(super::closing::UnprovenProof::Unproven(cause)) => Some(cause),
            Err(super::closing::UnprovenProof::Refused(issue)) => {
                remove_judgment_tree(engine, delivery_jt.take());
                return refused.fail(LaunchFailure::Refused(issue));
            }
        }
    } else {
        missing
    };
    let mut results = Vec::new();
    let mut all_passed = missing.is_none();
    if let Some(cause) = missing {
        results.push(CriterionJudgment {
            name: "task evidence".into(),
            verdict: CriterionVerdict::NoResult { cause },
            output: None,
            duration_ms: 0,
            reused: false,
            phase: CriterionPhase::Delivered,
            red_on_base: false,
        });
    }

    let mut runnable_specs = Vec::new();
    for spec in specs.into_iter().chain(task_specs) {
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
                phase: CriterionPhase::Delivered,
                red_on_base: false,
            });
        } else {
            runnable_specs.push(spec);
        }
    }

    if all_passed && !runnable_specs.is_empty() {
        /// Number of fresh `base_sha` passes unioned to diagnose a preexisting base flake.
        const BASE_FLAKE_VERIFY_PASSES: usize = 3;
        /// Total consecutive stability runs executed for `flake_sensitive` or quarantined criteria.
        const STABILITY_TOTAL_PASSES: usize = 3;

        // Collect all unique ephemeral environments declared by runnable checks and provision
        // fresh virgin instances isolated from any agent session's disposable stack.
        let required_envs: Vec<yunta_domain::id::EnvName> = runnable_specs
            .iter()
            .filter_map(|s| s.environment.as_deref())
            .filter_map(|name| yunta_domain::id::EnvName::parse(name).ok())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut virgin_lease = if !required_envs.is_empty() {
            match crate::environments::provision_virgin_envs_for_delivery(
                engine,
                run_id,
                &launch_config,
                &required_envs,
                &judge_tree_path,
                nonce,
            )
            .await
            {
                Ok(lease) => Some(lease),
                Err(failure) => {
                    remove_judgment_tree(engine, delivery_jt.take());
                    return refused.fail(failure);
                }
            }
        } else {
            None
        };

        let sess_dir = engine
            .data_dir()
            .join("r")
            .join(short_run_id(run_id))
            .join(format!("judge-{dp_token}-{nonce}"));
        let env_endpoints = virgin_lease
            .as_ref()
            .map(|l| (l.sandbox_endpoints.clone(), l.env_vars.clone()));
        let report_res = crate::exec_loop::closing::judge_specs_with_command_specs(
            engine,
            JudgmentPhase::Delivery,
            &runnable_specs,
            &judge_tree_path,
            &sess_dir,
            &ProcessMark::new(
                engine.data_dir(),
                &format!("judge-{run_id}-{delivery_point}-{nonce}"),
            ),
            Some(step.as_str()),
            &launch_config,
            env_endpoints.as_ref(),
            state.config.limits.judgment_timeout(),
            clone_ms,
        )
        .await;
        let report = match report_res {
            Ok(r) => r,
            Err(failure) => {
                if let Some(ref lease) = virgin_lease {
                    crate::environments::release_virgin_envs(engine, &lease.stack_ids).await;
                }
                remove_judgment_tree(engine, delivery_jt.take());
                return refused.fail(failure);
            }
        };

        let spec_by_id: BTreeMap<String, CheckSpec> = runnable_specs
            .iter()
            .map(|s| (s.id.clone(), s.clone()))
            .collect();
        let project_id_str = state
            .project
            .as_ref()
            .map(|p| p.as_str().to_string())
            .unwrap_or_else(|| "default".to_string());
        // A stability pass whose launch is refused fails the delivery judgment like the first pass.
        let mut stability_refused = None;
        let known_flaky_tests: BTreeSet<String> = engine
            .store_arc()
            .list_flaky_tests()
            .unwrap_or_default()
            .into_iter()
            .filter(|f| f.project_id == project_id_str)
            .map(|f| f.test_id)
            .collect();

        for mut v in report.verdicts {
            if v.infra_retries > 0 {
                // best-effort: record advisory infra_flake classification event.
                let _ = engine.append_next_event(
                    run_id,
                    Actor::engine(),
                    EventBody::FlakeDiagnosed {
                        command: v.id.clone(),
                        classification: yunta_domain::event::FlakeClass::InfraFlake,
                    },
                );
            }
            let check_spec = spec_by_id.get(&v.id);
            let mut guard_red_on_base = false;

            // `preexisting_base_flake`: only when a red guard declared `report: junit_xml`,
            // wrote valid JUnit XML (`$YUNTA_REPORT`), and all failing head tests also fail
            // across the union of 3 passes on fresh `base_sha` judgment trees (`F_head != empty && F_head <= F_base`).
            if v.status == CheckStatus::Red
                && v.is_guard
                && check_spec.is_some_and(|s| s.report_junit)
            {
                if let (Some(spec), Some(head_xml)) = (check_spec, v.report_xml.clone()) {
                    let mut base_xmls = Vec::new();
                    let mut base_refused = None;
                    for pass in 0..BASE_FLAKE_VERIFY_PASSES {
                        match run_single_base_flake_pass(
                            engine,
                            run_id,
                            state,
                            &launch_config,
                            spec,
                            virgin_lease.as_mut(),
                            nonce,
                            pass,
                        )
                        .await
                        {
                            Ok(Some(xml)) => base_xmls.push(xml),
                            Ok(None) => {}
                            Err(issue) => {
                                base_refused = Some(issue);
                                break;
                            }
                        }
                    }
                    let base_refs: Vec<&str> = base_xmls.iter().map(String::as_str).collect();
                    if let Some(issue) = base_refused {
                        // The guard stays red: a base that could not be judged clears nothing.
                        let remote = state.remote_caller || engine.is_remote_mode();
                        v.full_output.push_str(&format!(
                            "\nThe base comparison could not launch: {}; {}\n",
                            issue.message(remote),
                            issue.fix(remote)
                        ));
                    } else if let Ok(
                        yunta_domain::flakiness::FlakeDiagnosis::PreexistingBaseFlake { .. },
                    ) = engine.diagnose_guard_flakiness(
                        run_id,
                        &project_id_str,
                        &v.id,
                        false,
                        &head_xml,
                        &base_refs,
                    ) {
                        v.status = CheckStatus::Green;
                        guard_red_on_base = true;
                    }
                }
            }

            // `new_criterion_flake`: opt-in `flake_sensitive: true` or known flaky test in the
            // project executes `stability_runs: 3` consecutively over fresh head trees and reset/re-seeded virgin envs.
            let needs_stability = v.status == CheckStatus::Green
                && !v.is_guard
                && check_spec.is_some_and(|s| {
                    s.flake_sensitive
                        || known_flaky_tests
                            .iter()
                            .any(|qt| s.command.contains(qt) || s.id.contains(qt))
                });
            if needs_stability {
                if let Some(spec) = check_spec {
                    for pass in 1..STABILITY_TOTAL_PASSES {
                        let stab_jt = if delivery_jt.is_some() {
                            let stab_label =
                                format!("{}-stab-{nonce}-p{pass}", short_run_id(run_id));
                            match engine.workspace().prepare_judgment_tree_with_warm(
                                &stab_label,
                                &commit,
                                &state.config.workspace.warm,
                                None,
                            ) {
                                Ok(tree) => Some(tree),
                                Err(_) => {
                                    v = unavailable_stability_pass(
                                        v,
                                        "cannot prepare a clean stability checkout",
                                    );
                                    break;
                                }
                            }
                        } else {
                            None
                        };
                        let stab_tree_path = stab_jt
                            .as_ref()
                            .map_or(judge_tree_path.as_path(), |jt| jt.path.as_path());
                        if let Some(ref mut lease) = virgin_lease {
                            if let Err(failure) = crate::environments::reset_virgin_envs_and_reseed(
                                engine,
                                run_id,
                                &launch_config,
                                stab_tree_path,
                                lease,
                            )
                            .await
                            {
                                if let Some(jt) = stab_jt {
                                    // best-effort: clean up stability worktree after env reset error.
                                    let _ = engine.workspace().remove_tree(&jt.path);
                                }
                                match failure {
                                    LaunchFailure::Refused(issue) => {
                                        stability_refused = Some(issue)
                                    }
                                    LaunchFailure::Engine(_) => {
                                        v = unavailable_stability_pass(
                                            v,
                                            "cannot reset stability environment",
                                        );
                                    }
                                }
                                break;
                            }
                        }
                        let stab_sess_dir = engine
                            .data_dir()
                            .join("r")
                            .join(short_run_id(run_id))
                            .join(format!("judge-{dp_token}-{nonce}-s{pass}"));
                        let stab_env = virgin_lease
                            .as_ref()
                            .map(|l| (l.sandbox_endpoints.clone(), l.env_vars.clone()));
                        let next_verdict =
                            crate::exec_loop::closing::judge_specs_with_command_specs(
                                engine,
                                JudgmentPhase::Delivery,
                                std::slice::from_ref(spec),
                                stab_tree_path,
                                &stab_sess_dir,
                                &ProcessMark::new(
                                    engine.data_dir(),
                                    &format!("judge-{run_id}-{delivery_point}-{nonce}-s{pass}"),
                                ),
                                Some(step.as_str()),
                                &launch_config,
                                stab_env.as_ref(),
                                state.config.limits.judgment_timeout(),
                                0,
                            )
                            .await;
                        if let Some(jt) = stab_jt {
                            // best-effort: clean up temporary stability pass worktree.
                            let _ = engine.workspace().remove_tree(&jt.path);
                        }
                        let next_verdict = match next_verdict {
                            Ok(report) => report.verdicts.into_iter().next(),
                            Err(LaunchFailure::Refused(issue)) => {
                                stability_refused = Some(issue);
                                break;
                            }
                            Err(LaunchFailure::Engine(_)) => None,
                        };
                        let Some(next) = next_verdict else {
                            v = unavailable_stability_pass(v, "cannot execute stability check");
                            break;
                        };
                        if next.status == CheckStatus::Green {
                            continue;
                        }
                        v = next;
                        if v.status == CheckStatus::Red {
                            // best-effort: record new_criterion_flake classification event.
                            let _ = engine.append_next_event(
                                run_id,
                                Actor::engine(),
                                EventBody::FlakeDiagnosed {
                                    command: v.id.clone(),
                                    classification:
                                        yunta_domain::event::FlakeClass::NewCriterionFlake,
                                },
                            );
                        }
                        break;
                    }
                }
            }

            if stability_refused.is_some() {
                break;
            }

            let out_digest = if v.full_output.is_empty() {
                None
            } else {
                engine
                    .blobs()
                    .put(v.full_output.as_bytes(), MAX_STORED_OUTPUT_BYTES)
                    .ok()
            };
            if v.status != CheckStatus::Green && v.status != CheckStatus::Skipped {
                all_passed = false;
            }
            let verdict = match v.status {
                CheckStatus::Green => CriterionVerdict::Green,
                CheckStatus::Red => CriterionVerdict::Red {
                    exit_code: v.exit_code.unwrap_or(1),
                },
                CheckStatus::NoResult => CriterionVerdict::NoResult {
                    cause: v.cause.unwrap_or_else(|| v.distilled_output.clone()),
                },
                CheckStatus::Skipped => CriterionVerdict::Skipped {
                    reason: v.distilled_output.clone(),
                },
            };
            let red_on_base =
                guard_red_on_base || (!v.is_guard && prior_red_on_base.contains(&v.id));
            results.push(CriterionJudgment {
                name: v.id,
                verdict,
                output: out_digest,
                duration_ms: v.duration_ms,
                reused: false,
                phase: CriterionPhase::Delivered,
                red_on_base,
            });
        }

        if let Some(ref lease) = virgin_lease {
            crate::environments::release_virgin_envs(engine, &lease.stack_ids).await;
        }
        if let Some(issue) = stability_refused {
            remove_judgment_tree(engine, delivery_jt.take());
            return refused.fail(LaunchFailure::Refused(issue));
        }
    }

    // Evaluate `gone` criteria cleanly on the delivered tree, skipping accepted contested deviations.
    for (id, needle, glob_pat, _) in gone_criteria {
        if accepted_contested.contains(&id) {
            results.push(CriterionJudgment {
                name: id,
                verdict: CriterionVerdict::Skipped {
                    reason: "accepted contested deviation".to_string(),
                },
                output: None,
                duration_ms: 0,
                reused: false,
                phase: CriterionPhase::Delivered,
                red_on_base: false,
            });
            continue;
        }
        let still_present = evaluate_gone_criterion(&judge_tree_path, &needle, &glob_pat);
        let verdict = if still_present {
            all_passed = false;
            CriterionVerdict::Red { exit_code: 1 }
        } else {
            CriterionVerdict::Green
        };
        results.push(CriterionJudgment {
            name: id,
            verdict,
            output: None,
            duration_ms: 0,
            reused: false,
            phase: CriterionPhase::Delivered,
            red_on_base: true,
        });
    }

    remove_judgment_tree(engine, delivery_jt.take());

    // Record real verdicts in the append-only event log.
    engine.append_next_event(
        run_id,
        Actor::engine(),
        EventBody::DeliveryJudged {
            step,
            commit,
            delivery_point: delivery_point.clone(),
            results,
            includes_enclosing_invariants,
        },
    )?;

    if !all_passed {
        // Stop the run cleanly with an explicit decision so red delivery never ships.
        open_delivery_failure_decision(
            engine,
            run_id,
            state,
            delivery_node(&delivery_point, call_path),
        )?;
        return Ok(true);
    }

    Ok(false)
}

/// The node a delivery judgment's failure is reported on: the delivery point, or the call (or
/// `delivery`) when the point is no node path.
fn delivery_node(delivery_point: &str, call_path: Option<&NodePath>) -> NodePath {
    NodePath::parse(delivery_point)
        .unwrap_or_else(|_| call_path.cloned().unwrap_or_else(NodePath::delivery))
}

/// Opens the failure decision of a delivery judgment on `node`: retry judges the delivery again,
/// stop ends the run.
fn open_delivery_failure_decision(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    node: NodePath,
) -> Result<(), ProtocolError> {
    engine.append_next_event(
        run_id,
        Actor::engine(),
        EventBody::DecisionOpened {
            decision: engine.next_decision_id(),
            decision_kind: DecisionKind::Failure,
            node,
            menu: vec![
                DecisionOption {
                    id: OptionId::parse("retry").unwrap_or_else(|_| OptionId::example()),
                    label: "Retry the checks".to_string(),
                    offered: true,
                    withheld_reason: None,
                    to: None,
                },
                DecisionOption {
                    id: OptionId::parse("stop").unwrap_or_else(|_| OptionId::example()),
                    label: "Stop run".to_string(),
                    offered: true,
                    withheld_reason: None,
                    to: None,
                },
            ],
            commit: Some(state.head_commit.clone()),
            expires_at: None,
            parked_session: None,
            discarded_auto: None,
            allowed_approvers: None,
        },
    )?;
    Ok(())
}

/// Where a delivery judgment whose launch is refused fails. The judgment belongs to no node, so
/// the failure is reported where a red delivery is: on the delivery point, whose failure decision
/// shows each issue. Retry judges the delivery again; the engine's own error stops the run.
struct RefusedDelivery<'a> {
    engine: &'a Engine,
    run_id: &'a RunId,
    state: &'a RunState,
    delivery_point: &'a str,
    call_path: Option<&'a NodePath>,
}

impl RefusedDelivery<'_> {
    fn fail(&self, failure: LaunchFailure) -> Result<bool, ProtocolError> {
        let issue = match failure {
            LaunchFailure::Refused(issue) => issue,
            LaunchFailure::Engine(err) => return Err(err),
        };
        let node = delivery_node(self.delivery_point, self.call_path);
        let local = self
            .delivery_point
            .rsplit_once('/')
            .map_or(self.delivery_point, |(_, leaf)| leaf);
        let visit = NodePath::parse(local)
            .ok()
            .and_then(|path| self.state.nodes.get(&path))
            .map_or(1, |n| n.visits + 1);
        self.engine.append_next_event(
            self.run_id,
            Actor::engine(),
            EventBody::NodeFailed {
                node: node.clone(),
                visit,
                failure: Failure::LaunchRefused {
                    issues: vec![issue],
                },
                retry_at: None,
            },
        )?;
        open_delivery_failure_decision(self.engine, self.run_id, self.state, node)?;
        Ok(true)
    }
}

/// Removes a temporary judgment tree while still holding its lease, then drops the lease.
fn remove_judgment_tree(engine: &Engine, tree: Option<yunta_workspace::manager::JudgmentTree>) {
    if let Some(jt) = tree {
        // best-effort: the verdicts are recorded or the judgment stopped; a stale tree is collected later.
        let _ = engine.workspace().remove_tree(&jt.path);
        drop(jt);
    }
}

/// Executes `Step::OpenPullRequest`: checks that changes exist, detects branch rebinds,
/// pushes the real bound branch to the configured remote when present, renders the canonical
/// [`Receipt`] into the PR body, opens/updates the PR via `ForgePort` inside `spawn_blocking`,
/// and publishes the `yunta/verified` check run.
pub async fn execute_open_pull_request(
    engine: &Engine,
    run_id: &RunId,
    root_state: &RunState,
    state: &RunState,
    checked: &CheckedWorkflow,
    node: NodePath,
    visit: u32,
) -> Result<(), ProtocolError> {
    let head_commit = state.head_commit.clone();
    engine.append_next_event(
        run_id,
        Actor::engine(),
        EventBody::NodeStarted {
            node: node.clone(),
            visit,
            base_commit: head_commit.clone(),
            reads: Vec::new(),
            owed_by_route: None,
            run_changed_digest: None,
        },
    )?;

    if !state.has_changes() {
        engine.append_next_event(
            run_id,
            Actor::engine(),
            EventBody::NodeFailed {
                node,
                visit,
                failure: Failure::Forge {
                    action: "open_pull_request".to_string(),
                    response: "run has no committed changes to open a pull request".to_string(),
                    no_changes: true,
                },
                retry_at: None,
            },
        )?;
        return Ok(());
    }

    let mut head_branch = state
        .bound_branch
        .clone()
        .or_else(|| engine.run_branch_name(run_id))
        .unwrap_or_else(|| format!("yunta/{}", run_id.as_str()));

    let pr_node = checked
        .workflow
        .nodes
        .get(&node.leaf())
        .and_then(|n| match &n.kind {
            NodeKind::PullRequest(pr) => Some(pr),
            _ => None,
        });

    let base_branch = engine
        .resolve_default_base_branch_async(pr_node.and_then(|p| p.base.as_deref()))
        .await;
    let draft = pr_node.is_some_and(|p| p.draft);
    let rendered = pr_node
        .and_then(|p| p.title.as_deref())
        .or(state.config.forge.title.as_deref())
        .map(|template| {
            crate::exec_loop::prompt::render_prompt_templates_strict(
                template,
                state,
                checked,
                Some(&node),
                None,
            )
        })
        .transpose();
    let title = match rendered {
        Ok(Some(title)) => title,
        Ok(None) => state
            .inputs
            .get("request")
            .cloned()
            .unwrap_or_else(|| format!("Yunta run {}", run_id.as_str())),
        Err(err) => {
            engine.append_next_event(
                run_id,
                Actor::engine(),
                EventBody::NodeFailed {
                    node,
                    visit,
                    failure: Failure::Forge {
                        action: "render_pull_request_title".to_string(),
                        response: err,
                        no_changes: false,
                    },
                    retry_at: None,
                },
            )?;
            return Ok(());
        }
    };

    let existing_pr = engine.existing_pr_for_run(run_id);

    if let Some(tree) = engine.run_worktree_path(run_id) {
        if let Ok(Some(rebound)) = engine.workspace().detect_branch_rebind(&tree, &head_branch) {
            engine.append_next_event(
                run_id,
                Actor::engine(),
                EventBody::BranchRebound {
                    old_branch: head_branch,
                    new_branch: rebound.clone(),
                },
            )?;
            head_branch = rebound;
        }
        if let Some(pol) = engine.active_policy() {
            if head_branch == base_branch
                || yunta_domain::merge_queue::is_protected_branch(&head_branch)
            {
                if let Err(msg) = yunta_domain::merge_queue::verify_direct_push_allowed(
                    &head_branch,
                    pol.merge_queue_direct_push_allowed,
                ) {
                    engine.append_next_event(
                        run_id,
                        Actor::engine(),
                        EventBody::NodeFailed {
                            node,
                            visit,
                            failure: Failure::Forge {
                                action: format!("push `{head_branch}`"),
                                response: msg,
                                no_changes: false,
                            },
                            retry_at: None,
                        },
                    )?;
                    return Ok(());
                }
            }
        }
        // Push bound branch if the configured git remote exists in this repo, using an
        // explicit `--force-with-lease=refs/heads/<branch>:<last_pushed_sha>` on PR updates
        // so rewritten history never overwrites reviewer commits or forge branch syncs.
        let remote = state.config.forge.remote.clone();
        let git_for_push = engine.workspace().git().clone();
        let tree_for_push = tree.clone();
        let remote_for_check = remote.clone();
        let has_remote = tokio::task::spawn_blocking(move || {
            git_for_push
                .run(
                    &tree_for_push,
                    &["remote", "get-url", "--", &remote_for_check],
                )
                .is_ok()
        })
        .await
        .unwrap_or(false);
        if has_remote {
            // Look up the last pushed SHA unconditionally (never gating on `existing_pr`):
            // on a never-pushed branch this returns `None` (strict fast-forward push), while
            // after a prior push followed by a forge failure or daemon restart before
            // `PullRequestOpened` it recovers the exact persisted lease from `pushed-refs.json`.
            // Push strictly the judged `head_commit` SHA (never ambient worktree `HEAD`) so
            // an unjudged manual amend can never reach the remote under a verified receipt.
            let expected_remote_sha = engine.last_pushed_sha_for_run(run_id, &head_branch);
            let remote_auth = engine.remote_git_auth();
            let git_push = engine.workspace().git().clone();
            let tree_push = tree.clone();
            let remote_push = remote.clone();
            let commit_push = head_commit.clone();
            let branch_push = head_branch.clone();
            let expected_push = expected_remote_sha.clone();
            let auth_push = remote_auth.clone();
            let mut push_res = tokio::task::spawn_blocking(move || {
                git_push.push_commit_with_auth(
                    &tree_push,
                    &remote_push,
                    &commit_push,
                    &branch_push,
                    expected_push.as_deref(),
                    &auth_push,
                )
            })
            .await
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("git"), e.to_string()))?;

            // Crash-recovery fallback: if a push hit a stale-lease or non-fast-forward refusal
            // and the remote branch tip is an exact commit authored by THIS run (meaning a prior
            // crash occurred right between git push and sidecar persistence, never a reviewer
            // commit or base SHA), retry once with that exact verified commit SHA as the lease.
            if push_res.is_err() {
                let git_ls = engine.workspace().git().clone();
                let tree_ls = tree.clone();
                let remote_ls = remote.clone();
                let branch_ls = head_branch.clone();
                let auth_ls = remote_auth.clone();
                let remote_tip = tokio::task::spawn_blocking(move || {
                    git_ls
                        .ls_remote_branch_sha_with_auth(&tree_ls, &remote_ls, &branch_ls, &auth_ls)
                        .ok()
                        .flatten()
                })
                .await
                .ok()
                .flatten();
                if let Some(tip_sha) = remote_tip {
                    if expected_remote_sha.as_deref() != Some(tip_sha.as_str())
                        && engine.is_commit_authored_by_run(run_id, &tip_sha)
                    {
                        let git_retry = engine.workspace().git().clone();
                        let tree_retry = tree.clone();
                        let remote_retry = remote.clone();
                        let commit_retry = head_commit.clone();
                        let branch_retry = head_branch.clone();
                        let tip_for_retry = tip_sha.clone();
                        let auth_retry = remote_auth;
                        push_res = tokio::task::spawn_blocking(move || {
                            git_retry.push_commit_with_auth(
                                &tree_retry,
                                &remote_retry,
                                &commit_retry,
                                &branch_retry,
                                Some(&tip_for_retry),
                                &auth_retry,
                            )
                        })
                        .await
                        .map_err(|e| {
                            ProtocolError::new(ErrorCode::Internal, Some("git"), e.to_string())
                        })?;
                    }
                }
            }

            if let Err(err) = push_res {
                engine.append_next_event(
                    run_id,
                    Actor::engine(),
                    EventBody::NodeFailed {
                        node,
                        visit,
                        failure: Failure::Forge {
                            action: format!("push `{head_branch}` to `{remote}`"),
                            response: err.to_string(),
                            no_changes: false,
                        },
                        retry_at: None,
                    },
                )?;
                return Ok(());
            }
            engine.record_run_pushed_sha(run_id, &head_branch, &head_commit);
        }
    }

    let wf_name = root_state
        .workflow
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_else(|| "workflow".to_string());

    // Build canonical Receipt before `PullRequestOpened` so `through` covers every prior event
    // and the PR body renders the canonical receipt directly.
    let fresh_events = engine.events_for_run(run_id)?;
    let (pr_receipt, receipt_obj) =
        build_and_store_receipt(engine, run_id, root_state, &fresh_events, true)?;
    // The body leaves for the forge, where anybody who opens the pull request reads it.
    let receipt_read = match engine.prices() {
        Prices::Shown => receipt_obj,
        Prices::Hidden => receipt_obj.without_prices(),
    };
    let body = engine
        .render_receipt_pr_body(&receipt_read, &pr_receipt, &wf_name, &fresh_events)
        .unwrap_or_else(|| {
            render_receipt_markdown(&receipt_read, &pr_receipt, &wf_name, &fresh_events)
        });

    let forge = engine.forge_arc();
    let head_commit_for_pr = head_commit.clone();
    let title_for_pr = title.clone();
    let body_for_pr = body.clone();
    let action_label = if existing_pr.is_some() {
        "update_pull_request"
    } else {
        "open_pull_request"
    };
    let pr_res = tokio::task::spawn_blocking(move || {
        if let Some(num) = existing_pr {
            forge.update_pull_request(
                num,
                Some(&title_for_pr),
                Some(&body_for_pr),
                Some(&head_commit_for_pr),
            )
        } else {
            forge.open_pull_request(
                &PullRequestSpec {
                    head_branch,
                    base_branch,
                    title: title_for_pr,
                    body: body_for_pr,
                    draft,
                },
                &head_commit_for_pr,
            )
        }
    })
    .await
    .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("forge"), e.to_string()))?;

    let pr = match pr_res {
        Ok(pr) => pr,
        Err(err) => {
            engine.append_next_event(
                run_id,
                Actor::engine(),
                EventBody::NodeFailed {
                    node,
                    visit,
                    failure: Failure::Forge {
                        action: action_label.to_string(),
                        response: err.to_string(),
                        no_changes: false,
                    },
                    retry_at: None,
                },
            )?;
            return Ok(());
        }
    };

    engine.record_run_pr(run_id, pr.number);

    let wf_digest = root_state
        .workflow_digest
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let forge_chk = engine.forge_arc();
    let pr_num = pr.number;
    let check_spec = CommitCheckSpec {
        sha: head_commit,
        context: "yunta/verified".to_string(),
        state: "success".to_string(),
        description: format!("Verified by Yunta workflow `{wf_name}`"),
        workflow_digest: wf_digest,
        receipt_digest: pr_receipt.to_string(),
    };
    // best-effort: publish `yunta/verified` check on the delivered head SHA off Tokio workers.
    let _ =
        tokio::task::spawn_blocking(move || forge_chk.publish_commit_check(pr_num, &check_spec))
            .await;

    engine.append_next_event(
        run_id,
        Actor::engine(),
        EventBody::PullRequestOpened {
            url: pr.url.clone(),
            number: pr.number,
            receipt: pr_receipt,
            head_branch: pr.head_branch,
            base_branch: pr.base_branch,
        },
    )?;

    let mut outputs = BTreeMap::new();
    if let Ok(k) = yunta_domain::id::OutputName::parse("url") {
        outputs.insert(k, serde_json::json!(pr.url));
    }
    if let Ok(k) = yunta_domain::id::OutputName::parse("number") {
        outputs.insert(k, serde_json::json!(pr.number));
    }
    engine.append_next_event(
        run_id,
        Actor::engine(),
        EventBody::NodeFinished {
            node,
            visit,
            outputs,
        },
    )
}

fn collect_command_read_bindings(
    state: &RunState,
    checked: &CheckedWorkflow,
    reads: &[yunta_domain::workflow::ReadSpec],
) -> Vec<ReadBinding> {
    let active_nodes = yunta_domain::scheduler::active_walk_nodes(state, checked);
    let mut out = Vec::new();
    for spec in reads {
        if let ReadKind::NodeOutput { node, output, .. } = &spec.kind {
            if !active_nodes.contains(node) {
                continue;
            }
            let path = NodePath::from_node(node);
            if let Some(ns) = state.nodes.get(&path) {
                let src_visit = ns.last_finished_visit.unwrap_or_else(|| ns.visits.max(1));
                let digest = if let Some(d) = ns.documents.get(output) {
                    Some(d.clone())
                } else {
                    ns.outputs.get(output).and_then(|val| {
                        let bytes = serde_json::to_vec(val).ok()?;
                        Digest::parse(format!("sha256:{}", sha256_hex(&bytes))).ok()
                    })
                };
                if let Some(d) = digest {
                    out.push(ReadBinding {
                        read: format!("nodes.{node}.{output}"),
                        visit: src_visit,
                        digest: d,
                    });
                }
            }
        }
    }
    out
}

// Check decoded fields before validation can copy them into diagnostics or
// documents. Replacing a value could change the meaning of a workflow guard.
fn contains_proxy_credential(value: &serde_json::Value, credentials: &[String]) -> bool {
    let sensitive = |text: &str| credentials.iter().any(|secret| text.contains(secret));
    match value {
        serde_json::Value::String(text) => sensitive(text),
        serde_json::Value::Array(items) => items
            .iter()
            .any(|item| contains_proxy_credential(item, credentials)),
        serde_json::Value::Object(fields) => fields
            .iter()
            .any(|(key, value)| sensitive(key) || contains_proxy_credential(value, credentials)),
        _ => false,
    }
}

fn load_and_validate_command_outputs(
    engine: &Engine,
    run_id: &RunId,
    node: &NodePath,
    visit: u32,
    outputs_path: &Path,
    declared: &BTreeMap<OutputName, OutputType>,
    proxy_credentials: &[String],
) -> Result<BTreeMap<OutputName, serde_json::Value>, String> {
    use std::io::Read as _;

    // Open with `O_NOFOLLOW | O_NONBLOCK` on Unix so symlink replacement cannot race between
    // metadata check and open AND a FIFO (`mkfifo "$YUNTA_OUTPUTS"`) never deadlocks the open
    // waiting for a writer; then validate regular-file type, single hardlink (`nlink == 1`),
    // and size limit directly on the open file descriptor.
    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open_opts
            .custom_flags((nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK).bits());
    }
    let file = open_opts.open(outputs_path).map_err(|err| {
        let names = declared
            .keys()
            .map(OutputName::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "cannot open `$YUNTA_OUTPUTS` (`{}`) for command node `{node}` outputs [{names}] (must be a non-symlink regular file): {err}",
            outputs_path.display()
        )
    })?;
    let meta = file.metadata().map_err(|err| {
        format!(
            "cannot inspect `$YUNTA_OUTPUTS` (`{}`): {err}",
            outputs_path.display()
        )
    })?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "`$YUNTA_OUTPUTS` (`{}`) must be a regular file, not a symlink or special file",
            outputs_path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() > 1 {
            return Err(format!(
                "`$YUNTA_OUTPUTS` (`{}`) must not be a hard link (nlink={})",
                outputs_path.display(),
                meta.nlink()
            ));
        }
    }
    if meta.len() > MAX_STORED_OUTPUT_BYTES {
        return Err(format!(
            "`$YUNTA_OUTPUTS` size ({} bytes) exceeds limit ({MAX_STORED_OUTPUT_BYTES} bytes)",
            meta.len()
        ));
    }
    let mut raw_bytes = Vec::new();
    file.take(MAX_STORED_OUTPUT_BYTES.saturating_add(1))
        .read_to_end(&mut raw_bytes)
        .map_err(|err| format!("cannot read `$YUNTA_OUTPUTS`: {err}"))?;
    if u64::try_from(raw_bytes.len()).unwrap_or(u64::MAX) > MAX_STORED_OUTPUT_BYTES {
        return Err(format!(
            "`$YUNTA_OUTPUTS` exceeds maximum size ({MAX_STORED_OUTPUT_BYTES} bytes)"
        ));
    }
    let raw = String::from_utf8(raw_bytes)
        .map_err(|err| format!("`$YUNTA_OUTPUTS` is not valid UTF-8: {err}"))?;

    let parsed: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|err| format!("invalid JSON written to `$YUNTA_OUTPUTS`: {err}"))?;
    if !proxy_credentials.is_empty() && contains_proxy_credential(&parsed, proxy_credentials) {
        return Err("command output contains a proxy credential".to_string());
    }
    let Some(obj) = parsed.as_object() else {
        return Err(
            "`$YUNTA_OUTPUTS` must contain a JSON object mapping output names to values"
                .to_string(),
        );
    };

    // Validate and store every declared output BEFORE appending any events so a validation
    // error on a later output never leaves partial `DocumentAccepted` / `FindingPosted`
    // events committed in the run log.
    let mut validated = BTreeMap::new();
    let mut pending_events: Vec<EventBody> = Vec::new();
    let mut seen_finding_ids = BTreeSet::new();
    for (out_name, out_ty) in declared {
        let Some(val) = obj.get(out_name.as_str()) else {
            return Err(format!(
                "missing declared command output `{out_name}` in `$YUNTA_OUTPUTS`"
            ));
        };
        match out_ty {
            OutputType::Text => {
                if !val.is_string() {
                    return Err(format!("command output `{out_name}` must be a JSON string"));
                }
                validated.insert(out_name.clone(), val.clone());
            }
            OutputType::Int => {
                if !val.is_i64() && !val.is_u64() {
                    return Err(format!(
                        "command output `{out_name}` must be a JSON integer"
                    ));
                }
                validated.insert(out_name.clone(), val.clone());
            }
            OutputType::Bool => {
                if !val.is_boolean() {
                    return Err(format!(
                        "command output `{out_name}` must be a JSON boolean"
                    ));
                }
                validated.insert(out_name.clone(), val.clone());
            }
            OutputType::Paths => {
                let valid = val
                    .as_array()
                    .is_some_and(|arr| arr.iter().all(serde_json::Value::is_string));
                if !valid {
                    return Err(format!(
                        "command output `{out_name}` must be a JSON array of path strings"
                    ));
                }
                validated.insert(out_name.clone(), val.clone());
            }
            OutputType::Document(doc_kind) => {
                let mut extra_events = Vec::new();
                let (bytes, stored_val) = match doc_kind {
                    DocumentKind::Tasks | DocumentKind::Spec | DocumentKind::Recommendation => {
                        return Err(format!(
                            "command node `{node}` cannot emit `{out_name}` of restricted document kind; use an `agent` node so engine plan, proof, and judge-approval invariants apply"
                        ));
                    }
                    DocumentKind::Findings => {
                        let doc: FindingsDocument = serde_json::from_value(val.clone())
                            .map_err(|e| format!("invalid `findings` output `{out_name}`: {e}"))?;
                        for item in &doc.findings {
                            if !seen_finding_ids.insert(item.id.as_str().to_string()) {
                                return Err(format!(
                                    "invalid `findings` output `{out_name}`: duplicate finding id `{}`",
                                    item.id
                                ));
                            }
                            if item.proposed_criterion.is_some() {
                                return Err(format!(
                                    "invalid `findings` output `{out_name}`: command node finding `{}` cannot attach `proposed_criterion` (requires an `agent` review node to prove red on head)",
                                    item.id
                                ));
                            }
                        }
                        let b = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
                        let d = engine
                            .blobs()
                            .put(&b, MAX_STORED_OUTPUT_BYTES)
                            .map_err(|e| e.to_string())?;
                        let ids: Vec<&str> = doc.findings.iter().map(|f| f.id.as_str()).collect();
                        for item in &doc.findings {
                            extra_events.push(EventBody::FindingPosted {
                                id: item.id.clone(),
                                node: node.clone(),
                                severity: item.severity,
                                title: item.title.clone(),
                                location: item.location.clone(),
                            });
                        }
                        (
                            d.clone(),
                            serde_json::json!({ "digest": d.as_str(), "findings": ids }),
                        )
                    }
                    DocumentKind::Questions => {
                        let doc: QuestionsDocument = serde_json::from_value(val.clone())
                            .map_err(|e| format!("invalid `questions` output `{out_name}`: {e}"))?;
                        crate::tools::validate::validate_questions(&doc).map_err(|e| {
                            format!("invalid `questions` output `{out_name}`: {}", e.why)
                        })?;
                        let b = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
                        let d = engine
                            .blobs()
                            .put(&b, MAX_STORED_OUTPUT_BYTES)
                            .map_err(|e| e.to_string())?;
                        (d.clone(), serde_json::json!(d.as_str()))
                    }
                    DocumentKind::Text => {
                        let text = val.as_str().ok_or_else(|| {
                            format!("command text document output `{out_name}` must be a string")
                        })?;
                        let d = engine
                            .blobs()
                            .put(text.as_bytes(), MAX_STORED_OUTPUT_BYTES)
                            .map_err(|e| e.to_string())?;
                        (d, serde_json::json!(text))
                    }
                };
                pending_events.push(EventBody::DocumentAccepted {
                    node: node.clone(),
                    visit,
                    output: out_name.clone(),
                    doc_kind: *doc_kind,
                    digest: bytes,
                    session: None,
                    origin_seq: None,
                });
                pending_events.extend(extra_events);
                validated.insert(out_name.clone(), stored_val);
            }
        }
    }

    if !pending_events.is_empty() {
        let batch: Vec<(Actor, EventBody)> = pending_events
            .into_iter()
            .map(|body| (Actor::engine(), body))
            .collect();
        engine
            .append_next_events(run_id, batch)
            .map_err(|e| e.to_string())?;
    }
    Ok(validated)
}

fn render_receipt_markdown(
    receipt: &Receipt,
    receipt_digest: &Digest,
    wf_name: &str,
    events: &[Event],
) -> String {
    let mut out = String::new();
    if let Some(includes) = yunta_domain::event::included_change(events) {
        out.push_str(&format!("{includes}.\n\n"));
    }
    if !receipt.pending_usage.is_empty() {
        out.push_str("### Unsettled provider usage\n\n");
        for (start, pending) in &receipt.pending_usage {
            let used = amount_alone(pending.reported.used(), true);
            out.push_str(&format!(
                "- Turn {start} did not say what it used in all. {}\n",
                used.map_or_else(
                    || "Nothing is known of it.".to_owned(),
                    |used| format!("It used {}.", used.reader)
                )
            ));
        }
    }
    if !receipt.accepted_without_evidence.is_empty() {
        out.push_str("### Accepted Without Evidence\n");
        for dev in &receipt.accepted_without_evidence {
            out.push_str(&format!(
                "- `{}` on `{}` (accepted by `{}`): {}\n",
                dev.criterion, dev.node, dev.accepted_by, dev.reason
            ));
        }
        out.push('\n');
    }
    out.push_str(&format!(
        "## Yunta Delivery Receipt\n\n- Run: `{}`\n- Workflow: `{wf_name}`\n- Delivered commit: `{}`\n- Receipt digest: `{receipt_digest}`\n- Log digest (through seq `{}`): `{}`\n",
        receipt.run.as_str(),
        receipt.delivered_commit.as_deref().unwrap_or("none"),
        receipt.through.get(),
        receipt.log_digest,
    ));

    // Per-task 4-phase breakdown (`base -> proof -> head -> delivered`), keyed by owning
    // node path + task ID so sibling sub-workflow tasks with matching IDs stay distinct.
    let mut task_phases: BTreeMap<(NodePath, String), [Option<&'static str>; 4]> = BTreeMap::new();
    let mut task_digests: BTreeMap<(NodePath, String), BTreeSet<String>> = BTreeMap::new();
    for ev in events {
        if let EventBody::CriteriaJudged {
            node,
            task: Some(task_id),
            results,
            ..
        } = &ev.body
        {
            let key = (node.clone(), task_id.as_str().to_string());
            let entry = task_phases
                .entry(key.clone())
                .or_insert([None, None, None, None]);
            for r in results {
                let idx = match r.phase {
                    CriterionPhase::Base => 0,
                    CriterionPhase::Proof => 1,
                    CriterionPhase::Head => 2,
                    CriterionPhase::Delivered => 3,
                };
                let label = match &r.verdict {
                    CriterionVerdict::Green => "green",
                    CriterionVerdict::Red { .. } => "red",
                    CriterionVerdict::Skipped { .. } => "skipped",
                    CriterionVerdict::NoResult { .. } => "no_result",
                };
                if let Some(slot) = entry.get_mut(idx) {
                    *slot = Some(label);
                }
                if let Some(d) = &r.output {
                    task_digests
                        .entry(key.clone())
                        .or_default()
                        .insert(d.as_str().to_string());
                }
            }
        }
    }
    if !task_phases.is_empty() {
        out.push_str("\n### Task Verification (base -> proof -> head -> delivered)\n");
        for ((owner, task_id), phases) in &task_phases {
            let duplicate = task_phases.keys().filter(|(_, tid)| tid == task_id).count() > 1;
            let label = if duplicate || owner.parent().is_some() {
                format!("{owner}:{task_id}")
            } else {
                task_id.clone()
            };
            let digests = task_digests
                .get(&(owner.clone(), task_id.clone()))
                .map(|s| s.iter().cloned().collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            let digest_suffix = if digests.is_empty() {
                String::new()
            } else {
                format!(" (outputs: `{digests}`)")
            };
            out.push_str(&format!(
                "- `{label}`: base=`{}` -> proof=`{}` -> head=`{}` -> delivered=`{}`{digest_suffix}\n",
                phases[0].unwrap_or("-"),
                phases[1].unwrap_or("-"),
                phases[2].unwrap_or("-"),
                phases[3].unwrap_or("-"),
            ));
        }
    }

    out.push_str("\n### Delivery Verification\n");
    let latest_delivery = events.iter().rev().find_map(|e| match &e.body {
        EventBody::DeliveryJudged { results, .. } => Some(results),
        _ => None,
    });
    match latest_delivery {
        Some(results) if !results.is_empty() => {
            for r in results {
                let status = match &r.verdict {
                    CriterionVerdict::Green => "green",
                    CriterionVerdict::Red { .. } => "red",
                    CriterionVerdict::Skipped { .. } => "skipped",
                    CriterionVerdict::NoResult { .. } => "no_result",
                };
                let digest_note = r
                    .output
                    .as_ref()
                    .map(|d| format!(" (`{}`)", d.as_str()))
                    .unwrap_or_default();
                out.push_str(&format!("- `{}`: {status}{digest_note}\n", r.name));
            }
        }
        _ => out.push_str("- No delivery criteria declared.\n"),
    }

    // Gate decisions & human notes.
    let mut dec_nodes: BTreeMap<String, String> = BTreeMap::new();
    let mut dec_notes: BTreeMap<String, usize> = BTreeMap::new();
    let mut dec_answers: usize = 0;
    let mut resolved_decisions: Vec<(String, String, String, String, usize)> = Vec::new();
    for ev in events {
        match &ev.body {
            EventBody::DecisionOpened { decision, node, .. } => {
                dec_nodes.insert(decision.as_str().to_string(), node.as_str().to_string());
            }
            EventBody::DecisionNoted {
                decision,
                text: Some(_),
                ..
            } => {
                *dec_notes.entry(decision.as_str().to_string()).or_insert(0) += 1;
            }
            EventBody::NoteAnswered { .. } => {
                dec_answers += 1;
            }
            EventBody::DecisionResolved {
                decision,
                option,
                how,
                ..
            } => {
                let node = dec_nodes
                    .get(decision.as_str())
                    .cloned()
                    .unwrap_or_else(|| "decision".to_string());
                let notes = dec_notes.get(decision.as_str()).copied().unwrap_or(0);
                let how_s = how.as_str().to_string();
                resolved_decisions.push((
                    node,
                    option.as_str().to_string(),
                    how_s,
                    ev.actor.id.clone(),
                    notes,
                ));
            }
            _ => {}
        }
    }
    if !resolved_decisions.is_empty() {
        out.push_str("\n### Decisions & Notes\n");
        for (node, opt, how, actor, notes) in &resolved_decisions {
            out.push_str(&format!(
                "- `{node}`: `{opt}` ({how}, by `{actor}`, {notes} notes)\n"
            ));
        }
        if dec_answers > 0 {
            out.push_str(&format!("- Session note answers recorded: {dec_answers}\n"));
        }
    }

    if !receipt.knowledge_pins.is_empty() {
        out.push_str("\n### Knowledge Pins\n");
        for pin in &receipt.knowledge_pins {
            let sha = pin.pinned_sha.as_deref().unwrap_or("local");
            out.push_str(&format!(
                "- `{}` (`{}`): `{sha}` ({} docs)\n",
                pin.source_id, pin.kind, pin.doc_count
            ));
        }
    }

    if !receipt.sessions.is_empty() {
        out.push_str("\n### Sessions\n");
        for conversation in conversations(&receipt.sessions) {
            let providers = conversation.each_once(|s| s.provider.as_str());
            let boxes = conversation.each_once(|s| s.sandbox.as_str());
            // In code, because a gateway can name a model `@maker/model`, and outside of it a
            // forge reads that as a person.
            out.push_str(&format!(
                "- `{}` / `{}` (sandbox: `{}`)\n",
                providers.join("`, `"),
                conversation.figure(),
                boxes.join("`, `")
            ));
        }
    }
    out.push_str(&cost_section(receipt));
    out
}

/// What the run cost by model, for the body of its pull request: its tokens when nothing has a
/// price, or its readers may not see any.
fn cost_section(receipt: &Receipt) -> String {
    let known = receipt.known_use();
    let used = known.used();
    let Some(total) = amount_alone(used, receipt.used_at_least()) else {
        return String::new();
    };
    let priced = !used.has_no_price();
    let says = |meter: Meter| if priced { meter.reader } else { meter.amount };
    let title = if priced { "Cost" } else { "Usage" };
    let mut out = format!("\n### {title}\n\n{}\n\n", says(total));
    for of_model in known.iter() {
        let model = of_model.model.as_deref().unwrap_or("unknown model");
        if let Some(meter) = amount_alone(of_model.used(), false) {
            out.push_str(&format!("- `{model}`: {}\n", says(meter)));
        }
    }
    out
}

/// The box a session ran in, from the launch its `session_opened` recorded: the host config of
/// that moment, never this machine's current config.
fn receipt_sandbox_label(launch: &yunta_domain::launch::SessionLaunch) -> String {
    let backend = launch.sandbox.as_str();
    if launch.read_mode == ReadMode::Open {
        format!("{backend} (read.mode=open)")
    } else {
        backend.to_string()
    }
}

/// Builds a canonical verifiable [`Receipt`] covering `1..=through`, all opened
/// sessions, cited object digests, `unproven` tasks, and accepted deviations, and stores
/// it in the blob store.
fn build_and_store_receipt(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    events: &[Event],
    delivered: bool,
) -> Result<(Digest, Receipt), ProtocolError> {
    let through_seq = events.last().map(|e| e.seq).unwrap_or(Seq::FIRST);
    let prefix: Vec<&Event> = events
        .iter()
        .filter(|e| e.seq.get() <= through_seq.get())
        .collect();
    let log_json = serde_json::to_vec(&prefix).unwrap_or_default();
    let log_digest = Digest::parse(format!("sha256:{}", sha256_hex(&log_json)))
        .unwrap_or_else(|_| Digest::example());

    let mut seen_sessions: BTreeSet<SessionId> = BTreeSet::new();
    let mut sessions: Vec<ReceiptSession> = Vec::new();
    let mut cited_set: BTreeSet<Digest> = BTreeSet::new();
    let mut seen_unproven_plans: BTreeSet<super::DocIdentity> = BTreeSet::new();
    let mut accepted_without_evidence: Vec<AcceptedDeviation> = Vec::new();
    let mut contests = BTreeMap::new();
    let mut unkeyed = BTreeMap::new();

    let models_run = models_run(prefix.iter().copied());
    let went_on = sessions_that_went_on(events);
    for ev in &prefix {
        match &ev.body {
            EventBody::RunCreated {
                workflow_digest, ..
            } => {
                cited_set.insert(workflow_digest.clone());
            }
            EventBody::CallEntered {
                workflow_digest,
                prompt_files,
                ..
            } => {
                cited_set.insert(workflow_digest.clone());
                for d in prompt_files.values() {
                    cited_set.insert(d.clone());
                }
            }
            EventBody::SessionOpened {
                session,
                node,
                task,
                review_role,
                launch,
                ..
            } => {
                let first = seen_sessions.insert(session.clone());
                if let Some(ran) = models_run.of(session).filter(|_| first) {
                    let own = ran.own();
                    let before = went_on.get(session);
                    sessions.push(ReceiptSession {
                        id: session.clone(),
                        node: node.clone(),
                        task: task.clone(),
                        role: review_role.clone(),
                        provider: own.provider.clone(),
                        cli: own.cli,
                        model: own.id.clone(),
                        model_name: own.name.clone(),
                        goes_on_from: before.map(|before| before.from.clone()),
                        took_over: before.and_then(|before| before.took_over.clone()),
                        stand_in: ran.stand_in_view(),
                        earlier_stand_ins: ran.earlier_views(),
                        sandbox: receipt_sandbox_label(launch),
                        launch: launch.clone(),
                    });
                }
            }
            EventBody::DocumentAccepted {
                node,
                doc_kind,
                digest,
                origin_seq,
                ..
            } => {
                cited_set.insert(digest.clone());
                // Deduplicate genuine re-exports by `(digest, origin_seq)` while keeping
                // independent byte-identical sibling plans as separate unproven-task deviations.
                let plan_id: super::DocIdentity =
                    (digest.clone(), Some(origin_seq.unwrap_or(ev.seq.get())));
                if *doc_kind == DocumentKind::Tasks && seen_unproven_plans.insert(plan_id) {
                    if let Ok(bytes) = engine.blobs().get(digest) {
                        if let Ok(plan) = serde_json::from_slice::<TasksDocument>(&bytes) {
                            for task in plan.tasks {
                                if let Some(reason) = task.unproven {
                                    if !reason.trim().is_empty() {
                                        accepted_without_evidence.push(AcceptedDeviation {
                                            base_only: false,
                                            node: node.clone(),
                                            task: Some(task.id),
                                            criterion: "unproven_task".to_string(),
                                            reason,
                                            accepted_by: ev.actor.id.clone(),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            EventBody::CriterionContested {
                decision,
                node,
                task,
                criterion,
                reason,
                ..
            } => {
                let details = (node.clone(), task.clone(), reason.clone());
                if let Some(id) = decision {
                    contests.insert(id, details);
                } else {
                    unkeyed
                        .entry(criterion)
                        .and_modify(|value| *value = None)
                        .or_insert(Some(details));
                }
            }
            EventBody::ContestResolved {
                decision,
                accepted_criterion: Some(crit),
            } => {
                let (node, task, reason) = contests
                    .remove(decision)
                    .or_else(|| unkeyed.remove(crit).flatten())
                    .unwrap_or_else(|| {
                        (
                            NodePath::example(),
                            None,
                            "accepted contested deviation".to_string(),
                        )
                    });
                accepted_without_evidence.push(AcceptedDeviation {
                    base_only: events.iter().any(|e| matches!(&e.body, EventBody::DecisionResolved { decision: id, option, .. } if id == decision && option.as_str() == "approve_base")),
                    node,
                    task,
                    criterion: crit.clone(),
                    reason,
                    accepted_by: ev.actor.id.clone(),
                });
            }
            EventBody::DeliveryJudged { results, .. }
            | EventBody::CriteriaJudged { results, .. } => {
                for r in results {
                    if let Some(d) = &r.output {
                        cited_set.insert(d.clone());
                    }
                }
            }
            EventBody::PullRequestOpened { receipt, .. } => {
                cited_set.insert(receipt.clone());
            }
            _ => {}
        }
    }

    let knowledge_pins = engine.knowledge().current_pins().unwrap_or_default();
    let mut workflow_outputs = BTreeMap::new();
    let root_checked = engine.checked_workflow_for_run(run_id);
    if let Some(wf) = root_checked
        .as_ref()
        .map(|c| &c.workflow)
        .cloned()
        .or_else(|| engine.workflow_for_run(run_id))
    {
        let root_env = root_checked
            .as_ref()
            .map(|c| yunta_domain::scheduler::value_env_from_state(state, c));
        let active_nodes = root_checked
            .as_ref()
            .map(|c| yunta_domain::scheduler::active_walk_nodes(state, c));
        for (out_name, (_, target_ref)) in &wf.outputs {
            let trimmed = target_ref.trim().trim_end_matches('?');
            let is_plain_ref = trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
            if is_plain_ref && trimmed.starts_with("nodes.") {
                if let Some(rest) = trimmed.strip_prefix("nodes.") {
                    if let Some((nid, node_out)) = rest.split_once('.') {
                        if let (Ok(np), Ok(on)) =
                            (NodePath::parse(nid), OutputName::parse(node_out))
                        {
                            let in_walk = active_nodes
                                .as_ref()
                                .is_none_or(|act| act.contains(&np.leaf()));
                            if in_walk {
                                if let Some(ns) = state.nodes.get(&np) {
                                    if let Some(val) = ns.outputs.get(&on) {
                                        workflow_outputs.insert(out_name.clone(), val.clone());
                                    } else if let Some(d) = ns.documents.get(&on) {
                                        workflow_outputs.insert(
                                            out_name.clone(),
                                            serde_json::json!(d.as_str()),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            } else if let Some(env) = root_env.as_ref() {
                let evaluated = env.values.get(trimmed).cloned().or_else(|| {
                    yunta_domain::expr::parse_expr(trimmed)
                        .ok()
                        .and_then(|expr| yunta_domain::expr::eval_expr(&expr, env).ok().flatten())
                });
                if let Some(ev) = evaluated {
                    let jv = match ev {
                        yunta_domain::expr::ExprValue::Bool(b) => Some(serde_json::json!(b)),
                        yunta_domain::expr::ExprValue::Int(i)
                        | yunta_domain::expr::ExprValue::DocumentCount(i) => {
                            Some(serde_json::json!(i))
                        }
                        yunta_domain::expr::ExprValue::Text(s) => Some(serde_json::json!(s)),
                        yunta_domain::expr::ExprValue::Paths(v)
                        | yunta_domain::expr::ExprValue::ListText(v) => Some(serde_json::json!(v)),
                        yunta_domain::expr::ExprValue::Absent => None,
                    };
                    if let Some(val) = jv {
                        workflow_outputs.insert(out_name.clone(), val);
                    }
                }
            }
        }
    }
    let receipt = Receipt {
        target: state.run_target(),
        run: run_id.clone(),
        through: through_seq,
        log_digest,
        delivered_commit: delivered.then(|| state.head_commit.clone()),
        accepted_without_evidence,
        sessions,
        spent: state.spent(),
        at_least: state.sessions.values().any(|session| session.at_least),
        pending_usage: state.pending_usage(),
        cited_objects: cited_set.into_iter().collect(),
        knowledge_pins,
        workflow_outputs,
        created_at: engine.now(),
    };
    let raw = serde_json::to_vec_pretty(&receipt).unwrap_or_default();
    let digest = engine
        .blobs()
        .put(&raw, MAX_STORED_OUTPUT_BYTES)
        .map_err(crate::engine::store_error_to_protocol)?;
    Ok((digest, receipt))
}

/// Executes `Step::Finish`, computing a canonical verifiable [`Receipt`] covering
/// `1..=through`, all opened sessions, cited object digests, and accepted deviations.
pub fn execute_finish_run(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    outcome: RunOutcome,
) -> Result<(), ProtocolError> {
    execute_release_tree(engine, run_id, state)?;
    let fresh_events = engine.events_for_run(run_id)?;
    let (digest, _) = build_and_store_receipt(
        engine,
        run_id,
        state,
        &fresh_events,
        outcome == RunOutcome::Delivered,
    )?;
    engine.append_next_event(
        run_id,
        Actor::engine(),
        EventBody::RunFinished {
            outcome,
            receipt: digest,
        },
    )?;
    crate::learning::capture_run_completed_signal(engine, run_id, state, Some(outcome));
    Ok(())
}

/// Checks whether `needle` still exists inside any file matching `in_glob` under `tree`.
/// Returns `true` if `needle` is STILL FOUND (criterion is red), `false` if gone (green).
pub fn evaluate_gone_criterion(tree: &Path, needle: &str, in_glob: &str) -> bool {
    let matcher = GlobBuilder::new(in_glob)
        .literal_separator(true)
        .build()
        .ok()
        .map(|g| g.compile_matcher());
    yunta_blocking::run(|| a_file_contains(tree, needle, matcher.as_ref()))
}

fn a_file_contains(tree: &Path, needle: &str, matcher: Option<&globset::GlobMatcher>) -> bool {
    let mut it = walkdir::WalkDir::new(tree)
        .follow_links(false)
        .min_depth(1)
        .into_iter();
    while let Some(entry_res) = it.next() {
        let Ok(entry) = entry_res else {
            continue;
        };
        let name = entry.file_name();
        if name == ".git" || name == ".yunta" {
            if entry.file_type().is_dir() {
                it.skip_current_dir();
            }
            continue;
        }
        if entry.file_type().is_file() {
            let rel = entry
                .path()
                .strip_prefix(tree)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let matches = matcher.is_none_or(|m| m.is_match(&rel));
            if matches {
                if let Ok(content) = std::fs::read_to_string(entry.path()) {
                    if content.contains(needle) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

struct DeliveryChecks {
    specs: Vec<CheckSpec>,
    tasks: super::tasks::TaskChecks,
    missing: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn collect_delivery_checks(
    engine: &Engine,
    state: &RunState,
    events: &[Event],
    checked: &CheckedWorkflow,
    step: &StepId,
    delivery_point: &str,
    call_path: Option<&NodePath>,
    includes_enclosing_invariants: bool,
    extra_invariant_plans: &[(String, yunta_domain::workflow::Workflow)],
) -> DeliveryChecks {
    let active_scope = call_path.map(NodePath::as_str);
    let mut seen_invariants = BTreeSet::new();
    let mut specs = Vec::new();

    // 1. Workflow invariants (`command` nodes with `invariant: true`) across the active workflow
    //    and any enclosing or completed sub-workflows. Each workflow's invariants are qualified
    //    by their owning call path so a child invariant can never shadow an enclosing invariant.
    let active_label = active_scope.unwrap_or("");
    let plan_entries = std::iter::once((active_label, &checked.workflow)).chain(
        extra_invariant_plans
            .iter()
            .map(|(scope, wf)| (scope.as_str(), wf)),
    );
    for (scope, wf) in plan_entries {
        for (inv_id, node) in &wf.nodes {
            if !node.is_invariant() {
                continue;
            }
            let check_id = if scope.is_empty() {
                format!("invariant:{inv_id}")
            } else {
                format!("invariant:{scope}/{inv_id}")
            };
            if !seen_invariants.insert(check_id.clone()) {
                continue;
            }
            if let NodeKind::Command(c) = &node.kind {
                let (cmd, cmd_spec, cmd_name) = if let Some((_, s)) = &c.script {
                    (Some(s.clone()), None, None)
                } else if let Some((_, name)) = &c.run {
                    let def = state.config.commands.get(name);
                    (
                        def.map(|d| d.cmd.clone()),
                        def,
                        Some(name.as_str().to_string()),
                    )
                } else {
                    (None, None, None)
                };
                if let Some(command) = cmd {
                    let env_opt = c
                        .environment
                        .as_ref()
                        .or_else(|| cmd_spec.and_then(|d| d.environment.as_ref()))
                        .map(|e| e.as_str().to_string());
                    specs.push(CheckSpec {
                        id: check_id,
                        proves: node
                            .common
                            .description
                            .clone()
                            .unwrap_or_else(|| format!("Invariant `{inv_id}` holds")),
                        command,
                        is_guard: true,
                        is_compile_fast_fail: false,
                        requires_base_proof: false,
                        report_junit: cmd_spec.is_some_and(|d| {
                            d.report == yunta_domain::config::CommandReportFormat::JunitXml
                        }),
                        flake_sensitive: cmd_spec.is_some_and(|d| d.flake_sensitive),
                        repeatable: cmd_spec.is_some_and(|d| d.repeatable),
                        environment: env_opt,
                        command_name: cmd_name,
                    });
                }
            }
        }
    }

    // 2. Project guards from `.yunta/config.yaml`.
    for guard_name in &state.config.guards {
        if let Some(cmd_def) = state.config.commands.get(guard_name) {
            specs.push(CheckSpec {
                id: format!("guard:{guard_name}"),
                proves: format!("Project guard `{guard_name}` passes"),
                command: cmd_def.cmd.clone(),
                is_guard: true,
                is_compile_fast_fail: guard_name.as_str().contains("check")
                    || guard_name.as_str().contains("compile"),
                requires_base_proof: false,
                report_junit: cmd_def.report == yunta_domain::config::CommandReportFormat::JunitXml,
                flake_sensitive: cmd_def.flake_sensitive,
                repeatable: cmd_def.repeatable,
                environment: cmd_def.environment.as_ref().map(|e| e.as_str().to_string()),
                command_name: Some(guard_name.as_str().to_string()),
            });
        }
    }

    let preview = *step != StepId::run_level(StepKind::DeliveryJudge, 1)
        && NodeId::parse(delivery_point.rsplit('/').next().unwrap_or_default()).is_ok_and(|id| {
            checked
                .workflow
                .nodes
                .get(&id)
                .is_some_and(|node| matches!(node.kind, NodeKind::Gate(_)))
                && yunta_domain::scheduler::precedes_edits(&id, checked, state)
        });
    let point = if preview {
        super::tasks::Checkpoint::Edit
    } else if let Some(scope) = call_path.filter(|_| !includes_enclosing_invariants) {
        super::tasks::Checkpoint::Call(scope)
    } else {
        super::tasks::Checkpoint::Delivery
    };
    match super::tasks::applied_checks(engine, state, events, checked, &state.config, point) {
        Ok(tasks) => DeliveryChecks {
            specs,
            tasks,
            missing: None,
        },
        Err(cause) => DeliveryChecks {
            specs,
            tasks: Default::default(),
            missing: Some(cause),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ClosedTaskSpecBinding {
    Exact(Option<super::DocLineageId>),
}

/// Active accepted plan entry reconstructed from the run event log, carrying its exact lineage
/// `(plan_digest, plan_lineage)`, bound closed tasks, and distinct per-closure spec bindings
/// across root and sibling sub-workflow calls.
pub(crate) struct ActivePlanEntry {
    pub(crate) plan_digest: Digest,
    pub(crate) plan_lineage: super::DocLineage,
    pub(crate) closed_task_bindings: BTreeMap<String, BTreeSet<ClosedTaskSpecBinding>>,
}

/// Resolves historical closures with missing origin fields without attaching a sibling's
/// identical submission.
pub(crate) struct ActivePlansSummary {
    pub(crate) plans: Vec<ActivePlanEntry>,
    pub(crate) spec_docs: BTreeMap<Digest, SpecDocument>,
    pub(crate) plan_origins: BTreeMap<Digest, usize>,
    pub(crate) proof_origins: BTreeMap<Digest, usize>,
    pub(crate) evidence_errors: Vec<String>,
}

pub(crate) fn collect_active_plans_and_closed_tasks(
    engine: &Engine,
    events: &[Event],
) -> ActivePlansSummary {
    let mut plans_by_producer: BTreeMap<
        (NodePath, OutputName),
        (super::DocIdentity, Option<yunta_domain::id::SessionId>),
    > = BTreeMap::new();
    let mut specs_by_producer: BTreeMap<
        (NodePath, OutputName),
        (super::DocIdentity, Option<yunta_domain::id::SessionId>),
    > = BTreeMap::new();
    let mut plan_order: Vec<super::DocIdentity> = Vec::new();
    let mut plan_docs: BTreeMap<Digest, TasksDocument> = BTreeMap::new();
    let mut spec_docs: BTreeMap<Digest, SpecDocument> = BTreeMap::new();
    let mut latest_plan_by_scope: BTreeMap<Option<NodePath>, super::DocLineageId> = BTreeMap::new();
    let mut latest_spec_by_scope: BTreeMap<Option<NodePath>, (super::DocLineageId, SpecDocument)> =
        BTreeMap::new();
    let mut call_input_plans_by_scope: BTreeMap<NodePath, Vec<super::DocLineageId>> =
        BTreeMap::new();
    let mut call_input_specs_by_scope: BTreeMap<NodePath, Vec<super::DocLineageId>> =
        BTreeMap::new();
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
    enum PendingSpecBinding {
        Exact(Option<super::DocLineageId>),
        DeferredScope(Option<NodePath>),
    }
    let mut closed_bindings_by_plan: BTreeMap<
        super::DocLineageId,
        BTreeMap<String, BTreeSet<PendingSpecBinding>>,
    > = BTreeMap::new();
    let mut evidence_errors: Vec<String> = Vec::new();

    for ev in events {
        match &ev.body {
            EventBody::CallEntered {
                node: call_node,
                input_documents,
                ..
            } => {
                // Finalize any deferred-scope closures belonging to the re-entered call (or its
                // descendants) BEFORE clearing `latest_spec_by_scope` so a surviving parent plan's
                // prior-invocation closure never attaches to a spec accepted in the new invocation.
                for task_map in closed_bindings_by_plan.values_mut() {
                    for bindings in task_map.values_mut() {
                        let mut updated = BTreeSet::new();
                        for b in std::mem::take(bindings) {
                            match b {
                                PendingSpecBinding::DeferredScope(ref sc)
                                    if sc.as_ref().is_some_and(|s| {
                                        s == call_node || s.strip_prefix(call_node).is_some()
                                    }) =>
                                {
                                    let resolved =
                                        latest_spec_by_scope.get(sc).map(|((sd, _), _)| {
                                            let scope_spec_inputs = sc
                                                .as_ref()
                                                .and_then(|cp| call_input_specs_by_scope.get(cp))
                                                .map(Vec::as_slice)
                                                .unwrap_or(&[]);
                                            let spec_lin =
                                                super::infer_scoped_historical_doc_lineage(
                                                    sd,
                                                    sc.as_ref(),
                                                    None,
                                                    specs_by_producer.iter().map(
                                                        |((p, _), (id, sess))| {
                                                            (p, id, sess.as_ref())
                                                        },
                                                    ),
                                                    scope_spec_inputs.iter(),
                                                );
                                            (sd.clone(), spec_lin)
                                        });
                                    updated.insert(PendingSpecBinding::Exact(resolved));
                                }
                                other => {
                                    updated.insert(other);
                                }
                            }
                        }
                        *bindings = updated;
                    }
                }
                // Re-entering a call evicts prior plans/specs produced inside or exported on
                // `call_node` and prunes any bindings whose lineage has no surviving producer.
                plans_by_producer
                    .retain(|(p, _), _| p != call_node && p.strip_prefix(call_node).is_none());
                specs_by_producer
                    .retain(|(p, _), _| p != call_node && p.strip_prefix(call_node).is_none());
                latest_plan_by_scope.retain(|scope, _| {
                    scope
                        .as_ref()
                        .is_none_or(|s| s != call_node && s.strip_prefix(call_node).is_none())
                });
                latest_spec_by_scope.retain(|scope, _| {
                    scope
                        .as_ref()
                        .is_none_or(|s| s != call_node && s.strip_prefix(call_node).is_none())
                });
                call_input_plans_by_scope
                    .retain(|s, _| s != call_node && s.strip_prefix(call_node).is_none());
                call_input_specs_by_scope
                    .retain(|s, _| s != call_node && s.strip_prefix(call_node).is_none());
                let mut call_plan_inputs: Vec<super::DocLineageId> = Vec::new();
                let mut call_spec_inputs: Vec<super::DocLineageId> = Vec::new();
                let mut last_loaded_spec: Option<(Digest, SpecDocument)> = None;
                for doc_ref in input_documents.values() {
                    let resolved_lineage = match doc_ref.origin_seq {
                        Some(orig) => super::DocLineage::Exact(orig),
                        None => match doc_ref.doc_kind {
                            DocumentKind::Tasks => super::infer_historical_doc_lineage(
                                &doc_ref.digest,
                                doc_ref.source_session.as_ref(),
                                plans_by_producer
                                    .values()
                                    .map(|(id, sess)| (id, sess.as_ref())),
                            ),
                            DocumentKind::Spec => super::infer_historical_doc_lineage(
                                &doc_ref.digest,
                                doc_ref.source_session.as_ref(),
                                specs_by_producer
                                    .values()
                                    .map(|(id, sess)| (id, sess.as_ref())),
                            ),
                            _ => super::DocLineage::UniqueHistorical,
                        },
                    };
                    let id: super::DocLineageId = (doc_ref.digest.clone(), resolved_lineage);
                    match doc_ref.doc_kind {
                        DocumentKind::Tasks => {
                            let loaded = if plan_docs.contains_key(&doc_ref.digest) {
                                true
                            } else if let Ok(bytes) = engine.blobs().get(&doc_ref.digest) {
                                if let Ok(doc) = serde_json::from_slice::<TasksDocument>(&bytes) {
                                    plan_docs.insert(doc_ref.digest.clone(), doc);
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            };
                            if loaded {
                                call_plan_inputs.push(id);
                            }
                        }
                        DocumentKind::Spec => {
                            if let Ok(bytes) = engine.blobs().get(&doc_ref.digest) {
                                if let Ok(doc) = serde_json::from_slice::<SpecDocument>(&bytes) {
                                    spec_docs.insert(doc_ref.digest.clone(), doc.clone());
                                    last_loaded_spec = Some((doc_ref.digest.clone(), doc));
                                    call_spec_inputs.push(id);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if let Some((last_d, _)) = call_plan_inputs.last() {
                    let lin = super::infer_scoped_historical_doc_lineage(
                        last_d,
                        Some(call_node),
                        None,
                        plans_by_producer
                            .iter()
                            .map(|((p, _), (id, sess))| (p, id, sess.as_ref())),
                        call_plan_inputs.iter(),
                    );
                    latest_plan_by_scope.insert(Some(call_node.clone()), (last_d.clone(), lin));
                }
                if let Some((last_sd, last_doc)) = last_loaded_spec {
                    let lin = super::infer_scoped_historical_doc_lineage(
                        &last_sd,
                        Some(call_node),
                        None,
                        specs_by_producer
                            .iter()
                            .map(|((p, _), (id, sess))| (p, id, sess.as_ref())),
                        call_spec_inputs.iter(),
                    );
                    latest_spec_by_scope
                        .insert(Some(call_node.clone()), ((last_sd, lin), last_doc));
                }
                if !call_plan_inputs.is_empty() {
                    call_input_plans_by_scope.insert(call_node.clone(), call_plan_inputs);
                }
                if !call_spec_inputs.is_empty() {
                    call_input_specs_by_scope.insert(call_node.clone(), call_spec_inputs);
                }
                // Producer maps are the single canonical source of truth for document lineage
                // liveness across `CallEntered`, replacement, and final active selection.
                let plan_alive = |id: &super::DocLineageId| -> bool {
                    super::doc_lineage_alive(id, plans_by_producer.values().map(|(ad, _)| ad))
                };
                let spec_alive = |id: &super::DocLineageId| -> bool {
                    super::doc_lineage_alive(id, specs_by_producer.values().map(|(ad, _)| ad))
                };
                // Drop dangling parent-scope latest entries and forwarded inputs whose producer was evicted.
                latest_plan_by_scope.retain(|_, id| plan_alive(id));
                latest_spec_by_scope.retain(|_, (id, _)| spec_alive(id));
                for inputs in call_input_plans_by_scope.values_mut() {
                    inputs.retain(plan_alive);
                }
                call_input_plans_by_scope.retain(|_, v| !v.is_empty());
                for inputs in call_input_specs_by_scope.values_mut() {
                    inputs.retain(spec_alive);
                }
                call_input_specs_by_scope.retain(|_, v| !v.is_empty());
                closed_bindings_by_plan.retain(|id, _| plan_alive(id));
                // Prune any closed-task spec bindings whose spec lineage is no longer alive.
                for task_map in closed_bindings_by_plan.values_mut() {
                    for bindings in task_map.values_mut() {
                        bindings.retain(|b| match b {
                            PendingSpecBinding::Exact(Some(sd)) => spec_alive(sd),
                            _ => true,
                        });
                    }
                    task_map.retain(|_, b| !b.is_empty());
                }
            }
            EventBody::TaskClosed {
                node,
                task,
                passed: true,
                plan_digest,
                plan_origin,
                spec_digest,
                spec_origin,
                ..
            } => {
                let scope = node.parent();
                let scope_plan_inputs = scope
                    .as_ref()
                    .and_then(|cp| call_input_plans_by_scope.get(cp))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let scope_spec_inputs = scope
                    .as_ref()
                    .and_then(|cp| call_input_specs_by_scope.get(cp))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let (target_id, binding) = if let Some(pd) = plan_digest {
                    if let Some(sd) = spec_digest {
                        if !spec_docs.contains_key(sd) {
                            match engine.blobs().get(sd) {
                                Ok(b) => match serde_json::from_slice::<SpecDocument>(&b) {
                                    Ok(sp) => {
                                        spec_docs.insert(sd.clone(), sp);
                                    }
                                    Err(_) => evidence_errors.push(format!(
                                        "corrupt spec document blob `{}` referenced by TaskClosed",
                                        sd.as_str()
                                    )),
                                },
                                Err(_) => evidence_errors.push(format!(
                                    "missing spec document blob `{}` referenced by TaskClosed",
                                    sd.as_str()
                                )),
                            }
                        }
                    }
                    let resolved_plan_id = if let Some(orig) = plan_origin {
                        (pd.clone(), super::DocLineage::Exact(*orig))
                    } else {
                        let inferred = super::infer_scoped_historical_doc_lineage(
                            pd,
                            scope.as_ref(),
                            None,
                            plans_by_producer
                                .iter()
                                .map(|((p, _), (id, sess))| (p, id, sess.as_ref())),
                            scope_plan_inputs.iter(),
                        );
                        (pd.clone(), inferred)
                    };
                    let resolved_spec_id = spec_digest.as_ref().map(|sd| {
                        if let Some(orig) = spec_origin {
                            (sd.clone(), super::DocLineage::Exact(*orig))
                        } else {
                            let inferred = super::infer_scoped_historical_doc_lineage(
                                sd,
                                scope.as_ref(),
                                None,
                                specs_by_producer
                                    .iter()
                                    .map(|((p, _), (id, sess))| (p, id, sess.as_ref())),
                                scope_spec_inputs.iter(),
                            );
                            (sd.clone(), inferred)
                        }
                    });
                    (
                        Some(resolved_plan_id),
                        PendingSpecBinding::Exact(resolved_spec_id),
                    )
                } else {
                    let found = latest_plan_by_scope
                        .get(&scope)
                        .filter(|(d, _)| {
                            plan_docs
                                .get(d)
                                .is_some_and(|p| p.tasks.iter().any(|t| t.id == *task))
                        })
                        .map(|(d, _)| {
                            let resolved = super::infer_scoped_historical_doc_lineage(
                                d,
                                scope.as_ref(),
                                None,
                                plans_by_producer
                                    .iter()
                                    .map(|((p, _), (id, sess))| (p, id, sess.as_ref())),
                                scope_plan_inputs.iter(),
                            );
                            (d.clone(), resolved)
                        });
                    // Preserve any spec already accepted in `scope` independently of whether the
                    // plan lineage is exact or ambiguous; when no spec exists at close time,
                    // preserve the closure's own `scope` per closure so later-accepted specs in
                    // that scope are resolved accurately across multiple calls or exact plans.
                    let binding = if let Some(((sd, _), _)) = latest_spec_by_scope.get(&scope) {
                        let spec_lin = super::infer_scoped_historical_doc_lineage(
                            sd,
                            scope.as_ref(),
                            None,
                            specs_by_producer
                                .iter()
                                .map(|((p, _), (id, sess))| (p, id, sess.as_ref())),
                            scope_spec_inputs.iter(),
                        );
                        PendingSpecBinding::Exact(Some((sd.clone(), spec_lin)))
                    } else {
                        PendingSpecBinding::DeferredScope(scope.clone())
                    };
                    (found, binding)
                };
                if let Some(id) = target_id {
                    closed_bindings_by_plan
                        .entry(id)
                        .or_default()
                        .entry(task.to_string())
                        .or_default()
                        .insert(binding);
                }
            }
            EventBody::DocumentAccepted {
                node,
                output,
                doc_kind: DocumentKind::Tasks,
                digest,
                session,
                origin_seq,
                ..
            } => match engine.blobs().get(digest) {
                Ok(bytes) => match serde_json::from_slice::<TasksDocument>(&bytes) {
                    Ok(doc) => {
                        let key = (node.clone(), output.clone());
                        let orig = origin_seq.unwrap_or(ev.seq.get());
                        let new_id: super::DocIdentity = (digest.clone(), Some(orig));
                        let new_lin_id: super::DocLineageId =
                            (digest.clone(), super::DocLineage::Exact(orig));
                        let old_id =
                            plans_by_producer.insert(key, (new_id.clone(), session.clone()));
                        if let Some((prev, _)) = old_id {
                            if prev != new_id
                                && !plans_by_producer.values().any(|(id, _)| id == &prev)
                            {
                                let digest_still_alive =
                                    plans_by_producer.values().any(|((d, _), _)| d == &prev.0);
                                latest_plan_by_scope.retain(|_, id| {
                                    !super::doc_lineage_evicted_by_replacement(
                                        &prev,
                                        id,
                                        digest_still_alive,
                                    )
                                });
                                for inputs in call_input_plans_by_scope.values_mut() {
                                    inputs.retain(|id| {
                                        !super::doc_lineage_evicted_by_replacement(
                                            &prev,
                                            id,
                                            digest_still_alive,
                                        )
                                    });
                                }
                                call_input_plans_by_scope.retain(|_, v| !v.is_empty());
                                closed_bindings_by_plan.retain(|id, _| {
                                    !super::doc_lineage_evicted_by_replacement(
                                        &prev,
                                        id,
                                        digest_still_alive,
                                    )
                                });
                            }
                        }
                        let scope = node.parent();
                        latest_plan_by_scope.insert(scope, new_lin_id);
                        plan_docs.insert(digest.clone(), doc);
                        if !plan_order.contains(&new_id) {
                            plan_order.push(new_id);
                        }
                    }
                    Err(_) => evidence_errors.push(format!(
                        "corrupt parent tasks document blob `{}`",
                        digest.as_str()
                    )),
                },
                Err(_) => evidence_errors.push(format!(
                    "missing parent tasks document blob `{}`",
                    digest.as_str()
                )),
            },
            EventBody::DocumentAccepted {
                node,
                output,
                doc_kind: DocumentKind::Spec,
                digest,
                session,
                origin_seq,
                ..
            } => match engine.blobs().get(digest) {
                Ok(bytes) => match serde_json::from_slice::<SpecDocument>(&bytes) {
                    Ok(doc) => {
                        let key = (node.clone(), output.clone());
                        let orig = origin_seq.unwrap_or(ev.seq.get());
                        let new_id: super::DocIdentity = (digest.clone(), Some(orig));
                        let new_lin_id: super::DocLineageId =
                            (digest.clone(), super::DocLineage::Exact(orig));
                        let old_spec =
                            specs_by_producer.insert(key, (new_id.clone(), session.clone()));
                        if let Some((prev, _)) = old_spec {
                            if prev != new_id
                                && !specs_by_producer.values().any(|(id, _)| id == &prev)
                            {
                                let digest_still_alive =
                                    specs_by_producer.values().any(|((d, _), _)| d == &prev.0);
                                latest_spec_by_scope.retain(|_, (id, _)| {
                                    !super::doc_lineage_evicted_by_replacement(
                                        &prev,
                                        id,
                                        digest_still_alive,
                                    )
                                });
                                for inputs in call_input_specs_by_scope.values_mut() {
                                    inputs.retain(|id| {
                                        !super::doc_lineage_evicted_by_replacement(
                                            &prev,
                                            id,
                                            digest_still_alive,
                                        )
                                    });
                                }
                                call_input_specs_by_scope.retain(|_, v| !v.is_empty());
                                // Evict obsolete closures bound to the replaced spec lineage so
                                // revised spec criteria are re-executed and enforced cleanly.
                                for task_map in closed_bindings_by_plan.values_mut() {
                                    for bindings in task_map.values_mut() {
                                        bindings.retain(|b| match b {
                                            PendingSpecBinding::Exact(Some(sd)) => {
                                                !super::doc_lineage_evicted_by_replacement(
                                                    &prev,
                                                    sd,
                                                    digest_still_alive,
                                                )
                                            }
                                            _ => true,
                                        });
                                    }
                                    task_map.retain(|_, b| !b.is_empty());
                                }
                            }
                        }
                        spec_docs.insert(digest.clone(), doc.clone());
                        latest_spec_by_scope.insert(node.parent(), (new_lin_id, doc));
                    }
                    Err(_) => evidence_errors.push(format!(
                        "corrupt parent spec document blob `{}`",
                        digest.as_str()
                    )),
                },
                Err(_) => evidence_errors.push(format!(
                    "missing parent spec document blob `{}`",
                    digest.as_str()
                )),
            },
            _ => {}
        }
    }

    // Resolve every `PendingSpecBinding` (including per-closure deferred scopes on both exact
    // and ambiguous plans) into concrete `ClosedTaskSpecBinding::Exact(...)` entries against the
    // closure's own owning scope so multi-call and child-scope later specs are never lost.
    let finalize_bindings = |pending: BTreeMap<String, BTreeSet<PendingSpecBinding>>|
     -> BTreeMap<String, BTreeSet<ClosedTaskSpecBinding>> {
        let mut out: BTreeMap<String, BTreeSet<ClosedTaskSpecBinding>> = BTreeMap::new();
        for (task_id, bset) in pending {
            let entry = out.entry(task_id).or_default();
            for b in bset {
                match b {
                    PendingSpecBinding::Exact(sd) => {
                        entry.insert(ClosedTaskSpecBinding::Exact(sd));
                    }
                    PendingSpecBinding::DeferredScope(closure_scope) => {
                        let resolved =
                            latest_spec_by_scope
                                .get(&closure_scope)
                                .map(|((sd, _), _)| {
                                    let scope_spec_inputs = closure_scope
                                        .as_ref()
                                        .and_then(|cp| call_input_specs_by_scope.get(cp))
                                        .map(Vec::as_slice)
                                        .unwrap_or(&[]);
                                    let spec_lin = super::infer_scoped_historical_doc_lineage(
                                        sd,
                                        closure_scope.as_ref(),
                                        None,
                                        specs_by_producer
                                            .iter()
                                            .map(|((p, _), (id, sess))| (p, id, sess.as_ref())),
                                        scope_spec_inputs.iter(),
                                    );
                                    (sd.clone(), spec_lin)
                                });
                        entry.insert(ClosedTaskSpecBinding::Exact(resolved));
                    }
                }
            }
        }
        out
    };

    let active_ids: BTreeSet<&super::DocIdentity> =
        plans_by_producer.values().map(|(id, _)| id).collect();
    let active_origin_counts =
        super::count_distinct_origins_by_digest(plans_by_producer.values().map(|(id, _)| id));
    let mut emitted_ids: BTreeSet<super::DocIdentity> = BTreeSet::new();
    let mut plans = Vec::new();
    for plan_id in plan_order {
        if !active_ids.contains(&plan_id) || !emitted_ids.insert(plan_id.clone()) {
            continue;
        }
        if !plan_docs.contains_key(&plan_id.0) {
            continue;
        }
        let plan_lineage = super::DocLineage::from_opt_origin(plan_id.1);
        let mut pending_bindings = closed_bindings_by_plan
            .remove(&(plan_id.0.clone(), plan_lineage))
            .unwrap_or_default();
        // Attach `UniqueHistorical` closures ONLY when this digest has a single surviving origin;
        // never attach `Ambiguous` closures to any sibling by iteration order.
        if active_origin_counts.get(&plan_id.0).copied().unwrap_or(0) == 1 {
            if let Some(unique_hist) = closed_bindings_by_plan
                .remove(&(plan_id.0.clone(), super::DocLineage::UniqueHistorical))
            {
                for (task_id, bset) in unique_hist {
                    pending_bindings.entry(task_id).or_default().extend(bset);
                }
            }
        }
        let closed_task_bindings = finalize_bindings(pending_bindings);
        plans.push(ActivePlanEntry {
            plan_digest: plan_id.0,
            plan_lineage,
            closed_task_bindings,
        });
    }
    // Preserve any remaining ambiguous or unattributed closures in their own isolated entries
    // (`plan_lineage: Ambiguous`) so delivery still enforces their criteria (including per-closure
    // resolved specs across any number of scopes) without assigning them to an unrelated sibling.
    for ((digest, lin), pending_bindings) in closed_bindings_by_plan {
        if pending_bindings.is_empty() {
            continue;
        }
        if !plan_docs.contains_key(&digest) {
            continue;
        }
        let preserved_lineage = match lin {
            super::DocLineage::Exact(o) => super::DocLineage::Exact(o),
            super::DocLineage::UniqueHistorical | super::DocLineage::Ambiguous => {
                super::DocLineage::Ambiguous
            }
        };
        let closed_task_bindings = finalize_bindings(pending_bindings);
        plans.push(ActivePlanEntry {
            plan_digest: digest,
            plan_lineage: preserved_lineage,
            closed_task_bindings,
        });
    }

    ActivePlansSummary {
        plans,
        plan_origins: active_origin_counts,
        proof_origins: super::count_distinct_origins_by_digest(
            specs_by_producer.values().map(|(id, _)| id),
        ),
        spec_docs,
        evidence_errors,
    }
}

/// Emits `RunStopped` on terminal session stops (`ProviderLimit`, a cap),
/// releasing any in-memory tree lease lock while leaving the worktree intact on disk for `resume`.
pub fn emit_run_stopped(
    engine: &Engine,
    run_id: &RunId,
    reason: StopReason,
) -> Result<(), ProtocolError> {
    if engine.is_shutting_down() {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("daemon_shutting_down"),
            "daemon is shutting down",
        ));
    }
    engine.release_all_leases_for_run(run_id);
    engine.stop_and_fence_workers(run_id, Actor::engine(), reason)
}

/// Discard evidence from the earlier green check when a required pass cannot run.
fn unavailable_stability_pass(mut check: CheckVerdict, cause: &str) -> CheckVerdict {
    check.status = CheckStatus::NoResult;
    check.exit_code = None;
    check.cause = Some(cause.into());
    check.full_output = cause.into();
    check.distilled_output = cause.into();
    check.duration_ms = 0;
    check.report_xml = None;
    check.infra_retries = 0;
    check
}

/// Executes one fresh `base_sha` judgment pass for `spec` and returns the captured `$YUNTA_REPORT`
/// JUnit XML contents if written. A pass whose launch is refused returns the issue, so the guard
/// stays red and its output says why the base could not be compared.
#[allow(clippy::too_many_arguments)]
async fn run_single_base_flake_pass(
    engine: &Engine,
    run_id: &RunId,
    state: &RunState,
    launch_config: &yunta_domain::config::Config,
    spec: &CheckSpec,
    mut virgin_lease: Option<&mut crate::environments::VirginEnvLease>,
    nonce: u64,
    pass: usize,
) -> Result<Option<String>, LaunchIssue> {
    if state.base_sha.is_empty() || !engine.project_root().join(".git").exists() {
        return Ok(None);
    }
    let label = format!("{}-baseflake-{nonce}-p{pass}", short_run_id(run_id));
    let Ok(jt) = engine.workspace().prepare_judgment_tree_with_warm(
        &label,
        &state.base_sha,
        &state.config.workspace.warm,
        None,
    ) else {
        return Ok(None);
    };
    if let Some(ref mut lease) = virgin_lease {
        if let Err(failure) = crate::environments::reset_virgin_envs_and_reseed(
            engine,
            run_id,
            launch_config,
            &jt.path,
            lease,
        )
        .await
        {
            // best-effort: clean up temporary base-flake worktree on env reset failure.
            let _ = engine.workspace().remove_tree(&jt.path);
            return match failure {
                LaunchFailure::Refused(issue) => Err(issue),
                LaunchFailure::Engine(_) => Ok(None),
            };
        }
    }
    let sess_dir = engine
        .data_dir()
        .join("r")
        .join(short_run_id(run_id))
        .join(format!("baseflake-{nonce}-p{pass}"));
    let env_bindings = virgin_lease
        .as_ref()
        .map(|lease| (lease.sandbox_endpoints.clone(), lease.env_vars.clone()));
    let res = super::closing::judge_specs_with_command_specs(
        engine,
        JudgmentPhase::Delivery,
        std::slice::from_ref(spec),
        &jt.path,
        &sess_dir,
        &ProcessMark::new(engine.data_dir(), &format!("bf-{run_id}-{nonce}-p{pass}")),
        Some("base-flake"),
        launch_config,
        env_bindings.as_ref(),
        state.config.limits.judgment_timeout(),
        0,
    )
    .await;
    // best-effort: clean up temporary base-flake diagnosis worktree.
    let _ = engine.workspace().remove_tree(&jt.path);
    match res {
        Ok(report) => Ok(report
            .verdicts
            .into_iter()
            .next()
            .filter(|v| v.status == CheckStatus::Red)
            .and_then(|v| v.report_xml)),
        Err(LaunchFailure::Refused(issue)) => Err(issue),
        Err(LaunchFailure::Engine(_)) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A receipt labels each session's box from the backend its launch recorded, so a read mode
    /// or sandbox changed on the machine afterwards, or a receipt read on another machine, never
    /// relabels it.
    /// Reached by: `crates/engine/src/exec_loop/judge.rs`
    #[test]
    fn a_receipt_labels_the_box_from_the_recorded_launch() {
        use yunta_domain::launch::{SandboxBackend, SessionLaunch};
        for (backend, label) in [
            (SandboxBackend::Seatbelt, "seatbelt"),
            (SandboxBackend::Bubblewrap, "bubblewrap"),
            (SandboxBackend::External, "external"),
        ] {
            let recorded = SessionLaunch {
                sandbox: backend,
                ..SessionLaunch::example()
            };
            assert_eq!(receipt_sandbox_label(&recorded), label);
            let open = SessionLaunch {
                read_mode: ReadMode::Open,
                ..recorded
            };
            assert_eq!(
                receipt_sandbox_label(&open),
                format!("{label} (read.mode=open)")
            );
        }
    }

    /// The body of a pull request says each conversation of the run once, by the model a person
    /// picked and the one that answered last, with why. The names stay inside code: a gateway can
    /// name a model `@maker/model`, and a forge reads that as a person anywhere else.
    ///
    /// Reached by: `crates/domain/src/relay.rs`, `crates/domain/src/document.rs`
    #[test]
    fn a_pull_request_says_each_conversation_once_and_its_models_inside_code() {
        let session = |id: u8, provider: &str, model_name: &str, more: serde_json::Value| {
            let mut session = serde_json::json!({
                "id": format!("01JABCDEFGHJKMNPQRSTVWXY0{id}"),
                "node": "build",
                "provider": provider,
                "model": "the-id-1",
                "model_name": model_name,
                "sandbox": "seatbelt",
                "launch": yunta_domain::launch::SessionLaunch::example(),
            });
            if let (Some(session), Some(more)) = (session.as_object_mut(), more.as_object()) {
                session.extend(more.clone());
            }
            serde_json::from_value::<ReceiptSession>(session).expect("a session of a receipt")
        };
        let mut receipt = Receipt::example();
        receipt.sessions = vec![
            session(1, "claude", "Opus 5.6", serde_json::json!({})),
            session(
                2,
                "codex",
                "@maker/astra-2",
                serde_json::json!({
                    "goes_on_from": "01JABCDEFGHJKMNPQRSTVWXY01",
                    "took_over": { "from": "Opus 5.6", "because": "out_of_quota" },
                }),
            ),
            session(
                3,
                "codex",
                "GPT 6.3 Astra",
                serde_json::json!({
                    "earlier_stand_ins": [
                        { "model_name": "GPT 6.2 Sol", "from": "GPT 6.3 Astra", "because": "flagged" },
                    ],
                }),
            ),
        ];
        let body = render_receipt_markdown(&receipt, &Digest::example(), "ship", &[]);
        let sessions = body.split("### Sessions\n").nth(1).expect("the sessions");
        let sessions = sessions.lines().take_while(|line| !line.is_empty());
        assert_eq!(
            sessions.collect::<Vec<_>>(),
            [
                "- `claude`, `codex` / `Opus 5.6 → @maker/astra-2 (out of quota)` (sandbox: \
                 `seatbelt`)",
                "- `codex` / `GPT 6.3 Astra + GPT 6.2 Sol (flagged request)` (sandbox: `seatbelt`)",
            ],
            "{body}"
        );
    }
    use yunta_domain::config::Config;
    use yunta_domain::environment::{
        EnvResetStrategy, EnvServiceResources, EnvServiceSpec, EnvironmentSpec,
    };
    use yunta_domain::id::{EnvName, Timestamp};
    use yunta_forge::port::UnconfiguredForge;
    use yunta_sandbox::compose::ComposeBackend;

    fn test_clock() -> crate::engine::Clock {
        Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
    }

    #[tokio::test]
    async fn delivery_flake_diagnosis_classifies_preexisting_base_flake_and_resets_virgin_env() {
        let td = tempfile::tempdir().expect("tempdir");
        let project = td.path().join("repo");
        let person = td.path().join("person");
        let data = td.path().join("data");
        std::fs::create_dir_all(&project).expect("project");
        std::fs::create_dir_all(&person).expect("person");
        std::fs::create_dir_all(&data).expect("data");

        // Initialize a real Git repo with a base commit and a single test marker file.
        let git = yunta_workspace::git::HermeticGit::new(
            td.path().join("git-home"),
            &yunta_testkit::host::path_var(),
        )
        .expect("git");
        git.run(&project, &["init", "-b", "main"]).expect("init");
        std::fs::write(project.join("README.md"), "base\n").expect("readme");
        git.run(&project, &["add", "."]).expect("add");
        git.run(&project, &["commit", "-m", "initial"])
            .expect("commit");
        let base_sha = git.rev_parse(&project, "HEAD").expect("rev_parse");

        let engine = Engine::open(
            project.clone(),
            person,
            data,
            Arc::new(UnconfiguredForge::new("test")),
            test_clock(),
            true,
            yunta_testkit::host::host_paths(td.path().join("home")),
        )
        .expect("open engine");
        engine
            .set_compose_backend(ComposeBackend::InMemory)
            .expect("inmemory compose");

        // 1. Exercise `reset_virgin_envs_and_reseed` on a real provisioned virgin env lease.
        let env_name = EnvName::parse("db").expect("env name");
        let seed_marker = td.path().join("seed-count.txt");
        let pinned_img = format!("postgres@sha256:{}", "a".repeat(64));
        let mut cfg = Config::default();
        cfg.run.commands.insert(
            yunta_domain::id::CommandName::parse("seed-db").expect("cmd name"),
            yunta_domain::config::CommandSpec {
                cmd: format!("echo seeded >> {}", seed_marker.display()),
                report: yunta_domain::config::CommandReportFormat::default(),
                flake_sensitive: false,
                repeatable: true,
                environment: None,
                network: Vec::new(),
                secrets: Vec::new(),
            },
        );
        cfg.run.workspace.environments.insert(
            env_name.clone(),
            EnvironmentSpec {
                name: "db".to_string(),
                max_total_ttl_secs: 60,
                reset_strategy: EnvResetStrategy::Recreate,
                seed_command: Some("seed-db".to_string()),
                services: BTreeMap::from([(
                    "pg".to_string(),
                    EnvServiceSpec {
                        image: pinned_img,
                        port: 5432,
                        env: BTreeMap::new(),
                        readiness: None,
                        resources: EnvServiceResources::default(),
                    },
                )]),
            },
        );
        use yunta_store::traits::EventStore as _;
        let run_id = RunId::example();
        engine
            .store_arc()
            .append(&Event {
                run: run_id.clone(),
                seq: Seq::FIRST,
                at: engine.now(),
                actor: Actor::engine(),
                body: EventBody::RunCreated {
                    target: None,
                    project: yunta_domain::id::ProjectId::example(),
                    workflow: yunta_domain::id::WorkflowName::parse("ci").expect("wf name"),
                    workflow_digest: Digest::example(),
                    config: Box::new(cfg.run.clone()),
                    base_sha: base_sha.clone(),
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                    spend_project: None,
                    ask_always: false,
                    runner_overrides: BTreeMap::new(),
                    models: Default::default(),
                    merge_repair_item_id: None,
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    project_config_blob: None,
                    remote_caller: false,
                },
            })
            .expect("seed run created");
        let mut lease = crate::environments::provision_virgin_envs_for_delivery(
            &engine,
            &run_id,
            &cfg,
            std::slice::from_ref(&env_name),
            &project,
            1,
        )
        .await
        .expect("provision virgin env");
        crate::environments::reset_virgin_envs_and_reseed(
            &engine, &run_id, &cfg, &project, &mut lease,
        )
        .await
        .expect("reset and reseed virgin env");
        let seed_lines = std::fs::read_to_string(&seed_marker)
            .expect("seed marker")
            .lines()
            .count();
        assert_eq!(
            seed_lines, 2,
            "initial provision plus reset_virgin_envs_and_reseed must run seed_command twice"
        );
        crate::environments::release_virgin_envs(&engine, &lease.stack_ids).await;

        // 2. Exercise `run_single_base_flake_pass` + `diagnose_guard_flakiness` classifying
        //    `PreexistingBaseFlake` when failing head JUnit tests also fail on `base_sha`.
        let state = RunState {
            base_sha,
            config: cfg.run,
            ..Default::default()
        };
        let spec = CheckSpec {
            id: "guard:flaky_suite".to_string(),
            proves: "suite passes".to_string(),
            command: concat!(
                "cat > \"$YUNTA_REPORT\" <<'EOF'\n",
                "<testsuite name=\"s\"><testcase classname=\"c\" name=\"t_flake\">",
                "<failure message=\"base flaky\"/></testcase></testsuite>\n",
                "EOF\nexit 1"
            )
            .to_string(),
            is_guard: true,
            is_compile_fast_fail: false,
            requires_base_proof: false,
            report_junit: true,
            flake_sensitive: true,
            repeatable: true,
            environment: None,
            command_name: Some("flaky_suite".to_string()),
        };
        // A red JUnit compile guard can be cleared by the base comparison below.
        // A separate command confinement must still run every required guard.
        let mut isolated = Config {
            run: state.config.clone(),
            host: cfg.host.clone(),
        };
        let guard_token = td.path().join("guard-token");
        std::fs::write(&guard_token, "guard-token-value\n").expect("guard token");
        isolated.host.secrets.insert(
            yunta_domain::id::SecretName::parse("TEST_GUARD_TOKEN").unwrap(),
            yunta_domain::config::SecretSource::File(guard_token.display().to_string()),
        );
        isolated.run.commands.insert(
            yunta_domain::id::CommandName::parse("check").unwrap(),
            yunta_domain::config::CommandSpec {
                cmd: spec.command.clone(),
                secrets: vec![yunta_domain::id::SecretName::parse("TEST_GUARD_TOKEN").unwrap()],
                network: Vec::new(),
                repeatable: true,
                flake_sensitive: true,
                report: yunta_domain::config::CommandReportFormat::JunitXml,
                environment: None,
            },
        );
        let checks = [
            CheckSpec {
                is_compile_fast_fail: true,
                command_name: Some("check".into()),
                ..spec.clone()
            },
            CheckSpec {
                id: "guard:required".into(),
                command: "exit 9".into(),
                is_guard: true,
                ..Default::default()
            },
        ];
        let report = super::super::closing::judge_specs_with_command_specs(
            &engine,
            JudgmentPhase::Delivery,
            &checks,
            &project,
            &td.path().join("isolated"),
            &ProcessMark::new(engine.data_dir(), "isolated"),
            None,
            &isolated,
            None,
            isolated.run.limits.judgment_timeout(),
            0,
        )
        .await
        .unwrap();
        assert_eq!(report.verdicts[0].status, CheckStatus::Red);
        assert_eq!(report.verdicts[1].exit_code, Some(9));
        let mut timed = state.clone();
        timed.config.limits.judgment_timeout = yunta_domain::id::DurationSpec(1);
        let partial = CheckSpec {
            command: spec
                .command
                .replace("exit 1", "mkfifo blocked && cat blocked"),
            ..spec.clone()
        };
        let launch = engine.run_launch_config(&state).expect("launch config");
        assert_eq!(
            run_single_base_flake_pass(&engine, &run_id, &timed, &launch, &partial, None, 10, 0)
                .await,
            Ok(None)
        );
        let xml_p1 =
            run_single_base_flake_pass(&engine, &run_id, &state, &launch, &spec, None, 10, 1)
                .await
                .expect("base pass 1 launches")
                .expect("base pass 1 junit xml");
        let xml_p2 =
            run_single_base_flake_pass(&engine, &run_id, &state, &launch, &spec, None, 10, 2)
                .await
                .expect("base pass 2 launches")
                .expect("base pass 2 junit xml");
        // A base pass whose check declares a secret with no value returns the issue, so the guard
        // stays red with the reason instead of losing it.
        let mut unresolved = isolated.clone();
        unresolved.host.secrets.insert(
            yunta_domain::id::SecretName::parse("TEST_GUARD_TOKEN").unwrap(),
            yunta_domain::config::SecretSource::File(
                td.path().join("missing-token").display().to_string(),
            ),
        );
        let privileged = CheckSpec {
            command_name: Some("check".into()),
            ..spec.clone()
        };
        let refused = run_single_base_flake_pass(
            &engine,
            &run_id,
            &state,
            &unresolved,
            &privileged,
            None,
            10,
            3,
        )
        .await;
        assert!(
            matches!(refused, Err(LaunchIssue::Secret { .. })),
            "{refused:?}"
        );
        let diag = engine
            .diagnose_guard_flakiness(
                &run_id,
                "default",
                &spec.id,
                false,
                report.verdicts[0].report_xml.as_deref().unwrap(),
                &[xml_p1.as_str(), xml_p2.as_str()],
            )
            .expect("diagnose guard flakiness");
        assert!(
            matches!(
                diag,
                yunta_domain::flakiness::FlakeDiagnosis::PreexistingBaseFlake { .. }
            ),
            "expected PreexistingBaseFlake, got {diag:?}"
        );
    }

    #[test]
    fn command_outputs_rejects_symlinks_validates_atomically_and_emits_tasks_and_findings() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let project = tmp.path().join("project");
        let person = tmp.path().join("person");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&project).expect("project");
        std::fs::create_dir_all(&person).expect("person");
        std::fs::create_dir_all(&data).expect("data");
        std::fs::write(project.join("README.md"), "base\n").expect("readme");
        let git = yunta_workspace::git::HermeticGit::new(
            tmp.path().join("git-scratch"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        git.run(&project, &["init", "-b", "main"]).unwrap();
        git.run(&project, &["config", "user.name", "Test"]).unwrap();
        git.run(&project, &["config", "user.email", "t@example.invalid"])
            .unwrap();
        git.run(&project, &["add", "."]).unwrap();
        git.run(&project, &["commit", "-m", "init"]).unwrap();
        let base_sha = git.rev_parse(&project, "HEAD").unwrap();

        let forge: Arc<dyn yunta_forge::port::ForgePort> =
            Arc::new(yunta_forge::port::InMemoryForge::new());
        let clock: crate::engine::Clock =
            Arc::new(|| yunta_domain::id::Timestamp::from_millis(1_700_000_000_000));
        let engine = Engine::open(
            project,
            person,
            data,
            forge,
            clock,
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        use yunta_store::traits::EventStore;
        let run_id = RunId::example();
        engine
            .store_arc()
            .append(&Event {
                run: run_id.clone(),
                seq: yunta_domain::id::Seq::FIRST,
                at: yunta_domain::id::Timestamp::from_millis(1_700_000_000_000),
                actor: Actor::engine(),
                body: EventBody::RunCreated {
                    target: None,
                    project: yunta_domain::id::ProjectId::example(),
                    workflow: yunta_domain::id::WorkflowName::parse("wf").unwrap(),
                    workflow_digest: Digest::of_bytes(b"wf"),
                    base_sha,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                    spend_project: None,
                    ask_always: false,
                    runner_overrides: BTreeMap::new(),
                    models: Default::default(),
                    merge_repair_item_id: None,
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    project_config_blob: None,
                    remote_caller: false,
                    config: Box::default(),
                },
            })
            .unwrap();

        let node = NodePath::parse("cmd").unwrap();
        let mut declared = BTreeMap::new();
        declared.insert(
            OutputName::parse("a-findings").unwrap(),
            OutputType::Document(DocumentKind::Findings),
        );
        declared.insert(
            OutputName::parse("b-questions").unwrap(),
            OutputType::Document(DocumentKind::Questions),
        );

        // 1. Symlink and hardlink `$YUNTA_OUTPUTS` are rejected on open (`O_NOFOLLOW` / `nlink`).
        #[cfg(unix)]
        {
            let target = tmp.path().join("real-secret.json");
            std::fs::write(&target, "{}").unwrap();
            let sym = tmp.path().join("symlink-outputs.json");
            std::os::unix::fs::symlink(&target, &sym).unwrap();
            let err =
                load_and_validate_command_outputs(&engine, &run_id, &node, 1, &sym, &declared, &[])
                    .unwrap_err();
            assert!(
                err.contains("non-symlink") || err.contains("symlink"),
                "expected symlink error, got {err}"
            );

            let hard = tmp.path().join("hardlink-outputs.json");
            std::fs::hard_link(&target, &hard).unwrap();
            let hard_err = load_and_validate_command_outputs(
                &engine,
                &run_id,
                &node,
                1,
                &hard,
                &declared,
                &[],
            )
            .unwrap_err();
            assert!(
                hard_err.contains("hard link"),
                "expected hardlink error, got {hard_err}"
            );

            // FIFO (`mkfifo`) must fail immediately without blocking (`O_NONBLOCK` + `!is_file()`).
            let fifo = tmp.path().join("fifo-outputs.json");
            nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
            let fifo_err = load_and_validate_command_outputs(
                &engine,
                &run_id,
                &node,
                1,
                &fifo,
                &declared,
                &[],
            )
            .unwrap_err();
            assert!(
                fifo_err.contains("regular file"),
                "expected regular-file error for FIFO without hanging, got {fifo_err}"
            );
        }

        // 2. Restricted documents (`tasks`, `spec`, `recommendation`) are refused on command nodes.
        let mut restricted_decl = BTreeMap::new();
        restricted_decl.insert(
            OutputName::parse("plan").unwrap(),
            OutputType::Document(DocumentKind::Tasks),
        );
        let restricted_path = tmp.path().join("restricted.json");
        std::fs::write(&restricted_path, r#"{"plan":{"summary":"x","tasks":[]}}"#).unwrap();
        let restricted_err = load_and_validate_command_outputs(
            &engine,
            &run_id,
            &node,
            1,
            &restricted_path,
            &restricted_decl,
            &[],
        )
        .unwrap_err();
        assert!(restricted_err.contains("restricted document kind"));

        // 3. Partial failure (valid findings + invalid questions, or duplicate finding IDs) commits ZERO events.
        let finding_1 = "01JABCDEFGHJKMNPQRSTVWXY04";
        let finding_2 = "01JABCDEFGHJKMNPQRSTVWXY05";
        let partial_path = tmp.path().join("partial-outputs.json");
        std::fs::write(
            &partial_path,
            serde_json::json!({
                "a-findings": {
                    "findings": [{
                        "id": finding_1,
                        "severity": "major",
                        "title": "SQL injection",
                        "detail": "Unsanitized query",
                        "location": { "kind": "tree", "path": "src/db.rs", "line": 10 }
                    }]
                },
                "b-questions": { "not_valid_questions": true }
            })
            .to_string(),
        )
        .unwrap();
        assert!(load_and_validate_command_outputs(
            &engine,
            &run_id,
            &node,
            1,
            &partial_path,
            &declared,
            &[],
        )
        .is_err());

        let dup_path = tmp.path().join("dup-findings.json");
        std::fs::write(
            &dup_path,
            serde_json::json!({
                "a-findings": {
                    "findings": [
                        {
                            "id": finding_1,
                            "severity": "major",
                            "title": "First",
                            "detail": "Detail 1",
                            "location": { "kind": "tree", "path": "src/db.rs", "line": 10 }
                        },
                        {
                            "id": finding_1,
                            "severity": "minor",
                            "title": "Duplicate",
                            "detail": "Detail 2",
                            "location": { "kind": "tree", "path": "src/db.rs", "line": 12 }
                        }
                    ]
                },
                "b-questions": { "questions": [] }
            })
            .to_string(),
        )
        .unwrap();
        let dup_err = load_and_validate_command_outputs(
            &engine,
            &run_id,
            &node,
            1,
            &dup_path,
            &declared,
            &[],
        )
        .unwrap_err();
        assert!(dup_err.contains("duplicate finding id"));

        // Cross-output duplicate finding IDs and `proposed_criterion` on command findings MUST fail.
        let mut two_findings_decl = BTreeMap::new();
        two_findings_decl.insert(
            OutputName::parse("f-one").unwrap(),
            OutputType::Document(DocumentKind::Findings),
        );
        two_findings_decl.insert(
            OutputName::parse("f-two").unwrap(),
            OutputType::Document(DocumentKind::Findings),
        );
        let cross_dup_path = tmp.path().join("cross-dup-findings.json");
        std::fs::write(
            &cross_dup_path,
            serde_json::json!({
                "f-one": {
                    "findings": [{
                        "id": finding_1,
                        "severity": "major",
                        "title": "First",
                        "detail": "Detail 1",
                        "location": { "kind": "tree", "path": "src/db.rs", "line": 10 }
                    }]
                },
                "f-two": {
                    "findings": [{
                        "id": finding_1,
                        "severity": "minor",
                        "title": "Cross duplicate",
                        "detail": "Detail 2",
                        "location": { "kind": "tree", "path": "src/db.rs", "line": 12 }
                    }]
                }
            })
            .to_string(),
        )
        .unwrap();
        let cross_dup_err = load_and_validate_command_outputs(
            &engine,
            &run_id,
            &node,
            1,
            &cross_dup_path,
            &two_findings_decl,
            &[],
        )
        .unwrap_err();
        assert!(cross_dup_err.contains("duplicate finding id"));

        let proposed_path = tmp.path().join("proposed-criterion-finding.json");
        std::fs::write(
            &proposed_path,
            serde_json::json!({
                "a-findings": {
                    "findings": [{
                        "id": finding_1,
                        "severity": "major",
                        "title": "Has proposed criterion",
                        "detail": "Not allowed on command node",
                        "location": { "kind": "tree", "path": "src/db.rs", "line": 10 },
                        "proposed_criterion": { "cmd": "false", "proves": "fails" }
                    }]
                },
                "b-questions": { "questions": [] }
            })
            .to_string(),
        )
        .unwrap();
        let prop_err = load_and_validate_command_outputs(
            &engine,
            &run_id,
            &node,
            1,
            &proposed_path,
            &declared,
            &[],
        )
        .unwrap_err();
        assert!(prop_err.contains("proposed_criterion"));

        let after_fail = engine.events_for_run(&run_id).unwrap();
        assert!(
            !after_fail.iter().any(|e| matches!(
                e.body,
                EventBody::DocumentAccepted { .. } | EventBody::FindingPosted { .. }
            )),
            "failed output validation must emit zero DocumentAccepted or FindingPosted events"
        );

        // 4. Valid findings + questions commits atomically and emits FindingPosted events.
        let good_path = tmp.path().join("good-outputs.json");
        std::fs::write(
            &good_path,
            serde_json::json!({
                "a-findings": {
                    "findings": [{
                        "id": finding_2,
                        "severity": "major",
                        "title": "Missing check",
                        "detail": "Add validation",
                        "location": { "kind": "tree", "path": "src/lib.rs", "line": 5 }
                    }]
                },
                "b-questions": {
                    "questions": [{
                        "id": "q-one",
                        "text": "Keep fallback flag?",
                        "type": "bool",
                        "required": true
                    }]
                }
            })
            .to_string(),
        )
        .unwrap();
        let out = load_and_validate_command_outputs(
            &engine,
            &run_id,
            &node,
            1,
            &good_path,
            &declared,
            &[],
        )
        .expect("valid command outputs");
        let findings_val = out.get(&OutputName::parse("a-findings").unwrap()).unwrap();
        assert_eq!(
            findings_val["findings"],
            serde_json::json!([finding_2]),
            "findings summary must expose finding IDs array"
        );
        let events = engine.events_for_run(&run_id).unwrap();
        assert!(
            events.iter().any(|e| matches!(
                &e.body,
                EventBody::FindingPosted { id, .. } if id.as_str() == finding_2
            )),
            "Findings command output must emit FindingPosted events"
        );
    }

    #[test]
    fn historical_originless_call_input_and_task_closed_preserve_delivery_closures() {
        let td = tempfile::tempdir().unwrap();
        let project = td.path().join("repo");
        let person = td.path().join("person");
        let data = td.path().join("data");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&person).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let git = yunta_workspace::git::HermeticGit::new(
            td.path().join("git-home"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        git.run(&project, &["init", "-b", "main"]).unwrap();
        std::fs::write(project.join("README.md"), "base\n").unwrap();
        git.run(&project, &["add", "."]).unwrap();
        git.run(&project, &["commit", "-m", "init"]).unwrap();

        let engine = Engine::open(
            project,
            person,
            data,
            Arc::new(UnconfiguredForge::new("test")),
            test_clock(),
            true,
            yunta_testkit::host::host_paths(td.path().join("home")),
        )
        .unwrap();

        let task_id = yunta_domain::id::TaskId::parse("edit").unwrap();
        let plan = TasksDocument {
            summary: "Plan".into(),
            description: None,
            design: None,
            choices: Vec::new(),
            shapes: Vec::new(),
            risks: Vec::new(),
            out_of_scope: Vec::new(),
            tasks: vec![yunta_domain::document::TaskItem {
                id: task_id.clone(),
                title: "Edit".into(),
                scope: vec!["src/**".into()],
                criteria: vec![yunta_domain::document::TaskCriterion::Cmd {
                    cmd: "true".into(),
                    proves: "ok".into(),
                    proof: Vec::new(),
                    guard: false,
                    environment: None,
                }],
                changes: Vec::new(),
                uses: Vec::new(),
                depends_on: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: None,
            }],
        };
        let plan_bytes = serde_json::to_vec(&plan).unwrap();
        let plan_digest = engine.blobs().put(&plan_bytes, 1_000_000).unwrap();

        let mk_ev = |seq: u64, body: EventBody| Event {
            run: RunId::example(),
            seq: yunta_domain::id::Seq::new(seq).unwrap(),
            at: yunta_domain::id::Timestamp::from_millis(
                1_700_000_000_000 + i64::try_from(seq).unwrap_or(0),
            ),
            actor: Actor::engine(),
            body,
        };
        let call_node = NodePath::parse("exec-call").unwrap();
        let mut input_docs = BTreeMap::new();
        input_docs.insert(
            "plan".to_string(),
            yunta_domain::event::CallInputDocument {
                doc_kind: DocumentKind::Tasks,
                digest: plan_digest.clone(),
                source_session: None,
                origin_seq: None,
            },
        );
        let events = vec![
            mk_ev(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("planner").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_digest.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            mk_ev(
                2,
                EventBody::CallEntered {
                    node: call_node.clone(),
                    visit: 1,
                    workflow: yunta_domain::id::WorkflowName::parse("child").unwrap(),
                    workflow_digest: Digest::of_bytes(b"child"),
                    call_depth: 1,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    input_documents: input_docs,
                    prompt_files: BTreeMap::new(),
                },
            ),
            mk_ev(
                3,
                EventBody::TaskClosed {
                    node: NodePath::parse("exec-call/work").unwrap(),
                    task: task_id.clone(),
                    passed: true,
                    commit: Some("abc1234".into()),
                    plan_digest: Some(plan_digest.clone()),
                    plan_origin: None,
                    spec_digest: None,
                    spec_origin: None,
                },
            ),
        ];

        let collected = collect_active_plans_and_closed_tasks(&engine, &events);
        assert!(collected.evidence_errors.is_empty());
        assert_eq!(collected.plans.len(), 1);
        assert!(
            collected.plans[0]
                .closed_task_bindings
                .contains_key(task_id.as_str()),
            "historical CallEntered(origin_seq: None) + TaskClosed(plan_origin: None) must retain closed task"
        );
    }

    #[test]
    fn receipt_records_two_deviations_for_independent_byte_identical_plans_and_one_for_reexport() {
        let td = tempfile::tempdir().unwrap();
        let project = td.path().join("repo");
        let person = td.path().join("person");
        let data = td.path().join("data");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&person).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let git = yunta_workspace::git::HermeticGit::new(
            td.path().join("git-home"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        git.run(&project, &["init", "-b", "main"]).unwrap();
        std::fs::write(project.join("README.md"), "hello\n").unwrap();
        git.run(&project, &["add", "."]).unwrap();
        git.run(&project, &["commit", "-m", "init"]).unwrap();
        let base_sha = git.rev_parse(&project, "HEAD").unwrap();

        let engine = Engine::open(
            project,
            person,
            data,
            Arc::new(UnconfiguredForge::new("test")),
            test_clock(),
            true,
            yunta_testkit::host::host_paths(td.path().join("home")),
        )
        .unwrap();

        let plan = TasksDocument {
            summary: "Shared plan".into(),
            description: None,
            design: None,
            choices: Vec::new(),
            shapes: Vec::new(),
            risks: Vec::new(),
            out_of_scope: Vec::new(),
            tasks: vec![yunta_domain::document::TaskItem {
                id: yunta_domain::id::TaskId::parse("edit").unwrap(),
                title: "Edit".into(),
                scope: vec!["README.md".into()],
                criteria: vec![yunta_domain::document::TaskCriterion::Cmd {
                    cmd: "true".into(),
                    proves: "guard".into(),
                    proof: Vec::new(),
                    guard: true,
                    environment: None,
                }],
                changes: Vec::new(),
                uses: Vec::new(),
                depends_on: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: Some("verified manually".into()),
            }],
        };
        let plan_bytes = serde_json::to_vec(&plan).unwrap();
        let plan_digest = engine.blobs().put(&plan_bytes, 1_000_000).unwrap();
        let mk_ev = |seq: u64, body: EventBody| Event {
            run: RunId::example(),
            seq: yunta_domain::id::Seq::new(seq).unwrap(),
            at: yunta_domain::id::Timestamp::from_millis(
                1_700_000_000_000 + i64::try_from(seq).unwrap_or(0),
            ),
            actor: Actor::engine(),
            body,
        };
        let state = RunState {
            run_id: Some(RunId::example()),
            base_sha: base_sha.clone(),
            head_commit: base_sha,
            workflow: Some(yunta_domain::id::WorkflowName::parse("root").unwrap()),
            workflow_digest: Some(Digest::of_bytes(b"root")),
            ..Default::default()
        };

        // Case 1: Two independent byte-identical sibling plans (`origin_seq: Some(1)` vs `Some(2)`)
        // must produce two distinct unproven-task deviations.
        let independent_events = vec![
            mk_ev(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-a").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_digest.clone(),
                    session: None,
                    origin_seq: Some(1),
                },
            ),
            mk_ev(
                2,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-b").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_digest.clone(),
                    session: None,
                    origin_seq: Some(2),
                },
            ),
        ];
        let (_, receipt_indep) = build_and_store_receipt(
            &engine,
            &RunId::example(),
            &state,
            &independent_events,
            true,
        )
        .unwrap();
        assert_eq!(
            receipt_indep.accepted_without_evidence.len(),
            2,
            "two independent byte-identical sibling plans must emit two unproven-task deviations"
        );

        // Case 2: Genuine re-export (`origin_seq: Some(1)` repeated) must deduplicate to one deviation.
        let reexport_events = vec![
            mk_ev(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("sub/plan").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_digest.clone(),
                    session: None,
                    origin_seq: Some(1),
                },
            ),
            mk_ev(
                2,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("sub").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_digest,
                    session: None,
                    origin_seq: Some(1),
                },
            ),
        ];
        let (_, receipt_reexport) =
            build_and_store_receipt(&engine, &RunId::example(), &state, &reexport_events, true)
                .unwrap();
        assert_eq!(
            receipt_reexport.accepted_without_evidence.len(),
            1,
            "genuine re-export of the same plan origin must deduplicate to one deviation"
        );
    }

    #[test]
    fn ambiguous_historical_originless_siblings_preserve_surviving_sibling_closures_and_waivers() {
        let td = tempfile::tempdir().unwrap();
        let project = td.path().join("repo");
        let person = td.path().join("person");
        let data = td.path().join("data");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&person).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let git = yunta_workspace::git::HermeticGit::new(
            td.path().join("git-home"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        git.run(&project, &["init", "-b", "main"]).unwrap();
        std::fs::write(project.join("README.md"), "base\n").unwrap();
        git.run(&project, &["add", "."]).unwrap();
        git.run(&project, &["commit", "-m", "init"]).unwrap();

        let engine = Engine::open(
            project,
            person,
            data,
            Arc::new(UnconfiguredForge::new("test")),
            test_clock(),
            true,
            yunta_testkit::host::host_paths(td.path().join("home")),
        )
        .unwrap();

        let task_id = yunta_domain::id::TaskId::parse("edit").unwrap();
        let plan = TasksDocument {
            summary: "Shared plan".into(),
            description: None,
            design: None,
            choices: Vec::new(),
            shapes: Vec::new(),
            risks: Vec::new(),
            out_of_scope: Vec::new(),
            tasks: vec![yunta_domain::document::TaskItem {
                id: task_id.clone(),
                title: "Edit".into(),
                scope: vec!["src/**".into()],
                criteria: vec![yunta_domain::document::TaskCriterion::Cmd {
                    cmd: "true".into(),
                    proves: "ok".into(),
                    proof: Vec::new(),
                    guard: false,
                    environment: None,
                }],
                changes: Vec::new(),
                uses: Vec::new(),
                depends_on: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: None,
            }],
        };
        let plan_digest = engine
            .blobs()
            .put(&serde_json::to_vec(&plan).unwrap(), 1_000_000)
            .unwrap();
        let sess_a = yunta_domain::id::SessionId::from_parts(1_700_000_000_000, 1);
        let sess_b = yunta_domain::id::SessionId::from_parts(1_700_000_000_000, 2);
        let dec_b = yunta_domain::id::DecisionId::from_parts(1_700_000_000_000, 3);
        let mk_ev = |seq: u64, body: EventBody| Event {
            run: RunId::example(),
            seq: yunta_domain::id::Seq::new(seq).unwrap(),
            at: yunta_domain::id::Timestamp::from_millis(
                1_700_000_000_000 + i64::try_from(seq).unwrap_or(0),
            ),
            actor: Actor::engine(),
            body,
        };

        // Case 1: Two independent byte-identical plans A (`call-a`, sess_a) and B (`call-b`,
        // sess_b). A historical origin-less CallEntered forwards B using `source_session: sess_b`,
        // closes `edit`, and accepts a contest waiver. Re-entering `call-a` must NOT evict B's
        // closure or waiver.
        for use_source_session in [true, false] {
            let mut input_docs = BTreeMap::new();
            input_docs.insert(
                "plan".to_string(),
                yunta_domain::event::CallInputDocument {
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_digest.clone(),
                    source_session: use_source_session.then(|| sess_b.clone()),
                    origin_seq: None,
                },
            );
            let events = vec![
                mk_ev(
                    1,
                    EventBody::DocumentAccepted {
                        node: NodePath::parse("call-a").unwrap(),
                        visit: 1,
                        output: OutputName::parse("tasks").unwrap(),
                        doc_kind: DocumentKind::Tasks,
                        digest: plan_digest.clone(),
                        session: Some(sess_a.clone()),
                        origin_seq: None,
                    },
                ),
                mk_ev(
                    2,
                    EventBody::DocumentAccepted {
                        node: NodePath::parse("call-b").unwrap(),
                        visit: 1,
                        output: OutputName::parse("tasks").unwrap(),
                        doc_kind: DocumentKind::Tasks,
                        digest: plan_digest.clone(),
                        session: Some(sess_b.clone()),
                        origin_seq: None,
                    },
                ),
                mk_ev(
                    3,
                    EventBody::CallEntered {
                        node: NodePath::parse("exec-b").unwrap(),
                        visit: 1,
                        workflow: yunta_domain::id::WorkflowName::parse("child").unwrap(),
                        workflow_digest: Digest::of_bytes(b"child"),
                        call_depth: 1,
                        inputs: BTreeMap::new(),
                        given_gates: BTreeMap::new(),
                        workflow_pack: None,
                        workflow_pack_digest: None,
                        input_documents: input_docs,
                        prompt_files: BTreeMap::new(),
                    },
                ),
                mk_ev(
                    4,
                    EventBody::TaskClosed {
                        node: NodePath::parse("exec-b/work").unwrap(),
                        task: task_id.clone(),
                        passed: true,
                        commit: Some("abc1234".into()),
                        plan_digest: Some(plan_digest.clone()),
                        plan_origin: None,
                        spec_digest: None,
                        spec_origin: None,
                    },
                ),
                mk_ev(
                    5,
                    EventBody::CriterionContested {
                        decision: Some(dec_b.clone()),
                        node: NodePath::parse("exec-b/work").unwrap(),
                        task: Some(task_id.clone()),
                        criterion: "task:edit:c1".into(),
                        reason: "waive".into(),
                        plan_digest: Some(plan_digest.clone()),
                        plan_origin: None,
                        plan_session: use_source_session.then(|| sess_b.clone()),
                        spec_digest: None,
                        spec_origin: None,
                        spec_session: None,
                    },
                ),
                mk_ev(
                    6,
                    EventBody::DecisionOpened {
                        decision: dec_b.clone(),
                        decision_kind: yunta_domain::event::DecisionKind::Contest,
                        node: NodePath::parse("exec-b/work").unwrap(),
                        menu: Vec::new(),
                        commit: None,
                        expires_at: None,
                        parked_session: None,
                        discarded_auto: None,
                        allowed_approvers: None,
                    },
                ),
                mk_ev(
                    7,
                    EventBody::ContestResolved {
                        decision: dec_b.clone(),
                        accepted_criterion: Some("task:edit:c1".into()),
                    },
                ),
                // Re-enter `call-a`: must evict only A (origin 1), keeping B (origin 2) intact.
                mk_ev(
                    8,
                    EventBody::CallEntered {
                        node: NodePath::parse("call-a").unwrap(),
                        visit: 2,
                        workflow: yunta_domain::id::WorkflowName::parse("planner").unwrap(),
                        workflow_digest: Digest::of_bytes(b"planner"),
                        call_depth: 1,
                        inputs: BTreeMap::new(),
                        given_gates: BTreeMap::new(),
                        workflow_pack: None,
                        workflow_pack_digest: None,
                        input_documents: BTreeMap::new(),
                        prompt_files: BTreeMap::new(),
                    },
                ),
            ];

            use crate::exec_loop::DocLineage;
            // 1. Before sibling A re-enters (events 1..=7): both A (origin 1) and B (origin 2)
            //    are live with the same digest.
            let pre_reentry = &events[..7];
            let pre_collected = collect_active_plans_and_closed_tasks(&engine, pre_reentry);
            assert!(pre_collected.evidence_errors.is_empty());
            let pre_contests = crate::exec_loop::collect_accepted_contested_criteria(pre_reentry);
            let pre_a = pre_collected
                .plans
                .iter()
                .find(|p| p.plan_lineage == DocLineage::Exact(1))
                .expect("plan A alive before re-entry");
            let pre_b = pre_collected
                .plans
                .iter()
                .find(|p| p.plan_lineage == DocLineage::Exact(2))
                .expect("plan B alive before re-entry");
            assert!(
                !pre_a.closed_task_bindings.contains_key(task_id.as_str()),
                "sibling A must never inherit B's or ambiguous closures before re-entry (source_session={use_source_session})"
            );
            assert!(
                !pre_contests.is_accepted_for_plan(
                    Some(&plan_digest),
                    Some(1),
                    None,
                    None,
                    Some(&NodePath::parse("exec-b").unwrap()),
                    "task:edit:c1",
                ),
                "sibling A must never receive B's or ambiguous waiver before re-entry (source_session={use_source_session})"
            );
            if use_source_session {
                assert_eq!(pre_collected.plans.len(), 2);
                assert!(pre_b.closed_task_bindings.contains_key(task_id.as_str()));
                assert!(pre_contests.is_accepted_for_plan(
                    Some(&plan_digest),
                    Some(2),
                    None,
                    None,
                    Some(&NodePath::parse("exec-b").unwrap()),
                    "task:edit:c1",
                ));
            } else {
                // Ambiguous provenance must stay isolated: neither A nor B receives the closure
                // or waiver, while delivery still enforces the ambiguous closure in its own entry.
                assert!(!pre_b.closed_task_bindings.contains_key(task_id.as_str()));
                let ambig = pre_collected
                    .plans
                    .iter()
                    .find(|p| p.plan_lineage == DocLineage::Ambiguous)
                    .expect("ambiguous closure preserved in isolated entry before re-entry");
                assert!(ambig.closed_task_bindings.contains_key(task_id.as_str()));
                assert!(!pre_contests.is_accepted_for_plan(
                    Some(&plan_digest),
                    Some(2),
                    None,
                    None,
                    Some(&NodePath::parse("exec-b").unwrap()),
                    "task:edit:c1",
                ));
                assert!(!pre_contests.is_accepted_for_lineage(
                    Some((&plan_digest, DocLineage::Ambiguous)),
                    None,
                    Some(&NodePath::parse("exec-b").unwrap()),
                    "task:edit:c1",
                ));
            }

            // 2. After sibling A re-enters (event 8): A (origin 1) is evicted while B (origin 2)
            //    survives.
            let collected = collect_active_plans_and_closed_tasks(&engine, &events);
            assert!(collected.evidence_errors.is_empty());
            let contests = crate::exec_loop::collect_accepted_contested_criteria(&events);
            let post_b = collected
                .plans
                .iter()
                .find(|p| p.plan_lineage == DocLineage::Exact(2))
                .expect("plan B alive after A re-enters");
            if use_source_session {
                assert_eq!(collected.plans.len(), 1);
                assert_eq!(post_b.plan_lineage, DocLineage::Exact(2));
                assert!(post_b.closed_task_bindings.contains_key(task_id.as_str()));
                assert!(contests.is_accepted_for_plan(
                    Some(&plan_digest),
                    Some(2),
                    None,
                    None,
                    Some(&NodePath::parse("exec-b").unwrap()),
                    "task:edit:c1",
                ));
            } else {
                assert!(!post_b.closed_task_bindings.contains_key(task_id.as_str()));
                let ambig = collected
                    .plans
                    .iter()
                    .find(|p| p.plan_lineage == DocLineage::Ambiguous)
                    .expect("ambiguous closure still enforced after A re-enters");
                assert!(ambig.closed_task_bindings.contains_key(task_id.as_str()));
                assert!(
                    !contests.is_accepted_for_plan(
                        Some(&plan_digest),
                        Some(2),
                        None,
                        None,
                        Some(&NodePath::parse("exec-b").unwrap()),
                        "task:edit:c1",
                    ),
                    "ambiguous waiver must not retroactively authorize B after A re-enters"
                );
            }

            // 3. After another independent byte-identical producer C (origin 9) appears:
            //    B's resolved waiver stays strictly isolated from C, and ambiguous provenance
            //    authorizes neither B nor C.
            let mut events_with_c = events.clone();
            events_with_c.push(mk_ev(
                9,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-c").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_digest.clone(),
                    session: Some(yunta_domain::id::SessionId::from_parts(9, 9)),
                    origin_seq: None,
                },
            ));
            let collected_c = collect_active_plans_and_closed_tasks(&engine, &events_with_c);
            let contests_c = crate::exec_loop::collect_accepted_contested_criteria(&events_with_c);
            let plan_c = collected_c
                .plans
                .iter()
                .find(|p| p.plan_lineage == DocLineage::Exact(9))
                .expect("plan C alive");
            assert!(!plan_c.closed_task_bindings.contains_key(task_id.as_str()));
            assert!(
                !contests_c.is_accepted_for_plan(
                    Some(&plan_digest),
                    Some(9),
                    None,
                    None,
                    Some(&NodePath::parse("exec-b").unwrap()),
                    "task:edit:c1",
                ),
                "unrelated producer C must never receive B's or ambiguous waiver (source_session={use_source_session})"
            );
            assert_eq!(
                contests_c.is_accepted_for_plan(
                    Some(&plan_digest),
                    Some(2),
                    None,
                    None,
                    Some(&NodePath::parse("exec-b").unwrap()),
                    "task:edit:c1",
                ),
                use_source_session,
                "sibling B waiver status after producer C appears must match exact resolution"
            );
        }
    }

    #[test]
    fn same_scope_and_multi_input_byte_identical_siblings_preserve_ambiguity() {
        use crate::exec_loop::DocLineage;
        use yunta_domain::document::{DocumentKind, TaskCriterion, TaskItem, TasksDocument};
        use yunta_domain::event::{CallInputDocument, Event, EventBody};
        use yunta_domain::id::{
            DecisionId, Digest, NodePath, OutputName, RunId, Seq, TaskId, Timestamp,
        };

        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        let person = tmp.path().join("person");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&person).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let git = yunta_workspace::git::HermeticGit::new(
            tmp.path().join("git-home"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        git.run(&project, &["init", "-b", "main"]).unwrap();
        std::fs::write(project.join("README.md"), "base\n").unwrap();
        git.run(&project, &["add", "."]).unwrap();
        git.run(&project, &["commit", "-m", "init"]).unwrap();
        let engine = Engine::open(
            project,
            person,
            data,
            Arc::new(UnconfiguredForge::new("test")),
            test_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();

        let task_id = TaskId::parse("edit").unwrap();
        let plan = TasksDocument {
            summary: "shared plan".into(),
            description: None,
            design: None,
            tasks: vec![TaskItem {
                id: task_id.clone(),
                title: "Edit".into(),
                scope: vec!["**".into()],
                criteria: vec![TaskCriterion::Cmd {
                    cmd: "true".into(),
                    proves: "ok".into(),
                    proof: vec![],
                    guard: false,
                    environment: None,
                }],
                changes: vec![],
                uses: vec![],
                depends_on: vec![],
                invariants: vec![],
                notes: None,
                unproven: Some("test".into()),
            }],
            shapes: vec![],
            choices: vec![],
            risks: vec![],
            out_of_scope: vec![],
        };
        let plan_digest = engine
            .blobs()
            .put(&serde_json::to_vec(&plan).unwrap(), 65_536)
            .unwrap();

        let run_id = RunId::from_parts(200, 1);
        let mk_ev = |seq: u64, body: EventBody| Event {
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::example(),
            run: run_id.clone(),
            actor: yunta_domain::event::Actor::engine(),
            body,
        };

        // Case 1: Two byte-identical producers in the SAME root scope (`scope = None`) followed
        // by origin-less `TaskClosed` and `CriterionContested` at root node `work`.
        let dec_root = DecisionId::from_parts(200, 2);
        let root_events = vec![
            mk_ev(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-a").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_digest.clone(),
                    session: Some(yunta_domain::id::SessionId::from_parts(1, 1)),
                    origin_seq: None,
                },
            ),
            mk_ev(
                2,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-b").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_digest.clone(),
                    session: Some(yunta_domain::id::SessionId::from_parts(2, 2)),
                    origin_seq: None,
                },
            ),
            mk_ev(
                3,
                EventBody::TaskClosed {
                    node: NodePath::parse("work").unwrap(),
                    task: task_id.clone(),
                    passed: true,
                    commit: Some("abc".into()),
                    plan_digest: Some(plan_digest.clone()),
                    plan_origin: None,
                    spec_digest: None,
                    spec_origin: None,
                },
            ),
            mk_ev(
                4,
                EventBody::CriterionContested {
                    decision: Some(dec_root.clone()),
                    node: NodePath::parse("work").unwrap(),
                    task: Some(task_id.clone()),
                    criterion: "task:edit:c1".into(),
                    reason: "waive".into(),
                    plan_digest: Some(plan_digest.clone()),
                    plan_origin: None,
                    plan_session: None,
                    spec_digest: None,
                    spec_origin: None,
                    spec_session: None,
                },
            ),
            mk_ev(
                5,
                EventBody::DecisionOpened {
                    decision: dec_root.clone(),
                    decision_kind: yunta_domain::event::DecisionKind::Contest,
                    node: NodePath::parse("work").unwrap(),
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
                EventBody::ContestResolved {
                    decision: dec_root,
                    accepted_criterion: Some("task:edit:c1".into()),
                },
            ),
        ];

        let root_plans = collect_active_plans_and_closed_tasks(&engine, &root_events);
        let root_contests = crate::exec_loop::collect_accepted_contested_criteria(&root_events);
        for orig in [1u64, 2u64] {
            let entry = root_plans
                .plans
                .iter()
                .find(|p| p.plan_lineage == DocLineage::Exact(orig))
                .expect("exact sibling alive");
            assert!(
                !entry.closed_task_bindings.contains_key(task_id.as_str()),
                "same-scope ambiguous closure must not attach to exact origin {orig}"
            );
            assert!(
                !root_contests.is_accepted_for_plan(
                    Some(&plan_digest),
                    Some(orig),
                    None,
                    None,
                    None,
                    "task:edit:c1",
                ),
                "same-scope ambiguous contest must not promote to exact origin {orig}"
            );
        }
        assert!(
            root_plans
                .plans
                .iter()
                .any(|p| p.plan_lineage == DocLineage::Ambiguous
                    && p.closed_task_bindings.contains_key(task_id.as_str())),
            "same-scope ambiguous closure must remain isolated in an Ambiguous entry"
        );

        // Case 2: Call receiving TWO byte-identical `CallInputDocument`s with distinct origins
        // `{1, 2}` must preserve ambiguity rather than inheriting the last input's exact origin.
        let mut multi_inputs = BTreeMap::new();
        multi_inputs.insert(
            "plan-a".to_string(),
            CallInputDocument {
                doc_kind: DocumentKind::Tasks,
                digest: plan_digest.clone(),
                source_session: Some(yunta_domain::id::SessionId::from_parts(1, 1)),
                origin_seq: Some(1),
            },
        );
        multi_inputs.insert(
            "plan-b".to_string(),
            CallInputDocument {
                doc_kind: DocumentKind::Tasks,
                digest: plan_digest.clone(),
                source_session: Some(yunta_domain::id::SessionId::from_parts(2, 2)),
                origin_seq: Some(2),
            },
        );
        let dec_call = DecisionId::from_parts(200, 3);
        let mut call_events = root_events[..2].to_vec();
        call_events.extend([
            mk_ev(
                3,
                EventBody::CallEntered {
                    node: NodePath::parse("exec-both").unwrap(),
                    visit: 1,
                    workflow: yunta_domain::id::WorkflowName::parse("child").unwrap(),
                    workflow_digest: Digest::of_bytes(b"child"),
                    call_depth: 1,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    input_documents: multi_inputs,
                    prompt_files: BTreeMap::new(),
                },
            ),
            mk_ev(
                4,
                EventBody::TaskClosed {
                    node: NodePath::parse("exec-both/work").unwrap(),
                    task: task_id.clone(),
                    passed: true,
                    commit: Some("def".into()),
                    plan_digest: Some(plan_digest.clone()),
                    plan_origin: None,
                    spec_digest: None,
                    spec_origin: None,
                },
            ),
            mk_ev(
                5,
                EventBody::CriterionContested {
                    decision: Some(dec_call.clone()),
                    node: NodePath::parse("exec-both/work").unwrap(),
                    task: Some(task_id.clone()),
                    criterion: "task:edit:c1".into(),
                    reason: "waive".into(),
                    plan_digest: Some(plan_digest.clone()),
                    plan_origin: None,
                    plan_session: None,
                    spec_digest: None,
                    spec_origin: None,
                    spec_session: None,
                },
            ),
            mk_ev(
                6,
                EventBody::DecisionOpened {
                    decision: dec_call.clone(),
                    decision_kind: yunta_domain::event::DecisionKind::Contest,
                    node: NodePath::parse("exec-both/work").unwrap(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                },
            ),
            mk_ev(
                7,
                EventBody::ContestResolved {
                    decision: dec_call,
                    accepted_criterion: Some("task:edit:c1".into()),
                },
            ),
        ]);

        let call_plans = collect_active_plans_and_closed_tasks(&engine, &call_events);
        let call_contests = crate::exec_loop::collect_accepted_contested_criteria(&call_events);
        for orig in [1u64, 2u64] {
            let entry = call_plans
                .plans
                .iter()
                .find(|p| p.plan_lineage == DocLineage::Exact(orig))
                .expect("exact sibling alive");
            assert!(
                !entry.closed_task_bindings.contains_key(task_id.as_str()),
                "multi-input call ambiguous closure must not attach to exact origin {orig}"
            );
            assert!(
                !call_contests.is_accepted_for_plan(
                    Some(&plan_digest),
                    Some(orig),
                    None,
                    None,
                    Some(&NodePath::parse("exec-both").unwrap()),
                    "task:edit:c1",
                ),
                "multi-input call ambiguous contest must not promote to exact origin {orig}"
            );
        }
        assert!(
            call_plans
                .plans
                .iter()
                .any(|p| p.plan_lineage == DocLineage::Ambiguous
                    && p.closed_task_bindings.contains_key(task_id.as_str())),
            "multi-input call ambiguous closure must remain isolated in an Ambiguous entry"
        );

        // Case 3: Historical digest-less `TaskClosed` (`plan_digest: None`) on two byte-identical
        // same-scope plans MUST preserve the accepted spec binding on the isolated `Ambiguous`
        // entry (both when the spec was accepted before closure and when accepted after).
        let mut spec_tasks = BTreeMap::new();
        spec_tasks.insert(
            task_id.clone(),
            yunta_domain::document::TaskSpec {
                files: vec![],
                tests: vec![yunta_domain::document::SpecTest {
                    cmd: "false".into(),
                    proves: "historical spec test".into(),
                }],
            },
        );
        let spec_doc = SpecDocument { tasks: spec_tasks };
        let spec_digest = engine
            .blobs()
            .put(&serde_json::to_vec(&spec_doc).unwrap(), 65_536)
            .unwrap();
        let mut hist_before_events = root_events[..2].to_vec();
        hist_before_events.extend([
            mk_ev(
                3,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("write-spec").unwrap(),
                    visit: 1,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec_digest.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            mk_ev(
                4,
                EventBody::TaskClosed {
                    node: NodePath::parse("work").unwrap(),
                    task: task_id.clone(),
                    passed: true,
                    commit: Some("ghi".into()),
                    plan_digest: None,
                    plan_origin: None,
                    spec_digest: None,
                    spec_origin: None,
                },
            ),
        ]);
        let hist_before = collect_active_plans_and_closed_tasks(&engine, &hist_before_events);
        let ambig_before = hist_before
            .plans
            .iter()
            .find(|p| p.plan_lineage == DocLineage::Ambiguous)
            .expect("ambiguous entry for digest-less historical closure");
        let closures_before = ambig_before
            .closed_task_bindings
            .get(task_id.as_str())
            .expect("closed task preserved");
        assert!(
            closures_before.contains(&ClosedTaskSpecBinding::Exact(Some((
                spec_digest.clone(),
                DocLineage::Exact(3),
            )))),
            "digest-less historical closure on ambiguous plan must preserve accepted spec binding: {closures_before:?}"
        );
        assert!(hist_before.spec_docs.contains_key(&spec_digest));
        assert_eq!(hist_before.proof_origins.get(&spec_digest), Some(&1));
        let mut twin = hist_before_events.clone();
        twin.push(mk_ev(
            5,
            EventBody::DocumentAccepted {
                node: NodePath::parse("other-spec").unwrap(),
                visit: 1,
                output: OutputName::parse("spec").unwrap(),
                doc_kind: DocumentKind::Spec,
                digest: spec_digest.clone(),
                session: None,
                origin_seq: None,
            },
        ));
        assert_eq!(
            collect_active_plans_and_closed_tasks(&engine, &twin)
                .proof_origins
                .get(&spec_digest),
            Some(&2)
        );

        // Also check spec accepted AFTER a digest-less `TaskClosed`.
        let mut hist_after_events = root_events[..2].to_vec();
        hist_after_events.extend([
            mk_ev(
                3,
                EventBody::TaskClosed {
                    node: NodePath::parse("work").unwrap(),
                    task: task_id.clone(),
                    passed: true,
                    commit: Some("jkl".into()),
                    plan_digest: None,
                    plan_origin: None,
                    spec_digest: None,
                    spec_origin: None,
                },
            ),
            mk_ev(
                4,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("write-spec").unwrap(),
                    visit: 1,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec_digest.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
        ]);
        let hist_after = collect_active_plans_and_closed_tasks(&engine, &hist_after_events);
        let ambig_after = hist_after
            .plans
            .iter()
            .find(|p| p.plan_lineage == DocLineage::Ambiguous)
            .expect("ambiguous entry for digest-less closure with later spec");
        let closures_after = ambig_after
            .closed_task_bindings
            .get(task_id.as_str())
            .expect("closed task preserved");
        assert!(
            closures_after.contains(&ClosedTaskSpecBinding::Exact(Some((
                spec_digest.clone(),
                DocLineage::Exact(4),
            )))),
            "later-accepted spec in closure scope must bind per closure on ambiguous plan: {closures_after:?}"
        );

        // Case 4: TWO different child calls (`exec-1`, `exec-2`) both close digest-less tasks
        // against the ambiguous plan followed by DIFFERENT later-accepted specs (`S1` in `exec-1`,
        // `S2` in `exec-2`). BOTH specs must be preserved independently without losing scopes!
        let mut spec2_tasks = BTreeMap::new();
        spec2_tasks.insert(
            task_id.clone(),
            yunta_domain::document::TaskSpec {
                files: vec![],
                tests: vec![yunta_domain::document::SpecTest {
                    cmd: "false".into(),
                    proves: "second child call spec test".into(),
                }],
            },
        );
        let spec2_digest = engine
            .blobs()
            .put(
                &serde_json::to_vec(&SpecDocument { tasks: spec2_tasks }).unwrap(),
                65_536,
            )
            .unwrap();
        let mut ambig_input = BTreeMap::new();
        ambig_input.insert(
            "plan".to_string(),
            CallInputDocument {
                doc_kind: DocumentKind::Tasks,
                digest: plan_digest.clone(),
                source_session: None,
                origin_seq: None,
            },
        );
        let mut multi_call_hist = root_events[..2].to_vec();
        multi_call_hist.extend([
            mk_ev(
                3,
                EventBody::CallEntered {
                    node: NodePath::parse("exec-1").unwrap(),
                    visit: 1,
                    workflow: yunta_domain::id::WorkflowName::parse("child").unwrap(),
                    workflow_digest: Digest::of_bytes(b"child1"),
                    call_depth: 1,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    input_documents: ambig_input.clone(),
                    prompt_files: BTreeMap::new(),
                },
            ),
            mk_ev(
                4,
                EventBody::TaskClosed {
                    node: NodePath::parse("exec-1/work").unwrap(),
                    task: task_id.clone(),
                    passed: true,
                    commit: Some("c1".into()),
                    plan_digest: None,
                    plan_origin: None,
                    spec_digest: None,
                    spec_origin: None,
                },
            ),
            mk_ev(
                5,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("exec-1/write-spec").unwrap(),
                    visit: 1,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec_digest.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            mk_ev(
                6,
                EventBody::CallEntered {
                    node: NodePath::parse("exec-2").unwrap(),
                    visit: 1,
                    workflow: yunta_domain::id::WorkflowName::parse("child").unwrap(),
                    workflow_digest: Digest::of_bytes(b"child2"),
                    call_depth: 1,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    input_documents: ambig_input,
                    prompt_files: BTreeMap::new(),
                },
            ),
            mk_ev(
                7,
                EventBody::TaskClosed {
                    node: NodePath::parse("exec-2/work").unwrap(),
                    task: task_id.clone(),
                    passed: true,
                    commit: Some("c2".into()),
                    plan_digest: None,
                    plan_origin: None,
                    spec_digest: None,
                    spec_origin: None,
                },
            ),
            mk_ev(
                8,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("exec-2/write-spec").unwrap(),
                    visit: 1,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec2_digest.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
        ]);
        let multi_hist = collect_active_plans_and_closed_tasks(&engine, &multi_call_hist);
        let ambig_multi = multi_hist
            .plans
            .iter()
            .find(|p| p.plan_lineage == DocLineage::Ambiguous)
            .expect("ambiguous entry for multi-call digest-less closures");
        let closures_multi = ambig_multi
            .closed_task_bindings
            .get(task_id.as_str())
            .expect("multi-call closed task preserved");
        assert!(
            closures_multi.contains(&ClosedTaskSpecBinding::Exact(Some((
                spec_digest.clone(),
                DocLineage::Exact(5),
            )))) && closures_multi.contains(&ClosedTaskSpecBinding::Exact(Some((
                spec2_digest.clone(),
                DocLineage::Exact(8),
            )))),
            "both child calls' later-accepted specs must be preserved independently: {closures_multi:?}"
        );

        // Case 5: Re-entering a call must finalize prior-invocation `DeferredScope` closures
        // BEFORE clearing scope state so a surviving parent plan's earlier closure (with no spec)
        // never attaches to a new spec accepted during the re-entered invocation.
        let mut parent_input = BTreeMap::new();
        parent_input.insert(
            "plan".to_string(),
            CallInputDocument {
                doc_kind: DocumentKind::Tasks,
                digest: plan_digest.clone(),
                source_session: Some(yunta_domain::id::SessionId::from_parts(1, 1)),
                origin_seq: Some(1),
            },
        );
        let reentry_events = vec![
            root_events[0].clone(),
            mk_ev(
                2,
                EventBody::CallEntered {
                    node: NodePath::parse("exec-reenter").unwrap(),
                    visit: 1,
                    workflow: yunta_domain::id::WorkflowName::parse("child").unwrap(),
                    workflow_digest: Digest::of_bytes(b"child-visit-1"),
                    call_depth: 1,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    input_documents: parent_input.clone(),
                    prompt_files: BTreeMap::new(),
                },
            ),
            // Digest-less closure in visit 1 with NO spec accepted yet.
            mk_ev(
                3,
                EventBody::TaskClosed {
                    node: NodePath::parse("exec-reenter/work").unwrap(),
                    task: task_id.clone(),
                    passed: true,
                    commit: Some("r1".into()),
                    plan_digest: None,
                    plan_origin: None,
                    spec_digest: None,
                    spec_origin: None,
                },
            ),
            // Call re-enters (visit 2) and accepts a brand-new spec `spec2_digest`.
            mk_ev(
                4,
                EventBody::CallEntered {
                    node: NodePath::parse("exec-reenter").unwrap(),
                    visit: 2,
                    workflow: yunta_domain::id::WorkflowName::parse("child").unwrap(),
                    workflow_digest: Digest::of_bytes(b"child-visit-2"),
                    call_depth: 1,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    input_documents: parent_input,
                    prompt_files: BTreeMap::new(),
                },
            ),
            mk_ev(
                5,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("exec-reenter/write-spec").unwrap(),
                    visit: 2,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec2_digest.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
        ];
        let reentry_summary = collect_active_plans_and_closed_tasks(&engine, &reentry_events);
        let plan_entry = reentry_summary
            .plans
            .iter()
            .find(|p| p.plan_lineage == DocLineage::Exact(1))
            .expect("parent plan alive across child re-entry");
        let closures_reentry = plan_entry
            .closed_task_bindings
            .get(task_id.as_str())
            .expect("visit 1 closure preserved");
        assert_eq!(
            closures_reentry.len(),
            1,
            "visit 1 closure must have exactly one spec binding: {closures_reentry:?}"
        );
        assert!(
            closures_reentry.contains(&ClosedTaskSpecBinding::Exact(None)),
            "visit 1 closure must finalize to Exact(None) before re-entry and must NOT bind to visit 2's spec: {closures_reentry:?}"
        );
    }
}
