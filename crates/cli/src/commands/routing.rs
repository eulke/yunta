//! CLI handlers for workspace workflow discovery (`workspace.workflows`) and
//! read-only routing diagnosis (`work.diagnose`).

use serde_json::json;
use yunta_protocol::methods::Method;

use super::{CliOutput, CommandCtx};

/// Executes `yunta workspace workflows <workspace>` over `workspace.workflows`.
pub(super) async fn handle_workspace_workflows(
    ctx: &CommandCtx<'_>,
    workspace: String,
) -> CliOutput {
    ctx.exec(
        Method::WorkspaceWorkflows,
        json!({ "workspace": workspace }),
    )
    .await
}

/// Executes `yunta work diagnose <workspace> <request>` over read-only `work.diagnose`.
pub(super) async fn handle_work_diagnose(
    ctx: &CommandCtx<'_>,
    workspace: String,
    request: String,
    project: Option<String>,
    workflow: Option<String>,
) -> CliOutput {
    ctx.exec(
        Method::WorkDiagnose,
        json!({
            "workspace": workspace,
            "request": request,
            "project": project,
            "workflow": workflow,
        }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::cli::{Cli, Command, WorkAction, WorkspaceAction};

    #[test]
    fn parses_workspace_workflows_and_work_diagnose_commands() {
        let cli_wf = Cli::try_parse_from(["yunta", "workspace", "workflows", "checkout"])
            .expect("workspace workflows should parse");
        match cli_wf.command {
            Some(Command::Workspace {
                action: WorkspaceAction::Workflows { workspace },
            }) => assert_eq!(workspace, "checkout"),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli_diag = Cli::try_parse_from([
            "yunta",
            "work",
            "diagnose",
            "checkout",
            "Fix webhook retry loop",
            "--project",
            "shop",
            "--workflow",
            "yunta/fix",
        ])
        .expect("work diagnose should parse");
        match cli_diag.command {
            Some(Command::Work {
                action:
                    WorkAction::Diagnose {
                        workspace,
                        request,
                        project,
                        workflow,
                    },
            }) => {
                assert_eq!(workspace, "checkout");
                assert_eq!(request, "Fix webhook retry loop");
                assert_eq!(project.as_deref(), Some("shop"));
                assert_eq!(workflow.as_deref(), Some("yunta/fix"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
