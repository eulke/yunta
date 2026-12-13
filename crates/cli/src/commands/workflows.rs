//! Workflow and project registry CLI command handlers (`project`, `new`,
//! `show`, `check`, `graph`).

use serde_json::json;
use yunta_domain::workflow::workflow_skeleton;
use yunta_protocol::methods::Method;
use yunta_protocol::views::{ExpectedRevision, WorkflowPlace, WorkflowSourceView};

use super::{CliOutput, CommandCtx};
use crate::cli::{CheckArgs, ConfigScopeArg, GraphFormat, ProjectAction};

pub(super) async fn handle_project(ctx: &CommandCtx<'_>, action: ProjectAction) -> CliOutput {
    match action {
        ProjectAction::List => ctx.exec(Method::ProjectList, json!({})).await,
        ProjectAction::Add { name, path } => {
            ctx.exec(Method::ProjectAdd, json!({ "name": name, "path": path }))
                .await
        }
        ProjectAction::Remove { name } => {
            ctx.exec(Method::ProjectRemove, json!({ "name": name }))
                .await
        }
        ProjectAction::Show { name } => ctx.exec(Method::ProjectGet, json!({ "name": name })).await,
    }
}

pub(super) async fn handle_new(
    ctx: &CommandCtx<'_>,
    name: &str,
    shape: &str,
    force: bool,
    global: bool,
    project: Option<String>,
) -> CliOutput {
    let place = if global {
        WorkflowPlace::Person
    } else if let Some(proj) = project {
        WorkflowPlace::OtherProject { project: proj }
    } else {
        WorkflowPlace::Project
    };
    let source = workflow_skeleton(name, shape);
    let expected = if force {
        match ctx
            .invoke(Method::WorkflowGet, json!({ "name": name, "place": place }))
            .await
        {
            Ok(val) => match serde_json::from_value::<WorkflowSourceView>(val) {
                Ok(view) => ExpectedRevision::Revision {
                    sha256: view.revision,
                },
                Err(_) => ExpectedRevision::Absent,
            },
            Err(_) => ExpectedRevision::Absent,
        }
    } else {
        ExpectedRevision::Absent
    };
    ctx.exec(
        Method::WorkflowSave,
        json!({
            "name": name,
            "place": place,
            "source": source,
            "expected": expected,
        }),
    )
    .await
}

pub(super) async fn handle_show(
    ctx: &CommandCtx<'_>,
    workflow: String,
    global: bool,
    project: Option<String>,
) -> CliOutput {
    let place = if global {
        Some(WorkflowPlace::Person)
    } else {
        project.map(|p| WorkflowPlace::OtherProject { project: p })
    };
    ctx.exec(
        Method::WorkflowGet,
        json!({ "name": workflow, "place": place }),
    )
    .await
}

pub(super) async fn handle_check(ctx: &CommandCtx<'_>, args: CheckArgs) -> CliOutput {
    if let Some(maybe_path) = args.config {
        let scope_val = args.scope.map(ConfigScopeArg::as_str);
        let params = match maybe_path {
            Some(path) => {
                if tokio::fs::metadata(&path)
                    .await
                    .is_ok_and(|meta| meta.is_file())
                {
                    match tokio::fs::read_to_string(&path).await {
                        Ok(source) => json!({ "source": source, "scope": scope_val }),
                        Err(err) => {
                            return CliOutput::err(
                                format!("yunta check: cannot read `{}`: {err}\n", path.display()),
                                1,
                            );
                        }
                    }
                } else {
                    json!({ "path": path.to_string_lossy(), "scope": scope_val })
                }
            }
            None => json!({ "path": null, "scope": scope_val }),
        };
        return ctx.exec(Method::ConfigCheck, params).await;
    }
    let Some(target) = args.workflow else {
        return CliOutput::err(
            "yunta check: specify `<workflow>` or `--config [path]`\n".into(),
            2,
        );
    };
    let profile = args.profile.unwrap_or_default().as_str();
    let is_file = tokio::fs::metadata(&target)
        .await
        .is_ok_and(|meta| meta.is_file());
    let params = if is_file {
        match tokio::fs::read_to_string(&target).await {
            Ok(source) => json!({ "source": source, "profile": profile }),
            Err(err) => {
                return CliOutput::err(format!("yunta check: cannot read `{target}`: {err}\n"), 1);
            }
        }
    } else {
        json!({ "name": target, "profile": profile })
    };
    ctx.exec(Method::WorkflowCheck, params).await
}

pub(super) async fn handle_graph(
    ctx: &CommandCtx<'_>,
    workflow: Option<String>,
    run: Option<String>,
    format: GraphFormat,
) -> CliOutput {
    let fmt = match format {
        GraphFormat::Diagram => None,
        GraphFormat::Mermaid => Some("mermaid"),
        GraphFormat::Dot => Some("dot"),
    };
    ctx.exec_with_graph_format(
        Method::WorkflowGraph,
        json!({ "workflow": workflow, "run_id": run }),
        fmt,
    )
    .await
}
