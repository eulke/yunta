//! Runnable HTTP webhook receiver and `events.since` polling server for `yunta bridge github`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use yunta_client::bridge::{
    code_items, execute_bridge_command, http_status_for_error, parse_written_command,
    refusal_to_tell, run_event_poller, written_command, BridgeCommand,
    MAX_BRIDGE_WEBHOOK_BODY_BYTES,
};
use yunta_client::http::HttpClient;
use yunta_domain::event::RunStatus;
use yunta_domain::id::RunId;
use yunta_domain::ingestion::{
    ContentTrust, WorkItemCallback, WorkItemEnvelope, WorkItemPayload, WorkItemPriority,
    WorkItemSource, WorkItemTarget, WorkItemTriggerActor,
};
use yunta_forge::port::ForgePort;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    Applied, DelegatedActor, IngestionSubmitParams, IngestionSubmitResult, RunIdParams,
    RunListParams, RunSyncParams,
};
use yunta_protocol::views::{Page, RunView};
use yunta_render::plan::lines_after_command;

use crate::{
    classify_github_trust, insert_bounded, parse_github_fingerprint, post_comment_async,
    prepare_github_public_event, verify_github_signature, GitHubBridgeConfig, GITHUB_BRIDGE_MARKER,
    MAX_GITHUB_CORRELATION_ENTRIES,
};

/// Retain 4096 recent webhook deliveries and outbound posts to bound replay state.
const MAX_SEEN_GITHUB_DELIVERIES: usize = 4_096;

/// Maximum pages scanned during terminal fallback `run.list(all: true)` recovery (`20` pages = `2000` runs).
const MAX_GITHUB_RECOVERY_PAGES: usize = 20;

/// Single-request snapshot size for non-terminal `run.list(all: false)` recovery (`2000` runs)
/// so active/stopped routing never suffers multi-page cursor drift under mutable `updated_at_ms`.
const MAX_GITHUB_NONTERMINAL_SNAPSHOT: usize = 2_000;

/// Bounded FIFO replay cache of processed deliveries and posted comments, optionally
/// persisted to disk so duplicate deliveries stay rejected across bridge restarts.
struct DeliveryReplayCache {
    order: VecDeque<String>,
    set: BTreeSet<String>,
    in_flight: BTreeSet<String>,
    store_path: Option<PathBuf>,
}

impl DeliveryReplayCache {
    fn from_lines(store_path: Option<PathBuf>, raw: Option<String>) -> Self {
        let mut cache = Self {
            order: VecDeque::new(),
            set: BTreeSet::new(),
            in_flight: BTreeSet::new(),
            store_path,
        };
        if let Some(raw) = raw {
            for line in raw.lines() {
                let id = line.trim();
                if !id.is_empty() && cache.set.insert(id.to_string()) {
                    cache.order.push_back(id.to_string());
                    if cache.order.len() > MAX_SEEN_GITHUB_DELIVERIES {
                        if let Some(oldest) = cache.order.pop_front() {
                            cache.set.remove(&oldest);
                        }
                    }
                }
            }
        }
        cache
    }

    async fn load_async(store_path: Option<PathBuf>) -> Self {
        let raw = match store_path.clone() {
            Some(path) => tokio::task::spawn_blocking(move || std::fs::read_to_string(path).ok())
                .await
                .ok()
                .flatten(),
            None => None,
        };
        Self::from_lines(store_path, raw)
    }

    /// Atomically reserves `delivery` for single-flight processing, returning `false`
    /// if `delivery` was already committed or is currently in flight.
    fn try_begin(&mut self, delivery: &str) -> bool {
        if self.set.contains(delivery) || self.in_flight.contains(delivery) {
            return false;
        }
        self.in_flight.insert(delivery.to_string());
        true
    }

    /// Releases an in-flight reservation on transient failure so retries remain possible.
    fn abort(&mut self, delivery: &str) {
        self.in_flight.remove(delivery);
    }

    /// Prepares the updated FIFO snapshot for async durable flushing without blocking the runtime.
    fn stage_commit(&self, delivery: &str) -> Option<(Option<PathBuf>, Vec<String>)> {
        if self.set.contains(delivery) {
            return None;
        }
        let mut next: Vec<String> = self.order.iter().cloned().collect();
        next.push(delivery.to_string());
        if next.len() > MAX_SEEN_GITHUB_DELIVERIES {
            let excess = next.len() - MAX_SEEN_GITHUB_DELIVERIES;
            next.drain(0..excess);
        }
        Some((self.store_path.clone(), next))
    }

    /// Finalizes `delivery` in memory after durable flush has completed.
    fn finish_commit(&mut self, delivery: String) {
        self.in_flight.remove(&delivery);
        if self.set.insert(delivery.clone()) {
            self.order.push_back(delivery);
            while self.order.len() > MAX_SEEN_GITHUB_DELIVERIES {
                if let Some(oldest) = self.order.pop_front() {
                    self.set.remove(&oldest);
                }
            }
        }
    }
}

fn flush_replay_store_blocking(path: &Path, entries: &[String]) -> Result<(), ProtocolError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| {
                ProtocolError::internal(format!(
                    "failed to create GitHub replay store dir {}: {e}",
                    parent.display()
                ))
            })?;
        }
    }
    let body = entries.join("\n");
    let tmp_path = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp_path).map_err(|e| {
        ProtocolError::internal(format!(
            "failed to create temp GitHub replay cache {}: {e}",
            tmp_path.display()
        ))
    })?;
    std::io::Write::write_all(&mut f, format!("{body}\n").as_bytes()).map_err(|e| {
        ProtocolError::internal(format!(
            "failed to write GitHub replay cache {}: {e}",
            tmp_path.display()
        ))
    })?;
    f.sync_all().map_err(|e| {
        ProtocolError::internal(format!(
            "failed to fsync GitHub replay cache {}: {e}",
            tmp_path.display()
        ))
    })?;
    drop(f);
    std::fs::rename(&tmp_path, path).map_err(|e| {
        ProtocolError::internal(format!(
            "failed to atomically replace GitHub replay cache {}: {e}",
            path.display()
        ))
    })?;
    #[cfg(unix)]
    {
        let parent_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let dir = std::fs::File::open(parent_dir).map_err(|e| {
            ProtocolError::internal(format!(
                "failed to open GitHub replay cache dir {}: {e}",
                parent_dir.display()
            ))
        })?;
        dir.sync_all().map_err(|e| {
            ProtocolError::internal(format!(
                "failed to fsync GitHub replay cache dir {}: {e}",
                parent_dir.display()
            ))
        })?;
    }
    Ok(())
}

struct BridgeState {
    config: GitHubBridgeConfig,
    client: Arc<HttpClient>,
    forge: Arc<dyn ForgePort>,
    /// Bounded bidirectional correlation between `(owner/repo, issue/PR number)` and Yunta runs.
    issue_to_run: Arc<Mutex<BTreeMap<(String, u64), RunId>>>,
    run_to_issue: Arc<Mutex<BTreeMap<RunId, u64>>>,
    seen_deliveries: Mutex<DeliveryReplayCache>,
    /// Serializes durable temp-file writes in `spawn_blocking` without holding `seen_deliveries`.
    replay_flush_lock: Mutex<()>,
}

impl BridgeState {
    async fn commit_delivery(&self, delivery: &str) -> Result<(), ProtocolError> {
        let _flush_guard = self.replay_flush_lock.lock().await;
        let staged = {
            let mut guard = self.seen_deliveries.lock().await;
            let s = guard.stage_commit(delivery);
            if s.is_none() {
                guard.finish_commit(delivery.to_string());
                return Ok(());
            }
            s
        };
        if let Some((Some(path), entries)) = staged {
            let flush_res =
                tokio::task::spawn_blocking(move || flush_replay_store_blocking(&path, &entries))
                    .await;
            match flush_res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    self.seen_deliveries.lock().await.abort(delivery);
                    return Err(err);
                }
                Err(join_err) => {
                    self.seen_deliveries.lock().await.abort(delivery);
                    return Err(ProtocolError::internal(format!(
                        "GitHub replay flush join error: {join_err}"
                    )));
                }
            }
        }
        self.seen_deliveries
            .lock()
            .await
            .finish_commit(delivery.to_string());
        Ok(())
    }

    async fn post_once(
        &self,
        identity: String,
        number: u64,
        comment: String,
    ) -> Result<(), ProtocolError> {
        let key = format!("comment/{identity}");
        if !self.seen_deliveries.lock().await.try_begin(&key) {
            return Ok(());
        }
        if let Err(error) = post_comment_async(&self.forge, number, comment).await {
            self.seen_deliveries.lock().await.abort(&key);
            return Err(error);
        }
        if let Err(error) = self.commit_delivery(&key).await {
            self.seen_deliveries.lock().await.finish_commit(key);
            return Err(error);
        }
        Ok(())
    }

    async fn record_correlation(&self, repo_k: String, number: u64, run_id: RunId) {
        insert_bounded(
            &mut *self.issue_to_run.lock().await,
            (repo_k, number),
            run_id.clone(),
            MAX_GITHUB_CORRELATION_ENTRIES,
        );
        insert_bounded(
            &mut *self.run_to_issue.lock().await,
            run_id,
            number,
            MAX_GITHUB_CORRELATION_ENTRIES,
        );
    }

    /// Caches a webhook lookup `(repo_k, lookup_number) -> run.id` without letting a PR number
    /// or foreign-repo fingerprint overwrite the originating issue stored in `run_to_issue`, and
    /// ranking `(Active > Stopped > Terminal, RunId)` so resumable stopped runs supersede terminal
    /// history while preserving concurrent newer mappings not observed in the scan.
    async fn record_lookup_correlation(
        &self,
        repo_k: String,
        lookup_number: u64,
        run: &RunView,
        observed_priorities: &BTreeMap<RunId, RunPriority>,
    ) -> RunId {
        if let Some((fp_repo, fp_issue)) = run
            .work_item_fingerprint
            .as_deref()
            .and_then(parse_github_fingerprint)
        {
            if fp_repo.eq_ignore_ascii_case(&repo_k) {
                let mut r2i = self.run_to_issue.lock().await;
                if !r2i.contains_key(&run.id) {
                    insert_bounded(
                        &mut r2i,
                        run.id.clone(),
                        fp_issue,
                        MAX_GITHUB_CORRELATION_ENTRIES,
                    );
                }
            }
        }
        let cand_prio = run_priority(run.status);
        let key = (repo_k, lookup_number);
        let mut i2r = self.issue_to_run.lock().await;
        if let Some(existing) = i2r.get(&key).cloned() {
            let should_replace = match observed_priorities.get(&existing) {
                Some(&existing_prio) => (cand_prio, &run.id) > (existing_prio, &existing),
                None => cand_prio == RunPriority::Active && existing < run.id,
            };
            if should_replace {
                insert_bounded(
                    &mut i2r,
                    key,
                    run.id.clone(),
                    MAX_GITHUB_CORRELATION_ENTRIES,
                );
                return run.id.clone();
            }
            return existing;
        }
        insert_bounded(
            &mut i2r,
            key,
            run.id.clone(),
            MAX_GITHUB_CORRELATION_ENTRIES,
        );
        run.id.clone()
    }
}

/// Running GitHub bridge server (webhook listener + background `events.since` poller).
pub struct GitHubBridgeServer {
    addr: SocketAddr,
    issue_to_run: Arc<Mutex<BTreeMap<(String, u64), RunId>>>,
    run_to_issue: Arc<Mutex<BTreeMap<RunId, u64>>>,
    shutdown_tx: watch::Sender<bool>,
    http_task: Option<JoinHandle<()>>,
    poll_task: Option<JoinHandle<()>>,
}

impl GitHubBridgeServer {
    /// Binds and starts the GitHub webhook listener and outbound event poller.
    ///
    /// Fails closed immediately if `config.webhook_secret` is empty.
    pub async fn bind(
        config: GitHubBridgeConfig,
        client: HttpClient,
        forge: Arc<dyn ForgePort>,
    ) -> Result<Self, ProtocolError> {
        if config.webhook_secret.trim().is_empty() {
            return Err(ProtocolError::invalid(
                "missing_webhook_secret",
                "GitHub bridge requires a non-empty webhook secret (`--webhook-secret` or `YUNTA_GITHUB_WEBHOOK_SECRET`)",
            ));
        }

        let listener = TcpListener::bind(config.listen).await.map_err(|e| {
            ProtocolError::internal(format!(
                "failed to bind GitHub bridge listener on {}: {e}",
                config.listen
            ))
        })?;
        let addr = listener.local_addr().map_err(|e| {
            ProtocolError::internal(format!("failed to read GitHub bridge local addr: {e}"))
        })?;

        let client_arc = Arc::new(client);
        let issue_to_run = Arc::new(Mutex::new(BTreeMap::new()));
        let run_to_issue = Arc::new(Mutex::new(BTreeMap::new()));
        let replay_cache = DeliveryReplayCache::load_async(config.replay_store_path.clone()).await;
        let state = Arc::new(BridgeState {
            config: config.clone(),
            client: Arc::clone(&client_arc),
            forge: Arc::clone(&forge),
            issue_to_run: Arc::clone(&issue_to_run),
            run_to_issue: Arc::clone(&run_to_issue),
            seen_deliveries: Mutex::new(replay_cache),
            replay_flush_lock: Mutex::new(()),
        });

        let app = Router::new()
            .route("/healthz", get(handle_healthz))
            .route("/webhook", post(handle_webhook))
            .route("/github/webhook", post(handle_webhook))
            .layer(DefaultBodyLimit::max(MAX_BRIDGE_WEBHOOK_BODY_BYTES))
            .with_state(Arc::clone(&state));

        let (shutdown_tx, mut http_shutdown_rx) = watch::channel(false);
        let poll_shutdown_rx = shutdown_tx.subscribe();

        let http_task = tokio::spawn(async move {
            let serve = axum::serve(listener, app).with_graceful_shutdown(async move {
                loop {
                    if *http_shutdown_rx.borrow() || http_shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            });
            if let Err(err) = serve.await {
                tracing::warn!(error = %err, "github bridge HTTP server exited with error");
            }
        });

        let poll_task = tokio::spawn(async move {
            run_event_poller(
                client_arc,
                config.reader_name,
                config.poll_interval,
                poll_shutdown_rx,
                move |ev| {
                    let state = Arc::clone(&state);
                    async move {
                        let prepared = prepare_github_public_event(
                            &state.client,
                            &ev,
                            &state.run_to_issue,
                            state.config.public_url.as_deref(),
                            state.config.configured_repo.as_deref(),
                        )
                        .await?;
                        if let Some((number, comment)) = prepared {
                            state
                                .post_once(
                                    format!("{}/{}", ev.run_id, ev.position),
                                    number,
                                    comment,
                                )
                                .await?;
                        }
                        Ok(())
                    }
                },
                |stage, pos, err| {
                    tracing::warn!(
                        stage = ?stage,
                        position = ?pos,
                        error = %err,
                        "github bridge event poller error"
                    );
                },
            )
            .await;
        });

        Ok(Self {
            addr,
            issue_to_run,
            run_to_issue,
            shutdown_tx,
            http_task: Some(http_task),
            poll_task: Some(poll_task),
        })
    }

    /// Associates `repo_full_name` (`owner/repo`) and issue/PR `number` with `run_id`
    /// in the bounded correlation maps.
    pub async fn associate_issue(&self, repo_full_name: &str, number: u64, run_id: RunId) {
        let rk = repo_full_name.trim().to_ascii_lowercase();
        insert_bounded(
            &mut *self.issue_to_run.lock().await,
            (rk, number),
            run_id.clone(),
            MAX_GITHUB_CORRELATION_ENTRIES,
        );
        insert_bounded(
            &mut *self.run_to_issue.lock().await,
            run_id,
            number,
            MAX_GITHUB_CORRELATION_ENTRIES,
        );
    }

    /// Returns the bound HTTP socket address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Gracefully stops both the HTTP webhook listener and the background event poller.
    pub async fn stop(mut self) {
        // best-effort: signal background tasks to exit cleanly.
        let _ = self.shutdown_tx.send(true);
        if let Some(h) = self.http_task.take() {
            // best-effort: wait for webhook server drain.
            let _ = h.await;
        }
        if let Some(h) = self.poll_task.take() {
            // best-effort: wait for event poller exit.
            let _ = h.await;
        }
    }
}

impl Drop for GitHubBridgeServer {
    fn drop(&mut self) {
        // best-effort: notify background tasks if server is dropped without explicit stop().
        let _ = self.shutdown_tx.send(true);
        if let Some(h) = self.http_task.take() {
            h.abort();
        }
        if let Some(h) = self.poll_task.take() {
            h.abort();
        }
    }
}

/// Runs the GitHub bridge server until `shutdown_rx` signals `true`.
pub async fn run_github_bridge_server(
    config: GitHubBridgeConfig,
    client: HttpClient,
    forge: Arc<dyn ForgePort>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), ProtocolError> {
    let srv = GitHubBridgeServer::bind(config, client, forge).await?;
    tracing::info!(listen = %srv.local_addr(), "yunta GitHub bridge started");
    loop {
        if *shutdown_rx.borrow() || shutdown_rx.changed().await.is_err() {
            break;
        }
    }
    srv.stop().await;
    Ok(())
}

async fn handle_healthz() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "bridge": "github" })),
    )
}

async fn handle_webhook(
    State(state): State<Arc<BridgeState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let sig = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !verify_github_signature(&state.config.webhook_secret, &body, sig) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid_signature" })),
        )
            .into_response();
    }

    let event_type = headers
        .get("x-github-event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let delivery_id = headers
        .get("x-github-delivery")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    if event_type == "ping" {
        return (StatusCode::OK, Json(json!({ "ok": true, "event": "ping" }))).into_response();
    }

    match dispatch_github_webhook(&state, event_type, delivery_id.as_deref(), &body).await {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(err) => {
            let status = http_status_for_error(err.code);
            (status, Json(json!({ "error": err }))).into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
struct GhRepository {
    full_name: Option<String>,
    name: Option<String>,
    owner: Option<GhActor>,
}

#[derive(Debug, Deserialize)]
struct GhActor {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    login: String,
    #[serde(rename = "type", default)]
    actor_type: Option<String>,
}

impl GhActor {
    fn account_id(&self) -> String {
        if !self.login.trim().is_empty() {
            self.login.clone()
        } else if let Some(id) = self.id {
            id.to_string()
        } else {
            "unknown".to_string()
        }
    }

    fn is_bot(&self, bot_account_id: &str) -> bool {
        if self.login == bot_account_id {
            return true;
        }
        if let Some(id) = self.id {
            if id.to_string() == bot_account_id {
                return true;
            }
        }
        self.actor_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("bot"))
            && self.login.eq_ignore_ascii_case(bot_account_id)
    }
}

#[derive(Debug, Deserialize)]
struct GhLabel {
    name: String,
}

#[derive(Debug, Deserialize)]
struct GhIssue {
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    author_association: String,
    #[serde(default)]
    labels: Vec<GhLabel>,
    #[serde(default)]
    pull_request: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct GhComment {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    author_association: String,
    user: Option<GhActor>,
}

#[derive(Debug, Deserialize)]
struct GhPullRequestHead {
    #[serde(default)]
    repo: Option<GhPrRepo>,
}

#[derive(Debug, Deserialize)]
struct GhPrRepo {
    #[serde(default)]
    full_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GhPullRequest {
    number: u64,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    head: Option<GhPullRequestHead>,
    #[serde(default)]
    base: Option<GhPullRequestHead>,
}

#[derive(Debug, Deserialize)]
struct GhWebhookPayload {
    #[serde(default)]
    action: String,
    repository: Option<GhRepository>,
    sender: Option<GhActor>,
    issue: Option<GhIssue>,
    comment: Option<GhComment>,
    label: Option<GhLabel>,
    pull_request: Option<GhPullRequest>,
}

fn validate_owner_repo(
    repo: Option<&GhRepository>,
    configured_repo: Option<&str>,
) -> Result<(String, String), ProtocolError> {
    let Some(r) = repo else {
        return Err(ProtocolError::invalid(
            "missing_repository",
            "GitHub webhook payload missing `repository`",
        ));
    };
    let parsed = if let Some(ref full) = r.full_name {
        full.split_once('/')
            .map(|(o, n)| (o.trim().to_string(), n.trim().to_string()))
            .filter(|(o, n)| !o.is_empty() && !n.is_empty())
    } else {
        let owner = r
            .owner
            .as_ref()
            .map(|a| a.login.trim().to_string())
            .filter(|s| !s.is_empty());
        let name = r
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        owner.zip(name)
    };
    let Some((owner, name)) = parsed else {
        return Err(ProtocolError::invalid(
            "invalid_repository",
            "GitHub webhook `repository` must include non-empty owner and name",
        ));
    };
    if let Some(expected) = configured_repo.map(str::trim).filter(|s| !s.is_empty()) {
        if !repo_key(&owner, &name).eq_ignore_ascii_case(expected) {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("repository_mismatch"),
                format!(
                    "GitHub webhook repository `{owner}/{name}` does not match configured `{expected}`"
                ),
            ));
        }
    }
    Ok((owner, name))
}

fn extract_run_marker(text: &str) -> Option<RunId> {
    let prefix = "<!-- yunta:run=";
    let start = text.find(prefix)? + prefix.len();
    let rest = text.get(start..)?;
    let end = rest.find("-->")?;
    RunId::parse(rest.get(..end)?.trim()).ok()
}

fn repo_key(owner: &str, repo: &str) -> String {
    format!("{owner}/{repo}").to_ascii_lowercase()
}

fn pr_matches_repo_and_number(
    pr: &yunta_protocol::views::PullRequestView,
    expected_repo_key: &str,
    number: u64,
) -> bool {
    if pr.number != number {
        return false;
    }
    let Ok(url) = url::Url::parse(&pr.url) else {
        return false;
    };
    let mut segs = url.path_segments().into_iter().flatten();
    let (Some(o), Some(r)) = (segs.next(), segs.next()) else {
        return false;
    };
    format!("{o}/{r}").eq_ignore_ascii_case(expected_repo_key)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RunPriority {
    Terminal = 0,
    Stopped = 1,
    Active = 2,
}

fn run_priority(status: RunStatus) -> RunPriority {
    match status {
        RunStatus::Running | RunStatus::Waiting => RunPriority::Active,
        RunStatus::Stopped => RunPriority::Stopped,
        _ => RunPriority::Terminal,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LookupMatchMode {
    /// Issue or PR comments may target a run correlated by recorded PR or originating fingerprint.
    IssueOrPr,
    /// `pull_request` synchronization requires a recorded `run.pull_request` owned by that PR.
    RecordedPrOnly,
}

fn run_matches_mode(
    run: &RunView,
    expected_repo_key: &str,
    number: u64,
    mode: LookupMatchMode,
) -> bool {
    if run
        .pull_request
        .as_ref()
        .is_some_and(|pr| pr_matches_repo_and_number(pr, expected_repo_key, number))
    {
        return true;
    }
    if mode == LookupMatchMode::RecordedPrOnly {
        return false;
    }
    run.work_item_fingerprint
        .as_deref()
        .and_then(parse_github_fingerprint)
        .is_some_and(|(rk, n)| n == number && rk.eq_ignore_ascii_case(expected_repo_key))
}

fn record_run_observation(obs: &mut BTreeMap<RunId, RunView>, run: RunView) {
    match obs.get(&run.id) {
        Some(prev) if prev.progress() > run.progress() => {}
        _ => {
            obs.insert(run.id.clone(), run);
        }
    }
}

async fn resolve_run_for_issue_or_pr(
    state: &BridgeState,
    owner: &str,
    repo: &str,
    number: u64,
    body_hint: Option<&str>,
    mode: LookupMatchMode,
) -> Result<Option<RunId>, ProtocolError> {
    let rk = repo_key(owner, repo);
    let mut obs: BTreeMap<RunId, RunView> = BTreeMap::new();
    let mut explicit_cache_id: Option<RunId> = None;
    let cached = state
        .issue_to_run
        .lock()
        .await
        .get(&(rk.clone(), number))
        .cloned();
    if let Some(id) = cached {
        match state
            .client
            .call::<_, RunView>("run.get", &RunIdParams { run_id: id.clone() })
            .await
        {
            Ok(run) => {
                let cache_matches = match mode {
                    LookupMatchMode::IssueOrPr => {
                        explicit_cache_id = Some(run.id.clone());
                        true
                    }
                    LookupMatchMode::RecordedPrOnly => run_matches_mode(&run, &rk, number, mode),
                };
                if cache_matches {
                    record_run_observation(&mut obs, run);
                }
            }
            Err(err) if err.code == ErrorCode::NotFound => {
                let mut i2r = state.issue_to_run.lock().await;
                if i2r.get(&(rk.clone(), number)) == Some(&id) {
                    i2r.remove(&(rk.clone(), number));
                }
            }
            Err(err) => return Err(err),
        }
    }
    if let Some(hint) = body_hint {
        if let Some(id) = extract_run_marker(hint) {
            let verified = state
                .client
                .call::<_, RunView>("run.get", &RunIdParams { run_id: id.clone() })
                .await
                .ok();
            if let Some(run) = verified.filter(|run| run_matches_mode(run, &rk, number, mode)) {
                record_run_observation(&mut obs, run);
            }
        }
    }

    // Fetch all non-terminal runs (`Running`, `Waiting`, `Stopped`) in one atomic snapshot so
    // mutable `updated_at_ms` ordering cannot drop a run across pagination cursors and large
    // terminal history never blocks active routing.
    let nonterminal_page: Page<RunView> = state
        .client
        .call(
            "run.list",
            &RunListParams {
                cursor: None,
                limit: Some(MAX_GITHUB_NONTERMINAL_SNAPSHOT),
                all: false,
                project: None,
            },
        )
        .await?;
    if nonterminal_page.next_cursor.is_some() {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("github_recovery_truncated"),
            format!(
                "GitHub non-terminal run snapshot exceeded {MAX_GITHUB_NONTERMINAL_SNAPSHOT} live runs"
            ),
        ));
    }
    let mut nonterminal_ids = BTreeSet::new();
    for run in nonterminal_page.items {
        nonterminal_ids.insert(run.id.clone());
        record_run_observation(&mut obs, run);
    }

    // If an initially non-terminal run from `run.get` disappeared from the complete non-terminal
    // snapshot, it transitioned to a terminal state between calls; re-fetch so stale active
    // status never outranks a genuinely active run.
    let stale_nonterminal_ids: Vec<RunId> = obs
        .values()
        .filter(|run| {
            run_priority(run.status) != RunPriority::Terminal && !nonterminal_ids.contains(&run.id)
        })
        .map(|run| run.id.clone())
        .collect();
    for rid in stale_nonterminal_ids {
        match state
            .client
            .call::<_, RunView>(
                "run.get",
                &RunIdParams {
                    run_id: rid.clone(),
                },
            )
            .await
        {
            Ok(fresh) => record_run_observation(&mut obs, fresh),
            Err(err) if err.code == ErrorCode::NotFound => {
                obs.remove(&rid);
                let mut i2r = state.issue_to_run.lock().await;
                if i2r.get(&(rk.clone(), number)) == Some(&rid) {
                    i2r.remove(&(rk.clone(), number));
                }
            }
            Err(err) => return Err(err),
        }
    }

    let select_best = |obs: &BTreeMap<RunId, RunView>| -> Option<RunView> {
        let mut best: Option<&RunView> = None;
        for run in obs.values() {
            let matches = run_matches_mode(run, &rk, number, mode)
                || (mode == LookupMatchMode::IssueOrPr
                    && explicit_cache_id.as_ref() == Some(&run.id));
            if !matches {
                continue;
            }
            let prio = run_priority(run.status);
            let better = match best {
                None => true,
                Some(cur) => (prio, &run.id) > (run_priority(cur.status), &cur.id),
            };
            if better {
                best = Some(run);
            }
        }
        best.cloned()
    };

    let mut best_match = select_best(&obs);

    // Consult terminal history only when no active or stopped run matched in the non-terminal snapshot.
    if best_match
        .as_ref()
        .is_none_or(|run| run_priority(run.status) == RunPriority::Terminal)
    {
        let mut cursor: Option<String> = None;
        let mut exhausted = false;
        for _ in 0..MAX_GITHUB_RECOVERY_PAGES {
            let page: Page<RunView> = state
                .client
                .call(
                    "run.list",
                    &RunListParams {
                        cursor: cursor.clone(),
                        limit: Some(100),
                        all: true,
                        project: None,
                    },
                )
                .await?;
            for run in page.items {
                record_run_observation(&mut obs, run);
            }
            if page.next_cursor.is_none() {
                exhausted = true;
                break;
            }
            cursor = page.next_cursor;
        }
        if !exhausted {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("github_recovery_truncated"),
                format!(
                    "GitHub run recovery exceeded {MAX_GITHUB_RECOVERY_PAGES} pages before scanning all runs"
                ),
            ));
        }
        best_match = select_best(&obs);
    }

    let observed_priorities: BTreeMap<RunId, RunPriority> = obs
        .iter()
        .map(|(rid, run)| (rid.clone(), run_priority(run.status)))
        .collect();
    if let Some(run) = best_match {
        if mode == LookupMatchMode::RecordedPrOnly {
            return Ok(Some(run.id));
        }
        let selected = state
            .record_lookup_correlation(rk, number, &run, &observed_priorities)
            .await;
        return Ok(Some(selected));
    }
    Ok(None)
}

async fn pr_is_from_fork(forge: &Arc<dyn ForgePort>, pr_number: u64) -> bool {
    let f = Arc::clone(forge);
    match tokio::task::spawn_blocking(move || f.get_pull_request(pr_number)).await {
        Ok(Ok(pr)) => pr.is_fork,
        // Fail closed as ExternalUntrusted when the forge cannot verify PR head/base repo.
        _ => true,
    }
}

/// Comments what became of the `command` of the comment `source`, once, on the issue or pull
/// request the person wrote it on. The webhook does not wait for it: GitHub gives a webhook ten
/// seconds, and a rate limit can hold a comment for a minute. The command is settled by then, so
/// a comment GitHub does not take is only logged.
fn comment_outcome(
    state: &Arc<BridgeState>,
    number: u64,
    source: &str,
    command: &str,
    outcome: Result<&Applied, &ProtocolError>,
) {
    let lines = lines_after_command(command, outcome);
    if lines.is_empty() {
        return;
    }
    let items = code_items(&lines);
    let comment =
        crate::decorate_github_comment(items.trim_end(), None, crate::GITHUB_COMMENT_LIMIT);
    let identity = format!("answer/{number}/{source}");
    let state = Arc::clone(state);
    tokio::spawn(async move {
        if let Err(err) = state.post_once(identity, number, comment).await {
            tracing::warn!(number, error = %err, "failed to comment what became of a command");
        }
    });
}

/// A command a person wrote in a comment on an issue or a pull request.
struct CommentCommand<'a> {
    owner: &'a str,
    repo: &'a str,
    issue: &'a GhIssue,
    comment: &'a GhComment,
    /// The line of the comment that gives it.
    written: &'a str,
    delivery_id: Option<&'a str>,
    person: &'a DelegatedActor,
}

/// What a [`CommentCommand`] that is not refused came to.
enum Relayed {
    /// `/yunta run` asked for a run.
    Submitted(IngestionSubmitResult),
    /// A note goes on after its line, so nothing was added: the rest would be lost.
    NoteOfSeveralLines,
    Ran {
        run_id: RunId,
        applied: Applied,
    },
}

async fn relay_command(
    state: &Arc<BridgeState>,
    command: &CommentCommand<'_>,
) -> Result<Relayed, ProtocolError> {
    let CommentCommand {
        owner,
        repo,
        issue,
        comment,
        written,
        person,
        ..
    } = *command;
    let cmd = parse_written_command(written)?;
    if let BridgeCommand::Run { workflow, prompt } = cmd {
        let submitted = submit_run(state, command, workflow, prompt).await?;
        return Ok(Relayed::Submitted(submitted));
    }
    let run = resolve_run_for_issue_or_pr(
        state,
        owner,
        repo,
        issue.number,
        issue.body.as_deref(),
        LookupMatchMode::IssueOrPr,
    );
    let run_id = run.await?.ok_or_else(|| {
        let number = issue.number;
        ProtocolError::new(
            ErrorCode::NotFound,
            Some("run_not_found"),
            format!("no Yunta run belongs to `{owner}/{repo}#{number}`"),
        )
    })?;
    if matches!(cmd, BridgeCommand::Note { .. }) && comment.body.trim().contains(['\r', '\n']) {
        return Ok(Relayed::NoteOfSeveralLines);
    }
    let person = Some(person.clone());
    let applied = execute_bridge_command(&state.client, &run_id, cmd, person, None).await?;
    Ok(Relayed::Ran { run_id, applied })
}

async fn submit_run(
    state: &Arc<BridgeState>,
    command: &CommentCommand<'_>,
    workflow: Option<String>,
    prompt: Option<String>,
) -> Result<IngestionSubmitResult, ProtocolError> {
    let CommentCommand {
        owner,
        repo,
        issue,
        comment,
        delivery_id,
        person,
        ..
    } = *command;
    let from_fork = if issue.pull_request.is_some() {
        pr_is_from_fork(&state.forge, issue.number).await
    } else {
        false
    };
    let issue_trust = classify_github_trust(&issue.author_association, from_fork);
    let comment_trust = classify_github_trust(&comment.author_association, from_fork);
    let content_trust =
        if issue_trust == ContentTrust::Internal && comment_trust == ContentTrust::Internal {
            ContentTrust::Internal
        } else {
            ContentTrust::ExternalUntrusted
        };
    let wf = workflow.unwrap_or_else(|| state.config.default_workflow.clone());
    let body_md = prompt.unwrap_or_else(|| issue.body.clone().unwrap_or_default());
    let labels: Vec<String> = issue.labels.iter().map(|l| l.name.clone()).collect();
    let external_id = format!("{owner}/{repo}#{}", issue.number);
    let event_suffix = comment
        .id
        .map(|id| format!("comment-{id}"))
        .or_else(|| delivery_id.map(ToString::to_string))
        .unwrap_or_else(|| "comment".to_string());
    let envelope = WorkItemEnvelope {
        source: WorkItemSource::Github,
        external_id: external_id.clone(),
        fingerprint: WorkItemEnvelope::github_fingerprint(owner, repo, issue.number),
        idempotency_key: format!("github:{external_id}:{event_suffix}"),
        target: WorkItemTarget {
            workspace: None,
            work_item: None,
            project_id: state.config.default_project_id.clone(),
            workflow: wf,
            priority: WorkItemPriority::default(),
        },
        trigger_actor: WorkItemTriggerActor {
            external_account_id: person.external_account_id.clone(),
        },
        content_trust,
        payload: WorkItemPayload {
            title: issue.title.clone(),
            body_markdown: body_md,
            issue_type: Some(
                if issue.pull_request.is_some() {
                    "PullRequest"
                } else {
                    "Issue"
                }
                .to_string(),
            ),
            labels,
            acceptance_criteria: Vec::new(),
            artifacts: Vec::new(),
        },
        callback: Some(WorkItemCallback {
            bridge: state.config.reader_name.clone(),
            thread_ref: external_id,
        }),
    };
    let res: IngestionSubmitResult = state
        .client
        .call(
            "ingestion.submit",
            &IngestionSubmitParams {
                envelope,
                cooldown_ms: None,
            },
        )
        .await?;
    if let Some(ref run_id) = res.run_id {
        state
            .record_correlation(repo_key(owner, repo), issue.number, run_id.clone())
            .await;
    }
    Ok(res)
}

async fn dispatch_github_webhook(
    state: &Arc<BridgeState>,
    event_type: &str,
    delivery_id: Option<&str>,
    body: &[u8],
) -> Result<Value, ProtocolError> {
    let payload: GhWebhookPayload = serde_json::from_slice(body).map_err(|e| {
        ProtocolError::invalid(
            "invalid_payload",
            format!("malformed GitHub webhook JSON: {e}"),
        )
    })?;

    let delivery = delivery_id.map(str::trim).filter(|s| !s.is_empty());
    if delivery.is_some_and(|id| id.starts_with("comment/")) {
        return Err(ProtocolError::invalid(
            "invalid_delivery_id",
            "Use the GitHub webhook delivery identifier.",
        ));
    }
    if matches!(event_type, "pull_request" | "pull_request_review") && delivery.is_none() {
        return Err(ProtocolError::invalid(
            "missing_delivery_id",
            "GitHub pull_request webhook requires a non-empty X-GitHub-Delivery header",
        ));
    }

    if payload
        .sender
        .as_ref()
        .is_some_and(|s| s.is_bot(&state.config.bot_account_id))
    {
        return Ok(json!({ "ok": true, "ignored": "bot_sender" }));
    }

    let (owner, repo) = validate_owner_repo(
        payload.repository.as_ref(),
        state.config.configured_repo.as_deref(),
    )?;

    let tracked_delivery = matches!(
        event_type,
        "issues" | "issue_comment" | "pull_request" | "pull_request_review"
    )
    .then_some(delivery)
    .flatten();

    if let Some(deliv) = tracked_delivery {
        if !state.seen_deliveries.lock().await.try_begin(deliv) {
            return Err(ProtocolError::new(
                ErrorCode::Conflict,
                Some("duplicate_webhook_delivery"),
                format!("GitHub delivery `{deliv}` was already processed or is in flight"),
            ));
        }
    }

    let result =
        dispatch_github_event_inner(state, event_type, delivery, &owner, &repo, payload).await;

    match (tracked_delivery, result) {
        (Some(deliv), Ok(val)) => {
            state.commit_delivery(deliv).await?;
            Ok(val)
        }
        (Some(deliv), Err(err)) => {
            state.seen_deliveries.lock().await.abort(deliv);
            Err(err)
        }
        (None, res) => res,
    }
}

async fn dispatch_github_event_inner(
    state: &Arc<BridgeState>,
    event_type: &str,
    delivery_id: Option<&str>,
    owner: &str,
    repo: &str,
    payload: GhWebhookPayload,
) -> Result<Value, ProtocolError> {
    match event_type {
        "issues" => {
            let Some(issue) = payload.issue else {
                return Ok(json!({ "ok": true, "ignored": "missing_issue" }));
            };
            let issue_body = issue.body.as_deref().unwrap_or("");
            if issue_body.contains(GITHUB_BRIDGE_MARKER) {
                return Ok(json!({ "ok": true, "ignored": "bridge_marker" }));
            }
            let server_routed_issue = state.config.trigger_label.trim().is_empty()
                && matches!(payload.action.as_str(), "opened" | "labeled")
                && matches!(
                    state
                        .client
                        .call::<_, bool>("workspace.enabled", &json!({}))
                        .await,
                    Ok(true)
                );
            let trigger_matched = server_routed_issue
                || match payload.action.as_str() {
                    "labeled" => payload
                        .label
                        .as_ref()
                        .is_some_and(|l| l.name.eq_ignore_ascii_case(&state.config.trigger_label)),
                    "opened" => issue
                        .labels
                        .iter()
                        .any(|l| l.name.eq_ignore_ascii_case(&state.config.trigger_label)),
                    _ => false,
                };
            if !trigger_matched {
                return Ok(json!({ "ok": true, "ignored": "untriggered_issue_action" }));
            }

            let sender_id = payload
                .sender
                .as_ref()
                .map_or_else(|| "unknown".to_string(), GhActor::account_id);
            let labels: Vec<String> = issue.labels.iter().map(|l| l.name.clone()).collect();
            let content_trust = classify_github_trust(&issue.author_association, false);
            let external_id = format!("{owner}/{repo}#{}", issue.number);
            let delivery_suffix = delivery_id.unwrap_or("no-delivery");
            let envelope = WorkItemEnvelope {
                source: WorkItemSource::Github,
                external_id: external_id.clone(),
                fingerprint: WorkItemEnvelope::github_fingerprint(owner, repo, issue.number),
                idempotency_key: format!("github:{external_id}:{delivery_suffix}"),
                target: WorkItemTarget {
                    workspace: None,
                    work_item: None,
                    project_id: state.config.default_project_id.clone(),
                    workflow: state.config.default_workflow.clone(),
                    priority: WorkItemPriority::default(),
                },
                trigger_actor: WorkItemTriggerActor {
                    external_account_id: sender_id,
                },
                content_trust,
                payload: WorkItemPayload {
                    title: issue.title,
                    body_markdown: issue_body.to_string(),
                    issue_type: Some("Issue".to_string()),
                    labels,
                    acceptance_criteria: Vec::new(),
                    artifacts: Vec::new(),
                },
                callback: Some(WorkItemCallback {
                    bridge: state.config.reader_name.clone(),
                    thread_ref: external_id,
                }),
            };
            let res: IngestionSubmitResult = state
                .client
                .call(
                    "ingestion.submit",
                    &IngestionSubmitParams {
                        envelope,
                        cooldown_ms: None,
                    },
                )
                .await?;
            if let Some(ref run_id) = res.run_id {
                state
                    .record_correlation(repo_key(owner, repo), issue.number, run_id.clone())
                    .await;
            }
            Ok(json!({ "ok": true, "ingested": res }))
        }
        "issue_comment" => {
            if payload.action != "created" {
                return Ok(json!({ "ok": true, "ignored": "non_created_comment" }));
            }
            let (Some(issue), Some(comment)) = (payload.issue, payload.comment) else {
                return Ok(json!({ "ok": true, "ignored": "missing_comment" }));
            };
            if comment.body.contains(GITHUB_BRIDGE_MARKER) {
                return Ok(json!({ "ok": true, "ignored": "bridge_marker" }));
            }
            if comment
                .user
                .as_ref()
                .is_some_and(|u| u.is_bot(&state.config.bot_account_id))
            {
                return Ok(json!({ "ok": true, "ignored": "bot_commenter" }));
            }
            let Some(written) = written_command(&comment.body) else {
                return Ok(json!({ "ok": true, "ignored": "no_command" }));
            };

            let account = comment
                .user
                .as_ref()
                .or(payload.sender.as_ref())
                .map_or_else(|| "unknown".to_string(), GhActor::account_id);
            let event_id = delivery_id
                .map(|d| format!("github:{d}"))
                .or_else(|| comment.id.map(|id| format!("github:comment-{id}")))
                .ok_or_else(|| {
                    ProtocolError::invalid(
                        "missing_delivery_id",
                        "GitHub comment webhook requires X-GitHub-Delivery header or comment.id",
                    )
                })?;
            let source = comment
                .id
                .map_or_else(|| event_id.clone(), |id| id.to_string());
            let person = DelegatedActor {
                provider: "github".to_string(),
                external_account_id: account,
                webhook_event_id: event_id,
            };
            let command = CommentCommand {
                owner,
                repo,
                issue: &issue,
                comment: &comment,
                written,
                delivery_id,
                person: &person,
            };
            let tell = |outcome| comment_outcome(state, issue.number, &source, written, outcome);
            match relay_command(state, &command).await {
                Ok(Relayed::Submitted(res)) => Ok(json!({ "ok": true, "ingested": res })),
                Ok(Relayed::NoteOfSeveralLines) => {
                    let hint = crate::decorate_github_comment(
                        "**Note not added.** Your full comment stays here. Copy the text into **Add note** in the linked review, or post a new comment with `/yunta note <anchor> <text>` on one line.",
                        None,
                        crate::GITHUB_COMMENT_LIMIT,
                    );
                    state
                        .post_once(
                            format!("note/{}/{source}", issue.number),
                            issue.number,
                            hint,
                        )
                        .await?;
                    Ok(json!({ "ok": true, "relayed": false, "reason": "multiline_note" }))
                }
                Ok(Relayed::Ran { run_id, applied }) => {
                    tell(Ok(&applied));
                    Ok(json!({ "ok": true, "relayed": true, "run_id": run_id }))
                }
                Err(refused) => {
                    let refused = refusal_to_tell(&state.client, &person, refused).await?;
                    tell(Err(&refused));
                    Ok(json!({ "ok": true, "relayed": false, "refused": refused }))
                }
            }
        }
        "pull_request_review" | "pull_request" => {
            let Some(pr) = payload.pull_request else {
                return Ok(json!({ "ok": true, "ignored": "missing_pull_request" }));
            };
            let expected_repo = repo_key(owner, repo);
            let is_fork = match pr.head.as_ref().and_then(|h| h.repo.as_ref()) {
                // Deleted fork repositories omit `head.repo`; fail closed as a fork PR.
                None => true,
                Some(hr) => match hr
                    .full_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    // Missing head repository name cannot prove same-repo origin; fail closed.
                    None => true,
                    Some(hf) => {
                        let base_name = pr
                            .base
                            .as_ref()
                            .and_then(|b| b.repo.as_ref())
                            .and_then(|br| br.full_name.as_deref())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&expected_repo);
                        !hf.eq_ignore_ascii_case(base_name)
                    }
                },
            };
            if is_fork {
                return Ok(json!({ "ok": true, "ignored": "fork_pull_request" }));
            }
            let Some(run_id) = resolve_run_for_issue_or_pr(
                state,
                owner,
                repo,
                pr.number,
                pr.body.as_deref(),
                LookupMatchMode::RecordedPrOnly,
            )
            .await?
            else {
                return Ok(json!({ "ok": true, "ignored": "untracked_pr", "fork": false }));
            };
            let _: RunView = state
                .client
                .call(
                    "run.sync",
                    &RunSyncParams {
                        run_id: run_id.clone(),
                        return_after_commit: true,
                    },
                )
                .await?;
            Ok(json!({ "ok": true, "synced": true, "run_id": run_id }))
        }
        _ => Ok(json!({ "ok": true, "ignored": "unsupported_event" })),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use yunta_forge::port::InMemoryForge;

    /// The review shows the outstanding risk, proof boundary and the route each choice takes.
    /// Reached by: `crates/render/src/plan.rs`, `crates/protocol/src/views.rs`, `crates/bridge-github/src/lib.rs`
    #[test]
    fn review_card_shows_the_consequences_without_sharing_private_content() {
        let mut review = yunta_render::stories::sample_plan_review_decision();
        review.questions = Some(yunta_domain::document::QuestionsDocument::example());
        review.notes[0].text = "PRIVATE_NOTE".into();
        let body =
            crate::format_decision_comment_with_run(&review, None, crate::GITHUB_COMMENT_LIMIT);
        for line in [
            "Support global pack flag",
            "Undo: ",
            "Document fallback when HOME is unset",
            "implement",
            "1 more time after this",
            "Required answers: 1",
            "proof",
        ] {
            assert!(body.contains(line), "{body}");
        }
        assert!(!body.contains("PRIVATE_NOTE"));
        assert!(!body.contains("/yunta decide"));
        review
            .operation_inputs
            .insert("id".into(), "PRIVATE_INPUT".into());
        let restricted =
            crate::format_decision_comment_with_run(&review, None, crate::GITHUB_COMMENT_LIMIT);
        assert!(!restricted.contains("PRIVATE_INPUT"));
        assert!(!restricted.contains("Document fallback when HOME is unset"));
        assert!(!restricted.contains("Support global pack flag"));
        review.kind = yunta_domain::event::DecisionKind::Failure;
        review.question = "PRIVATE_ERROR".into();
        let failure =
            crate::format_decision_comment_with_run(&review, None, crate::GITHUB_COMMENT_LIMIT);
        assert!(!failure.contains("PRIVATE_ERROR"));
    }

    /// Historical evidence or a human approval cannot verify a new candidate.
    /// Reached by: `crates/bridge-github/src/lib.rs`, `crates/protocol/src/views.rs`
    #[test]
    fn review_distinguishes_unmet_checks_and_new_heads() {
        let mut run = make_github_run_view(&RunId::example(), RunStatus::Waiting, 42);
        let decision: yunta_protocol::views::DecisionView = serde_json::from_value(json!({
            "id": yunta_domain::id::DecisionId::example(), "run": run.id, "revision": run.revision,
            "node": "check", "kind":"failure", "open":true,
            "question":"private command output", "menu":[]
        }))
        .unwrap();
        run.delivery.push(yunta_protocol::views::DeliveryView {
            commit: run.head_commit.clone(),
            passed: true,
            passed_checks: 2,
            failed_checks: 0,
            clone_ms: 0,
            command_ms: 0,
        });
        run.failures.push(
            serde_json::from_value(json!({
                "node":"check", "visit":2, "kind":"command", "at":0, "exit_code":7
            }))
            .unwrap(),
        );
        let render = |run: &RunView| {
            crate::format_decision_comment_with_run(
                &decision,
                Some(run),
                crate::GITHUB_COMMENT_LIMIT,
            )
        };
        let same = render(&run);
        assert!(
            same.contains("def5678") && same.contains("2 passed"),
            "{same}"
        );
        assert!(!same.contains("private command output"), "{same}");
        assert!(
            same.contains("7") && same.contains("command") && same.contains("reviewer"),
            "{same}"
        );
        run.head_commit = "dec9876".into();
        let updated = render(&run);
        assert!(
            updated.contains("dec9876")
                && updated.contains("pending")
                && !updated.contains("2 passed"),
            "{updated}"
        );
        run.delivery.push(yunta_protocol::views::DeliveryView {
            commit: run.head_commit.clone(),
            passed: false,
            passed_checks: 1,
            failed_checks: 1,
            clone_ms: 0,
            command_ms: 0,
        });
        let failed = render(&run);
        assert!(
            failed.contains("1 failed") && failed.contains("dec9876"),
            "{failed}"
        );
    }

    #[test]
    fn stopped_and_resumed_events_only_notify_the_current_state() {
        use yunta_domain::event::StopReason;
        let mut run = make_github_run_view(&RunId::example(), RunStatus::Stopped, 42);
        run.stop_reason = Some(StopReason::EngineFault {
            fault_id: "f1".into(),
        });
        run.request = Some("private request".into());
        let text = crate::status_message(&run, "run_stopped").unwrap();
        assert!(text.contains("engine fault") && !text.contains("private request"));
        run.stop_reason = Some(StopReason::Person);
        assert_eq!(crate::status_message(&run, "run_stopped"), None);
        run.status = RunStatus::Running;
        assert_eq!(crate::status_message(&run, "run_stopped"), None);
        assert!(crate::status_message(&run, "run_resumed")
            .unwrap()
            .contains("resumed"));
        run.status = RunStatus::Finished;
        assert_eq!(crate::status_message(&run, "run_resumed"), None);
    }

    fn make_github_run_view(id: &RunId, status: RunStatus, issue: u64) -> RunView {
        RunView {
            target: None,
            id: id.clone(),
            revision: 1,
            workflow: "fix".into(),
            status,
            stop_reason: None,
            outcome: None,
            request: None,
            base_sha: "abc1234".into(),
            head_commit: "def5678".into(),
            branch: None,
            route: yunta_protocol::views::RouteView::default(),
            tasks: Vec::new(),
            decisions: Vec::new(),
            findings: Vec::new(),
            sessions: Vec::new(),
            usage: yunta_protocol::views::UsageView {
                tokens: Default::default(),
                weighted_tokens: 0,
                cap: 0,
                cache_hit_rate: 0.0,
            },
            trees: Vec::new(),
            delivery: Vec::new(),
            pull_request: None,
            receipt: None,
            failures: Vec::new(),
            follows: None,
            worker_recovery: None,
            work_item_fingerprint: Some(format!("github:acme/app#{issue}")),
            project: None,
            stopped_on: None,
        }
    }

    #[tokio::test]
    async fn github_recovery_preserves_concurrent_ingestion_and_revalidates_inactive_cache() {
        let old_finished_a = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FH1").unwrap();
        let newer_active_b = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FH2").unwrap();
        let run_a_json = serde_json::to_value(make_github_run_view(
            &old_finished_a,
            RunStatus::Finished,
            42,
        ))
        .unwrap();
        let run_b_json = serde_json::to_value(make_github_run_view(
            &newer_active_b,
            RunStatus::Running,
            42,
        ))
        .unwrap();
        let a_str = old_finished_a.to_string();

        let list_entered = Arc::new(tokio::sync::Notify::new());
        let list_release = Arc::new(tokio::sync::Notify::new());
        let pause_list = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let truncate_all_true = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let list_items = Arc::new(Mutex::new(vec![run_a_json.clone()]));
        let run_a_view = Arc::new(Mutex::new(run_a_json));
        let list_entered_srv = Arc::clone(&list_entered);
        let list_release_srv = Arc::clone(&list_release);
        let pause_list_srv = Arc::clone(&pause_list);
        let truncate_all_true_srv = Arc::clone(&truncate_all_true);
        let list_items_srv = Arc::clone(&list_items);
        let run_a_view_srv = Arc::clone(&run_a_view);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/rpc",
            post(move |Json(body): Json<Value>| {
                let run_a_view_srv = Arc::clone(&run_a_view_srv);
                let run_b_json = run_b_json.clone();
                let a_str = a_str.clone();
                let list_entered_srv = Arc::clone(&list_entered_srv);
                let list_release_srv = Arc::clone(&list_release_srv);
                let pause_list_srv = Arc::clone(&pause_list_srv);
                let truncate_all_true_srv = Arc::clone(&truncate_all_true_srv);
                let list_items_srv = Arc::clone(&list_items_srv);
                async move {
                    let id = body.get("id").cloned().unwrap_or(json!(1));
                    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                    match method {
                        "initialize" => (
                            StatusCode::OK,
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
                                    "server_version": "0.1.0",
                                    "capabilities": [],
                                    "actor_id": "gh-test",
                                    "role": "admin"
                                }
                            })),
                        )
                            .into_response(),
                        "run.get" => {
                            let rid = body
                                .pointer("/params/run_id")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let view = if rid == a_str {
                                run_a_view_srv.lock().await.clone()
                            } else {
                                run_b_json
                            };
                            (
                                StatusCode::OK,
                                Json(json!({ "jsonrpc": "2.0", "id": id, "result": view })),
                            )
                                .into_response()
                        }
                        "run.list" => {
                            let include_all = body
                                .pointer("/params/all")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            if pause_list_srv.load(std::sync::atomic::Ordering::SeqCst)
                                && include_all
                            {
                                list_entered_srv.notify_one();
                                list_release_srv.notified().await;
                            }
                            let mut items = list_items_srv.lock().await.clone();
                            if !include_all {
                                items.retain(|v| {
                                    !matches!(
                                        v.get("status").and_then(Value::as_str),
                                        Some("finished" | "closed" | "failed" | "cancelled")
                                    )
                                });
                            }
                            let next_cursor = if include_all
                                && truncate_all_true_srv.load(std::sync::atomic::Ordering::SeqCst)
                            {
                                Some("page-overflow")
                            } else {
                                None
                            };
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "items": items, "next_cursor": next_cursor }
                                })),
                            )
                                .into_response()
                        }
                        other => {
                            (StatusCode::BAD_REQUEST, format!("unexpected {other}")).into_response()
                        }
                    }
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Arc::new(
            HttpClient::connect(
                &format!("http://{addr}"),
                "test-token",
                "gh-test",
                "0.1.0",
                yunta_domain::event::Surface::Bridge,
            )
            .await
            .unwrap(),
        );
        let state = Arc::new(BridgeState {
            config: GitHubBridgeConfig::default(),
            client,
            forge: Arc::new(InMemoryForge::new()),
            issue_to_run: Arc::new(Mutex::new(BTreeMap::new())),
            run_to_issue: Arc::new(Mutex::new(BTreeMap::new())),
            seen_deliveries: Mutex::new(DeliveryReplayCache::from_lines(None, None)),
            replay_flush_lock: Mutex::new(()),
        });

        // 1. Concurrent ingestion establishes newer run B while recovery scans only historical finished A.
        let rec_task = tokio::spawn({
            let state = Arc::clone(&state);
            async move {
                resolve_run_for_issue_or_pr(
                    &state,
                    "acme",
                    "app",
                    42,
                    None,
                    LookupMatchMode::IssueOrPr,
                )
                .await
            }
        });
        list_entered.notified().await;
        state
            .record_correlation("acme/app".into(), 42, newer_active_b.clone())
            .await;
        list_release.notify_one();
        let resolved = rec_task.await.unwrap().unwrap();
        pause_list.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            resolved,
            Some(newer_active_b.clone()),
            "historical fallback recovery must not displace a concurrent newer ingestion"
        );
        assert_eq!(
            state
                .issue_to_run
                .lock()
                .await
                .get(&("acme/app".into(), 42))
                .cloned(),
            Some(newer_active_b.clone()),
            "issue_to_run must keep concurrent newer run B"
        );

        // 2. Inactive cached run A revalidates via `run.get`, scans `run.list`, and upgrades to active B.
        state
            .issue_to_run
            .lock()
            .await
            .insert(("acme/app".into(), 42), old_finished_a.clone());
        list_items.lock().await.push(
            serde_json::to_value(make_github_run_view(
                &newer_active_b,
                RunStatus::Running,
                42,
            ))
            .unwrap(),
        );
        list_release.notify_one();
        let upgraded = resolve_run_for_issue_or_pr(
            &state,
            "acme",
            "app",
            42,
            None,
            LookupMatchMode::IssueOrPr,
        )
        .await
        .unwrap();
        assert_eq!(
            upgraded,
            Some(newer_active_b.clone()),
            "inactive cached run A must revalidate and upgrade to newer active run B"
        );
        assert_eq!(
            state
                .issue_to_run
                .lock()
                .await
                .get(&("acme/app".into(), 42))
                .cloned(),
            Some(newer_active_b.clone()),
            "issue_to_run cache must be updated to newer active run B"
        );

        // 3. Cached finished run A upgrades to newer stopped run C so `/yunta resume` targets C.
        let newer_stopped_c = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FH3").unwrap();
        state
            .issue_to_run
            .lock()
            .await
            .insert(("acme/app".into(), 42), old_finished_a.clone());
        *list_items.lock().await = vec![
            serde_json::to_value(make_github_run_view(
                &old_finished_a,
                RunStatus::Finished,
                42,
            ))
            .unwrap(),
            serde_json::to_value(make_github_run_view(
                &newer_stopped_c,
                RunStatus::Stopped,
                42,
            ))
            .unwrap(),
        ];
        list_release.notify_one();
        let stopped_target = resolve_run_for_issue_or_pr(
            &state,
            "acme",
            "app",
            42,
            None,
            LookupMatchMode::IssueOrPr,
        )
        .await
        .unwrap();
        assert_eq!(
            stopped_target,
            Some(newer_stopped_c),
            "newer resumable stopped run C must supersede cached finished run A"
        );

        // 4. RecordedPrOnly (used by `pull_request` sync) must ignore active comment-originated run B
        // that has no recorded PR, and select ONLY the run that owns PR #42.
        state
            .issue_to_run
            .lock()
            .await
            .insert(("acme/app".into(), 42), newer_active_b.clone());
        let mut pr_owner_a = make_github_run_view(&old_finished_a, RunStatus::Running, 10);
        pr_owner_a.pull_request = Some(yunta_protocol::views::PullRequestView {
            number: 42,
            url: "https://github.com/acme/app/pull/42".into(),
            head_branch: "yunta/pr-42".into(),
            base_branch: "main".into(),
            state: "open".into(),
            merge_commit: None,
            stale: false,
        });
        *list_items.lock().await = vec![
            serde_json::to_value(make_github_run_view(
                &newer_active_b,
                RunStatus::Running,
                42,
            ))
            .unwrap(),
            serde_json::to_value(&pr_owner_a).unwrap(),
        ];
        list_release.notify_one();
        let pr_sync_target = resolve_run_for_issue_or_pr(
            &state,
            "acme",
            "app",
            42,
            None,
            LookupMatchMode::RecordedPrOnly,
        )
        .await
        .unwrap();
        assert_eq!(
            pr_sync_target,
            Some(old_finished_a.clone()),
            "PR synchronization must target the run that owns PR #42, never a comment run without a PR"
        );

        // 5. Cached active PR-owning run A (issue #10 -> PR #42) vs newer active comment run B (#42):
        // `IssueOrPr` must not short-circuit on cached active A and must select newer active B,
        // while `RecordedPrOnly` still selects PR-owning run A.
        *run_a_view.lock().await = serde_json::to_value(&pr_owner_a).unwrap();
        state
            .issue_to_run
            .lock()
            .await
            .insert(("acme/app".into(), 42), old_finished_a.clone());
        let marker_hint = format!("<!-- yunta:run={old_finished_a} -->");
        list_release.notify_one();
        let newest_active_target = resolve_run_for_issue_or_pr(
            &state,
            "acme",
            "app",
            42,
            Some(&marker_hint),
            LookupMatchMode::IssueOrPr,
        )
        .await
        .unwrap();
        assert_eq!(
            newest_active_target,
            Some(newer_active_b.clone()),
            "IssueOrPr must select newer active run B over cached/marked active run A"
        );
        list_release.notify_one();
        let pr_sync_still_a = resolve_run_for_issue_or_pr(
            &state,
            "acme",
            "app",
            42,
            Some(&marker_hint),
            LookupMatchMode::RecordedPrOnly,
        )
        .await
        .unwrap();
        assert_eq!(
            pr_sync_still_a,
            Some(old_finished_a.clone()),
            "RecordedPrOnly must still target PR-owning run A after IssueOrPr upgraded cache to B"
        );

        // 6. Stale `run.get` active snapshot consolidated against fresher `run.list` status:
        // cached run B (`rev 1`, Running) transitions to `rev 2` Stopped in `run.list`, so older
        // genuinely active run A (`rev 1`, Running) wins over stale B.
        let mut stale_b_stopped = make_github_run_view(&newer_active_b, RunStatus::Stopped, 42);
        stale_b_stopped.revision = 2;
        let active_a = make_github_run_view(&old_finished_a, RunStatus::Running, 42);
        *list_items.lock().await = vec![
            serde_json::to_value(&stale_b_stopped).unwrap(),
            serde_json::to_value(&active_a).unwrap(),
        ];
        state
            .issue_to_run
            .lock()
            .await
            .insert(("acme/app".into(), 42), newer_active_b.clone());
        let consolidated = resolve_run_for_issue_or_pr(
            &state,
            "acme",
            "app",
            42,
            None,
            LookupMatchMode::IssueOrPr,
        )
        .await
        .unwrap();
        assert_eq!(
            consolidated,
            Some(old_finished_a.clone()),
            "fresher Stopped revision in run.list must replace stale Active status from run.get"
        );

        // 7. Huge terminal history (`all: true` truncated) must NOT break active routing because
        // the single non-terminal snapshot (`all: false`) resolves active runs without scanning history.
        truncate_all_true.store(true, std::sync::atomic::Ordering::SeqCst);
        let active_under_large_history = resolve_run_for_issue_or_pr(
            &state,
            "acme",
            "app",
            42,
            None,
            LookupMatchMode::IssueOrPr,
        )
        .await
        .unwrap();
        assert_eq!(
            active_under_large_history,
            Some(old_finished_a),
            "active routing must succeed from non-terminal snapshot even when terminal history exceeds 2000 runs"
        );
        server.abort();
    }
}
