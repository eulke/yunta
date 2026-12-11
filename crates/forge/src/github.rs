//! Real GitHub REST API v3 [`ForgePort`] implementation over `reqwest` + `rustls`.
//!
//! Uses a dedicated internal single-threaded Tokio worker so synchronous [`ForgePort`]
//! calls work safely from sync tests, single-threaded runtimes, and multi-threaded
//! daemon workers without blocking caller threads or panicking on runtime drop.
//! Implements ETag conditional polling (`If-None-Match` -> `304 Not Modified`),
//! rate-limit and transient 5xx retry backoff, commit verification status publishing,
//! branch sync, and strict SHA-verified merges.

use std::collections::BTreeMap;
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::time::Duration;

use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, ETAG, IF_NONE_MATCH, USER_AGENT,
};
use reqwest::{Client, Method, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::port::{
    CommitCheckSpec, ForgeError, ForgePort, PullRequestRecord, PullRequestSpec, PullRequestState,
};

/// Default GitHub REST API root URL.
pub const DEFAULT_GITHUB_API_URL: &str = "https://api.github.com";

/// Default HTTP request timeout in seconds for GitHub API calls.
const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// Default maximum retry attempts for 429 rate-limit and 5xx transient responses.
const DEFAULT_MAX_RETRIES: u32 = 3;

/// Default base retry delay in milliseconds before exponential backoff.
const DEFAULT_RETRY_BASE_MS: u64 = 500;

/// Maximum retry delay in milliseconds honored from `Retry-After` to avoid indefinite stalls.
const MAX_RETRY_DELAY_MS: u64 = 30_000;

/// GitHub commit status description maximum length in characters.
const GITHUB_STATUS_DESC_MAX_CHARS: usize = 140;

/// Configuration for [`GitHubForge`].
#[derive(Debug, Clone)]
pub struct GitHubForgeConfig {
    pub api_base_url: String,
    pub owner: String,
    pub repo: String,
    pub token: String,
    pub timeout: Duration,
    pub max_retries: u32,
    pub retry_base_ms: u64,
}

impl GitHubForgeConfig {
    /// Builds a configuration targeting `github.com` for `owner/repo` with `token`.
    pub fn new(
        owner: impl Into<String>,
        repo: impl Into<String>,
        token: impl Into<String>,
    ) -> Self {
        Self {
            api_base_url: DEFAULT_GITHUB_API_URL.to_string(),
            owner: owner.into(),
            repo: repo.into(),
            token: token.into(),
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            max_retries: DEFAULT_MAX_RETRIES,
            retry_base_ms: DEFAULT_RETRY_BASE_MS,
        }
    }

    /// Overrides the REST API base URL (for GitHub Enterprise Server or local wire-double tests).
    pub fn with_api_base_url(mut self, url: impl Into<String>) -> Self {
        self.api_base_url = url.into().trim_end_matches('/').to_string();
        self
    }

    /// Overrides retry settings (useful for fast deterministic retry tests).
    pub fn with_retries(mut self, max_retries: u32, retry_base_ms: u64) -> Self {
        self.max_retries = max_retries;
        self.retry_base_ms = retry_base_ms;
        self
    }
}

/// Parses `owner/repo`, HTTPS, or SSH GitHub remote URLs into `(owner, repo)`.
pub fn parse_github_owner_repo(input: &str) -> Option<(String, String)> {
    let trimmed = input.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }

    // Handle `git@host:owner/repo(.git)`
    if let Some((_, rest)) = trimmed.split_once(':') {
        if !trimmed.contains("://") && trimmed.contains('@') {
            return split_owner_repo(rest);
        }
    }

    // Handle `https://host/owner/repo(.git)` or `ssh://git@host/owner/repo(.git)`
    if trimmed.contains("://") {
        let parsed = url::Url::parse(trimmed).ok()?;
        return split_owner_repo(parsed.path());
    }

    // Bare `owner/repo`
    split_owner_repo(trimmed)
}

fn split_owner_repo(raw_path: &str) -> Option<(String, String)> {
    let path = raw_path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim();
    if parts.next().is_some() || owner.is_empty() || repo.is_empty() {
        return None;
    }
    if owner.contains(' ') || repo.contains(' ') {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

#[derive(Debug, Clone)]
struct CachedPr {
    etag: String,
    pr: GhPullRequest,
}

#[derive(Debug, Clone)]
struct CachedReviews {
    etag: String,
    reviews: Vec<GhReview>,
}

#[derive(Debug, Default)]
struct EtagCache {
    prs: BTreeMap<u64, CachedPr>,
    reviews: BTreeMap<u64, CachedReviews>,
}

enum ForgeCommand {
    OpenPr {
        spec: PullRequestSpec,
        head_sha: String,
        reply: std_mpsc::SyncSender<Result<PullRequestRecord, ForgeError>>,
    },
    UpdatePr {
        number: u64,
        title: Option<String>,
        body: Option<String>,
        head_sha: Option<String>,
        reply: std_mpsc::SyncSender<Result<PullRequestRecord, ForgeError>>,
    },
    GetPr {
        number: u64,
        reply: std_mpsc::SyncSender<Result<PullRequestRecord, ForgeError>>,
    },
    PostComment {
        number: u64,
        body: String,
        reply: std_mpsc::SyncSender<Result<(), ForgeError>>,
    },
    PublishCheck {
        number: u64,
        spec: CommitCheckSpec,
        reply: std_mpsc::SyncSender<Result<(), ForgeError>>,
    },
    SyncBranch {
        number: u64,
        target_branch: String,
        reply: std_mpsc::SyncSender<Result<String, ForgeError>>,
    },
    MergeStrict {
        number: u64,
        expected_head_sha: String,
        reply: std_mpsc::SyncSender<Result<String, ForgeError>>,
    },
}

struct GitHubForgeInner {
    tx: Mutex<Option<tokio::sync::mpsc::UnboundedSender<ForgeCommand>>>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Drop for GitHubForgeInner {
    fn drop(&mut self) {
        if let Ok(mut tx) = self.tx.lock() {
            tx.take();
        }
        if let Ok(mut handle) = self.worker.lock() {
            if let Some(join) = handle.take() {
                // best-effort: join the lightweight HTTP worker on drop.
                let _ = join.join();
            }
        }
    }
}

/// Real GitHub REST API implementation of [`ForgePort`].
#[derive(Clone)]
pub struct GitHubForge {
    inner: Arc<GitHubForgeInner>,
}

impl std::fmt::Debug for GitHubForge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHubForge").finish_non_exhaustive()
    }
}

impl GitHubForge {
    /// Creates a new [`GitHubForge`] client and spawns its dedicated HTTP/TLS worker runtime.
    pub fn new(config: GitHubForgeConfig) -> Result<Self, ForgeError> {
        let mut default_headers = HeaderMap::new();
        default_headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        default_headers.insert(
            "X-GitHub-Api-Version",
            HeaderValue::from_static("2022-11-28"),
        );
        let ua = format!("yunta/{}", env!("CARGO_PKG_VERSION"));
        if let Ok(v) = HeaderValue::from_str(&ua) {
            default_headers.insert(USER_AGENT, v);
        }
        if !config.token.is_empty() {
            let auth = format!("Bearer {}", config.token);
            let hv = HeaderValue::from_str(&auth)
                .map_err(|e| ForgeError::AuthRefused(format!("invalid forge token header: {e}")))?;
            default_headers.insert(AUTHORIZATION, hv);
        }

        let client = Client::builder()
            .default_headers(default_headers)
            .timeout(config.timeout)
            .build()
            .map_err(|e| ForgeError::Transport(format!("cannot build GitHub HTTP client: {e}")))?;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ForgeCommand>();
        let worker = std::thread::Builder::new()
            .name("yunta-github-forge".to_string())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(async move {
                    let runner = AsyncGitHubClient {
                        client,
                        config,
                        cache: EtagCache::default(),
                    };
                    let mut runner = runner;
                    while let Some(cmd) = rx.recv().await {
                        match cmd {
                            ForgeCommand::OpenPr {
                                spec,
                                head_sha,
                                reply,
                            } => {
                                let res = runner.open_pull_request(&spec, &head_sha).await;
                                // best-effort: caller may have dropped its receiver after timeout.
                                let _ = reply.send(res);
                            }
                            ForgeCommand::UpdatePr {
                                number,
                                title,
                                body,
                                head_sha,
                                reply,
                            } => {
                                let res = runner
                                    .update_pull_request(
                                        number,
                                        title.as_deref(),
                                        body.as_deref(),
                                        head_sha.as_deref(),
                                    )
                                    .await;
                                // best-effort: caller may have dropped its receiver after timeout.
                                let _ = reply.send(res);
                            }
                            ForgeCommand::GetPr { number, reply } => {
                                let res = runner.get_pull_request(number).await;
                                // best-effort: caller may have dropped its receiver after timeout.
                                let _ = reply.send(res);
                            }
                            ForgeCommand::PostComment {
                                number,
                                body,
                                reply,
                            } => {
                                let res = runner.post_comment(number, &body).await;
                                // best-effort: caller may have dropped its receiver after timeout.
                                let _ = reply.send(res);
                            }
                            ForgeCommand::PublishCheck {
                                number,
                                spec,
                                reply,
                            } => {
                                let res = runner.publish_commit_check(number, &spec).await;
                                // best-effort: caller may have dropped its receiver after timeout.
                                let _ = reply.send(res);
                            }
                            ForgeCommand::SyncBranch {
                                number,
                                target_branch,
                                reply,
                            } => {
                                let res = runner.sync_pr_branch(number, &target_branch).await;
                                // best-effort: caller may have dropped its receiver after timeout.
                                let _ = reply.send(res);
                            }
                            ForgeCommand::MergeStrict {
                                number,
                                expected_head_sha,
                                reply,
                            } => {
                                let res = runner
                                    .merge_pull_request_strict(number, &expected_head_sha)
                                    .await;
                                // best-effort: caller may have dropped its receiver after timeout.
                                let _ = reply.send(res);
                            }
                        }
                    }
                });
            })
            .map_err(|e| ForgeError::Transport(format!("cannot spawn GitHub forge thread: {e}")))?;

        Ok(Self {
            inner: Arc::new(GitHubForgeInner {
                tx: Mutex::new(Some(tx)),
                worker: Mutex::new(Some(worker)),
            }),
        })
    }

    fn dispatch<T>(
        &self,
        make: impl FnOnce(std_mpsc::SyncSender<Result<T, ForgeError>>) -> ForgeCommand,
    ) -> Result<T, ForgeError> {
        let (reply_tx, reply_rx) = std_mpsc::sync_channel(1);
        let cmd = make(reply_tx);
        {
            let guard = self
                .inner
                .tx
                .lock()
                .map_err(|_| ForgeError::Transport("forge worker lock poisoned".to_string()))?;
            let Some(tx) = guard.as_ref() else {
                return Err(ForgeError::Transport("forge worker shut down".to_string()));
            };
            tx.send(cmd)
                .map_err(|_| ForgeError::Transport("forge worker channel closed".to_string()))?;
        }
        reply_rx
            .recv()
            .map_err(|_| ForgeError::Transport("forge worker dropped reply".to_string()))?
    }
}

impl ForgePort for GitHubForge {
    fn open_pull_request(
        &self,
        spec: &PullRequestSpec,
        head_sha: &str,
    ) -> Result<PullRequestRecord, ForgeError> {
        self.dispatch(|reply| ForgeCommand::OpenPr {
            spec: spec.clone(),
            head_sha: head_sha.to_string(),
            reply,
        })
    }

    fn update_pull_request(
        &self,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        head_sha: Option<&str>,
    ) -> Result<PullRequestRecord, ForgeError> {
        self.dispatch(|reply| ForgeCommand::UpdatePr {
            number,
            title: title.map(String::from),
            body: body.map(String::from),
            head_sha: head_sha.map(String::from),
            reply,
        })
    }

    fn get_pull_request(&self, number: u64) -> Result<PullRequestRecord, ForgeError> {
        self.dispatch(|reply| ForgeCommand::GetPr { number, reply })
    }

    fn post_comment(&self, number: u64, body: &str) -> Result<(), ForgeError> {
        self.dispatch(|reply| ForgeCommand::PostComment {
            number,
            body: body.to_string(),
            reply,
        })
    }

    fn publish_commit_check(&self, number: u64, spec: &CommitCheckSpec) -> Result<(), ForgeError> {
        self.dispatch(|reply| ForgeCommand::PublishCheck {
            number,
            spec: spec.clone(),
            reply,
        })
    }

    fn sync_pr_branch(&self, number: u64, target_branch: &str) -> Result<String, ForgeError> {
        self.dispatch(|reply| ForgeCommand::SyncBranch {
            number,
            target_branch: target_branch.to_string(),
            reply,
        })
    }

    fn merge_pull_request_strict(
        &self,
        number: u64,
        expected_head_sha: &str,
    ) -> Result<String, ForgeError> {
        self.dispatch(|reply| ForgeCommand::MergeStrict {
            number,
            expected_head_sha: expected_head_sha.to_string(),
            reply,
        })
    }
}

struct AsyncGitHubClient {
    client: Client,
    config: GitHubForgeConfig,
    cache: EtagCache,
}

impl AsyncGitHubClient {
    fn repo_url(&self, suffix: &str) -> String {
        format!(
            "{}/repos/{}/{}{}",
            self.config.api_base_url, self.config.owner, self.config.repo, suffix
        )
    }

    async fn send_with_retry(
        &self,
        method: Method,
        url: &str,
        body: Option<&Value>,
        if_none_match: Option<&str>,
    ) -> Result<(StatusCode, HeaderMap, String), ForgeError> {
        let mut attempt = 0u32;
        loop {
            let mut req = self.client.request(method.clone(), url);
            if let Some(etag) = if_none_match {
                req = req.header(IF_NONE_MATCH, etag);
            }
            if let Some(payload) = body {
                req = req.json(payload);
            }

            let is_idempotent = method != Method::POST;
            let resp = match req.send().await {
                Ok(r) => r,
                Err(err) => {
                    if is_idempotent && attempt < self.config.max_retries {
                        attempt += 1;
                        let delay = self.backoff_delay(attempt, None);
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(ForgeError::Transport(format!(
                        "GitHub HTTP request to `{url}` failed: {err}"
                    )));
                }
            };

            let status = resp.status();
            let headers = resp.headers().clone();
            let text = resp.text().await.unwrap_or_default();

            let is_rate_limited = status == StatusCode::TOO_MANY_REQUESTS
                || (status == StatusCode::FORBIDDEN
                    && headers
                        .get("x-ratelimit-remaining")
                        .and_then(|v| v.to_str().ok())
                        == Some("0"));
            let is_transient = is_rate_limited || (is_idempotent && status.is_server_error());

            if is_transient && attempt < self.config.max_retries {
                attempt += 1;
                let retry_after_ms = parse_retry_after_ms(&headers);
                let delay = self.backoff_delay(attempt, retry_after_ms);
                tokio::time::sleep(delay).await;
                continue;
            }

            return Ok((status, headers, text));
        }
    }

    fn backoff_delay(&self, attempt: u32, retry_after_ms: Option<u64>) -> Duration {
        if let Some(ms) = retry_after_ms {
            return Duration::from_millis(ms.min(MAX_RETRY_DELAY_MS));
        }
        let mult = 1u64.checked_shl(attempt.saturating_sub(1)).unwrap_or(1);
        let ms = self
            .config
            .retry_base_ms
            .saturating_mul(mult)
            .min(MAX_RETRY_DELAY_MS);
        Duration::from_millis(ms)
    }

    async fn open_pull_request(
        &mut self,
        spec: &PullRequestSpec,
        head_sha: &str,
    ) -> Result<PullRequestRecord, ForgeError> {
        let url = self.repo_url("/pulls");
        let payload = json!({
            "title": spec.title,
            "head": spec.head_branch,
            "base": spec.base_branch,
            "body": spec.body,
            "draft": spec.draft,
        });
        let (status, headers, text) = self
            .send_with_retry(Method::POST, &url, Some(&payload), None)
            .await?;
        if status == StatusCode::CREATED || status == StatusCode::OK {
            let mut pr: GhPullRequest = serde_json::from_str(&text).map_err(|e| {
                ForgeError::Transport(format!("invalid GitHub PR response JSON: {e}"))
            })?;
            if pr.head.sha.is_empty() {
                pr.head.sha = head_sha.to_string();
            }
            if let Some(etag) = header_str(&headers, ETAG) {
                self.cache.prs.insert(
                    pr.number,
                    CachedPr {
                        etag,
                        pr: pr.clone(),
                    },
                );
            }
            return Ok(pr.into_record(&[]));
        }
        Err(map_github_error(status, &text, None))
    }

    async fn update_pull_request(
        &mut self,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        head_sha: Option<&str>,
    ) -> Result<PullRequestRecord, ForgeError> {
        let url = self.repo_url(&format!("/pulls/{number}"));
        let mut map = serde_json::Map::new();
        if let Some(t) = title {
            map.insert("title".to_string(), json!(t));
        }
        if let Some(b) = body {
            map.insert("body".to_string(), json!(b));
        }
        let payload = Value::Object(map);
        let (status, headers, text) = self
            .send_with_retry(Method::PATCH, &url, Some(&payload), None)
            .await?;
        if status.is_success() {
            let mut pr: GhPullRequest = serde_json::from_str(&text).map_err(|e| {
                ForgeError::Transport(format!("invalid GitHub PR update JSON: {e}"))
            })?;
            if let Some(sha) = head_sha {
                if pr.head.sha.is_empty() {
                    pr.head.sha = sha.to_string();
                }
            }
            if let Some(etag) = header_str(&headers, ETAG) {
                self.cache.prs.insert(
                    number,
                    CachedPr {
                        etag,
                        pr: pr.clone(),
                    },
                );
            }
            let reviews = self.fetch_reviews(number).await.unwrap_or_default();
            return Ok(pr.into_record(&reviews));
        }
        Err(map_github_error(status, &text, Some(number)))
    }

    async fn get_pull_request(&mut self, number: u64) -> Result<PullRequestRecord, ForgeError> {
        let url = self.repo_url(&format!("/pulls/{number}"));
        let cached_etag = self.cache.prs.get(&number).map(|c| c.etag.clone());
        let (status, headers, text) = self
            .send_with_retry(Method::GET, &url, None, cached_etag.as_deref())
            .await?;

        let pr = if status == StatusCode::NOT_MODIFIED {
            self.cache
                .prs
                .get(&number)
                .map(|c| c.pr.clone())
                .ok_or_else(|| {
                    ForgeError::Transport(format!("304 Not Modified for uncached PR #{number}"))
                })?
        } else if status.is_success() {
            let parsed: GhPullRequest = serde_json::from_str(&text)
                .map_err(|e| ForgeError::Transport(format!("invalid GitHub PR JSON: {e}")))?;
            if let Some(etag) = header_str(&headers, ETAG) {
                self.cache.prs.insert(
                    number,
                    CachedPr {
                        etag,
                        pr: parsed.clone(),
                    },
                );
            }
            parsed
        } else {
            return Err(map_github_error(status, &text, Some(number)));
        };

        let reviews = if pr.merged || pr.state == "closed" {
            Vec::new()
        } else {
            self.fetch_reviews(number).await?
        };
        Ok(pr.into_record(&reviews))
    }

    async fn fetch_reviews(&mut self, number: u64) -> Result<Vec<GhReview>, ForgeError> {
        /// Upper bound on GitHub pagination hops when fetching pull-request reviews.
        const MAX_REVIEW_PAGES: usize = 50;

        let first_url = self.repo_url(&format!("/pulls/{number}/reviews?per_page=100"));
        let cached_etag = self.cache.reviews.get(&number).map(|c| c.etag.clone());
        let (status, headers, text) = self
            .send_with_retry(Method::GET, &first_url, None, cached_etag.as_deref())
            .await?;

        if status == StatusCode::NOT_MODIFIED {
            return Ok(self
                .cache
                .reviews
                .get(&number)
                .map(|c| c.reviews.clone())
                .unwrap_or_default());
        }
        if !status.is_success() {
            return Err(map_github_error(status, &text, Some(number)));
        }

        let first_etag = header_str(&headers, ETAG);
        let mut all_reviews: Vec<GhReview> = serde_json::from_str(&text)
            .map_err(|e| ForgeError::Transport(format!("invalid GitHub reviews JSON: {e}")))?;

        let mut next_url = parse_next_link(&headers);
        let mut page = 1usize;
        while let Some(url) = next_url {
            if page >= MAX_REVIEW_PAGES {
                break;
            }
            page += 1;
            let (st, hdrs, body) = self.send_with_retry(Method::GET, &url, None, None).await?;
            if !st.is_success() {
                return Err(map_github_error(st, &body, Some(number)));
            }
            let page_reviews: Vec<GhReview> = serde_json::from_str(&body)
                .map_err(|e| ForgeError::Transport(format!("invalid GitHub reviews JSON: {e}")))?;
            all_reviews.extend(page_reviews);
            next_url = parse_next_link(&hdrs);
        }

        if let Some(etag) = first_etag {
            self.cache.reviews.insert(
                number,
                CachedReviews {
                    etag,
                    reviews: all_reviews.clone(),
                },
            );
        }
        Ok(all_reviews)
    }

    async fn post_comment(&self, number: u64, body: &str) -> Result<(), ForgeError> {
        let url = self.repo_url(&format!("/issues/{number}/comments"));
        let payload = json!({ "body": body });
        let (status, _, text) = self
            .send_with_retry(Method::POST, &url, Some(&payload), None)
            .await?;
        if status.is_success() {
            Ok(())
        } else {
            Err(map_github_error(status, &text, Some(number)))
        }
    }

    async fn publish_commit_check(
        &self,
        number: u64,
        spec: &CommitCheckSpec,
    ) -> Result<(), ForgeError> {
        // First publish via GitHub Check Runs (supports rich verification receipts);
        // fall back to Commit Statuses when using a token without Checks write scope.
        let check_url = self.repo_url("/check-runs");
        let (check_status, conclusion) = match spec.state.as_str() {
            "success" | "green" => ("completed", Some("success")),
            "failure" | "error" | "red" => ("completed", Some("failure")),
            _ => ("in_progress", None),
        };
        let mut check_body = serde_json::Map::new();
        check_body.insert("name".to_string(), json!(spec.context));
        check_body.insert("head_sha".to_string(), json!(spec.sha));
        check_body.insert("status".to_string(), json!(check_status));
        if let Some(conc) = conclusion {
            check_body.insert("conclusion".to_string(), json!(conc));
        }
        check_body.insert(
            "output".to_string(),
            json!({
                "title": spec.description,
                "summary": format!(
                    "Workflow digest: `{}`\nReceipt digest: `{}`",
                    spec.workflow_digest, spec.receipt_digest
                )
            }),
        );
        let (status, _, text) = self
            .send_with_retry(
                Method::POST,
                &check_url,
                Some(&Value::Object(check_body)),
                None,
            )
            .await?;
        if status.is_success() {
            return Ok(());
        }
        if status != StatusCode::FORBIDDEN && status != StatusCode::NOT_FOUND {
            return Err(map_github_error(status, &text, Some(number)));
        }

        // Fallback: classic Commit Status API (`POST /repos/{owner}/{repo}/statuses/{sha}`).
        let status_url = self.repo_url(&format!("/statuses/{}", spec.sha));
        let gh_state = match spec.state.as_str() {
            "success" | "green" => "success",
            "failure" | "red" => "failure",
            "error" => "error",
            _ => "pending",
        };
        let desc: String = spec
            .description
            .chars()
            .take(GITHUB_STATUS_DESC_MAX_CHARS)
            .collect();
        let status_payload = json!({
            "state": gh_state,
            "context": spec.context,
            "description": desc,
        });
        let (st2, _, text2) = self
            .send_with_retry(Method::POST, &status_url, Some(&status_payload), None)
            .await?;
        if st2.is_success() {
            Ok(())
        } else {
            Err(map_github_error(st2, &text2, Some(number)))
        }
    }

    async fn sync_pr_branch(
        &mut self,
        number: u64,
        _target_branch: &str,
    ) -> Result<String, ForgeError> {
        /// Maximum refresh polls after GitHub's asynchronous `202 Accepted` branch update.
        const MAX_UPDATE_BRANCH_POLLS: u32 = 3;

        let prior_sha = self.cache.prs.get(&number).map(|c| c.pr.head.sha.clone());
        let url = self.repo_url(&format!("/pulls/{number}/update-branch"));
        let (status, _, text) = self
            .send_with_retry(Method::PUT, &url, Some(&json!({})), None)
            .await?;
        if !status.is_success() {
            return Err(map_github_error(status, &text, Some(number)));
        }
        // Invalidate cached ETag and fetch fresh PR head SHA; when GitHub returns 202 Accepted,
        // wait briefly if the reported head SHA has not yet advanced past the cached SHA.
        let mut refreshed = {
            self.cache.prs.remove(&number);
            self.get_pull_request(number).await?
        };
        if status == StatusCode::ACCEPTED {
            for attempt in 1..=MAX_UPDATE_BRANCH_POLLS {
                if prior_sha
                    .as_deref()
                    .is_none_or(|prev| refreshed.head_sha != prev)
                {
                    break;
                }
                tokio::time::sleep(self.backoff_delay(attempt, None)).await;
                self.cache.prs.remove(&number);
                refreshed = self.get_pull_request(number).await?;
            }
        }
        Ok(refreshed.head_sha)
    }

    async fn merge_pull_request_strict(
        &mut self,
        number: u64,
        expected_head_sha: &str,
    ) -> Result<String, ForgeError> {
        let url = self.repo_url(&format!("/pulls/{number}/merge"));
        let payload = json!({
            "sha": expected_head_sha,
            "merge_method": "merge",
        });
        let (status, _, text) = self
            .send_with_retry(Method::PUT, &url, Some(&payload), None)
            .await?;
        if status.is_success() {
            self.cache.prs.remove(&number);
            let parsed: GhMergeResponse = serde_json::from_str(&text).map_err(|e| {
                ForgeError::Transport(format!("invalid GitHub merge response JSON: {e}"))
            })?;
            return Ok(parsed.sha);
        }
        Err(map_github_error(status, &text, Some(number)))
    }
}

#[derive(Debug, Clone, Deserialize)]
struct GhPullRequest {
    number: u64,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    draft: bool,
    head: GhRef,
    base: GhRef,
}

#[derive(Debug, Clone, Deserialize)]
struct GhRef {
    #[serde(rename = "ref", default)]
    ref_name: String,
    #[serde(default)]
    sha: String,
}

#[derive(Debug, Clone, Deserialize)]
struct GhReview {
    #[serde(default)]
    state: String,
    #[serde(default)]
    user: Option<GhUser>,
}

#[derive(Debug, Clone, Deserialize)]
struct GhUser {
    #[serde(default)]
    login: String,
}

#[derive(Debug, Deserialize)]
struct GhMergeResponse {
    sha: String,
}

impl GhPullRequest {
    fn into_record(self, reviews: &[GhReview]) -> PullRequestRecord {
        let state = derive_pr_state(&self.state, self.merged, reviews);
        PullRequestRecord {
            number: self.number,
            url: self.html_url,
            head_branch: self.head.ref_name,
            base_branch: self.base.ref_name,
            head_sha: self.head.sha,
            title: self.title,
            body: self.body.unwrap_or_default(),
            state,
            draft: self.draft,
        }
    }
}

fn derive_pr_state(state: &str, merged: bool, reviews: &[GhReview]) -> PullRequestState {
    if merged {
        return PullRequestState::Merged;
    }
    if state.eq_ignore_ascii_case("closed") {
        return PullRequestState::Closed;
    }

    // Track the latest decisive review (`APPROVED` / `CHANGES_REQUESTED` / `DISMISSED`)
    // per reviewer login so an approval after requested changes clears the block.
    let mut latest_by_reviewer: BTreeMap<String, &str> = BTreeMap::new();
    for (idx, rev) in reviews.iter().enumerate() {
        let s = rev.state.as_str();
        if !matches!(s, "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED") {
            continue;
        }
        let reviewer = rev
            .user
            .as_ref()
            .map(|u| u.login.clone())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| format!("anon-{idx}"));
        latest_by_reviewer.insert(reviewer, s);
    }

    if latest_by_reviewer
        .values()
        .any(|s| *s == "CHANGES_REQUESTED")
    {
        return PullRequestState::ChangesRequested;
    }
    if latest_by_reviewer.values().any(|s| *s == "APPROVED") {
        return PullRequestState::Approved;
    }
    PullRequestState::Open
}

fn header_str(headers: &HeaderMap, key: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(key)
        .and_then(|v| v.to_str().ok())
        .map(String::from)
}

fn parse_next_link(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("link")?.to_str().ok()?;
    for part in raw.split(',') {
        let mut sections = part.split(';');
        let url_part = sections.next()?.trim();
        let is_next = sections.any(|s| {
            let trimmed = s.trim();
            trimmed == r#"rel="next""# || trimmed == "rel=next"
        });
        if is_next {
            let trimmed = url_part
                .strip_prefix('<')
                .and_then(|s| s.strip_suffix('>'))?;
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn parse_retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    if let Some(raw) = headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    {
        if let Ok(secs) = raw.parse::<u64>() {
            return Some(secs.saturating_mul(1000));
        }
        if let Ok(target) = httpdate::parse_http_date(raw) {
            if let Ok(target_ts) = jiff::Timestamp::try_from(target) {
                let delta_ms = target_ts
                    .as_millisecond()
                    .saturating_sub(jiff::Timestamp::now().as_millisecond());
                let wait_ms = u64::try_from(delta_ms.max(0)).unwrap_or(0);
                return Some(wait_ms.max(1000));
            }
        }
    }
    if let Some(raw) = headers
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    {
        if let Ok(reset_epoch) = raw.parse::<i64>() {
            let now_epoch = jiff::Timestamp::now().as_second();
            let wait_secs =
                u64::try_from(reset_epoch.saturating_sub(now_epoch).max(1)).unwrap_or(1);
            return Some(wait_secs.saturating_mul(1000));
        }
    }
    None
}

fn map_github_error(status: StatusCode, body: &str, number: Option<u64>) -> ForgeError {
    let msg = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(String::from))
        .unwrap_or_else(|| body.trim().to_string());
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            ForgeError::AuthRefused(format!("HTTP {}: {msg}", status.as_u16()))
        }
        StatusCode::NOT_FOUND => {
            if let Some(n) = number {
                ForgeError::NotFound { number: n }
            } else {
                ForgeError::Transport(format!("GitHub HTTP 404: {msg}"))
            }
        }
        StatusCode::CONFLICT
        | StatusCode::METHOD_NOT_ALLOWED
        | StatusCode::UNPROCESSABLE_ENTITY => {
            ForgeError::Conflict(format!("HTTP {}: {msg}", status.as_u16()))
        }
        _ => ForgeError::Transport(format!("GitHub HTTP {}: {msg}", status.as_u16())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_remote_formats() {
        assert_eq!(
            parse_github_owner_repo("eulke/yunta"),
            Some(("eulke".to_string(), "yunta".to_string()))
        );
        assert_eq!(
            parse_github_owner_repo("https://github.com/eulke/yunta.git"),
            Some(("eulke".to_string(), "yunta".to_string()))
        );
        assert_eq!(
            parse_github_owner_repo("git@github.com:eulke/yunta.git"),
            Some(("eulke".to_string(), "yunta".to_string()))
        );
        assert_eq!(
            parse_github_owner_repo("ssh://git@github.com/eulke/yunta.git"),
            Some(("eulke".to_string(), "yunta".to_string()))
        );
        assert_eq!(parse_github_owner_repo("not-a-repo"), None);
    }

    #[test]
    fn derives_pr_state_from_latest_reviewer_verdicts() {
        let rev = |login: &str, state: &str| GhReview {
            state: state.to_string(),
            user: Some(GhUser {
                login: login.to_string(),
            }),
        };
        assert_eq!(
            derive_pr_state("open", false, &[rev("alice", "CHANGES_REQUESTED")]),
            PullRequestState::ChangesRequested
        );
        // Alice later approves -> clears her earlier request-changes.
        assert_eq!(
            derive_pr_state(
                "open",
                false,
                &[rev("alice", "CHANGES_REQUESTED"), rev("alice", "APPROVED"),]
            ),
            PullRequestState::Approved
        );
        // Merged wins over closed.
        assert_eq!(
            derive_pr_state("closed", true, &[]),
            PullRequestState::Merged
        );
        assert_eq!(
            derive_pr_state("closed", false, &[]),
            PullRequestState::Closed
        );
    }

    #[test]
    fn parse_retry_after_supports_http_date_and_seconds() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("12"));
        assert_eq!(parse_retry_after_ms(&headers), Some(12_000));

        let future = std::time::SystemTime::now() + Duration::from_secs(30);
        let http_date = httpdate::fmt_http_date(future);
        let mut date_headers = HeaderMap::new();
        date_headers.insert(
            "retry-after",
            HeaderValue::from_str(&http_date).expect("valid header"),
        );
        let wait_ms = parse_retry_after_ms(&date_headers).expect("parsed HTTP-date");
        assert!((25_000..=35_000).contains(&wait_ms), "got {wait_ms}ms");
    }
}
