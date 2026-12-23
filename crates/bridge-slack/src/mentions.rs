//! Natural Slack `@yunta` mentions in managed workspaces.
//!
//! Mentions carry the signed Slack team, channel, user, delivery identifier, and
//! persistent thread timestamp to the server. Replies are delivered strictly
//! via `chat.postEphemeral` to the requesting user and never post public channel
//! messages, decision cards, or unauthorized project names.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use yunta_domain::routing::{
    WorkDiagnoseParams, WorkDiagnoseResult, WorkspaceWorkflowsParams, WorkspaceWorkflowsResult,
};
use yunta_domain::workspaces::{SlackOrigin, WorkItem, WorkListParams, WorkSubmitParams};
use yunta_protocol::views::Page;

use super::workspaces::{action_error_text, clamp_private_text, receipt_text, unavailable_text};
use super::{check_allowed_slack_user, SlackInnerEvent, SlackServerState};

/// Formats the caller's authorized workspace workflow catalog as plain private text.
pub(super) fn format_workflows_private(result: &WorkspaceWorkflowsResult) -> String {
    if result.items.is_empty() {
        return format!(
            "Workspace {} has no installed workflows available for your access.",
            result.workspace
        );
    }
    let mut lines = vec![format!(
        "Workspace {} available workflows:",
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

/// Handles a signed Slack `app_mention` event when workspace governance is enabled.
/// Replies privately with `chat.postEphemeral` and never calls `chat.postMessage`.
pub(super) async fn handle_workspace_mention(
    state: &SlackServerState,
    team_id: Option<&str>,
    event_id: Option<&str>,
    user: &str,
    channel: &str,
    ev: &SlackInnerEvent,
) -> Response {
    let thread_ts = ev
        .thread_ts
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| ev.ts.as_deref().map(str::trim).filter(|s| !s.is_empty()))
        .map(str::to_owned);

    let reply_text = if check_allowed_slack_user(&state.config, user).is_err() {
        unavailable_text().to_string()
    } else {
        let resolved_team = team_id
            .or(ev.team.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let resolved_trigger = event_id
            .or(ev.ts.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (resolved_team, resolved_trigger) {
            (Some(team), Some(trigger)) => {
                let origin = SlackOrigin {
                    team_id: team.to_string(),
                    channel_id: channel.to_string(),
                    user_id: user.to_string(),
                    trigger_id: trigger.to_string(),
                    thread_ts: thread_ts.clone(),
                };
                let cleaned = strip_slack_mentions(&ev.text, &state.config.bot_user_id);
                evaluate_mention_request(state, origin, &cleaned).await
            }
            _ => unavailable_text().to_string(),
        }
    };

    let delivered = if let Some(ref api) = state.api {
        match api
            .post_ephemeral(channel, user, thread_ts.as_deref(), &reply_text)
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

async fn evaluate_mention_request(
    state: &SlackServerState,
    origin: SlackOrigin,
    text: &str,
) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("status") {
        return resolve_thread_status(state, origin, None).await;
    }
    if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "status ") {
        let target = rest.trim();
        if !target.is_empty() {
            return resolve_thread_status(state, origin, Some(target.to_string())).await;
        }
    }
    if trimmed.eq_ignore_ascii_case("workflows") || trimmed.eq_ignore_ascii_case("catalog") {
        let params = WorkspaceWorkflowsParams {
            workspace: None,
            slack: Some(origin),
        };
        return match state
            .client
            .call::<_, WorkspaceWorkflowsResult>("workspace.workflows", &params)
            .await
        {
            Ok(res) => format_workflows_private(&res),
            Err(_) => unavailable_text().to_string(),
        };
    }
    if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "diagnose ") {
        let request = rest.trim();
        if request.is_empty() {
            return "Include a request after diagnose, for example: @yunta diagnose checkout retries fail."
                .to_string();
        }
        return diagnose_private(state, origin, request).await;
    }

    // Natural request: first reuse `work.submit` so workspace automation rules resolve
    // centrally under live grants while still requiring human confirmation to start.
    let submit_params = WorkSubmitParams {
        workspace: None,
        project: None,
        workflow: String::new(),
        request: trimmed.to_string(),
        idempotency_key: format!(
            "slack-mention:{}:{}:{}:{}",
            origin.team_id, origin.channel_id, origin.user_id, origin.trigger_id
        ),
        operation: None,
        inputs: Default::default(),
        slack: Some(origin.clone()),
    };
    match state
        .client
        .call::<_, WorkItem>("work.submit", &submit_params)
        .await
    {
        Ok(item) => receipt_text(&item),
        Err(err) if err.rule.as_deref() == Some("ambiguous_routing_rule") => {
            diagnose_private(state, origin, trimmed).await
        }
        Err(err) if err.rule.as_deref() == Some("workspace_access") => {
            // Fall back to read-only diagnosis so authorized users get safe suggestions
            // when no automation rule matched, while unauthorized users still fail closed.
            diagnose_private(state, origin, trimmed).await
        }
        Err(err) => action_error_text(&err).to_string(),
    }
}

async fn resolve_thread_status(
    state: &SlackServerState,
    origin: SlackOrigin,
    target: Option<String>,
) -> String {
    let hint = "Use /yunta status <work-id>, /yunta workflows, or mention @yunta with a request.";
    let implicit = target.is_none();
    if implicit && origin.thread_ts.is_none() {
        return hint.to_string();
    }
    let params = WorkListParams {
        workspace: None,
        slack: Some(origin),
        target,
    };
    let Ok(page) = state
        .client
        .call::<_, Page<WorkItem>>("work.list", &params)
        .await
    else {
        return unavailable_text().to_string();
    };
    match page.items.as_slice() {
        [item] => receipt_text(item),
        _ if implicit => hint.to_string(),
        _ => unavailable_text().to_string(),
    }
}

async fn diagnose_private(state: &SlackServerState, origin: SlackOrigin, request: &str) -> String {
    let params = WorkDiagnoseParams {
        workspace: None,
        request: request.to_string(),
        workflow: None,
        project: None,
        slack: Some(origin),
    };
    match state
        .client
        .call::<_, WorkDiagnoseResult>("work.diagnose", &params)
        .await
    {
        Ok(res) => format_diagnose_private(&res, request),
        Err(_) => unavailable_text().to_string(),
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
