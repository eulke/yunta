//! Real Jira REST API v3 outbound HTTP client (`reqwest` + jittered `backon` retries).

use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use url::Url;
use yunta_client::bridge::parse_retry_after_header;
use yunta_protocol::error::{ErrorCode, ProtocolError};

/// Timeout for each Jira REST API HTTP request (`30` seconds).
const JIRA_API_TIMEOUT_SECS: u64 = 30;

/// Maximum retry attempts on transient Jira 429 / 5xx responses (`3` attempts).
const JIRA_API_MAX_RETRIES: usize = 3;

/// Minimum exponential backoff delay between Jira REST API retries (`200` ms).
const JIRA_API_RETRY_MIN_MS: u64 = 200;

/// Maximum exponential backoff delay between Jira REST API retries (`4` seconds).
const JIRA_API_RETRY_MAX_SECS: u64 = 4;

/// Maximum `Retry-After` wait respected on Jira 429 / 503 responses (`60` seconds).
const JIRA_API_MAX_RETRY_AFTER_SECS: u64 = 60;

/// Hidden Jira comment property key marking comments written by this bridge for anti-loop immunity.
pub const JIRA_BRIDGE_PROPERTY_KEY: &str = "yunta.bridge";

/// Validates a Jira issue key so URL path segments cannot escape `/rest/api/3/issue/`.
pub fn validate_issue_key(issue_key: &str) -> Result<&str, ProtocolError> {
    let key = issue_key.trim();
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ProtocolError::invalid(
            "invalid_jira_issue_key",
            format!("invalid Jira issue key `{issue_key}`"),
        ));
    }
    Ok(key)
}

/// Configuration for [`JiraApiClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JiraApiConfig {
    pub base_url: String,
    pub email: Option<String>,
    pub api_token: String,
}

/// Real Jira REST API v3 client for posting ADF comments, issue transitions, and PR remote links.
#[derive(Clone)]
pub struct JiraApiClient {
    base_url: Url,
    email: Option<String>,
    api_token: String,
    http: Client,
}

impl JiraApiClient {
    /// Builds a validated [`JiraApiClient`] enforcing `http://` or `https://` base URL.
    pub fn new(config: JiraApiConfig) -> Result<Self, ProtocolError> {
        let base_url = Url::parse(config.base_url.trim()).map_err(|e| {
            ProtocolError::invalid(
                "invalid_jira_url",
                format!("invalid Jira base URL `{}`: {e}", config.base_url),
            )
        })?;
        if !matches!(base_url.scheme(), "http" | "https") {
            return Err(ProtocolError::invalid(
                "invalid_jira_url",
                "Jira base URL must use http:// or https://",
            ));
        }
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(JIRA_API_TIMEOUT_SECS))
            .build()
            .map_err(|e| {
                ProtocolError::internal(format!("failed to build Jira HTTP client: {e}"))
            })?;
        Ok(Self {
            base_url,
            email: config.email.filter(|s| !s.trim().is_empty()),
            api_token: config.api_token,
            http,
        })
    }

    /// Posts an Atlassian Document Format (ADF) comment with hidden anti-loop metadata property.
    pub async fn post_comment(
        &self,
        issue_key: &str,
        adf: &Value,
        run_id: &str,
        event_position: Option<u64>,
    ) -> Result<(), ProtocolError> {
        let url = self.issue_endpoint(issue_key, "comment")?;
        let mut prop_val = json!({
            "origin": "bridge-jira",
            "run_id": run_id,
        });
        if let Some(pos) = event_position {
            if let Some(obj) = prop_val.as_object_mut() {
                obj.insert("event_position".to_string(), json!(pos));
            }
        }
        let payload = json!({
            "body": adf,
            "properties": [
                {
                    "key": JIRA_BRIDGE_PROPERTY_KEY,
                    "value": prop_val
                }
            ]
        });
        self.post_json(&url, &payload).await
    }

    /// Transitions a Jira issue to `transition_id`.
    pub async fn transition_issue(
        &self,
        issue_key: &str,
        transition_id: &str,
    ) -> Result<(), ProtocolError> {
        let url = self.issue_endpoint(issue_key, "transitions")?;
        let payload = json!({
            "transition": { "id": transition_id }
        });
        self.post_json(&url, &payload).await
    }

    /// Attaches a remote pull request link to `issue_key`.
    pub async fn add_remote_link(
        &self,
        issue_key: &str,
        pr_url: &str,
        title: &str,
    ) -> Result<(), ProtocolError> {
        let url = self.issue_endpoint(issue_key, "remotelink")?;
        let payload = json!({
            "object": {
                "url": pr_url,
                "title": title
            }
        });
        self.post_json(&url, &payload).await
    }

    fn issue_endpoint(&self, issue_key: &str, suffix: &str) -> Result<Url, ProtocolError> {
        let key = validate_issue_key(issue_key)?;
        let mut url = self.base_url.clone();
        {
            let mut segs = url.path_segments_mut().map_err(|()| {
                ProtocolError::invalid(
                    "invalid_jira_url",
                    "Jira base URL does not support path segments",
                )
            })?;
            segs.pop_if_empty();
            segs.extend(["rest", "api", "3", "issue", key, suffix]);
        }
        Ok(url)
    }

    async fn post_json(&self, url: &Url, payload: &Value) -> Result<(), ProtocolError> {
        let mut backoff = ExponentialBuilder::default()
            .with_min_delay(Duration::from_millis(JIRA_API_RETRY_MIN_MS))
            .with_max_delay(Duration::from_secs(JIRA_API_RETRY_MAX_SECS))
            .with_max_times(JIRA_API_MAX_RETRIES)
            .with_jitter()
            .build();

        loop {
            let mut req = self.http.post(url.clone()).json(payload);
            if let Some(ref email) = self.email {
                req = req.basic_auth(email, Some(&self.api_token));
            } else if !self.api_token.is_empty() {
                req = req.bearer_auth(&self.api_token);
            }

            match req.send().await {
                Ok(resp) if resp.status().is_success() => return Ok(()),
                Ok(resp)
                    if resp.status() == StatusCode::TOO_MANY_REQUESTS
                        || resp.status().is_server_error() =>
                {
                    let status = resp.status();
                    let retry_after = parse_retry_after_header(
                        resp.headers()
                            .get(reqwest::header::RETRY_AFTER)
                            .and_then(|v| v.to_str().ok()),
                        Duration::from_secs(JIRA_API_MAX_RETRY_AFTER_SECS),
                    );
                    if let Some(base_delay) = backoff.next() {
                        let delay = retry_after.unwrap_or(base_delay);
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("jira_api_unavailable"),
                        format!(
                            "Jira API request to {url} failed after retries with status {status}"
                        ),
                    ));
                }
                Ok(resp) => {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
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
                        Some("jira_api_rejected"),
                        format!("Jira API request to {url} rejected ({status}): {body}"),
                    ));
                }
                Err(err) => {
                    if let Some(delay) = backoff.next() {
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("jira_api_network"),
                        format!("Jira API network error on {url}: {err}"),
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn validate_issue_key_blocks_url_path_traversal_and_query_injection() {
        assert_eq!(validate_issue_key("PAY-42").unwrap(), "PAY-42");
        assert_eq!(validate_issue_key("PROJ_1-99").unwrap(), "PROJ_1-99");
        for bad in [
            "",
            "   ",
            "../admin",
            "PAY-1/../../secret",
            "PAY-1?expand=names",
            "PAY-1#frag",
            "PAY 1",
        ] {
            assert!(
                validate_issue_key(bad).is_err(),
                "expected invalid issue key `{bad}` to be rejected"
            );
        }
        let client = JiraApiClient::new(JiraApiConfig {
            base_url: "https://jira.acme.test/ctx/".into(),
            email: None,
            api_token: "tok".into(),
        })
        .unwrap();
        assert_eq!(
            client.issue_endpoint("PAY-42", "comment").unwrap().as_str(),
            "https://jira.acme.test/ctx/rest/api/3/issue/PAY-42/comment"
        );
        assert!(client.issue_endpoint("../secret", "comment").is_err());
    }
}
