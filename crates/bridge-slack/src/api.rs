//! Real Slack Web API outbound HTTP client (`reqwest` + `slack-blocks` + jittered `backon`).

use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};
use reqwest::{Client, ClientBuilder, StatusCode};
use serde_json::{json, Map, Value};
use slack_blocks::Block;
use url::Url;
use yunta_bridge::protocol::error::{ErrorCode, ProtocolError};
use yunta_bridge::webhook::retry_after;

/// Default Slack Web API base URL.
pub const DEFAULT_SLACK_API_URL: &str = "https://slack.com/api";

/// Timeout for each Slack Web API HTTP request (`30` seconds).
const SLACK_API_TIMEOUT_SECS: u64 = 30;

/// Maximum retry attempts on transient Slack 429 / 5xx responses (`3` attempts).
const SLACK_API_MAX_RETRIES: usize = 3;

/// Minimum backoff delay between Slack Web API retries (`200` ms).
const SLACK_API_RETRY_MIN_MS: u64 = 200;

/// Maximum backoff delay between Slack Web API retries (`4` seconds).
const SLACK_API_RETRY_MAX_SECS: u64 = 4;

/// Maximum `Retry-After` wait respected on Slack 429 / 503 responses (`60` seconds).
const SLACK_API_MAX_RETRY_AFTER_SECS: u64 = 60;

/// The body of a message: its `text`, which is what a notification says when it has `blocks` too.
fn message(
    channel: &str,
    thread_ts: Option<&str>,
    text: &str,
    blocks: &[Block<'_>],
) -> Map<String, Value> {
    /// Slack accepts up to 50 blocks in one message.
    const MAX_MESSAGE_BLOCKS: usize = 50;
    /// Plain notifications stay within the readable fallback budget.
    const MAX_PLAIN_CHARS: usize = 4000;
    let mut body = Map::from_iter([("channel".into(), json!(channel))]);
    if let Some(ts) = thread_ts.filter(|ts| !ts.trim().is_empty()) {
        body.insert("thread_ts".into(), json!(ts));
    }
    if blocks.is_empty() {
        body.insert("text".into(), json!(text));
        return body;
    }
    let fallback: String = text.chars().take(MAX_PLAIN_CHARS).collect();
    body.insert("text".into(), json!(fallback));
    let mut visible: Vec<_> = blocks.iter().take(MAX_MESSAGE_BLOCKS).collect();
    if blocks.len() > MAX_MESSAGE_BLOCKS {
        visible.pop();
        visible.extend(blocks.last());
    }
    body.insert("blocks".into(), json!(visible));
    body
}

/// Real Slack Web API client (`chat.postMessage`, `views.open`).
#[derive(Clone)]
pub struct SlackApiClient {
    base_url: Url,
    bot_token: String,
    http: Client,
}

impl SlackApiClient {
    /// Creates a validated [`SlackApiClient`] targeting `api_base_url` with `bot_token`, over the
    /// client that `http` starts.
    pub fn new(
        api_base_url: &str,
        bot_token: impl Into<String>,
        http: ClientBuilder,
    ) -> Result<Self, ProtocolError> {
        let base_url = Url::parse(api_base_url.trim()).map_err(|e| {
            tracing::debug!(%e, url = api_base_url, "invalid Slack API URL");
            ProtocolError::invalid(
                "invalid_slack_api_url",
                format!("`{api_base_url}` is not a valid Slack API URL."),
            )
            .with_fix("Use an http:// or https:// Slack API URL.")
        })?;
        if !matches!(base_url.scheme(), "http" | "https") {
            return Err(ProtocolError::invalid(
                "invalid_slack_api_url",
                "Slack API URL must use http:// or https://.",
            ));
        }
        let http = http
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(SLACK_API_TIMEOUT_SECS))
            .build()
            .map_err(|e| {
                tracing::warn!(%e, "failed to build Slack HTTP client");
                ProtocolError::internal("Could not build the Slack HTTP client.")
            })?;
        Ok(Self {
            base_url,
            bot_token: bot_token.into(),
            http,
        })
    }

    /// Posts a Block Kit message with plain-text notification fallback via `chat.postMessage`
    /// and returns the resulting Slack message timestamp (`ts`).
    pub async fn post_message(
        &self,
        channel: &str,
        thread_ts: Option<&str>,
        plain_fallback: &str,
        blocks: &[Block<'_>],
    ) -> Result<String, ProtocolError> {
        let payload = json!(message(channel, thread_ts, plain_fallback, blocks));
        let body = self.post_api_json("chat.postMessage", &payload).await?;
        body.get("ts")
            .and_then(Value::as_str)
            .filter(|ts| !ts.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("slack_ack_missing"),
                    "Slack did not return a message timestamp. Check the thread before retrying.",
                )
            })
    }

    /// Posts a private ephemeral message visible only to `user` via `chat.postEphemeral`
    /// and returns Slack's `message_ts` when supplied. Without `blocks` it is its `text` alone.
    pub async fn post_ephemeral(
        &self,
        channel: &str,
        user: &str,
        thread_ts: Option<&str>,
        text: &str,
        blocks: &[Block<'_>],
    ) -> Result<String, ProtocolError> {
        let mut payload = message(channel, thread_ts, text, blocks);
        payload.insert("user".into(), json!(user));
        let payload = json!(payload);
        let body = self.post_api_json("chat.postEphemeral", &payload).await?;
        Ok(body
            .get("message_ts")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    }

    /// Opens a Block Kit confirmation modal via `views.open` and returns the
    /// created Slack view identifier when supplied by Slack.
    pub async fn open_view(&self, trigger_id: &str, view: &Value) -> Result<String, ProtocolError> {
        if trigger_id.trim().is_empty() {
            return Err(ProtocolError::invalid(
                "missing_slack_trigger_id",
                "Slack views.open requires a non-empty trigger_id",
            ));
        }
        let payload = json!({
            "trigger_id": trigger_id,
            "view": view,
        });
        let body = self.post_api_json("views.open", &payload).await?;
        Ok(body
            .get("view")
            .and_then(|v| v.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    }

    async fn post_api_json(&self, endpoint: &str, payload: &Value) -> Result<Value, ProtocolError> {
        let mut base = self.base_url.clone();
        if !base.path().ends_with('/') {
            let p = format!("{}/", base.path());
            base.set_path(&p);
        }
        let url = base.join(endpoint).map_err(|e| {
            tracing::debug!(%e, endpoint, "invalid Slack API endpoint URL");
            ProtocolError::invalid(
                "invalid_slack_api_url",
                "The Slack API endpoint URL is invalid.",
            )
        })?;

        let mut backoff = ExponentialBuilder::default()
            .with_min_delay(Duration::from_millis(SLACK_API_RETRY_MIN_MS))
            .with_max_delay(Duration::from_secs(SLACK_API_RETRY_MAX_SECS))
            .with_max_times(SLACK_API_MAX_RETRIES)
            .with_jitter()
            .build();

        loop {
            let resp = self
                .http
                .post(url.clone())
                .bearer_auth(&self.bot_token)
                .json(payload)
                .send()
                .await;

            match resp {
                Ok(r) if r.status().is_success() => {
                    let body: Value = r.json().await.map_err(|e| {
                        tracing::warn!(%e, endpoint, "invalid Slack API JSON response");
                        ProtocolError::internal("Slack returned an unexpected response.")
                    })?;
                    if body.get("ok").and_then(Value::as_bool) != Some(true) {
                        let err_code = body
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown_error");
                        let code = match err_code {
                            "channel_not_found" | "message_not_found" | "not_in_channel" => {
                                ErrorCode::NotFound
                            }
                            "invalid_auth" | "token_revoked" | "not_authed" => {
                                ErrorCode::Unauthenticated
                            }
                            "missing_scope" | "restricted_action" => ErrorCode::Forbidden,
                            "invalid_arguments" | "invalid_blocks" | "msg_too_long" => {
                                ErrorCode::Invalid
                            }
                            _ => ErrorCode::Internal,
                        };
                        return Err(ProtocolError::new(
                            code,
                            Some("slack_api_error"),
                            format!("Slack {endpoint} returned ok=false: {err_code}"),
                        ));
                    }
                    return Ok(body);
                }
                Ok(r)
                    if r.status() == StatusCode::TOO_MANY_REQUESTS
                        || r.status().is_server_error() =>
                {
                    let status = r.status();
                    let asked = retry_after(
                        r.headers()
                            .get(reqwest::header::RETRY_AFTER)
                            .and_then(|v| v.to_str().ok()),
                        Duration::from_secs(SLACK_API_MAX_RETRY_AFTER_SECS),
                    );
                    if let Some(base_delay) = backoff.next() {
                        let delay = asked.unwrap_or(base_delay);
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("slack_api_unavailable"),
                        format!("Slack API request failed after retries ({status})"),
                    ));
                }
                Ok(r) => {
                    let status = r.status();
                    let text = r.text().await.unwrap_or_default();
                    tracing::warn!(%status, endpoint, %text, "Slack API request rejected");
                    let code = match status {
                        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
                            ErrorCode::Invalid
                        }
                        StatusCode::UNAUTHORIZED => ErrorCode::Unauthenticated,
                        StatusCode::FORBIDDEN => ErrorCode::Forbidden,
                        StatusCode::NOT_FOUND => ErrorCode::NotFound,
                        StatusCode::CONFLICT => ErrorCode::Conflict,
                        _ => ErrorCode::Internal,
                    };
                    return Err(ProtocolError::new(
                        code,
                        Some("slack_api_rejected"),
                        format!("Slack API rejected the request with HTTP {status}."),
                    ));
                }
                Err(err) => {
                    if let Some(delay) = backoff.next() {
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    tracing::warn!(%err, endpoint, "Slack API network error");
                    return Err(ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("slack_api_network"),
                        "Could not reach the Slack API.",
                    )
                    .with_fix("Check network connectivity to Slack and retry."));
                }
            }
        }
    }
}
