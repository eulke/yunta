//! Private Slack `@yunta` mentions for managed listeners and workspace servers.
//!
//! A mention asks for work in the thread it is written in, for the person who wrote it. Replies are
//! delivered strictly via `chat.postEphemeral` to that person and never post public channel
//! messages, decision cards, or unauthorized project names.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use yunta_bridge::command_words::quoted;
use yunta_bridge::domain::routing::{
    WorkDiagnoseParams, WorkDiagnoseResult, WorkspaceWorkflowsParams, WorkspaceWorkflowsResult,
};
use yunta_bridge::domain::workspaces::{WorkItem, WorkSubmitParams};
use yunta_bridge::protocol::bridges::rule;
use yunta_bridge::protocol::error::ProtocolError;
use yunta_bridge::Person;

use super::place::Place;
use super::workspaces::{
    action_error_text, clamp_private_text, item_of, receipt_text, refusal_text, unavailable_text,
    work_from,
};
use super::{check_allowed_slack_user, tell_in_thread, SlackServerState, Told};

/// Formats the caller's authorized workspace workflow catalog as plain private text.
pub(super) fn format_workflows_private(result: &WorkspaceWorkflowsResult) -> String {
    if result.items.is_empty() {
        return format!(
            "Workspace {} has no installed workflows available for your access.",
            result.workspace
        );
    }
    let mut lines = vec![format!(
        "Available workflows of workspace {}:",
        result.workspace
    )];
    for item in &result.items {
        let mode = if item.can_run { "run" } else { "read-only" };
        if item.description.trim().is_empty() {
            lines.push(format!("- {} / {} ({mode})", item.project, item.workflow));
        } else {
            lines.push(format!(
                "- {} / {} ({mode}): {}",
                item.project,
                item.workflow,
                item.description.trim()
            ));
        }
    }
    clamp_private_text(&lines.join("\n"))
}

/// Formats read-only `work.diagnose` suggestions as plain private text with explicit
/// human confirmation commands.
pub(super) fn format_diagnose_private(result: &WorkDiagnoseResult, request: &str) -> String {
    if result.suggestions.is_empty() {
        return clamp_private_text(&format!(
            "Workspace {}: no authorized project and workflow matched. Use /yunta workflows to inspect available options.",
            result.workspace
        ));
    }
    let mut lines = vec![format!(
        "Workspace {} read-only suggestions (nothing started):",
        result.workspace
    )];
    for (idx, s) in result.suggestions.iter().enumerate() {
        lines.push(format!(
            "{}. {} / {}: {}",
            idx + 1,
            s.project,
            s.workflow,
            s.reason
        ));
    }
    if let Some(top) = result.suggestions.first() {
        lines.push(format!(
            "To submit for confirmation: /yunta run {} --project {} {}",
            top.workflow,
            top.project,
            request.trim()
        ));
    }
    clamp_private_text(&lines.join("\n"))
}

/// Strips `<@USER_ID>` Slack mention tokens from an `app_mention` message body.
pub(super) fn strip_slack_mentions(text: &str, bot_user_id: &str) -> String {
    let mut kept = Vec::new();
    for token in text.split_whitespace() {
        let is_mention = token.starts_with("<@") && token.ends_with('>');
        if is_mention {
            let inner = token
                .trim_start_matches("<@")
                .trim_end_matches('>')
                .split('|')
                .next()
                .unwrap_or("");
            if kept.is_empty() || inner == bot_user_id {
                continue;
            }
        }
        kept.push(token);
    }
    kept.join(" ")
}

/// Handles a signed Slack `app_mention` event on a server with workspaces: `text`, which `user` wrote
/// in the thread of `place` and Slack calls `event`. Replies privately with `chat.postEphemeral` and
/// never calls `chat.postMessage`.
pub(super) async fn handle_workspace_mention(
    state: &SlackServerState,
    place: &Place,
    user: &str,
    event: &str,
    text: &str,
) -> Response {
    let told: Told = if check_allowed_slack_user(&state.config, user).is_err() {
        vec![unavailable_text().to_owned()].into()
    } else {
        let person = place.person(&state.bridge, user, event);
        let request = strip_slack_mentions(text, &state.config.bot_user);
        if let Some(answer) = query(&person, place, &request, state.picker.is_some()).await {
            vec![answer].into()
        } else if let Some(picker) = &state.picker {
            let delivery = format!("mention:{event}");
            picker.offer(state, place, user, &delivery, &request).await
        } else {
            let key = format!("mention/{}/{user}/{event}", place.channel_fact());
            let served = &state.config.place;
            let wanted = WorkSubmitParams {
                project: served.project.clone(),
                workflow: served.workflow.clone().unwrap_or_default(),
                request,
                ..work_from(&state.bridge, place, event, &key)
            };
            vec![evaluate_mention_request(&person, place, wanted).await].into()
        }
    };
    if state.picker.is_some() {
        tell_in_thread(state, place.clone(), user.into(), told);
        return Json(json!({"ok": true})).into_response();
    }

    let delivered = if let Some(ref api) = state.api {
        match api
            .post_ephemeral(
                place.channel(),
                user,
                place.thread(),
                &told.text,
                &told.blocks,
            )
            .await
        {
            Ok(_) => true,
            Err(err) => {
                tracing::warn!(error = %err, "failed to deliver private ephemeral Slack reply");
                false
            }
        }
    } else {
        false
    };

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "private_workspace": true,
            "delivered": delivered
        })),
    )
        .into_response()
}

/// Questions stay read-only. An empty managed request opens a form for the missing text.
async fn query(person: &Person, place: &Place, text: &str, managed: bool) -> Option<String> {
    if (!managed && text.is_empty()) || text.eq_ignore_ascii_case("status") {
        return Some(resolve_thread_status(person, place, None).await);
    }
    if let Some(target) = strip_prefix_ignore_ascii_case(text, "status ") {
        return Some(resolve_thread_status(person, place, Some(target.trim().to_owned())).await);
    }
    if text.eq_ignore_ascii_case("workflows") || text.eq_ignore_ascii_case("catalog") {
        let params = WorkspaceWorkflowsParams {
            workspace: None,
            facts: place.facts(),
        };
        let listed: Result<WorkspaceWorkflowsResult, _> =
            person.call("workspace.workflows", &params).await;
        return Some(match listed {
            Ok(listed) => format_workflows_private(&listed),
            Err(error) => refused("/yunta workflows", place, &error),
        });
    }
    if managed && text.eq_ignore_ascii_case("diagnose") {
        return Some(
            "Include a request after diagnose, such as @yunta diagnose checkout retries fail."
                .into(),
        );
    }
    let request = strip_prefix_ignore_ascii_case(text, "diagnose ")?;
    Some(diagnose_private(person, place, request.trim()).await)
}

/// What `person` reads of what they wrote, which `wanted` has as a request for work.
async fn evaluate_mention_request(
    person: &Person,
    place: &Place,
    wanted: WorkSubmitParams,
) -> String {
    let trimmed = wanted.request.trim();
    // Natural request: first reuse `work.submit` so workspace automation rules resolve
    // centrally under live grants while still requiring human confirmation to start.
    match person.call::<_, WorkItem>("work.submit", &wanted).await {
        Ok(item) => receipt_text(&item),
        // Fall back to read-only diagnosis so authorized users get safe suggestions
        // when no automation rule matched, while unauthorized users still fail closed.
        Err(error)
            if matches!(
                error.rule.as_deref(),
                Some("ambiguous_routing_rule" | "workspace_access" | rule::WORKFLOW_REQUIRED)
            ) =>
        {
            diagnose_private(person, place, trimmed).await
        }
        Err(error) => {
            // The first word after `run` is a workflow, and they wrote none.
            let command = format!("/yunta run --prompt {}", quoted(trimmed));
            refusal_text(&command, Some(place), &error)
                .unwrap_or_else(|| action_error_text(&error).to_string())
        }
    }
}

/// What they read when Yunta did not answer a question of theirs, which `command` asks too.
fn refused(command: &str, place: &Place, error: &ProtocolError) -> String {
    refusal_text(command, Some(place), error).unwrap_or_else(|| unavailable_text().to_string())
}

async fn resolve_thread_status(person: &Person, place: &Place, target: Option<String>) -> String {
    let implicit = target.is_none();
    match item_of(person, place, target).await {
        Ok(Some(item)) => receipt_text(&item),
        Ok(None) if implicit => {
            "Use /yunta status <work-id>, /yunta workflows, or mention @yunta with a request."
                .to_string()
        }
        Ok(None) => unavailable_text().to_string(),
        Err(error) => {
            refusal_text("", None, &error).unwrap_or_else(|| unavailable_text().to_string())
        }
    }
}

async fn diagnose_private(person: &Person, place: &Place, request: &str) -> String {
    let params = WorkDiagnoseParams {
        request: request.to_string(),
        facts: place.facts(),
        ..WorkDiagnoseParams::default()
    };
    let diagnosed: Result<WorkDiagnoseResult, _> = person.call("work.diagnose", &params).await;
    match diagnosed {
        Ok(diagnosed) => format_diagnose_private(&diagnosed, request),
        Err(error) => {
            let command = format!("/yunta diagnose {}", quoted(request));
            refused(&command, place, &error)
        }
    }
}

fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| text.get(prefix.len()..))
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_leading_and_bot_slack_mentions() {
        assert_eq!(
            strip_slack_mentions("<@U_BOT> fix checkout retry backoff", "U_BOT"),
            "fix checkout retry backoff"
        );
        assert_eq!(
            strip_slack_mentions("<@U_BOT|yunta>   status", "U_BOT"),
            "status"
        );
        assert_eq!(
            strip_slack_mentions("<@U_BOT> ask <@U_BOT> diagnose timeout", "U_BOT"),
            "ask diagnose timeout"
        );
    }
}
