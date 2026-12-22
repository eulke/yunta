//! Workspace commands use the signed Slack origin for each request. The server
//! chooses the authorized projects and rechecks access on selection and start.
//! Private replies never populate the public channel or thread delivery indexes.

use axum::response::{IntoResponse, Response};
use axum::Json;
use clap::{Parser, Subcommand};
use serde_json::json;
use yunta_client::http::HttpClient;
use yunta_domain::workspaces::{
    SlackOrigin, WorkAction, WorkItem, WorkListParams, WorkRespondParams, WorkStatus,
    WorkSubmitParams,
};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::views::Page;
use yunta_render::views::run_scope_label;

use super::{map_err_response, SlackServerState, SlackSlashForm, SLACK_TEXT_LIMIT};

#[derive(Parser)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_help_subcommand = true
)]
struct SlashCommand {
    #[arg(long, global = true)]
    run: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Run {
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        operation: Option<String>,
        workflow: Option<String>,
        #[arg(long)]
        prompt: Option<String>,
        text: Vec<String>,
    },
    Request {
        #[arg(long)]
        workspace: Option<String>,
        operation: String,
        #[arg(required = true)]
        text: Vec<String>,
    },
    Select {
        id: String,
        project: String,
    },
    Start {
        id: String,
    },
    Status {
        id: Option<String>,
    },
    #[command(external_subcommand)]
    Live(Vec<String>),
}

pub(super) async fn enabled(client: &HttpClient) -> Result<bool, ProtocolError> {
    client.call("workspace.enabled", &json!({})).await
}

pub(super) async fn ignore_live_event(client: &HttpClient) -> Option<Response> {
    match enabled(client).await {
        Ok(false) => None,
        Ok(true) => {
            Some(Json(json!({ "ok": true, "ignored": "private_workspace" })).into_response())
        }
        Err(error) => Some(map_err_response(error)),
    }
}

fn private(text: &str) -> Response {
    let text = if text.chars().count() > SLACK_TEXT_LIMIT {
        "Open Yunta to review the full request. The details exceed Slack's message limit."
    } else {
        text
    };
    Json(json!({"response_type":"ephemeral", "mrkdwn":false, "text": text})).into_response()
}

fn unavailable() -> Response {
    private(
        "This request is unavailable here. Check the workspace, channel and your access in Yunta.",
    )
}

fn receipt(item: &WorkItem) -> Response {
    let id = &item.id;
    if matches!(item.status, WorkStatus::NeedsSelection | WorkStatus::Ready) && !item.can_respond {
        return unavailable();
    }
    let summary = match item.status {
        WorkStatus::NeedsSelection => {
            let suggestion = item
                .suggested_project
                .as_ref()
                .map_or_else(String::new, |project| {
                    format!("Your request mentions {project}. ")
                });
            format!(
                "{suggestion}Choose a project with /yunta select {id} <project>. Choices include {}.",
                item.choices.join(", ")
            )
        }
        WorkStatus::Ready => {
            let preview = item.preview.as_ref().map_or_else(String::new, |target| {
                let repository = target.repository.as_deref().unwrap_or("Local repository");
                format!("{repository} · Write scope {}\n", run_scope_label(target))
            });
            format!("{preview}Confirm with /yunta start {id}.")
        }
        WorkStatus::Requested => "The owning team can review this request in Yunta.".into(),
        WorkStatus::Running => "Running.".into(),
        WorkStatus::Finished => "Finished.".into(),
        WorkStatus::Declined => "The owning team declined this request.".into(),
        WorkStatus::Stopped => "Stopped.".into(),
        WorkStatus::Closed => "Closed.".into(),
    };
    let project = item.project.as_ref().map_or_else(String::new, |project| {
        format!(" · {project} · {}", item.workflow)
    });
    let operation = item
        .operation
        .as_ref()
        .map_or_else(String::new, |name| format!(" · operation {name}"));
    let run = item
        .run_id
        .as_ref()
        .map_or_else(String::new, |run| format!(" Run {run}."));
    private(&format!(
        "Workspace {}{project}{operation}\n{summary}{run}\n/yunta status {id}",
        item.workspace
    ))
}

async fn status(state: &SlackServerState, origin: SlackOrigin, id: Option<String>) -> Response {
    let hint = "Use /yunta status <work-id> or /yunta --run <run-id> status.";
    if id.is_none() && origin.thread_ts.is_none() {
        return private(hint);
    }
    let implicit = id.is_none();
    let params = WorkListParams {
        workspace: None,
        slack: Some(origin),
        target: id,
    };
    let Ok(page) = state
        .client
        .call::<_, Page<WorkItem>>("work.list", &params)
        .await
    else {
        return unavailable();
    };
    match page.items.as_slice() {
        [item] => receipt(item),
        _ if implicit => private(hint),
        _ => unavailable(),
    }
}

pub(super) async fn handle_command(
    state: &SlackServerState,
    form: &SlackSlashForm,
) -> Option<Response> {
    let Some(tokens) = shlex::split(&form.text) else {
        return Some(private("Close the quotation marks in your command."));
    };
    let Ok(args) = SlashCommand::try_parse_from(&tokens) else {
        return Some(private("Use /yunta run [workflow] [--workspace <id>] [--project <id>] <request> or /yunta request <operation> <request>."));
    };
    let origin = SlackOrigin {
        team_id: form.team_id.clone(),
        channel_id: form.channel_id.clone(),
        user_id: form.user_id.clone(),
        trigger_id: form.trigger_id.clone(),
        thread_ts: form.thread_ts.clone().filter(|s| !s.trim().is_empty()),
    };
    if args.run.is_some()
        && !matches!(
            args.command,
            Command::Live(_) | Command::Status { id: None }
        )
    {
        return Some(private("Use --run only with status or a live command."));
    }
    let submit = |workspace, project, workflow, request, operation| WorkSubmitParams {
        workspace,
        project,
        workflow,
        request,
        operation,
        idempotency_key: format!(
            "slack:{}:{}:{}:{}",
            origin.team_id, origin.channel_id, origin.user_id, origin.trigger_id
        ),
        slack: Some(origin.clone()),
    };
    let respond = |id, action, project| WorkRespondParams {
        id,
        action,
        project,
        slack: Some(origin.clone()),
    };
    let result: Result<WorkItem, ProtocolError> =
        match args.command {
            Command::Run {
                workspace,
                project,
                operation,
                workflow,
                prompt,
                text,
            } => {
                let targeted = workspace.is_some() || project.is_some() || operation.is_some();
                let workflow = workflow.unwrap_or_else(|| state.config.default_workflow.clone());
                let request = prompt.into_iter().chain(text).collect::<Vec<_>>().join(" ");
                let params = submit(workspace, project, workflow, request, operation);
                let result = state.client.call("work.submit", &params).await;
                if !targeted
                    && result
                        .as_ref()
                        .is_err_and(|error| error.rule.as_deref() == Some("workspace_unconfigured"))
                {
                    return None;
                }
                result
            }
            Command::Request {
                workspace,
                operation,
                text,
            } => {
                let params = submit(
                    workspace,
                    None,
                    String::new(),
                    text.join(" "),
                    Some(operation),
                );
                state.client.call("work.submit", &params).await
            }
            Command::Select { id, project } => {
                state
                    .client
                    .call(
                        "work.respond",
                        &respond(id, WorkAction::Select, Some(project)),
                    )
                    .await
            }
            Command::Start { id } => {
                state
                    .client
                    .call("work.respond", &respond(id, WorkAction::Start, None))
                    .await
            }
            Command::Status { id } => return Some(status(state, origin, id.or(args.run)).await),
            Command::Live(tokens) => return match enabled(&state.client).await {
                Ok(true) if tokens.first().is_some_and(|name| name == "decide") => Some(private(
                    "Open Yunta to review decisions for this workspace.",
                )),
                Ok(false) => None,
                Ok(true) => Some(private(
                    "Use /yunta status <work-id> here. Open Yunta for live commands and decisions.",
                )),
                Err(_) => Some(unavailable()),
            },
        };
    let item = match result {
        Ok(item) => item,
        Err(error) if error.rule.as_deref() == Some("work_request") => {
            return Some(private(
                "Include a request after the workflow or operation name.",
            ));
        }
        Err(_) => return Some(unavailable()),
    };
    Some(receipt(&item))
}
