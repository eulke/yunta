//! GitHub REST and GraphQL [`ForgePort`] implementation over `reqwest` + `rustls`,
//! `backon`, `parse_link_header`, `httpdate`, and `gix-url`.
//!
//! Uses a dedicated internal single-threaded Tokio worker so synchronous [`ForgePort`]
//! calls work from sync tests, single-threaded runtimes, and the daemon's workers without
//! panicking on runtime drop. A caller's thread waits for the answer through
//! [`yunta_blocking::run`], so the other tasks of its runtime go on.
//! Implements per-URL ETag conditional polling (`If-None-Match` -> `304 Not Modified`)
//! across paginated review endpoints, RFC 8288 `Link` pagination with same-origin
//! checks, jittered `backon` backoff honoring numeric and HTTP-date `Retry-After`
//! and 403 secondary rate limits, strict non-retry semantics on non-idempotent
//! `PUT /merge` and `PUT /update-branch`, commit verification check publishing,
//! branch sync, and strict SHA-verified merges.
//!
//! `tracking` reads a revision's checks and discussion and reconciles pull request settings.

mod tracking;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::time::Duration;

use backon::{ExponentialBuilder, Retryable};
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, ETAG, IF_NONE_MATCH, USER_AGENT,
};
use reqwest::{Client, Method, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use url::Url;

use yunta_domain::pull_request::PullRequestSettings;
use yunta_forge::port::{
    CommitCheckSpec, ForgeError, ForgePort, GitCredentials, PullRequestNeeds,
    PullRequestObservation, PullRequestRecord, PullRequestSpec, PullRequestState,
    PullRequestTarget,
};

/// Default GitHub REST API root URL.
pub const DEFAULT_GITHUB_API_URL: &str = "https://api.github.com";

/// Default HTTP request timeout in seconds for GitHub API calls.
const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// Default maximum retry attempts for rate-limit and idempotent transient responses.
const DEFAULT_MAX_RETRIES: u32 = 3;

/// Default base retry delay in milliseconds before jittered exponential backoff.
const DEFAULT_RETRY_BASE_MS: u64 = 500;

/// Maximum retry delay in milliseconds honored from `Retry-After` to avoid indefinite stalls.
const MAX_RETRY_DELAY_MS: u64 = 30_000;

/// GitHub commit status description maximum length in characters.
const GITHUB_STATUS_DESC_MAX_CHARS: usize = 140;

/// Upper bound on cached per-URL ETag entries kept in memory per forge client.
const MAX_CACHED_PAGES: usize = 512;

/// Upper bound on GitHub pagination hops when fetching pull-request reviews (20,000 reviews at 100/page).
const MAX_REVIEW_PAGES: usize = 200;

/// Maximum GitHub REST response body size in bytes buffered in memory to prevent unbounded allocation.
const MAX_GITHUB_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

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

/// Parses `owner/repo`, HTTPS, SSH, or SCP GitHub remote URLs into `(owner, repo)`
/// via `gix-url`, rejecting non-network schemes and stripping query/fragment suffixes.
pub fn parse_github_owner_repo(input: &str) -> Option<(String, String)> {
    let trimmed = input.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }

    // Parse full git URLs (HTTPS, SSH, git://, SCP `git@host:owner/repo.git`) with `gix-url`.
    if trimmed.contains("://") || (trimmed.contains('@') && trimmed.contains(':')) {
        let parsed = gix_url::parse(trimmed.as_bytes()).ok()?;
        match parsed.scheme {
            gix_url::Scheme::Https
            | gix_url::Scheme::Http
            | gix_url::Scheme::Ssh
            | gix_url::Scheme::Git => {}
            _ => return None,
        }
        let path = std::str::from_utf8(parsed.path.as_ref()).ok()?;
        let path = path.split(['?', '#']).next()?;
        return split_owner_repo(path);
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
    let invalid = |s: &str| {
        s.chars()
            .any(|c| c.is_whitespace() || matches!(c, ':' | '?' | '#'))
    };
    if invalid(owner) || invalid(repo) {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

/// Per-operation retry semantics preventing blind retries on non-idempotent mutations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryPolicy {
    /// Safe read (`GET`): retry on transport errors, 5xx, 429, and 403 rate limits.
    IdempotentRead,
    /// Pre-execution rejection only (`POST`/`PATCH`): retry only when GitHub explicitly
    /// rejected the call with 429 or a 403 primary/secondary rate limit.
    RateLimitOnly,
    /// Non-idempotent state mutation (`PUT /merge`, `PUT /update-branch`): never retry automatically.
    Never,
}

#[derive(Debug, Clone)]
struct CachedPage {
    etag: String,
    body: String,
    next_url: Option<String>,
}

/// Bounded per-URL HTTP ETag cache so each paginated URL validates independently.
#[derive(Debug, Default)]
struct PerUrlEtagCache {
    pages: BTreeMap<String, CachedPage>,
}

impl PerUrlEtagCache {
    fn get(&self, url: &str) -> Option<&CachedPage> {
        self.pages.get(url)
    }

    fn insert(&mut self, url: String, page: CachedPage) {
        if self.pages.len() >= MAX_CACHED_PAGES && !self.pages.contains_key(&url) {
            if let Some(oldest_key) = self.pages.keys().next().cloned() {
                self.pages.remove(&oldest_key);
            }
        }
        self.pages.insert(url, page);
    }

    fn remove(&mut self, url: &str) {
        self.pages.remove(url);
    }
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
    Observe {
        number: u64,
        needs: PullRequestNeeds,
        reply: std_mpsc::SyncSender<Result<PullRequestObservation, ForgeError>>,
    },
    Reconcile {
        target: PullRequestTarget,
        settings: PullRequestSettings,
        reply: std_mpsc::SyncSender<Result<PullRequestObservation, ForgeError>>,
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
    DefaultBranch {
        reply: std_mpsc::SyncSender<Result<String, ForgeError>>,
    },
}

struct GitHubForgeInner {
    tx: Mutex<Option<tokio::sync::mpsc::UnboundedSender<ForgeCommand>>>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl GitHubForgeInner {
    fn close_channel(&self) {
        if let Ok(mut tx) = self.tx.lock() {
            tx.take();
        }
    }

    fn shutdown_blocking(&self) {
        self.close_channel();
        if let Ok(mut handle) = self.worker.lock() {
            if let Some(join) = handle.take() {
                // best-effort: join the background HTTP worker outside Tokio runtime drop paths.
                let _ = join.join();
            }
        }
    }
}

impl Drop for GitHubForgeInner {
    fn drop(&mut self) {
        // Close the command channel without blocking the dropping thread (which may be a Tokio worker).
        // The worker thread observes `rx.recv() == None` and exits cleanly on its own.
        self.close_channel();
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
    /// Creates a new [`GitHubForge`] client from `http`, a builder that already trusts the roots
    /// of its process, and spawns its dedicated HTTP/TLS worker runtime.
    pub fn new(
        config: GitHubForgeConfig,
        http: reqwest::ClientBuilder,
    ) -> Result<Self, ForgeError> {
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

        let api_base = Url::parse(&config.api_base_url).map_err(|e| {
            ForgeError::Transport(format!(
                "invalid GitHub API base URL `{}`: {e}",
                config.api_base_url
            ))
        })?;

        // Never follow HTTP redirects automatically so `Authorization: Bearer ...` cannot leak
        // to an untrusted redirect target.
        let client = http
            .default_headers(default_headers)
            .redirect(reqwest::redirect::Policy::none())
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
                    let mut runner = AsyncGitHubClient {
                        client,
                        api_base,
                        config,
                        cache: PerUrlEtagCache::default(),
                    };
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
                            ForgeCommand::Observe {
                                number,
                                needs,
                                reply,
                            } => {
                                let result = runner.observe(number, needs).await;
                                // best-effort: the caller may have stopped waiting.
                                let _ = reply.send(result);
                            }
                            ForgeCommand::Reconcile {
                                target,
                                settings,
                                reply,
                            } => {
                                let result = runner.reconcile(&target, settings).await;
                                // best-effort: the caller may have stopped waiting.
                                let _ = reply.send(result);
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
                            ForgeCommand::DefaultBranch { reply } => {
                                let res = runner.default_branch().await;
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

    /// Gracefully stops the dedicated GitHub HTTP worker thread without blocking an async executor.
    pub async fn shutdown(&self) {
        let inner = Arc::clone(&self.inner);
        // best-effort: worker thread join during shutdown.
        let _ = tokio::task::spawn_blocking(move || inner.shutdown_blocking()).await;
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
        yunta_blocking::run(|| reply_rx.recv())
            .map_err(|_| ForgeError::Transport("forge worker dropped reply".to_string()))?
    }
}

impl ForgePort for GitHubForge {
    fn git_credentials(&self, trusted_kind: &str) -> Option<GitCredentials> {
        crate::kind::git_credentials(trusted_kind)
    }

    fn observe_pull_request(
        &self,
        number: u64,
        needs: PullRequestNeeds,
    ) -> Result<PullRequestObservation, ForgeError> {
        self.dispatch(|reply| ForgeCommand::Observe {
            number,
            needs,
            reply,
        })
    }

    fn reconcile_pull_request(
        &self,
        target: &PullRequestTarget,
        settings: PullRequestSettings,
    ) -> Result<PullRequestObservation, ForgeError> {
        self.dispatch(|reply| ForgeCommand::Reconcile {
            target: target.clone(),
            settings,
            reply,
        })
    }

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

    fn default_branch(&self) -> Result<String, ForgeError> {
        self.dispatch(|reply| ForgeCommand::DefaultBranch { reply })
    }

    fn shutdown_blocking(&self) {
        self.inner.shutdown_blocking();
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

struct RetryAttemptError {
    retryable: bool,
    retry_after_ms: Option<u64>,
    outcome: Result<(StatusCode, HeaderMap, String), ForgeError>,
}

struct AsyncGitHubClient {
    client: Client,
    api_base: Url,
    config: GitHubForgeConfig,
    cache: PerUrlEtagCache,
}

impl AsyncGitHubClient {
    fn repo_url(&self, suffix: &str) -> String {
        format!(
            "{}/repos/{}/{}{}",
            self.config.api_base_url, self.config.owner, self.config.repo, suffix
        )
    }

    async fn send_request(
        &self,
        method: Method,
        url: &str,
        body: Option<&Value>,
        if_none_match: Option<&str>,
        policy: RetryPolicy,
    ) -> Result<(StatusCode, HeaderMap, String), ForgeError> {
        let max_times = match policy {
            RetryPolicy::Never => 0,
            RetryPolicy::IdempotentRead | RetryPolicy::RateLimitOnly => {
                usize::try_from(self.config.max_retries).unwrap_or(0)
            }
        };
        let backoff = ExponentialBuilder::default()
            .with_min_delay(Duration::from_millis(self.config.retry_base_ms.max(1)))
            .with_max_delay(Duration::from_millis(MAX_RETRY_DELAY_MS))
            .with_max_times(max_times)
            .with_jitter();

        let result = (|| {
            let method = method.clone();
            async move {
                let mut req = self.client.request(method, url);
                if let Some(etag) = if_none_match {
                    req = req.header(IF_NONE_MATCH, etag);
                }
                if let Some(payload) = body {
                    req = req.json(payload);
                }

                let mut resp = match req.send().await {
                    Ok(r) => r,
                    Err(err) => {
                        return Err(RetryAttemptError {
                            retryable: policy == RetryPolicy::IdempotentRead,
                            retry_after_ms: None,
                            outcome: Err(ForgeError::Transport(format!(
                                "GitHub HTTP request to `{url}` failed: {err}"
                            ))),
                        });
                    }
                };

                let status = resp.status();
                let headers = resp.headers().clone();
                let mut buf = Vec::new();
                loop {
                    match resp.chunk().await {
                        Ok(Some(chunk)) => {
                            if buf.len().saturating_add(chunk.len()) > MAX_GITHUB_RESPONSE_BYTES {
                                return Err(RetryAttemptError {
                                    retryable: false,
                                    retry_after_ms: None,
                                    outcome: Err(ForgeError::Transport(format!(
                                        "GitHub HTTP response from `{url}` exceeded {MAX_GITHUB_RESPONSE_BYTES} bytes"
                                    ))),
                                });
                            }
                            buf.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(err) => {
                            return Err(RetryAttemptError {
                                retryable: policy == RetryPolicy::IdempotentRead,
                                retry_after_ms: None,
                                outcome: Err(ForgeError::Transport(format!(
                                    "GitHub HTTP response body read from `{url}` failed: {err}"
                                ))),
                            });
                        }
                    }
                }
                let text = String::from_utf8_lossy(&buf).into_owned();

                let rate_limited = is_github_rate_limited(status, &headers, &text);
                let retryable = match policy {
                    RetryPolicy::Never => false,
                    RetryPolicy::RateLimitOnly => rate_limited,
                    RetryPolicy::IdempotentRead => rate_limited || status.is_server_error(),
                };
                if retryable {
                    let retry_after_ms = parse_retry_after_ms(&headers);
                    return Err(RetryAttemptError {
                        retryable: true,
                        retry_after_ms,
                        outcome: Ok((status, headers, text)),
                    });
                }

                Ok((status, headers, text))
            }
        })
        .retry(backoff)
        .when(|err: &RetryAttemptError| err.retryable)
        .adjust(|err: &RetryAttemptError, dur: Option<Duration>| {
            let default_delay = dur?;
            Some(match err.retry_after_ms {
                Some(ms) => Duration::from_millis(ms.min(MAX_RETRY_DELAY_MS)),
                None => default_delay,
            })
        })
        .await;

        match result {
            Ok(resp) => Ok(resp),
            Err(err) => err.outcome,
        }
    }

    /// Executes a conditional `GET` for `url` using per-URL ETag caching and RFC 8288
    /// `Link` pagination parsing with same-origin validation.
    async fn get_cached_page(
        &mut self,
        url: &str,
        pr_number: Option<u64>,
    ) -> Result<(String, Option<String>), ForgeError> {
        let cached_etag = self.cache.get(url).map(|c| c.etag.clone());
        let (status, headers, text) = self
            .send_request(
                Method::GET,
                url,
                None,
                cached_etag.as_deref(),
                RetryPolicy::IdempotentRead,
            )
            .await?;

        if status == StatusCode::NOT_MODIFIED {
            let cached = self.cache.get(url).ok_or_else(|| {
                ForgeError::Transport(format!("304 Not Modified for uncached URL `{url}`"))
            })?;
            return Ok((cached.body.clone(), cached.next_url.clone()));
        }

        if !status.is_success() {
            return Err(map_github_error(status, &headers, &text, pr_number));
        }

        let next_url = parse_next_link(&headers, &self.api_base)?;
        if let Some(etag) = header_str(&headers, ETAG) {
            self.cache.insert(
                url.to_string(),
                CachedPage {
                    etag,
                    body: text.clone(),
                    next_url: next_url.clone(),
                },
            );
        } else {
            self.cache.remove(url);
        }
        Ok((text, next_url))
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
            .send_request(
                Method::POST,
                &url,
                Some(&payload),
                None,
                RetryPolicy::RateLimitOnly,
            )
            .await?;
        if status == StatusCode::CREATED || status == StatusCode::OK {
            let mut pr: GhPullRequest = serde_json::from_str(&text).map_err(|e| {
                ForgeError::Transport(format!("invalid GitHub PR response JSON: {e}"))
            })?;
            if pr.head.sha.is_empty() {
                pr.head.sha = head_sha.to_string();
            }
            if let Some(etag) = header_str(&headers, ETAG) {
                let pr_url = self.repo_url(&format!("/pulls/{}", pr.number));
                self.cache.insert(
                    pr_url,
                    CachedPage {
                        etag,
                        body: text,
                        next_url: None,
                    },
                );
            }
            let expected_repo = format!("{}/{}", self.config.owner, self.config.repo);
            return Ok(pr.into_record(&[], Some(&expected_repo)));
        }
        Err(map_github_error(status, &headers, &text, None))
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
            .send_request(
                Method::PATCH,
                &url,
                Some(&payload),
                None,
                RetryPolicy::RateLimitOnly,
            )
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
                self.cache.insert(
                    url,
                    CachedPage {
                        etag,
                        body: text,
                        next_url: None,
                    },
                );
            } else {
                self.cache.remove(&url);
            }
            let reviews = self.fetch_reviews(number).await.unwrap_or_default();
            let expected_repo = format!("{}/{}", self.config.owner, self.config.repo);
            return Ok(pr.into_record(&reviews, Some(&expected_repo)));
        }
        Err(map_github_error(status, &headers, &text, Some(number)))
    }

    async fn get_pull_request(&mut self, number: u64) -> Result<PullRequestRecord, ForgeError> {
        let url = self.repo_url(&format!("/pulls/{number}"));
        let (body, _) = self.get_cached_page(&url, Some(number)).await?;
        let pr: GhPullRequest = serde_json::from_str(&body)
            .map_err(|e| ForgeError::Transport(format!("invalid GitHub PR JSON: {e}")))?;

        let reviews = if pr.merged || pr.state == "closed" {
            Vec::new()
        } else {
            self.fetch_reviews(number).await?
        };
        let expected_repo = format!("{}/{}", self.config.owner, self.config.repo);
        Ok(pr.into_record(&reviews, Some(&expected_repo)))
    }

    /// Fetches all pages of reviews for PR `#number`, caching and conditionally validating
    /// every page URL independently so updates on page 2+ are never masked by a `304` on page 1.
    ///
    /// Fails closed if pagination exceeds [`MAX_REVIEW_PAGES`] or cycles so later reviews are
    /// never silently truncated.
    async fn fetch_reviews(&mut self, number: u64) -> Result<Vec<GhReview>, ForgeError> {
        self.fetch_reviews_bounded(number, MAX_REVIEW_PAGES).await
    }

    async fn fetch_reviews_bounded(
        &mut self,
        number: u64,
        max_pages: usize,
    ) -> Result<Vec<GhReview>, ForgeError> {
        let mut all_reviews = Vec::new();
        let mut current_url = Some(self.repo_url(&format!("/pulls/{number}/reviews?per_page=100")));
        let mut seen_urls = BTreeSet::new();
        let mut page = 0usize;

        while let Some(url) = current_url {
            if !seen_urls.insert(url.clone()) {
                return Err(ForgeError::Transport(format!(
                    "GitHub PR #{number} review pagination cycle detected at `{url}`"
                )));
            }
            if page >= max_pages {
                return Err(ForgeError::Transport(format!(
                    "GitHub PR #{number} review pagination exceeded {max_pages} pages; refusing truncated review verdict"
                )));
            }
            page += 1;
            let (body, next_url) = self.get_cached_page(&url, Some(number)).await?;
            let page_reviews: Vec<GhReview> = serde_json::from_str(&body)
                .map_err(|e| ForgeError::Transport(format!("invalid GitHub reviews JSON: {e}")))?;
            all_reviews.extend(page_reviews);
            current_url = next_url;
        }
        Ok(all_reviews)
    }

    async fn fetch_repo_info(&mut self) -> Result<GhRepoInfo, ForgeError> {
        // Use conditional ETag caching (`get_cached_page`) rather than permanent caching so
        // repository `default_branch` or allowed merge-method changes take effect automatically.
        let url = self.repo_url("");
        let (body, _) = self.get_cached_page(&url, None).await?;
        serde_json::from_str(&body)
            .map_err(|e| ForgeError::Transport(format!("invalid GitHub repository JSON: {e}")))
    }

    async fn default_branch(&mut self) -> Result<String, ForgeError> {
        let info = self.fetch_repo_info().await?;
        let branch = info.default_branch.trim();
        if branch.is_empty() {
            return Err(ForgeError::Transport(
                "GitHub repository metadata omitted default_branch".to_string(),
            ));
        }
        Ok(branch.to_string())
    }

    async fn fetch_pr_head_sha(&mut self, number: u64) -> Result<String, ForgeError> {
        let pr_url = self.repo_url(&format!("/pulls/{number}"));
        let (body, _) = self.get_cached_page(&pr_url, Some(number)).await?;
        let pr: GhPullRequest = serde_json::from_str(&body)
            .map_err(|e| ForgeError::Transport(format!("invalid GitHub PR JSON: {e}")))?;
        Ok(pr.head.sha)
    }

    async fn post_comment(&self, number: u64, body: &str) -> Result<(), ForgeError> {
        let url = self.repo_url(&format!("/issues/{number}/comments"));
        let payload = json!({ "body": body });
        let (status, headers, text) = self
            .send_request(
                Method::POST,
                &url,
                Some(&payload),
                None,
                RetryPolicy::RateLimitOnly,
            )
            .await?;
        if status.is_success() {
            Ok(())
        } else {
            Err(map_github_error(status, &headers, &text, Some(number)))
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
        let (status, headers, text) = self
            .send_request(
                Method::POST,
                &check_url,
                Some(&Value::Object(check_body)),
                None,
                RetryPolicy::RateLimitOnly,
            )
            .await?;
        if status.is_success() {
            return Ok(());
        }
        if (status != StatusCode::FORBIDDEN || is_github_rate_limited(status, &headers, &text))
            && status != StatusCode::NOT_FOUND
        {
            return Err(map_github_error(status, &headers, &text, Some(number)));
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
        let (st2, headers2, text2) = self
            .send_request(
                Method::POST,
                &status_url,
                Some(&status_payload),
                None,
                RetryPolicy::RateLimitOnly,
            )
            .await?;
        if st2.is_success() {
            Ok(())
        } else {
            Err(map_github_error(st2, &headers2, &text2, Some(number)))
        }
    }

    async fn sync_pr_branch(
        &mut self,
        number: u64,
        target_branch: &str,
    ) -> Result<String, ForgeError> {
        /// Maximum refresh polls after GitHub's asynchronous `202 Accepted` branch update.
        const MAX_UPDATE_BRANCH_POLLS: u32 = 3;

        let pr_url = self.repo_url(&format!("/pulls/{number}"));
        let expected_repo = format!("{}/{}", self.config.owner, self.config.repo);
        // Always refresh PR metadata via conditional ETag GET before `PUT /update-branch` so
        // warm-but-stale cached PR snapshots cannot mask a `202 Accepted` async branch update or
        // a retargeted/fork/closed PR.
        let (pr_body, _) = self.get_cached_page(&pr_url, Some(number)).await?;
        let live_pr: GhPullRequest = serde_json::from_str(&pr_body)
            .map_err(|e| ForgeError::Transport(format!("invalid GitHub PR JSON: {e}")))?;
        let live_record = live_pr.into_record(&[], Some(&expected_repo));
        if live_record.is_fork {
            return Err(ForgeError::Conflict(format!(
                "refusing to update fork or unverifiable-repository PR #{number}"
            )));
        }
        if matches!(
            live_record.state,
            PullRequestState::Merged | PullRequestState::Closed
        ) {
            return Err(ForgeError::Conflict(format!(
                "refusing to update non-open PR #{number}"
            )));
        }
        if live_record.base_branch != target_branch {
            return Err(ForgeError::Conflict(format!(
                "PR #{number} base branch is `{}`, expected `{target_branch}`",
                live_record.base_branch
            )));
        }
        let prior_sha = Some(live_record.head_sha.clone());

        let url = self.repo_url(&format!("/pulls/{number}/update-branch"));
        let payload = json!({ "expected_head_sha": live_record.head_sha });
        let (status, headers, text) = self
            .send_request(Method::PUT, &url, Some(&payload), None, RetryPolicy::Never)
            .await?;
        if !status.is_success() {
            return Err(map_github_error(status, &headers, &text, Some(number)));
        }

        // Invalidate cached ETag and fetch fresh PR head SHA; when GitHub returns 202 Accepted,
        // poll until the reported head SHA advances past the pre-sync SHA or the poll cap elapses.
        self.cache.remove(&pr_url);
        let mut refreshed_sha = self.fetch_pr_head_sha(number).await?;
        if status == StatusCode::ACCEPTED {
            use backon::BackoffBuilder;
            let mut poll_backoff = ExponentialBuilder::default()
                .with_min_delay(Duration::from_millis(self.config.retry_base_ms.max(1)))
                .with_max_delay(Duration::from_millis(MAX_RETRY_DELAY_MS))
                .with_max_times(usize::try_from(MAX_UPDATE_BRANCH_POLLS).unwrap_or(3))
                .with_jitter()
                .build();
            while prior_sha
                .as_deref()
                .is_some_and(|prev| refreshed_sha == prev)
            {
                let Some(delay) = poll_backoff.next() else {
                    break;
                };
                tokio::time::sleep(delay).await;
                self.cache.remove(&pr_url);
                refreshed_sha = self.fetch_pr_head_sha(number).await?;
            }
            if prior_sha
                .as_deref()
                .is_some_and(|prev| refreshed_sha == prev)
            {
                // Poll budget elapsed with an unchanged head SHA: confirm via GitHub compare API
                // whether the PR branch already incorporates `target_branch` (`behind_by == 0`);
                // otherwise return a retryable Transport error so callers never certify an
                // unsynchronized tree.
                let encoded_base: String = target_branch
                    .chars()
                    .flat_map(|c| match c {
                        '%' => "%25".chars().collect::<Vec<_>>(),
                        '#' => "%23".chars().collect::<Vec<_>>(),
                        '?' => "%3F".chars().collect::<Vec<_>>(),
                        ' ' => "%20".chars().collect::<Vec<_>>(),
                        other => vec![other],
                    })
                    .collect();
                let compare_url =
                    self.repo_url(&format!("/compare/{encoded_base}...{refreshed_sha}"));
                let up_to_date = match self
                    .send_request(
                        Method::GET,
                        &compare_url,
                        None,
                        None,
                        RetryPolicy::IdempotentRead,
                    )
                    .await
                {
                    Ok((cmp_status, _, cmp_text)) if cmp_status.is_success() => {
                        #[derive(Deserialize)]
                        struct GhCompareStatus {
                            #[serde(default)]
                            behind_by: Option<u64>,
                        }
                        serde_json::from_str::<GhCompareStatus>(&cmp_text)
                            .ok()
                            .and_then(|c| c.behind_by)
                            == Some(0)
                    }
                    _ => false,
                };
                if !up_to_date {
                    return Err(ForgeError::Transport(format!(
                        "PR #{number} asynchronous branch sync against `{target_branch}` is still in progress (head remains `{refreshed_sha}`)"
                    )));
                }
            }
        }
        Ok(refreshed_sha)
    }

    async fn merge_pull_request_strict(
        &mut self,
        number: u64,
        expected_head_sha: &str,
    ) -> Result<String, ForgeError> {
        let merge_method = select_merge_method(self.fetch_repo_info().await.ok().as_ref());
        let url = self.repo_url(&format!("/pulls/{number}/merge"));
        let payload = json!({
            "sha": expected_head_sha,
            "merge_method": merge_method,
        });
        // Non-idempotent state mutation: never automatically retry `PUT /merge`.
        let (status, headers, text) = self
            .send_request(Method::PUT, &url, Some(&payload), None, RetryPolicy::Never)
            .await?;
        if status.is_success() {
            let pr_url = self.repo_url(&format!("/pulls/{number}"));
            self.cache.remove(&pr_url);
            let parsed: GhMergeResponse = serde_json::from_str(&text).map_err(|e| {
                ForgeError::Transport(format!("invalid GitHub merge response JSON: {e}"))
            })?;
            return Ok(parsed.sha);
        }
        Err(map_github_error(status, &headers, &text, Some(number)))
    }
}

#[derive(Debug, Clone, Deserialize)]
struct GhRepoInfo {
    #[serde(default)]
    default_branch: String,
    #[serde(default)]
    allow_merge_commit: Option<bool>,
    #[serde(default)]
    allow_squash_merge: Option<bool>,
    #[serde(default)]
    allow_rebase_merge: Option<bool>,
}

fn select_merge_method(info: Option<&GhRepoInfo>) -> &'static str {
    let Some(repo) = info else {
        return "merge";
    };
    if repo.allow_merge_commit != Some(false) {
        "merge"
    } else if repo.allow_squash_merge == Some(true) {
        "squash"
    } else if repo.allow_rebase_merge == Some(true) {
        "rebase"
    } else {
        "merge"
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
    merge_commit_sha: Option<String>,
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
    #[serde(default)]
    repo: Option<GhRepo>,
}

#[derive(Debug, Clone, Deserialize)]
struct GhRepo {
    #[serde(default)]
    full_name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct GhReview {
    #[serde(default)]
    state: String,
    #[serde(default)]
    commit_id: Option<String>,
    #[serde(default)]
    user: Option<GhUser>,
}

#[derive(Debug, Clone, Deserialize)]
struct GhUser {
    #[serde(default)]
    login: String,
    #[serde(rename = "type", default)]
    user_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GhMergeResponse {
    sha: String,
}

impl GhPullRequest {
    fn into_record(self, reviews: &[GhReview], expected_repo: Option<&str>) -> PullRequestRecord {
        let (state, approved_head_sha, approved_by) = derive_pr_state_and_approval(
            &self.state,
            self.merged,
            self.draft,
            &self.head.sha,
            reviews,
        );
        let head_full_name = self
            .head
            .repo
            .as_ref()
            .map(|r| r.full_name.trim())
            .filter(|s| !s.is_empty());
        let base_full_name = self
            .base
            .repo
            .as_ref()
            .map(|r| r.full_name.trim())
            .filter(|s| !s.is_empty());
        let is_fork = match (head_full_name, base_full_name) {
            (Some(head_name), Some(base_name)) => {
                let same_repo = head_name.eq_ignore_ascii_case(base_name);
                let matches_expected =
                    expected_repo.is_none_or(|exp| base_name.eq_ignore_ascii_case(exp.trim()));
                !(same_repo && matches_expected)
            }
            // Fail closed whenever repository ownership cannot be verified on both head and base.
            _ => true,
        };
        let merge_commit_sha = self
            .merge_commit_sha
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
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
            approved_head_sha,
            approved_by,
            is_fork,
            merge_commit_sha,
        }
    }
}

fn eligible_human_reviewer(user: Option<&GhUser>) -> Option<&str> {
    let user = user?;
    let login = user.login.trim();
    if login.is_empty() {
        return None;
    }
    if login.to_ascii_lowercase().ends_with("[bot]") {
        return None;
    }
    if let Some(kind) = user.user_type.as_deref().map(str::trim) {
        if !kind.is_empty() && !kind.eq_ignore_ascii_case("User") {
            return None;
        }
    }
    Some(login)
}

fn derive_pr_state_and_approval(
    state: &str,
    merged: bool,
    draft: bool,
    head_sha: &str,
    reviews: &[GhReview],
) -> (PullRequestState, Option<String>, Option<String>) {
    if merged {
        return (PullRequestState::Merged, None, None);
    }
    if state.eq_ignore_ascii_case("closed") {
        return (PullRequestState::Closed, None, None);
    }

    // Track the latest decisive review (`APPROVED` / `CHANGES_REQUESTED` / `DISMISSED`)
    // per reviewer login together with the reviewed `commit_id` and human eligibility.
    let mut latest_by_reviewer: BTreeMap<String, (&str, Option<&str>, Option<String>)> =
        BTreeMap::new();
    for (idx, rev) in reviews.iter().enumerate() {
        let s = rev.state.as_str();
        if !matches!(s, "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED") {
            continue;
        }
        let human_login = eligible_human_reviewer(rev.user.as_ref()).map(ToString::to_string);
        let reviewer_key = rev
            .user
            .as_ref()
            .map(|u| u.login.trim().to_string())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| format!("anon-{idx}"));
        let cid = rev
            .commit_id
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty());
        latest_by_reviewer.insert(reviewer_key, (s, cid, human_login));
    }

    if latest_by_reviewer
        .values()
        .any(|(s, _, _)| *s == "CHANGES_REQUESTED")
    {
        return (PullRequestState::ChangesRequested, None, None);
    }
    // A draft pull request cannot satisfy approval gates until marked ready for review,
    // and only identifiable eligible human reviewers (never bots or anonymous entries)
    // satisfy approval.
    if !draft
        && latest_by_reviewer
            .values()
            .any(|(s, _, human)| *s == "APPROVED" && human.is_some())
    {
        let head_approver = if head_sha.is_empty() {
            None
        } else {
            latest_by_reviewer.values().find_map(|(s, cid, human)| {
                if *s == "APPROVED" && *cid == Some(head_sha) {
                    human.clone()
                } else {
                    None
                }
            })
        };
        let approved_sha = head_approver.as_ref().map(|_| head_sha.to_string());
        return (PullRequestState::Approved, approved_sha, head_approver);
    }
    (PullRequestState::Open, None, None)
}

fn header_str(headers: &HeaderMap, key: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(key)
        .and_then(|v| v.to_str().ok())
        .map(String::from)
}

/// Detects GitHub primary (`429` or `403` with `x-ratelimit-remaining: 0`) and
/// secondary (`403` with `Retry-After` or secondary/abuse rate-limit error message)
/// rate limits.
fn is_github_rate_limited(status: StatusCode, headers: &HeaderMap, body: &str) -> bool {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return true;
    }
    if status != StatusCode::FORBIDDEN {
        return false;
    }
    if headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        == Some("0")
    {
        return true;
    }
    if headers.contains_key("retry-after") {
        return true;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("secondary rate limit")
        || lower.contains("api rate limit exceeded")
        || lower.contains("abuse detection")
}

/// A missing next link ends pagination. A malformed, ambiguous or cross-origin link
/// must fail the read because treating it as the last page hides later verdicts.
fn parse_next_link(headers: &HeaderMap, api_base: &Url) -> Result<Option<String>, ForgeError> {
    let invalid = || ForgeError::Transport("GitHub returned an invalid pagination link".into());
    let mut next = None;
    for value in headers.get_all("link") {
        let raw = value.to_str().map_err(|_| invalid())?;
        let links = parse_link_header::parse(raw).map_err(|_| invalid())?;
        for link in links {
            if link.rels().any(|rel| rel.eq_ignore_ascii_case("next")) {
                if next.is_some() || !is_same_origin(&link.uri, api_base) {
                    return Err(invalid());
                }
                next = Some(link.uri.to_string());
            }
        }
    }
    Ok(next)
}

fn is_same_origin(candidate: &Url, base: &Url) -> bool {
    candidate.scheme() == base.scheme()
        && candidate.host_str() == base.host_str()
        && candidate.port_or_known_default() == base.port_or_known_default()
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
                return Some(wait_ms);
            }
        }
    }
    // Consult `X-RateLimit-Reset` only when primary quota is actually exhausted
    // (`X-RateLimit-Remaining: 0`) so 5xx / secondary-403 retries use jittered backoff.
    let primary_exhausted = headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "0");
    if primary_exhausted {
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
    }
    None
}

fn map_github_error(
    status: StatusCode,
    headers: &HeaderMap,
    body: &str,
    number: Option<u64>,
) -> ForgeError {
    let msg = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(String::from))
        .unwrap_or_else(|| body.trim().to_string());
    if status.is_redirection() {
        return ForgeError::Transport(format!(
            "GitHub HTTP {} redirect refused to prevent credential leakage",
            status.as_u16()
        ));
    }
    if status == StatusCode::FORBIDDEN && is_github_rate_limited(status, headers, body) {
        return ForgeError::Transport(format!("GitHub HTTP 403 rate limited: {msg}"));
    }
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
        assert_eq!(
            parse_github_owner_repo("https://github.com/eulke/yunta.git?tab=code#readme"),
            Some(("eulke".to_string(), "yunta".to_string()))
        );
        assert_eq!(parse_github_owner_repo("file:///eulke/yunta"), None);
        assert_eq!(parse_github_owner_repo("ext::eulke/yunta"), None);
        assert_eq!(parse_github_owner_repo("not-a-repo"), None);
    }

    #[test]
    fn derives_pr_state_from_latest_reviewer_verdicts() {
        let rev = |login: &str, state: &str, commit_id: Option<&str>| GhReview {
            state: state.to_string(),
            commit_id: commit_id.map(String::from),
            user: Some(GhUser {
                login: login.to_string(),
                user_type: Some("User".to_string()),
            }),
        };
        assert_eq!(
            derive_pr_state_and_approval(
                "open",
                false,
                false,
                "sha-cur",
                &[rev("alice", "CHANGES_REQUESTED", Some("sha-cur"))]
            ),
            (PullRequestState::ChangesRequested, None, None)
        );
        // Alice later approves current head -> Approved with approved_head_sha + approved_by.
        assert_eq!(
            derive_pr_state_and_approval(
                "open",
                false,
                false,
                "sha-cur",
                &[
                    rev("alice", "CHANGES_REQUESTED", Some("sha-old")),
                    rev("alice", "APPROVED", Some("sha-cur")),
                ]
            ),
            (
                PullRequestState::Approved,
                Some("sha-cur".to_string()),
                Some("alice".to_string())
            )
        );
        // Stale approval on an earlier commit yields approved_head_sha = None so require_reapproval rejects it.
        assert_eq!(
            derive_pr_state_and_approval(
                "open",
                false,
                false,
                "sha-new",
                &[rev("alice", "APPROVED", Some("sha-old"))]
            ),
            (PullRequestState::Approved, None, None)
        );
        // Draft PR with approval review stays Open (never satisfies approval gates while draft).
        assert_eq!(
            derive_pr_state_and_approval(
                "open",
                false,
                true,
                "sha-cur",
                &[rev("alice", "APPROVED", Some("sha-cur"))]
            ),
            (PullRequestState::Open, None, None)
        );
        // Draft PR with requested changes still surfaces ChangesRequested.
        assert_eq!(
            derive_pr_state_and_approval(
                "open",
                false,
                true,
                "sha-cur",
                &[rev("alice", "CHANGES_REQUESTED", Some("sha-cur"))]
            ),
            (PullRequestState::ChangesRequested, None, None)
        );
        // Merged wins over closed and draft.
        assert_eq!(
            derive_pr_state_and_approval("closed", true, true, "sha-cur", &[]),
            (PullRequestState::Merged, None, None)
        );
        assert_eq!(
            derive_pr_state_and_approval("closed", false, true, "sha-cur", &[]),
            (PullRequestState::Closed, None, None)
        );
    }

    #[test]
    fn select_merge_method_respects_repository_capabilities() {
        assert_eq!(select_merge_method(None), "merge");
        assert_eq!(
            select_merge_method(Some(&GhRepoInfo {
                default_branch: "trunk".into(),
                allow_merge_commit: Some(false),
                allow_squash_merge: Some(true),
                allow_rebase_merge: Some(false),
            })),
            "squash"
        );
        assert_eq!(
            select_merge_method(Some(&GhRepoInfo {
                default_branch: "main".into(),
                allow_merge_commit: Some(false),
                allow_squash_merge: Some(false),
                allow_rebase_merge: Some(true),
            })),
            "rebase"
        );
        assert_eq!(
            select_merge_method(Some(&GhRepoInfo {
                default_branch: "main".into(),
                allow_merge_commit: Some(true),
                allow_squash_merge: Some(true),
                allow_rebase_merge: Some(true),
            })),
            "merge"
        );
    }

    #[tokio::test]
    async fn fetch_reviews_bounded_fails_closed_on_page_overflow_and_oversized_response_fails() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let path = req_line.split_whitespace().nth(1).unwrap_or("");
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0
                            || line.trim().is_empty()
                        {
                            break;
                        }
                    }
                    if path.contains("oversized") {
                        let chunk = vec![b'a'; 1024 * 1024];
                        let total = MAX_GITHUB_RESPONSE_BYTES + 1024 * 1024;
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                        );
                        let _ = w.write_all(hdr.as_bytes()).await;
                        for _ in 0..=(MAX_GITHUB_RESPONSE_BYTES / chunk.len()) {
                            if w.write_all(&chunk).await.is_err() {
                                break;
                            }
                        }
                        return;
                    }
                    let next_page = if path.contains("page=2") { 3 } else { 2 };
                    let link = format!(
                        "<http://{addr}/repos/o/r/pulls/1/reviews?per_page=100&page={next_page}>; rel=\"next\""
                    );
                    let body = "[]";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nLink: {link}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = w.write_all(resp.as_bytes()).await;
                });
            }
        });

        let api_base = Url::parse(&format!("http://{addr}")).unwrap();
        let mut client = AsyncGitHubClient {
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            api_base,
            config: GitHubForgeConfig::new("o", "r", "tok")
                .with_api_base_url(format!("http://{addr}"))
                .with_retries(0, 1),
            cache: PerUrlEtagCache::default(),
        };

        let overflow = client.fetch_reviews_bounded(1, 2).await.unwrap_err();
        assert!(
            matches!(overflow, ForgeError::Transport(ref m) if m.contains("exceeded 2 pages")),
            "pagination overflow must fail closed, got {overflow:?}"
        );

        let too_big = client
            .send_request(
                Method::GET,
                &format!("http://{addr}/oversized"),
                None,
                None,
                RetryPolicy::Never,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(too_big, ForgeError::Transport(ref m) if m.contains("exceeded")),
            "oversized response must fail closed, got {too_big:?}"
        );

        srv.abort();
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

        // `X-RateLimit-Reset` must be ignored when primary quota is NOT exhausted (`remaining != 0`).
        let distant_reset = (jiff::Timestamp::now().as_second() + 3600).to_string();
        let mut non_exhausted = HeaderMap::new();
        non_exhausted.insert("x-ratelimit-remaining", HeaderValue::from_static("4999"));
        non_exhausted.insert(
            "x-ratelimit-reset",
            HeaderValue::from_str(&distant_reset).expect("valid reset"),
        );
        assert_eq!(parse_retry_after_ms(&non_exhausted), None);

        // When primary quota IS exhausted (`remaining == 0`), `X-RateLimit-Reset` applies.
        non_exhausted.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        assert!(parse_retry_after_ms(&non_exhausted).is_some_and(|ms| ms >= 3_500_000));
    }

    #[test]
    fn parse_next_link_uses_rfc8288_and_enforces_same_origin() {
        let base = Url::parse("https://api.github.com").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "link",
            HeaderValue::from_static(
                r#"<https://api.github.com/meta>, <https://api.github.com/repos/a/b/pulls/1/reviews?page=2>; title="next, page"; rel="Next", <https://api.github.com/repos/a/b/pulls/1/reviews?page=5>; rel="last""#,
            ),
        );
        assert_eq!(
            parse_next_link(&headers, &base).unwrap().as_deref(),
            Some("https://api.github.com/repos/a/b/pulls/1/reviews?page=2")
        );

        let mut evil = HeaderMap::new();
        evil.insert(
            "link",
            HeaderValue::from_static(r#"<https://evil.example/steal?page=2>; rel="next""#),
        );
        assert!(
            parse_next_link(&evil, &base).is_err(),
            "cross-origin Link rel=next must be rejected to prevent Bearer token leakage"
        );
    }

    #[test]
    fn detects_secondary_403_rate_limits() {
        let mut with_retry_after = HeaderMap::new();
        with_retry_after.insert("retry-after", HeaderValue::from_static("1"));
        assert!(is_github_rate_limited(
            StatusCode::FORBIDDEN,
            &with_retry_after,
            r#"{"message":"You have exceeded a secondary rate limit"}"#,
        ));

        assert!(is_github_rate_limited(
            StatusCode::FORBIDDEN,
            &HeaderMap::new(),
            r#"{"message":"You have exceeded a secondary rate limit. Please wait."}"#,
        ));

        assert!(!is_github_rate_limited(
            StatusCode::FORBIDDEN,
            &HeaderMap::new(),
            r#"{"message":"Resource not accessible by personal access token"}"#,
        ));
    }

    #[test]
    fn github_reviews_reject_bots_and_anonymous_approvals_and_detect_forks() {
        let bot_only = vec![
            GhReview {
                state: "APPROVED".into(),
                commit_id: Some("sha-head".into()),
                user: Some(GhUser {
                    login: "dependabot[bot]".into(),
                    user_type: Some("Bot".into()),
                }),
            },
            GhReview {
                state: "APPROVED".into(),
                commit_id: Some("sha-head".into()),
                user: Some(GhUser {
                    login: "ci-automation".into(),
                    user_type: Some("Bot".into()),
                }),
            },
            GhReview {
                state: "APPROVED".into(),
                commit_id: Some("sha-head".into()),
                user: None,
            },
        ];
        assert_eq!(
            derive_pr_state_and_approval("open", false, false, "sha-head", &bot_only),
            (PullRequestState::Open, None, None),
            "bot and anonymous reviews must never produce human approval"
        );

        let human = vec![GhReview {
            state: "APPROVED".into(),
            commit_id: Some("sha-head".into()),
            user: Some(GhUser {
                login: "alice".into(),
                user_type: Some("User".into()),
            }),
        }];
        assert_eq!(
            derive_pr_state_and_approval("open", false, false, "sha-head", &human),
            (
                PullRequestState::Approved,
                Some("sha-head".into()),
                Some("alice".into())
            )
        );

        let fork_pr = GhPullRequest {
            number: 7,
            html_url: "https://github.com/org/repo/pull/7".into(),
            title: "Fork PR".into(),
            body: None,
            state: "open".into(),
            merged: false,
            merge_commit_sha: None,
            draft: false,
            head: GhRef {
                ref_name: "feat".into(),
                sha: "sha-head".into(),
                repo: Some(GhRepo {
                    full_name: "attacker/repo".into(),
                }),
            },
            base: GhRef {
                ref_name: "main".into(),
                sha: "sha-base".into(),
                repo: Some(GhRepo {
                    full_name: "org/repo".into(),
                }),
            },
        };
        assert!(fork_pr.into_record(&human, Some("org/repo")).is_fork);

        let deleted_fork_pr = GhPullRequest {
            number: 8,
            html_url: "https://github.com/org/repo/pull/8".into(),
            title: "Deleted fork PR".into(),
            body: None,
            state: "open".into(),
            merged: false,
            merge_commit_sha: None,
            draft: false,
            head: GhRef {
                ref_name: "feat".into(),
                sha: "sha-head".into(),
                repo: None,
            },
            base: GhRef {
                ref_name: "main".into(),
                sha: "sha-base".into(),
                repo: Some(GhRepo {
                    full_name: "org/repo".into(),
                }),
            },
        };
        assert!(
            deleted_fork_pr
                .into_record(&human, Some("org/repo"))
                .is_fork
        );

        let blank_head_repo_pr = GhPullRequest {
            number: 9,
            html_url: "https://github.com/org/repo/pull/9".into(),
            title: "Blank head repo PR".into(),
            body: None,
            state: "open".into(),
            merged: false,
            merge_commit_sha: None,
            draft: false,
            head: GhRef {
                ref_name: "feat".into(),
                sha: "sha-head".into(),
                repo: Some(GhRepo {
                    full_name: "   ".into(),
                }),
            },
            base: GhRef {
                ref_name: "main".into(),
                sha: "sha-base".into(),
                repo: Some(GhRepo {
                    full_name: "org/repo".into(),
                }),
            },
        };
        assert!(
            blank_head_repo_pr
                .into_record(&human, Some("org/repo"))
                .is_fork
        );

        let same_repo_merged = GhPullRequest {
            number: 10,
            html_url: "https://github.com/org/repo/pull/10".into(),
            title: "Same repo merged".into(),
            body: None,
            state: "closed".into(),
            merged: true,
            merge_commit_sha: Some("merge-commit-abc".into()),
            draft: false,
            head: GhRef {
                ref_name: "feat".into(),
                sha: "sha-head".into(),
                repo: Some(GhRepo {
                    full_name: "org/repo".into(),
                }),
            },
            base: GhRef {
                ref_name: "main".into(),
                sha: "sha-base".into(),
                repo: Some(GhRepo {
                    full_name: "org/repo".into(),
                }),
            },
        };
        let merged_rec = same_repo_merged.into_record(&human, Some("org/repo"));
        assert!(!merged_rec.is_fork);
        assert_eq!(
            merged_rec.merge_commit_sha.as_deref(),
            Some("merge-commit-abc")
        );
    }
}
