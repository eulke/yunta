//! What `/yunta run` starts from Slack on a server without workspaces.
//!
//! One command can start a run in each of several projects. The answer to it says which, and each
//! run gets its message and its thread from what happens in it, in `update`. A server with
//! workspaces chooses the project with the person instead, in `workspaces`.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use yunta_bridge::domain::ingestion::{
    AskedWork, ContentTrust, WorkItemEnvelope, WorkItemPayload, WorkItemTriggerActor,
};
use yunta_bridge::protocol::error::ProtocolError;
use yunta_bridge::protocol::methods::IngestedRun;
use yunta_bridge::refusal::Commander;
use yunta_bridge::render::plan::lines_after_command;

use super::{blocks::escape_slack_text, SlackCommand, SlackServerState};

/// Submits what `commander` `asked` for with `sent`, and answers which runs have it. The error is why
/// there is none.
pub(super) async fn start_work(
    state: &SlackServerState,
    sent: &SlackCommand,
    commander: &Commander,
    asked: AskedWork,
) -> Result<Response, ProtocolError> {
    // A command in a chat has no item to take a title from.
    let title = asked.words.clone().unwrap_or_else(|| {
        let workflow = asked.workflow.as_ref();
        match workflow.or(state.config.place.workflow.as_ref()) {
            Some(workflow) => format!("Slack run ({workflow})"),
            None => "Slack run".into(),
        }
    });
    let words = asked.words.clone();
    let envelope = envelope_of(state, sent, commander, &title, asked);
    let work = envelope.fingerprint.clone();
    let answer = state.bridge.submit(envelope).await?;

    let started: Vec<_> = answer.runs.iter().filter(|run| run.started).collect();
    let refused =
        |command: &str, why: &ProtocolError| lines_after_command(command, Err(why)).join("\n");
    let rest = commander.rest_of(&work, words.as_deref(), &answer, refused);
    let rest = rest.await.unwrap_or_else(|error| {
        tracing::warn!(error = %error, "failed to read what a command leaves without a new run");
        Some("Some of this work has no new run, and Yunta cannot say more now.".into())
    });
    let ids = |runs: &[&IngestedRun]| -> Vec<_> {
        runs.iter().map(|run| run.run_id.to_string()).collect()
    };
    let all: Vec<_> = answer.runs.iter().collect();
    let text = match rest.as_deref().map(escape_slack_text) {
        Some(rest) if started.is_empty() => rest,
        Some(rest) => format!("Run submitted ({}).\n\n{rest}", ids(&started).join(", ")),
        None => format!("Run submitted ({}).", ids(&all).join(", ")),
    };
    Ok(privately(&text, &ids(&all)))
}

/// The answer that only the person who sent the command sees, with the `runs` that have its work.
fn privately(text: &str, runs: &[String]) -> Response {
    let answer = json!({"response_type": "ephemeral", "text": text, "run_ids": runs});
    (StatusCode::OK, Json(answer)).into_response()
}

fn envelope_of(
    state: &SlackServerState,
    sent: &SlackCommand,
    commander: &Commander,
    title: &str,
    asked: AskedWork,
) -> WorkItemEnvelope {
    // The work of a command is its own, and not what a thread that it was typed in is about.
    let work = sent.place.whole_channel().named(&sent.name);
    let payload = WorkItemPayload {
        title: title.to_owned(),
        facts: sent.place.facts(),
        ..WorkItemPayload::default()
    };
    WorkItemEnvelope {
        trigger_actor: WorkItemTriggerActor {
            external_account_id: commander.person.account().to_owned(),
            trusted: commander.vouched,
        },
        content_trust: if commander.vouched {
            ContentTrust::Internal
        } else {
            ContentTrust::ExternalUntrusted
        },
        asked: Some(asked),
        ..state
            .bridge
            .work_item(work, Some(&sent.name), &state.config.place, payload)
    }
}
