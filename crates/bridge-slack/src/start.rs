//! What `/yunta run` starts from Slack on a server without workspaces.
//!
//! One command can start a run in each of several projects. Each run gets a message of its own that
//! names it, and the thread of that message is where people talk to that run and to no other. A
//! server with workspaces chooses the project with the person instead, in `workspaces`.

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

use super::{blocks::escape_slack_text, markdown_section_block, SlackCommand, SlackServerState};

/// Submits what `commander` `asked` for with `sent` and introduces each run that starts in the
/// channel. The error is why there is none.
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
    // The thread of the command can hold one run. Several get a message each in the channel.
    let channel = sent.place.channel();
    let thread = sent.place.thread().filter(|_| started.len() == 1);
    for run in &started {
        introduce(state, channel, thread, run, &title).await;
    }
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
    let work = sent.place.named(&sent.name);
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

/// Introduces `run` in `thread`, or in the channel, where its message begins the run's own thread.
/// Slack can send one command twice, and the server gives both the same answer: a run is introduced
/// once, and again only when its message did not get through.
async fn introduce(
    state: &SlackServerState,
    channel: &str,
    thread: Option<&str>,
    run: &IngestedRun,
    title: &str,
) {
    // Before the message, so that an event of the run that comes meanwhile finds its channel.
    let record =
        state.record_submitted_run(channel.into(), thread.map(Into::into), run.run_id.clone());
    if !record.await {
        return;
    }
    let mut posted = None;
    if let Some(api) = &state.api {
        let IngestedRun {
            run_id,
            project,
            workflow,
            ..
        } = run;
        let intro = format!("Started Yunta run `{run_id}` (`{project}`, `{workflow}`): {title}");
        let blocks = vec![markdown_section_block(intro.clone())];
        posted = api
            .post_message(channel, thread, &intro, &blocks)
            .await
            .ok();
        if posted.is_none() {
            state.record_not_introduced(run_id).await;
        }
    }
    if thread.is_none() {
        state
            .attach_posted_thread_root(channel.into(), posted, run.run_id.clone())
            .await;
    }
}
