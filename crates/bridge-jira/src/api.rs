//! Real Jira REST API v3 outbound HTTP client (`reqwest` + jittered `backon` retries).

use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use url::Url;
use yunta_client::bridge::parse_retry_after_header;
use yunta_client::http::{http_client_builder, ClientCaBundle};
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

/// Page size requested per Jira comment-reconciliation GET (`100` comments per page).
const JIRA_COMMENT_RECONCILE_LIMIT: usize = 100;

/// Safety bound on paginated Jira comment-reconciliation requests (`1000` pages = `100,000` comments),
/// covering full issue comment histories while preventing infinite loops against non-terminating servers.
const MAX_JIRA_COMMENT_RECONCILE_PAGES: usize = 1_000;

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

/// What a comment of the connector is about. The hidden property of the comment holds it, so sending
/// the comment again finds the one that is already there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentSubject<'a> {
    /// An event of a run.
    Event { run_id: &'a str, position: u64 },
    /// The comment of a person, by the id of its webhook event.
    Comment(&'a str),
}

impl CommentSubject<'_> {
    fn property(self) -> Value {
        match self {
            Self::Event { run_id, position } => json!({
                "origin": "bridge-jira",
                "run_id": run_id,
                "event_position": position,
            }),
            Self::Comment(event) => json!({ "origin": "bridge-jira", "answers": event }),
        }
    }

    /// Whether `property` holds this subject, whatever else it holds.
    fn is_in(self, property: &Value) -> bool {
        let subject = self.property();
        let mut subject = subject.as_object().into_iter().flatten();
        subject.all(|(key, value)| property.get(key) == Some(value))
    }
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
    /// Builds a validated [`JiraApiClient`] enforcing `http://` or `https://` base URL, trusting
    /// the system's roots plus `ca_bundle`.
    pub fn new(config: JiraApiConfig, ca_bundle: &ClientCaBundle) -> Result<Self, ProtocolError> {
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
        let http = http_client_builder(ca_bundle)
            .and_then(|builder| {
                builder
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_secs(JIRA_API_TIMEOUT_SECS))
                    .build()
            })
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

    /// Checks whether a comment whose `yunta.bridge` property is about `subject`
    /// already exists on `issue_key` across all comment pages (newest-first, up to `100,000`
    /// comments) so retries after ambiguous POST failures or restarts do not duplicate comments.
    pub async fn has_comment(
        &self,
        issue_key: &str,
        subject: CommentSubject<'_>,
    ) -> Result<bool, ProtocolError> {
        let mut start_at = 0usize;
        for _ in 0..MAX_JIRA_COMMENT_RECONCILE_PAGES {
            let mut url = self.issue_endpoint(issue_key, "comment")?;
            url.query_pairs_mut()
                .append_pair("expand", "properties")
                .append_pair("orderBy", "-created")
                .append_pair("startAt", &start_at.to_string())
                .append_pair("maxResults", &JIRA_COMMENT_RECONCILE_LIMIT.to_string());

            let mut req = self.http.get(url.clone());
            if let Some(ref email) = self.email {
                req = req.basic_auth(email, Some(&self.api_token));
            } else if !self.api_token.is_empty() {
                req = req.bearer_auth(&self.api_token);
            }

            let resp = req.send().await.map_err(|err| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("jira_api_network"),
                    format!("Jira comment lookup error on {url}: {err}"),
                )
            })?;
            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("jira_reconcile_inconclusive"),
                    format!("Jira comment lookup on {url} failed ({status}): {body}"),
                ));
            }
            let body: Value = resp.json().await.map_err(|err| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("jira_reconcile_inconclusive"),
                    format!("failed to decode Jira comments response: {err}"),
                )
            })?;
            let Some(comments) = body.get("comments").and_then(Value::as_array) else {
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("jira_reconcile_inconclusive"),
                    format!("Jira comments response from {url} missing `comments` array"),
                ));
            };
            if comments.iter().any(|comment| {
                comment
                    .get("properties")
                    .and_then(Value::as_array)
                    .is_some_and(|props| {
                        props.iter().any(|prop| {
                            prop.get("key").and_then(Value::as_str)
                                == Some(JIRA_BRIDGE_PROPERTY_KEY)
                                && prop.get("value").is_some_and(|value| subject.is_in(value))
                        })
                    })
            }) {
                return Ok(true);
            }
            let total = body
                .get("total")
                .and_then(Value::as_u64)
                .and_then(|t| usize::try_from(t).ok());
            let is_last = body.get("isLast").and_then(Value::as_bool);
            if comments.is_empty() {
                if total.is_some_and(|t| start_at < t) || is_last == Some(false) {
                    return Err(ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("jira_reconcile_inconclusive"),
                        format!(
                            "Jira comment pagination for `{issue_key}` returned an empty page before reaching total comments"
                        ),
                    ));
                }
                return Ok(false);
            }
            start_at = start_at.saturating_add(comments.len());
            if is_last == Some(true) || total.is_some_and(|t| start_at >= t) {
                return Ok(false);
            }
            if is_last == Some(false) || total.is_some_and(|t| start_at < t) {
                continue;
            }
            if comments.len() < JIRA_COMMENT_RECONCILE_LIMIT {
                return Ok(false);
            }
        }
        Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("jira_reconcile_truncated"),
            format!(
                "Jira comment reconciliation for `{issue_key}` exceeded {MAX_JIRA_COMMENT_RECONCILE_PAGES} pages without exhausting comments"
            ),
        ))
    }

    /// Posts an Atlassian Document Format (ADF) comment with hidden anti-loop metadata property.
    ///
    /// Reconciles existing comments before retrying an ambiguous 5xx or network error so a
    /// committed comment whose response was dropped is never duplicated.
    pub async fn post_comment(
        &self,
        issue_key: &str,
        adf: &Value,
        subject: CommentSubject<'_>,
    ) -> Result<(), ProtocolError> {
        let url = self.issue_endpoint(issue_key, "comment")?;
        let payload = json!({
            "body": adf,
            "properties": [
                {
                    "key": JIRA_BRIDGE_PROPERTY_KEY,
                    "value": subject.property()
                }
            ]
        });
        self.post_json(&url, &payload, Some((issue_key, subject)))
            .await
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
        self.post_json(&url, &payload, None).await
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
        self.post_json(&url, &payload, None).await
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

    async fn post_json(
        &self,
        url: &Url,
        payload: &Value,
        reconcile_comment: Option<(&str, CommentSubject<'_>)>,
    ) -> Result<(), ProtocolError> {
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
                    if status.is_server_error() {
                        if let Some((issue_key, subject)) = reconcile_comment {
                            match self.has_comment(issue_key, subject).await {
                                Ok(true) => return Ok(()),
                                Ok(false) => {}
                                Err(lookup_err) => return Err(lookup_err),
                            }
                        }
                    }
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
                    if let Some((issue_key, subject)) = reconcile_comment {
                        match self.has_comment(issue_key, subject).await {
                            Ok(true) => return Ok(()),
                            Ok(false) => {}
                            Err(lookup_err) => return Err(lookup_err),
                        }
                    }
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
        let client = JiraApiClient::new(
            JiraApiConfig {
                base_url: "https://jira.acme.test/ctx/".into(),
                email: None,
                api_token: "tok".into(),
            },
            &ClientCaBundle::default(),
        )
        .unwrap();
        assert_eq!(
            client.issue_endpoint("PAY-42", "comment").unwrap().as_str(),
            "https://jira.acme.test/ctx/rest/api/3/issue/PAY-42/comment"
        );
        assert!(client.issue_endpoint("../secret", "comment").is_err());
    }

    #[tokio::test]
    async fn post_comment_reconciles_ambiguous_server_error_without_duplicating() {
        use axum::{extract::State, routing::post, Json, Router};
        use std::sync::{Arc, Mutex};

        let comments: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let post_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        #[derive(Clone)]
        struct WireState {
            comments: Arc<Mutex<Vec<Value>>>,
            post_attempts: Arc<std::sync::atomic::AtomicUsize>,
        }

        let app = Router::new()
            .route(
                "/rest/api/3/issue/{key}/comment",
                post(
                    |State(st): State<WireState>, Json(body): Json<Value>| async move {
                        let attempt = st
                            .post_attempts
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        st.comments.lock().unwrap().push(body);
                        if attempt == 0 {
                            (StatusCode::INTERNAL_SERVER_ERROR, "ambiguous gateway drop")
                        } else {
                            (StatusCode::CREATED, "ok")
                        }
                    },
                )
                .get(|State(st): State<WireState>| async move {
                    let stored = st.comments.lock().unwrap().clone();
                    (StatusCode::OK, Json(json!({ "comments": stored })))
                }),
            )
            .with_state(WireState {
                comments: Arc::clone(&comments),
                post_attempts: Arc::clone(&post_attempts),
            });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = JiraApiClient::new(
            JiraApiConfig {
                base_url: format!("http://{addr}"),
                email: Some("bot@acme.test".into()),
                api_token: "tok".into(),
            },
            &ClientCaBundle::default(),
        )
        .unwrap();
        client
            .post_comment(
                "PAY-42",
                &json!({ "type": "doc" }),
                CommentSubject::Event {
                    run_id: "run-123",
                    position: 7,
                },
            )
            .await
            .expect("ambiguous 500 should reconcile via GET /comment and succeed");

        assert_eq!(
            post_attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "committed comment must not be posted a second time after reconciliation"
        );
        assert_eq!(comments.lock().unwrap().len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn post_comment_does_not_repost_when_reconciliation_lookup_fails() {
        use axum::{extract::State, routing::post, Router};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let post_attempts = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/rest/api/3/issue/{key}/comment",
                post(|State(attempts): State<Arc<AtomicUsize>>| async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::INTERNAL_SERVER_ERROR, "ambiguous error")
                })
                .get(|| async move { (StatusCode::SERVICE_UNAVAILABLE, "lookup unavailable") }),
            )
            .with_state(Arc::clone(&post_attempts));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = JiraApiClient::new(
            JiraApiConfig {
                base_url: format!("http://{addr}"),
                email: Some("bot@acme.test".into()),
                api_token: "tok".into(),
            },
            &ClientCaBundle::default(),
        )
        .unwrap();
        let err = client
            .post_comment(
                "PAY-42",
                &json!({ "type": "doc" }),
                CommentSubject::Event {
                    run_id: "run-123",
                    position: 9,
                },
            )
            .await
            .expect_err("failed reconciliation lookup must abort retry rather than double-posting");
        assert_eq!(err.code, ErrorCode::Unavailable);
        assert_eq!(
            post_attempts.load(Ordering::SeqCst),
            1,
            "must not issue a second POST while reconciliation state is unknown"
        );
        server.abort();
    }

    #[tokio::test]
    async fn post_comment_reconciles_paginated_history_beyond_five_hundred_comments() {
        use axum::{
            extract::{Query, State},
            routing::post,
            Json, Router,
        };
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        #[derive(serde::Deserialize)]
        struct PageQuery {
            #[serde(rename = "startAt", default)]
            start_at: usize,
            #[serde(rename = "maxResults", default)]
            max_results: usize,
        }

        let post_attempts = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/rest/api/3/issue/{key}/comment",
                post(|State(attempts): State<Arc<AtomicUsize>>| async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::INTERNAL_SERVER_ERROR, "ambiguous drop")
                })
                .get(|Query(q): Query<PageQuery>| async move {
                    let total = 550usize;
                    let page_size = q.max_results.clamp(1, 100);
                    let end = (q.start_at + page_size).min(total);
                    let comments: Vec<Value> = (q.start_at..end)
                        .map(|idx| {
                            if idx == 540 {
                                json!({
                                    "id": idx.to_string(),
                                    "properties": [{
                                        "key": JIRA_BRIDGE_PROPERTY_KEY,
                                        "value": {
                                            "origin": "bridge-jira",
                                            "run_id": "run-550",
                                            "event_position": 42
                                        }
                                    }]
                                })
                            } else {
                                json!({ "id": idx.to_string(), "properties": [] })
                            }
                        })
                        .collect();
                    (
                        StatusCode::OK,
                        Json(json!({
                            "startAt": q.start_at,
                            "maxResults": page_size,
                            "total": total,
                            "comments": comments
                        })),
                    )
                }),
            )
            .with_state(Arc::clone(&post_attempts));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = JiraApiClient::new(
            JiraApiConfig {
                base_url: format!("http://{addr}"),
                email: Some("bot@acme.test".into()),
                api_token: "tok".into(),
            },
            &ClientCaBundle::default(),
        )
        .unwrap();
        client
            .post_comment(
                "PAY-550",
                &json!({ "type": "doc" }),
                CommentSubject::Event {
                    run_id: "run-550",
                    position: 42,
                },
            )
            .await
            .expect("marker at comment #540 must be found across paginated GET responses");
        assert_eq!(
            post_attempts.load(Ordering::SeqCst),
            1,
            "must not duplicate POST after finding marker beyond comment 500"
        );
        server.abort();
    }
}
