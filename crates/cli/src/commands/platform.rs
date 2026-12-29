//! Platform CLI handlers: workspace naming, work-item ingestion, federated
//! knowledge, continuous learning, merge queue, initiatives, adoption, and deployments.

use serde_json::{json, Value};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Method;

use super::{unreadable_file_error, CliOutput, CommandCtx};
use crate::cli::{
    AdoptionAction, DeploymentAction, IngestAction, InitiativeAction, KnowledgeAction,
    LearningAction, MergeQueueAction, WorkAction, WorkspaceAction,
};

pub(super) async fn handle_work(ctx: &CommandCtx<'_>, action: WorkAction) -> CliOutput {
    match action {
        WorkAction::List { workspace, target } => {
            ctx.exec(
                Method::WorkList,
                json!({ "workspace": workspace, "target": target }),
            )
            .await
        }
        WorkAction::Show { target, workspace } => {
            ctx.exec(
                Method::WorkList,
                json!({ "target": target, "workspace": workspace }),
            )
            .await
        }
        WorkAction::Submit {
            workspace,
            workflow,
            project,
            request,
            operation,
            inputs,
            key,
        } => {
            let mut parsed_inputs = std::collections::BTreeMap::new();
            for raw in inputs {
                let Some((k, v)) = raw.split_once('=') else {
                    return ctx.render_usage_error(
                        "invalid_input",
                        &format!("Invalid `--input` `{raw}`: expected `KEY=VALUE`."),
                        2,
                    );
                };
                parsed_inputs.insert(k.to_string(), v.to_string());
            }
            ctx.exec(
                Method::WorkSubmit,
                json!({
                    "workspace": workspace,
                    "project": project,
                    "workflow": workflow.unwrap_or_default(),
                    "request": request,
                    "operation": operation,
                    "inputs": parsed_inputs,
                    "idempotency_key": key,
                }),
            )
            .await
        }
        WorkAction::Respond {
            id,
            action,
            project,
        } => {
            ctx.exec(
                Method::WorkRespond,
                json!({ "id": id, "action": action, "project": project }),
            )
            .await
        }
        WorkAction::Diagnose {
            workspace,
            request,
            project,
            workflow,
        } => super::routing::handle_work_diagnose(ctx, workspace, request, project, workflow).await,
    }
}

pub(super) async fn handle_workspace(ctx: &CommandCtx<'_>, action: WorkspaceAction) -> CliOutput {
    match action {
        WorkspaceAction::List => ctx.exec(Method::WorkspaceList, json!({})).await,
        WorkspaceAction::Enabled => ctx.exec(Method::WorkspaceEnabled, json!({})).await,
        WorkspaceAction::Workflows { workspace } => {
            super::routing::handle_workspace_workflows(ctx, workspace).await
        }
        WorkspaceAction::Remove { id, revision } => {
            ctx.exec(
                Method::WorkspaceRemove,
                json!({"id":id,"revision":revision}),
            )
            .await
        }
        WorkspaceAction::Save { file } => {
            let raw = match tokio::fs::read(&file).await {
                Ok(bytes) => bytes,
                Err(e) => return ctx.render_error_with_code(&unreadable_file_error(&file, &e), 1),
            };
            let workspace = match serde_json::from_slice::<yunta_domain::workspaces::Workspace>(
                &raw,
            ) {
                Ok(w) => w,
                Err(e) => {
                    tracing::warn!(path = %file.display(), error = %e, "invalid workspace JSON");
                    return ctx.render_error(
                        &ProtocolError::invalid(
                            "invalid_workspace_json",
                            format!("Invalid workspace JSON in `{}`.", file.display()),
                        )
                        .with_fix("Fix the workspace definition and try again."),
                    );
                }
            };
            ctx.exec(Method::WorkspaceSave, json!({"workspace":workspace}))
                .await
        }
        WorkspaceAction::Preview {
            template,
            fallback,
            worktree,
            work_key,
            work_title,
            workflow,
            run,
            existing,
        } => {
            let mut cfg = yunta_domain::naming::WorkspaceNamingConfig::default();
            if let Some(t) = template {
                cfg.branch.template = t;
            }
            if let Some(f) = fallback {
                cfg.branch.fallback_template = Some(f);
            }
            if let Some(wt) = worktree {
                cfg.worktree.rel_path = wt;
            }
            let naming_ctx = yunta_domain::naming::NamingContext {
                run_id: run,
                workflow_name: workflow,
                work_item_key: work_key,
                work_item_title: work_title,
                ..Default::default()
            };
            ctx.exec(
                Method::WorkspacePreview,
                json!({
                    "config": cfg,
                    "context": naming_ctx,
                    "existing_branches": existing,
                    "existing_worktrees": [],
                }),
            )
            .await
        }
    }
}

pub(super) async fn handle_ingest(ctx: &CommandCtx<'_>, action: IngestAction) -> CliOutput {
    match action {
        IngestAction::Submit {
            envelope,
            cooldown_ms,
        } => {
            let raw = match tokio::fs::read_to_string(&envelope).await {
                Ok(s) => s,
                Err(err) => {
                    return ctx.render_error_with_code(&unreadable_file_error(&envelope, &err), 1);
                }
            };
            let parsed: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!(path = %envelope.display(), error = %err, "invalid ingestion JSON");
                    return ctx.render_error(
                        &ProtocolError::invalid(
                            "invalid_ingest_json",
                            format!("Invalid JSON in `{}`.", envelope.display()),
                        )
                        .with_fix("Fix the JSON envelope and try again."),
                    );
                }
            };
            ctx.exec(
                Method::IngestionSubmit,
                json!({ "envelope": parsed, "cooldown_ms": cooldown_ms }),
            )
            .await
        }
    }
}

pub(super) async fn handle_knowledge(ctx: &CommandCtx<'_>, action: KnowledgeAction) -> CliOutput {
    match action {
        KnowledgeAction::Sources { project } => {
            ctx.exec(Method::KnowledgeSources, json!({"project_id":project}))
                .await
        }
        KnowledgeAction::Resolve { project, budget } => {
            ctx.exec(
                Method::KnowledgeResolve,
                json!({ "project_id": project, "budget_bytes": budget }),
            )
            .await
        }
        KnowledgeAction::Search {
            query,
            source,
            limit,
            project,
        } => {
            ctx.exec(
                Method::KnowledgeSearch,
                json!({
                    "query": query,
                    "source_id": source,
                    "limit": limit,
                    "project_id": project,
                }),
            )
            .await
        }
        KnowledgeAction::Get {
            source,
            path,
            start,
            max_lines,
            project,
        } => {
            ctx.exec(
                Method::KnowledgeGet,
                json!({
                    "source_id": source,
                    "path": path,
                    "start_line": start,
                    "max_lines": max_lines,
                    "project_id": project,
                }),
            )
            .await
        }
        KnowledgeAction::Sync { source, project } => {
            ctx.exec(
                Method::KnowledgeSync,
                json!({ "source_id": source,"project_id":project }),
            )
            .await
        }
    }
}

pub(super) async fn handle_learning(ctx: &CommandCtx<'_>, action: LearningAction) -> CliOutput {
    match action {
        LearningAction::Signals { since, limit } => {
            ctx.exec(
                Method::LearningSignals,
                json!({ "since_seq": since, "limit": limit }),
            )
            .await
        }
        LearningAction::Proposals => ctx.exec(Method::LearningProposals, json!({})).await,
        LearningAction::Dismiss {
            proposal_id,
            cooldown_ms,
        } => {
            ctx.exec(
                Method::LearningDismiss,
                json!({ "proposal_id": proposal_id, "cooldown_ms": cooldown_ms }),
            )
            .await
        }
        LearningAction::Trigger { target_source_id } => {
            ctx.exec(
                Method::LearningTrigger,
                json!({ "target_source_id": target_source_id, "changes": [] }),
            )
            .await
        }
        LearningAction::PurgeRun { run_id } => {
            ctx.exec(Method::LearningPurgeRun, json!({ "run_id": run_id }))
                .await
        }
        LearningAction::PurgeActor { actor_id } => {
            ctx.exec(Method::LearningPurgeActor, json!({ "actor_id": actor_id }))
                .await
        }
    }
}

pub(super) async fn handle_merge_queue(
    ctx: &CommandCtx<'_>,
    action: MergeQueueAction,
) -> CliOutput {
    match action {
        MergeQueueAction::Status { project } => {
            ctx.exec(Method::MergeQueueStatus, json!({ "project_id": project }))
                .await
        }
        MergeQueueAction::Enqueue {
            pr,
            run,
            branch,
            target,
            sha,
            project,
        } => {
            ctx.exec(
                Method::MergeQueueEnqueue,
                json!({
                    "project_id": project,
                    "pr_number": pr,
                    "run_id": run,
                    "branch_name": branch,
                    "target_branch": target,
                    "pr_head_sha": sha,
                }),
            )
            .await
        }
        MergeQueueAction::Pause { item_id } => {
            ctx.exec(Method::MergeQueuePause, json!({ "item_id": item_id }))
                .await
        }
        MergeQueueAction::Resume { item_id } => {
            ctx.exec(Method::MergeQueueResume, json!({ "item_id": item_id }))
                .await
        }
        MergeQueueAction::Evict { item_id, reason } => {
            ctx.exec(
                Method::MergeQueueEvict,
                json!({ "item_id": item_id, "reason": reason }),
            )
            .await
        }
    }
}

pub(super) async fn handle_initiative(ctx: &CommandCtx<'_>, action: InitiativeAction) -> CliOutput {
    match action {
        InitiativeAction::List => ctx.exec(Method::InitiativeList, json!({})).await,
        InitiativeAction::Define {
            ref spec,
            ref workspace,
        }
        | InitiativeAction::Check {
            ref spec,
            ref workspace,
        } => {
            let is_define = matches!(action, InitiativeAction::Define { .. });
            let raw = match tokio::fs::read_to_string(spec).await {
                Ok(s) => s,
                Err(err) => {
                    return ctx.render_error_with_code(&unreadable_file_error(spec, &err), 1);
                }
            };
            let parsed: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!(path = %spec.display(), error = %err, "invalid initiative JSON");
                    return ctx.render_error(
                        &ProtocolError::invalid(
                            "invalid_initiative_json",
                            format!("Invalid JSON spec in `{}`.", spec.display()),
                        )
                        .with_fix("Fix the initiative JSON spec and try again."),
                    );
                }
            };
            let method = if is_define {
                Method::InitiativeDefine
            } else {
                Method::InitiativeCheck
            };
            ctx.exec(method, json!({ "spec": parsed, "workspace": workspace }))
                .await
        }
        InitiativeAction::Start {
            id,
            workspace,
            work_item,
        } => {
            ctx.exec(
                Method::InitiativeStart,
                json!({ "id": id, "workspace": workspace, "work_item": work_item }),
            )
            .await
        }
        InitiativeAction::Get { id } => ctx.exec(Method::InitiativeGet, json!({ "id": id })).await,
        InitiativeAction::Pause { id } => {
            ctx.exec(Method::InitiativePause, json!({ "id": id })).await
        }
        InitiativeAction::Resume { id } => {
            ctx.exec(Method::InitiativeResume, json!({ "id": id }))
                .await
        }
        InitiativeAction::Abort { id } => {
            ctx.exec(Method::InitiativeAbort, json!({ "id": id })).await
        }
    }
}

pub(super) async fn handle_adoption(ctx: &CommandCtx<'_>, action: AdoptionAction) -> CliOutput {
    match action {
        AdoptionAction::Status { project, pack } => {
            ctx.exec(
                Method::AdoptionStatus,
                json!({ "project_id": project, "pack_ref": pack }),
            )
            .await
        }
        AdoptionAction::Promote {
            pack_ref,
            level,
            project,
        } => {
            ctx.exec(
                Method::AdoptionPromote,
                json!({
                    "project_id": project,
                    "pack_ref": pack_ref,
                    "target_level": level,
                }),
            )
            .await
        }
    }
}

pub(super) async fn handle_deployment(ctx: &CommandCtx<'_>, action: DeploymentAction) -> CliOutput {
    match action {
        DeploymentAction::Status {
            sha,
            environment,
            outcome,
            project,
        } => {
            ctx.exec(
                Method::DeploymentStatus,
                json!({
                    "project_id": project,
                    "environment": environment,
                    "merge_sha": sha,
                    "outcome": outcome.as_str(),
                }),
            )
            .await
        }
    }
}
