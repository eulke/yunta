//! Commands on a server with workspaces, where work belongs to teams.
//!
//! Each is asked for the person who wrote it, and the server chooses among the projects they may use
//! and checks their access again when they select one and when they start. What it goes by beside
//! their words is the fact of the channel, for the rules of the teams. So the bridge says nothing of
//! a team that the server did not say to that person.
//!
//! Every reply is private, and it never repeats the values of an operation's inputs or what the
//! server says of its contract.

use std::collections::BTreeMap;

use axum::response::{IntoResponse, Response};
use axum::Json;
use clap::{ArgAction, Parser, Subcommand};
use serde_json::json;
use yunta_bridge::command_words;
use yunta_bridge::domain::id::InputName;
use yunta_bridge::domain::mark::Marked;
use yunta_bridge::domain::model::capital;
use yunta_bridge::domain::routing::{
    WorkDiagnoseParams, WorkDiagnoseResult, WorkspaceWorkflowsParams, WorkspaceWorkflowsResult,
};
use yunta_bridge::domain::workspaces::{
    WorkAction, WorkItem, WorkListParams, WorkRespondParams, WorkStatus, WorkSubmitParams,
};
use yunta_bridge::protocol::bridges::rule;
use yunta_bridge::protocol::error::{ErrorCode, ProtocolError};
use yunta_bridge::protocol::views::Page;
use yunta_bridge::refusal::{runs_of_teams, which_place};
use yunta_bridge::render::views::run_scope_label;
use yunta_bridge::{Bridge, Person};

use super::blocks::escape_slack_text;
use super::mentions::{format_diagnose_private, format_workflows_private};
use super::place::Place;
use super::{ephemeral_reply, map_err_response, SlackCommand, SlackServerState, SLACK_TEXT_LIMIT};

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
    Live(#[expect(dead_code, reason = "the runs read the whole line again")] Vec<String>),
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

pub(super) async fn ignore_live_event(bridge: &Bridge) -> Option<Response> {
    match bridge.has_workspaces().await {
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

/// What somebody reads in private of why Yunta did not take their `command`, as Slack text. `None`
/// when there is no more to say than that it is unavailable, which must not tell a stranger that
/// something is there.
///
/// `asked_in` is where a request that looks for a project comes from. It is told what a rule has to
/// ask for, because only Slack shows a person those ids, and none of them is what they call the
/// channel.
pub(super) fn refusal_text(
    command: &str,
    asked_in: Option<&Place>,
    refusal: &ProtocolError,
) -> Option<String> {
    let text = which_place(command, refusal).or_else(|| {
        match (refusal.rule.as_deref()?, asked_in) {
            (rule::ACCOUNT_NOT_LINKED, _) => {
                Some(yunta_bridge::render::views::present_error(refusal).inline_text())
            }
            (rule::WORKFLOW_REQUIRED, _) => Some(
                "Nothing says which workflow to run. Name one after `/yunta run`. `/yunta workflows` lists them."
                    .into(),
            ),
            ("workspace_access", Some(place)) => Some(format!(
                "{} An administrator can give this channel a project with a rule that asks for the fact `channel` with `{}`.",
                unavailable_text(),
                place.channel_fact()
            )),
            _ => None,
        }
    });
    text.as_deref().map(escape_slack_text)
}

/// The answer to `command`, which Yunta did not take, with `otherwise` when there is no more to say.
fn refused(
    command: &str,
    asked_in: Option<&Place>,
    refusal: &ProtocolError,
    otherwise: &str,
) -> Response {
    match refusal_text(command, asked_in, refusal) {
        Some(text) => ephemeral_reply(&[text]),
        None => private(otherwise),
    }
}

/// What the server gets of any request for work made in `place`, which Slack calls `name`. `key` is
/// how one that comes again is known.
pub(super) fn work_from(bridge: &Bridge, place: &Place, name: &str, key: &str) -> WorkSubmitParams {
    WorkSubmitParams {
        idempotency_key: bridge.reference(key),
        external_ref: Some(bridge.reference(place.named(name))),
        facts: place.facts(),
        ..WorkSubmitParams::default()
    }
}

/// The item of `id`, or without one the item that was asked for in the thread of `place`. `None` when
/// no item is the one, or several are.
pub(super) async fn item_of(
    person: &Person,
    place: &Place,
    id: Option<String>,
) -> Result<Option<WorkItem>, ProtocolError> {
    let external_refs = match (&id, place.thread()) {
        (Some(_), _) => Vec::new(),
        (None, Some(_)) => vec![person.bridge().reference(place)],
        (None, None) => return Ok(None),
    };
    let wanted = WorkListParams {
        target: id,
        external_refs,
        ..WorkListParams::default()
    };
    let mut found = person
        .call::<_, Page<WorkItem>>("work.list", &wanted)
        .await?;
    let only = found.items.pop();
    Ok(only.filter(|_| found.items.is_empty()))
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
        WorkStatus::Declined => "The owning team declined this request.".into(),
        WorkStatus::Running | WorkStatus::Finished | WorkStatus::Stopped | WorkStatus::Closed => {
            format!("{}.", capital(item.status.word()))
        }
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

async fn status(person: &Person, sent: &SlackCommand, id: Option<String>) -> Response {
    let implicit = id.is_none();
    match item_of(person, &sent.place, id).await {
        Ok(Some(item)) => receipt(&item),
        Ok(None) if implicit => {
            private("Use /yunta status <work-id> or /yunta --run <run-id> status.")
        }
        Ok(None) => unavailable(),
        Err(error) => refused(&sent.text, None, &error, unavailable_text()),
    }
}

/// Reads a request the same way for the project picker and the standalone bridge.
pub(super) fn requested(
    line: &str,
    origin: WorkSubmitParams,
) -> Result<WorkSubmitParams, &'static str> {
    let args = parse(line)?;
    work(args.command, origin, &yunta_bridge::DefaultPlace::default())
}

fn parse(line: &str) -> Result<SlashCommand, &'static str> {
    let tokens = command_words::arguments(line, &WORKSPACE_RUN_FLAGS)
        .ok_or("Close the quotation marks in your command.")?;
    let args = SlashCommand::try_parse_from(&tokens).map_err(|_| {
        "Use /yunta run [workflow] [--workspace <id>] [--project <id>] [--operation <op>] [--input KEY=VALUE] <request> or /yunta request <operation> [--input KEY=VALUE] <request>."
    })?;
    if args.run.is_some()
        && !matches!(
            args.command,
            Command::Live(_) | Command::Status { id: None }
        )
    {
        return Err("Use --run only with status or a live command.");
    }
    Ok(args)
}

fn work(
    command: Command,
    origin: WorkSubmitParams,
    defaults: &yunta_bridge::DefaultPlace,
) -> Result<WorkSubmitParams, &'static str> {
    let inputs =
        |raw: &[String]| parse_operation_inputs(raw).map_err(OperationInputError::guidance);
    match command {
        Command::Run {
            workspace,
            project,
            operation,
            inputs: raw,
            workflow,
            prompt,
            text,
        } => {
            if operation.as_deref().is_none_or(|op| op.trim().is_empty()) && !raw.is_empty() {
                return Err(OperationInputError::UnexpectedForNonOperation.guidance());
            }
            Ok(WorkSubmitParams {
                workspace,
                project: project.or_else(|| defaults.project.clone()),
                workflow: workflow
                    .or_else(|| defaults.workflow.clone())
                    .unwrap_or_default(),
                request: prompt.into_iter().chain(text).collect::<Vec<_>>().join(" "),
                operation,
                inputs: inputs(&raw)?,
                ..origin
            })
        }
        Command::Request {
            workspace,
            inputs: raw,
            operation,
            text,
        } => Ok(WorkSubmitParams {
            workspace,
            request: text.join(" "),
            operation: Some(operation),
            inputs: inputs(&raw)?,
            ..origin
        }),
        _ => Err("Use /yunta run to request work."),
    }
}

/// Answers the command `sent` by `person` when it is for a server with workspaces. `None` leaves it
/// to the runs of a server without them.
pub(super) async fn handle_command(
    state: &SlackServerState,
    sent: &SlackCommand,
    person: &Person,
) -> Option<Response> {
    let SlackCommand {
        place,
        user,
        name,
        text: line,
        ..
    } = sent;
    let args = match parse(line) {
        Ok(args) => args,
        Err(why) => return Some(private(why)),
    };
    let key = format!("{}/{user}/{name}", place.channel_fact());
    let from_here = work_from(&state.bridge, place, name, &key);
    // An item that somebody names is there already, so its place is not what is wrong.
    let looks_for_a_place = matches!(args.command, Command::Run { .. } | Command::Request { .. });
    let result: Result<WorkItem, ProtocolError> = match args.command {
        command @ (Command::Run { .. } | Command::Request { .. }) => {
            let wanted = match work(command, from_here, &state.config.place) {
                Ok(wanted) => wanted,
                Err(why) => return Some(private(why)),
            };
            if wanted.operation.is_none() {
                match state.bridge.has_workspaces().await {
                    Ok(true) => {}
                    Ok(false) => return None,
                    Err(_) => return Some(unavailable()),
                }
            }
            person.call("work.submit", &wanted).await
        }
        Command::Select { id, project } => {
            let selects = WorkRespondParams {
                id,
                action: WorkAction::Select,
                project: Some(project),
            };
            person.call("work.respond", &selects).await
        }
        Command::Start { id } => {
            let starts = WorkRespondParams {
                id,
                action: WorkAction::Start,
                project: None,
            };
            person.call("work.respond", &starts).await
        }
        Command::Status { id } => {
            return match state.bridge.has_workspaces().await {
                Ok(true) => Some(status(person, sent, id.or(args.run)).await),
                // Nobody has an item to ask about there, so it asks how a run goes.
                Ok(false) => None,
                Err(_) => Some(unavailable()),
            };
        }
        Command::Workflows { workspace } => {
            let params = WorkspaceWorkflowsParams {
                workspace,
                facts: place.facts(),
            };
            let listed: Result<WorkspaceWorkflowsResult, _> =
                person.call("workspace.workflows", &params).await;
            return Some(match listed {
                Ok(listed) => private(&format_workflows_private(&listed)),
                Err(error) => refused(line, Some(place), &error, unavailable_text()),
            });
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
                labels: Vec::new(),
                facts: place.facts(),
            };
            let diagnosed: Result<WorkDiagnoseResult, _> =
                person.call("work.diagnose", &params).await;
            return Some(match diagnosed {
                Ok(diagnosed) => private(&format_diagnose_private(&diagnosed, &request)),
                Err(error) => refused(line, Some(place), &error, unavailable_text()),
            });
        }
        Command::Live(_) => {
            return match state.bridge.has_workspaces().await {
                Ok(true) => Some(private(&format!(
                    "{} Use /yunta status <work-id> here for what you asked for.",
                    yunta_bridge::render::views::present_error(&runs_of_teams()).inline_text()
                ))),
                Ok(false) => None,
                Err(_) => Some(unavailable()),
            }
        }
    };
    let error = match result {
        Ok(item) => return Some(receipt(&item)),
        Err(error) => error,
    };
    let what_to_mend = match error.rule.as_deref() {
        Some("work_request") => "Include a request after the workflow or operation name.",
        Some("work_inputs") => OperationInputError::UnexpectedForNonOperation.guidance(),
        Some("operation_contract") => {
            "Check the operation inputs in Yunta and pass each required --input KEY=VALUE."
        }
        _ => {
            let asked_in = looks_for_a_place.then_some(place);
            return Some(refused(line, asked_in, &error, action_error_text(&error)));
        }
    };
    Some(private(what_to_mend))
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
            source: None,
            external_ref: None,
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
    /// Reached by: `crates/bridge-slack/src/mentions.rs`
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
        item.run_id = Some(yunta_bridge::domain::id::RunId::example());
        assert!(receipt_text(&item).contains("Inbox"));
        item.status = WorkStatus::Finished;
        assert!(receipt_text(&item).contains("verify its receipt"));
    }

    #[test]
    fn receipt_text_shows_initiative_continuity_and_never_echoes_secrets() {
        for (status, expected_summary) in [
            (WorkStatus::Running, "Running. Initiative checkout-review."),
            (WorkStatus::Finished, "Done. Initiative checkout-review."),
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
