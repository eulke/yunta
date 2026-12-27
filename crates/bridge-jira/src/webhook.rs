//! What Jira sends, and what becomes of each event.
//!
//! Jira signs an event with a secret, or an app of Atlassian Connect sends a token with the hash of
//! the request in it. The token names a person, so an event cannot say that it is by another. A
//! signature says nothing of who or when, so there the time of the event counts.
//!
//! Jira sends an event again for as long as 90 minutes when it has no answer. So the answer says what
//! was done with the event or why nothing was, and no event waits for a run to go on.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::header::AUTHORIZATION;
use axum::http::uri::PathAndQuery;
use axum::http::{HeaderMap, Method, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use yunta_bridge::domain::ingestion::{
    AskedWork, ContentTrust, WorkItemEnvelope, WorkItemPayload, WorkItemTriggerActor,
};
use yunta_bridge::protocol::error::{ErrorCode, ProtocolError};
use yunta_bridge::refusal::Commander;
use yunta_bridge::webhook::status_of;
use yunta_bridge::written_command::{asks_for_a_run, written_command};

use crate::auth::{verify_jira_jwt, verify_jira_signature};
use crate::command::CommentCommand;
use crate::event::{
    classify_jira_trust, is_triggered, issue_before, issue_now, parse_jira_webhook_payload,
    trust_of_actor, JiraWebhookEvent, NOBODY,
};
use crate::issue::Issue;
use crate::{Jira, JiraBridgeConfig};

/// What marks a comment or a description as written by this bridge, where a property of the comment
/// does not come with the event.
const JIRA_BRIDGE_MARKER: &str = "<!-- yunta:bridge-jira -->";

/// The path a token was made for when the request names none.
const DEFAULT_JIRA_WEBHOOK_URI: &str = "/webhook";

/// How far ahead of the clock here a signed webhook may be stamped (`300` seconds), for a clock that
/// runs late.
const JIRA_MAX_AHEAD_SECS: i64 = 300;

/// How old a signed webhook may be (`6_000` seconds, 100 minutes). Jira stamps it once, can take 15
/// minutes to send it, and sends one that failed up to five times more, each up to 15 minutes after
/// the one before. The other 10 are for slow answers and clocks that differ. What was handled is
/// refused by its id, whatever its age.
const JIRA_MAX_AGE_SECS: i64 = 6_000;

/// Milliseconds per second used to normalize Jira webhook timestamps (`1000`).
const MILLIS_PER_SECOND: i64 = 1_000;

/// Threshold distinguishing Unix epoch millisecond timestamps from second timestamps (`10_000_000_000`).
const EPOCH_MILLIS_THRESHOLD: i64 = 10_000_000_000;

pub(crate) fn routes(jira: Arc<Jira>) -> Router {
    Router::new()
        .route("/webhook", post(receive))
        .route("/jira/webhook", post(receive))
        .with_state(jira)
}

#[derive(Debug, Default, Deserialize)]
struct JiraJwtQuery {
    jwt: Option<String>,
}

async fn receive(
    State(jira): State<Arc<Jira>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    query: Result<Query<JiraJwtQuery>, QueryRejection>,
    body: Bytes,
) -> Response {
    let header = |name: &str| headers.get(name).and_then(|said| said.to_str().ok());
    let signature = header("x-hub-signature").or_else(|| header("x-hub-signature-256"));
    let query_jwt = query.ok().and_then(|Query(query)| query.jwt);
    let jwt = header(AUTHORIZATION.as_str()).or(query_jwt.as_deref());
    let path = uri.path_and_query();
    let path = path.map_or(DEFAULT_JIRA_WEBHOOK_URI, PathAndQuery::as_str);
    let auth =
        authenticate_jira_request(&jira.config, method.as_str(), path, &body, signature, jwt);
    let done = match auth {
        Ok(auth) => jira.handle(auth, &headers, &body).await,
        Err(why) => Err(why),
    };
    match done {
        Ok(done) => Json(done).into_response(),
        Err(why) => (status_of(why.code), Json(json!({ "error": why }))).into_response(),
    }
}

enum JiraAuth {
    Hmac,
    Jwt { sub: Option<String> },
}

fn authenticate_jira_request(
    config: &JiraBridgeConfig,
    method: &str,
    request_uri: &str,
    raw_body: &[u8],
    hmac_signature_header: Option<&str>,
    jwt_token: Option<&str>,
) -> Result<JiraAuth, ProtocolError> {
    if config.webhook_secret.trim().is_empty() {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("missing_jira_secret"),
            "Jira bridge webhook secret must be configured",
        ));
    }
    let sig_ok = hmac_signature_header
        .is_some_and(|sig| verify_jira_signature(&config.webhook_secret, raw_body, sig));
    if sig_ok {
        return Ok(JiraAuth::Hmac);
    }
    if let Some(jwt) = jwt_token {
        let claims = verify_jira_jwt(
            &config.webhook_secret,
            jwt,
            method,
            request_uri,
            config.expected_jwt_iss.as_deref(),
            config.expected_jwt_aud.as_deref(),
        )?;
        let sub = claims
            .sub
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        return Ok(JiraAuth::Jwt { sub });
    }
    Err(ProtocolError::new(
        ErrorCode::Unauthenticated,
        Some("invalid_jira_webhook_auth"),
        "Jira webhook failed HMAC-SHA256 / Atlassian Connect JWT authentication",
    ))
}

fn bind_verified_jwt_actor(
    ev: &mut JiraWebhookEvent,
    auth: &JiraAuth,
) -> Result<(), ProtocolError> {
    let JiraAuth::Jwt { sub } = auth else {
        return Ok(());
    };
    let Some(sub) = sub.as_deref() else {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("missing_jira_jwt_sub"),
            "Jira Connect JWT must carry a non-empty `sub` claim to attribute webhook actors",
        ));
    };
    let payload_actor = ev.actor_account_id.trim();
    if payload_actor == NOBODY {
        ev.actor_account_id = sub.to_string();
        return Ok(());
    }
    if payload_actor != sub {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("jira_actor_mismatch"),
            format!(
                "Jira Connect JWT subject `{sub}` does not match webhook actor `{payload_actor}`"
            ),
        ));
    }
    Ok(())
}

fn validate_jira_timestamp_value(raw_ts: i64, now_ms: i64) -> Result<(), ProtocolError> {
    let ts_secs = if raw_ts.unsigned_abs() >= EPOCH_MILLIS_THRESHOLD.unsigned_abs() {
        raw_ts / MILLIS_PER_SECOND
    } else {
        raw_ts
    };
    let age_secs = (now_ms / MILLIS_PER_SECOND).saturating_sub(ts_secs);
    if !(-JIRA_MAX_AHEAD_SECS..=JIRA_MAX_AGE_SECS).contains(&age_secs) {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("stale_jira_timestamp"),
            "Jira webhook stamped over 100 minutes ago or over 5 minutes ahead",
        ));
    }
    Ok(())
}

fn validate_jira_hmac_timestamp(
    ev: &JiraWebhookEvent,
    headers: &HeaderMap,
    now_ms: i64,
) -> Result<(), ProtocolError> {
    // Always validate the HMAC-signed JSON body timestamp when present so an unsigned
    // HTTP header can never shadow a stale signed body timestamp.
    if let Some(body_ts) = ev.event_timestamp_ms {
        validate_jira_timestamp_value(body_ts, now_ms)?;
    }
    if let Some(raw_header) = headers
        .get("x-jira-webhook-timestamp")
        .or_else(|| headers.get("x-atlassian-webhook-timestamp"))
    {
        let header_ts = raw_header
            .to_str()
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .ok_or_else(|| {
                ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("invalid_jira_timestamp"),
                    "malformed Jira webhook timestamp header",
                )
            })?;
        validate_jira_timestamp_value(header_ts, now_ms)?;
    }
    Ok(())
}

fn ignored(why: &str) -> Value {
    json!({ "ok": true, "ignored": why })
}

impl Jira {
    /// Does what an event that is by Jira asks for, once. Gives what Jira is answered.
    async fn handle(
        self: &Arc<Self>,
        auth: JiraAuth,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<Value, ProtocolError> {
        let mut event = parse_jira_webhook_payload(body)?;
        bind_verified_jwt_actor(&mut event, &auth)?;
        if matches!(auth, JiraAuth::Hmac) {
            validate_jira_hmac_timestamp(&event, headers, (self.now_ms)())?;
        }
        let delivery = &event.webhook_event_id;
        let name = format!("event/{delivery}");
        let once = self.deliveries.handle(&name, self.dispatch(&event)).await?;
        once.ok_or_else(|| {
            let why =
                format!("Jira webhook delivery `{delivery}` was already processed or is in flight");
            ProtocolError::new(ErrorCode::Conflict, Some("duplicate_webhook_delivery"), why)
        })
    }

    async fn dispatch(self: &Arc<Self>, event: &JiraWebhookEvent) -> Result<Value, ProtocolError> {
        let config = &self.config;
        let comment = event.comment_body.as_deref();
        let is_marked = |text: &str| text.contains(JIRA_BRIDGE_MARKER);
        if event.actor_account_id == config.bot_account_id
            || event.has_bridge_property
            || comment.is_some_and(is_marked)
            || is_marked(&event.description_markdown)
        {
            return Ok(ignored("loop"));
        }

        let issue = Issue::new(&config.site_id, &event.issue_key);
        if let Some(written) = comment.and_then(written_command) {
            // Every site has comments of its own numbers, and one name in Yunta for this bridge.
            let delivery = format!("{}:{}", config.site_id, event.webhook_event_id);
            let is_own = trust_of_actor(config, event) == ContentTrust::Internal;
            let by = Commander {
                person: self.bridge.person(&event.actor_account_id, delivery),
                vouched: asks_for_a_run(written) && is_own,
            };
            let command = CommentCommand {
                issue: &issue,
                event,
                written,
                by,
            };
            return self.obey(&command).await;
        }
        // Any other comment is talk, also on an issue whose label starts work.
        if comment.is_some() {
            return Ok(ignored("no_trigger"));
        }

        let is_in = match is_triggered(config, &event.labels, event.status_name.as_deref()) {
            Some(triggered) => triggered,
            None => self.bridge.has_workspaces().await?,
        };
        if !is_in {
            return Ok(ignored("no_trigger"));
        }
        let before = issue_before(config, &issue, event);
        let envelope = self.work_item(&issue, event, None, before);
        let _waits = self.requests.begin(issue.key());
        let ingested = self.bridge.submit_event(envelope).await?;
        Ok(json!({ "ok": true, "ingested": ingested }))
    }

    /// `issue` as `event` shows it, as work, with what a person `asked` for in a comment when one
    /// did, or with what the issue was `before` when the event only changed it.
    pub(crate) fn work_item(
        &self,
        issue: &Issue,
        event: &JiraWebhookEvent,
        asked: Option<AskedWork>,
        before: Option<WorkItemPayload>,
    ) -> WorkItemEnvelope {
        let config = &self.config;
        let (delivery, item) = (
            Some(event.webhook_event_id.as_str()),
            issue_now(issue, event),
        );
        WorkItemEnvelope {
            // People know it by its key, and so does the pattern of a rule.
            external_id: issue.key().into(),
            trigger_actor: WorkItemTriggerActor {
                external_account_id: event.actor_account_id.clone(),
                trusted: trust_of_actor(config, event) == ContentTrust::Internal,
            },
            content_trust: classify_jira_trust(config, event),
            asked,
            before,
            ..self.bridge.work_item(issue, delivery, &config.place, item)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::event::tests::read;

    #[test]
    fn unsigned_timestamp_header_cannot_bypass_stale_signed_body_timestamp() {
        let now_ms = 1_700_001_000_000i64;
        let two_hours_ago = now_ms - 7_200_000;
        let mut event = read(&json!({
            "webhook_event_id": "evt-stale-1", "issue_key": "PAY-7", "summary": "Replay",
            "actor_account_id": "acct-1", "actor_account_type": "atlassian",
            "event_timestamp_ms": two_hours_ago,
        }));
        let mut headers = HeaderMap::new();
        let now = now_ms.to_string().parse().unwrap();
        headers.insert("x-jira-webhook-timestamp", now);
        let refused = validate_jira_hmac_timestamp(&event, &headers, now_ms).unwrap_err();
        assert_eq!(refused.code, ErrorCode::Unauthenticated);
        assert_eq!(refused.rule.as_deref(), Some("stale_jira_timestamp"));

        event.event_timestamp_ms = Some(now_ms);
        assert!(validate_jira_hmac_timestamp(&event, &headers, now_ms).is_ok());
    }
}
