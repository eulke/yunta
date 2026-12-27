//! Workspace commands use the signed Slack origin for each request. The server
//! chooses the authorized projects and rechecks access on selection and start.
//! Private replies never populate the public channel or thread delivery indexes
//! and never echo raw operation input values or server contract details.

use std::collections::BTreeMap;

use axum::response::{IntoResponse, Response};
use axum::Json;
use clap::{ArgAction, Parser, Subcommand};
use serde_json::json;
use yunta_client::command_words;
use yunta_client::http::HttpClient;
use yunta_domain::id::InputName;
use yunta_domain::routing::{
    WorkDiagnoseParams, WorkDiagnoseResult, WorkspaceWorkflowsParams, WorkspaceWorkflowsResult,
};
use yunta_domain::workspaces::{
    SlackOrigin, WorkAction, WorkItem, WorkListParams, WorkRespondParams, WorkStatus,
    WorkSubmitParams,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::views::Page;
use yunta_render::views::run_scope_label;

use super::mentions::{format_diagnose_private, format_workflows_private};
use super::{map_err_response, SlackServerState, SlackSlashForm, SLACK_TEXT_LIMIT};

/// The flags `/yunta run` takes only on a server with workspaces.
const WORKSPACE_RUN_FLAGS: [&str; 2] = ["--operation", "--input"];

#[derive(Parser)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_help_subcommand = true
)]
struct SlashCommand {
    // A second `--run` is no error here: the parser of the live commands refuses it, and says why.
    #[arg(long, global = true, overrides_with = "run")]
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
        #[arg(
            long = "input",
            value_name = "KEY=VALUE",
            action = ArgAction::Append,
            allow_hyphen_values = true
        )]
        inputs: Vec<String>,
        workflow: Option<String>,
        #[arg(long)]
        prompt: Option<String>,
        text: Vec<String>,
    },
    Request {
        #[arg(long)]
        workspace: Option<String>,
        #[arg(
            long = "input",
            value_name = "KEY=VALUE",
            action = ArgAction::Append,
            allow_hyphen_values = true
        )]
        inputs: Vec<String>,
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
    Workflows {
        #[arg(long)]
        workspace: Option<String>,
    },
    Diagnose {
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        workflow: Option<String>,
        #[arg(required = true)]
        text: Vec<String>,
    },
    #[command(external_subcommand)]
    Live(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OperationInputError {
    Malformed,
    Blank,
    Duplicate,
    UnexpectedForNonOperation,
}

impl OperationInputError {
    fn guidance(self) -> &'static str {
        match self {
            Self::Malformed => {
                "Pass each operation input as --input KEY=VALUE with a valid input name."
            }
            Self::Blank => "Provide a non-empty key and value for each --input KEY=VALUE entry.",
            Self::Duplicate => "Pass each --input KEY=VALUE key only once.",
            Self::UnexpectedForNonOperation => {
                "Use --input KEY=VALUE only with /yunta request <operation> or /yunta run --operation <operation>."
            }
        }
    }
}

fn parse_operation_inputs(
    raw_inputs: &[String],
) -> Result<BTreeMap<String, String>, OperationInputError> {
    let mut parsed = BTreeMap::new();
    for raw in raw_inputs {
        if raw.trim().is_empty() {
            return Err(OperationInputError::Blank);
        }
        let Some((key, value)) = raw.split_once('=') else {
            return Err(OperationInputError::Malformed);
        };
        if key.trim().is_empty() || value.trim().is_empty() {
            return Err(OperationInputError::Blank);
        }
        if key != key.trim() || InputName::parse(key).is_err() {
            return Err(OperationInputError::Malformed);
        }
        if parsed.contains_key(key) {
            return Err(OperationInputError::Duplicate);
        }
        parsed.insert(key.to_string(), value.to_string());
    }
    Ok(parsed)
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

pub(super) fn clamp_private_text(text: &str) -> String {
    if text.chars().count() > SLACK_TEXT_LIMIT {
        "Open Yunta to review the full request. The details exceed Slack's message limit."
            .to_string()
    } else {
        text.to_string()
    }
}

fn private(text: &str) -> Response {
    let text = clamp_private_text(text);
    Json(json!({"response_type":"ephemeral", "mrkdwn":false, "text": text})).into_response()
}

pub(super) fn unavailable_text() -> &'static str {
    "This request is unavailable here. Check the workspace, channel and your access in Yunta."
}

pub(super) fn unavailable() -> Response {
    private(unavailable_text())
}

pub(super) fn action_error_text(error: &ProtocolError) -> &'static str {
    match error.code {
        ErrorCode::Unavailable | ErrorCode::Internal => {
            "Yunta cannot confirm the result. Check Work items in Yunta before you retry. If you have a work ID, use /yunta status <work-id>."
        }
        _ => unavailable_text(),
    }
}

pub(super) fn receipt_text(item: &WorkItem) -> String {
    let id = &item.id;
    if matches!(item.status, WorkStatus::NeedsSelection | WorkStatus::Ready) && !item.can_respond {
        return unavailable_text().to_string();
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
        if item.workflow.trim().is_empty() {
            format!(" · {project}")
        } else {
            format!(" · {project} · {}", item.workflow)
        }
    });
    let operation = item
        .operation
        .as_ref()
        .map_or_else(String::new, |name| format!(" · operation {name}"));
    let initiative = item
        .initiative_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map_or_else(String::new, |id| format!(" Initiative {id}."));
    let run = item
        .run_id
        .as_ref()
        .map_or_else(String::new, |run| format!(" Run {run}."));
    let guidance = match item.status {
        WorkStatus::Stopped if item.run_id.is_some() => {
            "\nOpen Inbox in Yunta to review the stopped run and your options."
        }
        WorkStatus::Stopped => "\nOpen Work items in Yunta to check the request history.",
        WorkStatus::Finished if item.run_id.is_some() => {
            "\nOpen the run in Yunta to verify its receipt."
        }
        _ => "",
    };
    clamp_private_text(&format!(
        "Workspace {}{project}{operation}\n{summary}{initiative}{run}{guidance}\n/yunta status {id}",
        item.workspace
    ))
}

fn receipt(item: &WorkItem) -> Response {
    private(&receipt_text(item))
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
    let Some(tokens) = command_words::arguments(&form.text, &WORKSPACE_RUN_FLAGS) else {
        return Some(private("Close the quotation marks in your command."));
    };
    let Ok(args) = SlashCommand::try_parse_from(&tokens) else {
        return Some(private(
            "Use /yunta run [workflow] [--workspace <id>] [--project <id>] [--operation <op>] [--input KEY=VALUE] <request> or /yunta request <operation> [--input KEY=VALUE] <request>.",
        ));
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
    let submit = |workspace, project, workflow, request, operation, inputs| WorkSubmitParams {
        workspace,
        project,
        workflow,
        request,
        operation,
        inputs,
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
                inputs,
                workflow,
                prompt,
                text,
            } => {
                let has_operation = operation.as_deref().is_some_and(|op| !op.trim().is_empty());
                if !has_operation && !inputs.is_empty() {
                    return Some(private(
                        OperationInputError::UnexpectedForNonOperation.guidance(),
                    ));
                }
                let parsed_inputs = match parse_operation_inputs(&inputs) {
                    Ok(parsed) => parsed,
                    Err(error) => return Some(private(error.guidance())),
                };
                let names_operation = operation.is_some();
                let workflow = workflow.unwrap_or_else(|| state.config.default_workflow.clone());
                let request = prompt.into_iter().chain(text).collect::<Vec<_>>().join(" ");
                let params = submit(
                    workspace,
                    project,
                    workflow,
                    request,
                    operation,
                    parsed_inputs,
                );
                let result = state.client.call("work.submit", &params).await;
                let elsewhere =
                    |error: &ProtocolError| error.rule.as_deref() == Some("workspace_unconfigured");
                if !names_operation && result.as_ref().is_err_and(elsewhere) {
                    return None;
                }
                result
            }
            Command::Request {
                workspace,
                inputs,
                operation,
                text,
            } => {
                let parsed_inputs = match parse_operation_inputs(&inputs) {
                    Ok(parsed) => parsed,
                    Err(error) => return Some(private(error.guidance())),
                };
                let params = submit(
                    workspace,
                    None,
                    String::new(),
                    text.join(" "),
                    Some(operation),
                    parsed_inputs,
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
            Command::Workflows { workspace } => {
                let params = WorkspaceWorkflowsParams {
                    workspace,
                    slack: Some(origin),
                };
                return match state
                    .client
                    .call::<_, WorkspaceWorkflowsResult>("workspace.workflows", &params)
                    .await
                {
                    Ok(res) => Some(private(&format_workflows_private(&res))),
                    Err(_) => Some(unavailable()),
                };
            }
            Command::Diagnose {
                workspace,
                project,
                workflow,
                text,
            } => {
                let request = text.join(" ");
                let params = WorkDiagnoseParams {
                    workspace,
                    request: request.clone(),
                    workflow,
                    project,
                    slack: Some(origin),
                };
                return match state
                    .client
                    .call::<_, WorkDiagnoseResult>("work.diagnose", &params)
                    .await
                {
                    Ok(res) => Some(private(&format_diagnose_private(&res, &request))),
                    Err(_) => Some(unavailable()),
                };
            }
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
        Err(error) if error.rule.as_deref() == Some("work_inputs") => {
            return Some(private(
                OperationInputError::UnexpectedForNonOperation.guidance(),
            ));
        }
        Err(error) if error.rule.as_deref() == Some("operation_contract") => {
            return Some(private(
                "Check the operation inputs in Yunta and pass each required --input KEY=VALUE.",
            ));
        }
        Err(error) => return Some(private(action_error_text(&error))),
    };
    Some(receipt(&item))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn sample_work_item() -> WorkItem {
        WorkItem {
            id: "work-init-1".into(),
            suggested_project: None,
            preview: None,
            initiative_id: Some("checkout-review".into()),
            source: Some(yunta_domain::ingestion::WorkItemSource::Slack),
            workspace: "checkout".into(),
            request: "SECRET_REQUEST_TEXT_NEVER_ECHO".into(),
            workflow: "review".into(),
            project: Some("shop".into()),
            operation: None,
            choices: vec![],
            actor: "alice".into(),
            status: WorkStatus::Running,
            run_id: None,
            can_respond: false,
            operation_inputs: BTreeMap::from([("order-id".into(), "SECRET_OP_INPUT_42".into())]),
            outputs: BTreeMap::from([("ledger-ref".into(), "SECRET_OUTPUT_42".into())]),
            history: vec![],
            runs: vec![],
            explanation: None,
        }
    }

    #[test]
    fn parses_repeatable_quoted_inputs_with_embedded_equals_on_request_and_run() {
        let cases = [
            (
                r#"request reconcile --input order-id="ORD 42" --input filter="a=b=c" Check totals"#,
                Some("reconcile"),
                vec![("filter", "a=b=c"), ("order-id", "ORD 42")],
            ),
            (
                r#"request --workspace store --input 'order-id=ORD 42' --input=note="currency=USD&region=eu-west" reconcile Check totals"#,
                Some("reconcile"),
                vec![
                    ("note", "currency=USD&region=eu-west"),
                    ("order-id", "ORD 42"),
                ],
            ),
            (
                r#"run review --project default --operation reconcile --input order-id="ORD 42" --input filter="k=v=1" Check totals"#,
                Some("reconcile"),
                vec![("filter", "k=v=1"), ("order-id", "ORD 42")],
            ),
            (
                r#"run --project default --operation reconcile --input order-id=ORD-42 review --prompt "Check totals""#,
                Some("reconcile"),
                vec![("order-id", "ORD-42")],
            ),
        ];

        for (raw_command, expected_op, expected_pairs) in cases {
            let tokens = command_words::arguments(raw_command, &WORKSPACE_RUN_FLAGS)
                .expect("valid shell tokens");
            let parsed = SlashCommand::try_parse_from(&tokens).expect("valid slash command");
            let (op, raw_inputs) = match parsed.command {
                Command::Request {
                    operation, inputs, ..
                } => (Some(operation), inputs),
                Command::Run {
                    operation, inputs, ..
                } => (operation, inputs),
                _ => panic!("unexpected command variant for `{raw_command}`"),
            };
            assert_eq!(op.as_deref(), expected_op);
            let map = parse_operation_inputs(&raw_inputs).expect("valid operation inputs");
            let expected: BTreeMap<String, String> = expected_pairs
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            assert_eq!(map, expected, "command: {raw_command}");
        }
    }

    #[test]
    fn rejects_malformed_blank_duplicate_and_non_operation_inputs_without_echo() {
        let malformed = [
            "SECRET_MISSING_EQ",
            "BAD_KEY=SECRET_VAL",
            " order-id=SECRET_VAL",
            "-bad=SECRET_VAL",
        ];
        for raw in malformed {
            let err = parse_operation_inputs(&[raw.to_string()]).unwrap_err();
            assert_eq!(err, OperationInputError::Malformed, "input: {raw}");
            assert!(!err.guidance().contains("SECRET"));
            assert!(!err.guidance().contains("BAD_KEY"));
        }

        let blank = [
            "",
            "   ",
            "=SECRET_VAL",
            "   =SECRET_VAL",
            "order-id=",
            "order-id=   ",
        ];
        for raw in blank {
            let err = parse_operation_inputs(&[raw.to_string()]).unwrap_err();
            assert_eq!(err, OperationInputError::Blank, "input: {raw}");
            assert!(!err.guidance().contains("SECRET"));
            assert!(!err.guidance().contains("order-id"));
        }

        let dup_err = parse_operation_inputs(&[
            "order-id=SECRET_ONE".to_string(),
            "order-id=SECRET_TWO".to_string(),
        ])
        .unwrap_err();
        assert_eq!(dup_err, OperationInputError::Duplicate);
        assert!(!dup_err.guidance().contains("SECRET"));
        assert!(!dup_err.guidance().contains("order-id"));

        let non_op_guidance = OperationInputError::UnexpectedForNonOperation.guidance();
        assert!(non_op_guidance.contains("--operation"));
        assert!(!non_op_guidance.contains("SECRET"));
    }

    /// Both private entry points let the sender check before repeating an uncertain start.
    /// Reached by: `crates/bridge-slack/src/mentions.rs`.
    #[test]
    fn private_recovery_points_to_visible_work_and_never_echoes_error_details() {
        let failure = ProtocolError::new(ErrorCode::Unavailable, None, "SECRET");
        let reply = action_error_text(&failure);
        assert!(reply.contains("before you retry") && reply.contains("/yunta status"));
        assert!(!reply.contains("SECRET"));
        let denied = ProtocolError::new(ErrorCode::Forbidden, None, "SECRET");
        assert_eq!(action_error_text(&denied), unavailable_text());

        let mut item = sample_work_item();
        item.status = WorkStatus::Stopped;
        assert!(receipt_text(&item).contains("Work items"));
        item.run_id = Some(yunta_domain::id::RunId::example());
        assert!(receipt_text(&item).contains("Inbox"));
        item.status = WorkStatus::Finished;
        assert!(receipt_text(&item).contains("verify its receipt"));
    }

    #[test]
    fn receipt_text_shows_initiative_continuity_and_never_echoes_secrets() {
        for (status, expected_summary) in [
            (WorkStatus::Running, "Running. Initiative checkout-review."),
            (
                WorkStatus::Finished,
                "Finished. Initiative checkout-review.",
            ),
            (WorkStatus::Stopped, "Stopped. Initiative checkout-review."),
            (WorkStatus::Closed, "Closed. Initiative checkout-review."),
        ] {
            let mut item = sample_work_item();
            item.status = status;
            let text = receipt_text(&item);
            assert!(
                text.contains("Workspace checkout · shop · review"),
                "{text}"
            );
            assert!(text.contains(expected_summary), "{text}");
            assert!(text.contains("/yunta status work-init-1"), "{text}");
            assert!(!text.contains("/yunta start"), "{text}");
            assert!(!text.contains("SECRET_REQUEST_TEXT_NEVER_ECHO"), "{text}");
            assert!(!text.contains("SECRET_OP_INPUT_42"), "{text}");
            assert!(!text.contains("SECRET_OUTPUT_42"), "{text}");
        }

        let mut no_project = sample_work_item();
        no_project.project = None;
        let text = receipt_text(&no_project);
        assert!(text.starts_with("Workspace checkout\n"), "{text}");
        assert!(
            text.contains("Running. Initiative checkout-review."),
            "{text}"
        );
    }
}
