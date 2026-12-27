//! What `/yunta run` starts from Slack on a server without workspaces.
//!
//! One command can start a run in each of several projects. Each run gets a message of its own that
//! names it, and the thread of that message is where people talk to that run and to no other. A
//! server with workspaces chooses the project with the person instead, in `workspaces`.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use yunta_client::not_started::{Commander, NotStarted};
use yunta_domain::ingestion::{
    AskedWork, ContentTrust, WorkItemCallback, WorkItemEnvelope, WorkItemPayload, WorkItemPriority,
    WorkItemSource, WorkItemTarget, WorkItemTriggerActor,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    DelegatedActor, IngestedRun, IngestionSubmitParams, IngestionSubmitResult,
};

use super::{
    map_err_response, markdown_section_block, workspaces, SlackServerState, SlackSlashForm,
    MILLIS_PER_SECOND,
};

/// Submits what the person `asked` for and introduces each run that starts in the channel.
pub(super) async fn start_work(
    state: &SlackServerState,
    form: &SlackSlashForm,
    asked: AskedWork,
) -> Response {
    let config = &state.config;
    let channel = Some(form.channel_id.trim())
        .filter(|channel| !channel.is_empty())
        .unwrap_or(&config.default_channel);
    let thread = (form.thread_ts.as_deref())
        .map(str::trim)
        .filter(|thread| !thread.is_empty());
    // A command in a chat has no ticket to take a title from.
    let title = asked.words.clone().unwrap_or_else(|| {
        let workflow = asked.workflow.as_ref().unwrap_or(&config.default_workflow);
        format!("Slack run ({workflow})")
    });
    let envelope = envelope_of(state, form, channel, thread, &title, asked.clone());
    let work = envelope.fingerprint.clone();
    let commander = Commander {
        actor: DelegatedActor {
            provider: "slack".into(),
            external_account_id: form.user_id.clone(),
            webhook_event_id: envelope.idempotency_key.clone(),
        },
        trusted: envelope.trigger_actor.trusted,
        in_private: false,
    };
    let submitted: Result<IngestionSubmitResult, ProtocolError> = state
        .client
        .call(
            "ingestion.submit",
            &IngestionSubmitParams {
                envelope,
                cooldown_ms: None,
            },
        )
        .await;
    let told = match NotStarted::of(Some(&asked), &submitted) {
        Some(not_started) => {
            let told = not_started.answer_to(&commander, &state.client, &work);
            // A daemon that cannot take work can be one that says nothing of its runs either.
            let refusals = || commander.trusted.then(|| not_started.refusals());
            told.await.unwrap_or_else(|_| refusals())
        }
        None => None,
    };
    let runs = match (submitted, &told) {
        (Ok(submitted), _) => submitted.runs,
        (Err(_), Some(told)) => return privately(told, &[]),
        (Err(error), None) if error.code == ErrorCode::Forbidden => {
            return workspaces::unavailable()
        }
        (Err(error), None) => return map_err_response(error),
    };
    let started: Vec<_> = runs.iter().filter(|run| run.started).collect();
    // The thread of the command can hold one run. Several get a message each in the channel.
    let thread = thread.filter(|_| started.len() == 1);
    for run in &started {
        introduce(state, channel, thread, run, &title).await;
    }
    let ids = |runs: &[&IngestedRun]| -> Vec<_> {
        runs.iter().map(|run| run.run_id.to_string()).collect()
    };
    let all: Vec<_> = runs.iter().collect();
    let text = match told {
        Some(told) if started.is_empty() => told,
        Some(told) => format!("Run submitted ({}).\n\n{told}", ids(&started).join(", ")),
        None => format!("Run submitted ({}).", ids(&all).join(", ")),
    };
    privately(&text, &ids(&all))
}

/// The answer that only the person who sent the command sees, with the `runs` that have its work.
fn privately(text: &str, runs: &[String]) -> Response {
    let answer = json!({"response_type": "ephemeral", "text": text, "run_ids": runs});
    (StatusCode::OK, Json(answer)).into_response()
}

fn envelope_of(
    state: &SlackServerState,
    form: &SlackSlashForm,
    channel: &str,
    thread: Option<&str>,
    title: &str,
    asked: AskedWork,
) -> WorkItemEnvelope {
    let config = &state.config;
    let command = if form.trigger_id.trim().is_empty() {
        let now_secs = (state.now_ms)() / MILLIS_PER_SECOND;
        format!("{}-{now_secs}", form.channel_id)
    } else {
        form.trigger_id.clone()
    };
    let external_id = format!("slack:{channel}:{command}");
    let known = config.allowed_users.contains(&form.user_id);
    WorkItemEnvelope {
        source: WorkItemSource::Slack,
        fingerprint: format!("slack:{channel}:{}", thread.unwrap_or(&command)),
        idempotency_key: format!("slack:{external_id}"),
        external_id,
        target: WorkItemTarget {
            workspace: None,
            work_item: None,
            project_id: config.default_project_id.clone(),
            workflow: config.default_workflow.clone(),
            priority: WorkItemPriority::default(),
        },
        trigger_actor: WorkItemTriggerActor {
            external_account_id: form.user_id.clone(),
            trusted: known,
        },
        content_trust: if known {
            ContentTrust::Internal
        } else {
            ContentTrust::ExternalUntrusted
        },
        payload: WorkItemPayload {
            title: title.to_owned(),
            issue_type: Some("SlackCommand".into()),
            ..WorkItemPayload::default()
        },
        asked: Some(asked),
        before: None,
        callback: Some(WorkItemCallback {
            bridge: config.reader_name.clone(),
            thread_ref: channel.to_owned(),
        }),
    }
}

/// Introduces `run` in `thread`, or in the channel, where its message begins the run's own thread.
/// Slack can send one command twice, and the daemon gives both the same answer: a run is introduced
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
            let mut correlations = state.correlations.lock().await;
            correlations.set_introduced(run_id, false);
        }
    }
    if thread.is_none() {
        state
            .attach_posted_thread_root(channel.into(), posted, run.run_id.clone())
            .await;
    }
}
