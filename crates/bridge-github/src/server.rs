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
    execute_bridge_command, http_status_for_error, parse_bridge_command, run_event_poller,
    BridgeCommand, MAX_BRIDGE_WEBHOOK_BODY_BYTES,
};
use yunta_client::http::HttpClient;
use yunta_domain::id::RunId;
use yunta_domain::ingestion::{
    ContentTrust, WorkItemCallback, WorkItemEnvelope, WorkItemPayload, WorkItemPriority,
    WorkItemSource, WorkItemTarget, WorkItemTriggerActor,
};
use yunta_forge::port::ForgePort;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    DelegatedActor, IngestionSubmitParams, IngestionSubmitResult, RunIdParams, RunListParams,
};
use yunta_protocol::views::{Page, RunView};

use crate::{
    classify_github_trust, post_comment_async, prepare_github_public_event,
    verify_github_signature, GitHubBridgeConfig, GITHUB_BRIDGE_MARKER,
};

/// Maximum number of recent `X-GitHub-Delivery` identifiers cached for replay protection (`4096`).
const MAX_SEEN_GITHUB_DELIVERIES: usize = 4_096;

/// Bounded FIFO replay cache of processed `X-GitHub-Delivery` identifiers, optionally
/// persisted to disk so duplicate deliveries stay rejected across bridge restarts.
struct DeliveryReplayCache {
    order: VecDeque<String>,
    set: BTreeSet<String>,
    in_flight: BTreeSet<String>,
    store_path: Option<PathBuf>,
}

impl DeliveryReplayCache {
    fn load(store_path: Option<PathBuf>) -> Self {
        let mut cache = Self {
            order: VecDeque::new(),
            set: BTreeSet::new(),
            in_flight: BTreeSet::new(),
            store_path,
        };
        if let Some(ref path) = cache.store_path {
            if let Ok(raw) = std::fs::read_to_string(path) {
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
        }
        cache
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

    /// Atomically commits `delivery` to the FIFO set and durably flushes `store_path`
    /// via temp-file write + `sync_all` + atomic rename.
    fn commit(&mut self, delivery: String) -> Result<(), ProtocolError> {
        self.in_flight.remove(&delivery);
        if self.set.contains(&delivery) {
            return Ok(());
        }
        let mut next_order = self.order.clone();
        next_order.push_back(delivery.clone());
        while next_order.len() > MAX_SEEN_GITHUB_DELIVERIES {
            next_order.pop_front();
        }
        if let Some(ref path) = self.store_path {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    ProtocolError::internal(format!(
                        "failed to create GitHub replay store dir {}: {e}",
                        parent.display()
                    ))
                })?;
            }
            let body = next_order
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("\n");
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
        }
        self.set.insert(delivery);
        self.order = next_order;
        self.set.retain(|id| self.order.iter().any(|x| x == id));
        Ok(())
    }
}

struct BridgeState {
    config: GitHubBridgeConfig,
    client: Arc<Mutex<HttpClient>>,
    /// Bidirectional correlation between `(owner/repo, issue/PR number)` and Yunta runs.
    issue_to_run: Mutex<BTreeMap<(String, u64), RunId>>,
    run_to_issue: Arc<Mutex<BTreeMap<RunId, u64>>>,
    /// Processed `X-GitHub-Delivery` identifiers preventing duplicate PR sync replays.
    seen_deliveries: Mutex<DeliveryReplayCache>,
}

/// Running GitHub bridge server (webhook listener + background `events.since` poller).
pub struct GitHubBridgeServer {
    addr: SocketAddr,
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

        let client_arc = Arc::new(Mutex::new(client));
        let run_to_issue = Arc::new(Mutex::new(BTreeMap::new()));
        let state = Arc::new(BridgeState {
            config: config.clone(),
            client: Arc::clone(&client_arc),
            issue_to_run: Mutex::new(BTreeMap::new()),
            run_to_issue: Arc::clone(&run_to_issue),
            seen_deliveries: Mutex::new(DeliveryReplayCache::load(
                config.replay_store_path.clone(),
            )),
        });

        let app = Router::new()
            .route("/healthz", get(handle_healthz))
            .route("/webhook", post(handle_webhook))
            .route("/github/webhook", post(handle_webhook))
            .layer(DefaultBodyLimit::max(MAX_BRIDGE_WEBHOOK_BODY_BYTES))
            .with_state(state);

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

        let poll_client = Arc::clone(&client_arc);
        let poll_forge = Arc::clone(&forge);
        let poll_reader = config.reader_name.clone();
        let poll_interval = config.poll_interval;
        let poll_public_url = config.public_url.clone();
        let poll_project_id = config.default_project_id.clone();

        let poll_task = tokio::spawn(async move {
            run_event_poller(
                Arc::clone(&poll_client),
                poll_reader,
                poll_interval,
                poll_shutdown_rx,
                move |ev| {
                    let c = Arc::clone(&poll_client);
                    let f = Arc::clone(&poll_forge);
                    let map = Arc::clone(&run_to_issue);
                    let pub_url = poll_public_url.clone();
                    let proj = poll_project_id.clone();
                    async move {
                        let prepared = {
                            let mut client_guard = c.lock().await;
                            let mut map_guard = map.lock().await;
                            prepare_github_public_event(
                                &mut client_guard,
                                &ev,
                                &mut map_guard,
                                pub_url.as_deref(),
                                &proj,
                            )
                            .await?
                        };
                        if let Some((number, comment)) = prepared {
                            post_comment_async(&f, number, comment).await?;
                        }
                        Ok(())
                    }
                },
            )
            .await;
        });

        Ok(Self {
            addr,
            shutdown_tx,
            http_task: Some(http_task),
            poll_task: Some(poll_task),
        })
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

fn split_owner_repo(repo: Option<&GhRepository>) -> (String, String) {
    if let Some(r) = repo {
        if let Some(ref full) = r.full_name {
            if let Some((o, n)) = full.split_once('/') {
                return (o.to_string(), n.to_string());
            }
        }
        let owner = r
            .owner
            .as_ref()
            .map(|a| a.login.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "owner".to_string());
        let name = r
            .name
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "repo".to_string());
        return (owner, name);
    }
    ("owner".to_string(), "repo".to_string())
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

async fn resolve_run_for_issue_or_pr(
    state: &BridgeState,
    owner: &str,
    repo: &str,
    number: u64,
    body_hint: Option<&str>,
) -> Result<Option<RunId>, ProtocolError> {
    let rk = repo_key(owner, repo);
    if let Some(id) = state
        .issue_to_run
        .lock()
        .await
        .get(&(rk.clone(), number))
        .cloned()
    {
        return Ok(Some(id));
    }
    if let Some(hint) = body_hint {
        if let Some(id) = extract_run_marker(hint) {
            // Verify ownership on the daemon before trusting an untrusted HTML marker.
            let verified = {
                let client = state.client.lock().await;
                client
                    .call::<_, RunView>("run.get", &RunIdParams { run_id: id.clone() })
                    .await
                    .ok()
            };
            if verified.is_some_and(|run| {
                run.pull_request
                    .as_ref()
                    .is_some_and(|pr| pr_matches_repo_and_number(pr, &rk, number))
            }) {
                state
                    .issue_to_run
                    .lock()
                    .await
                    .insert((rk, number), id.clone());
                state.run_to_issue.lock().await.insert(id.clone(), number);
                return Ok(Some(id));
            }
        }
    }
    let page: Page<RunView> = {
        let client = state.client.lock().await;
        client
            .call(
                "run.list",
                &RunListParams {
                    cursor: None,
                    limit: Some(100),
                    all: false,
                    project: None,
                },
            )
            .await?
    };
    for run in page.items {
        if run
            .pull_request
            .as_ref()
            .is_some_and(|pr| pr_matches_repo_and_number(pr, &rk, number))
        {
            state
                .issue_to_run
                .lock()
                .await
                .insert((rk, number), run.id.clone());
            state
                .run_to_issue
                .lock()
                .await
                .insert(run.id.clone(), number);
            return Ok(Some(run.id));
        }
    }
    Ok(None)
}

async fn dispatch_github_webhook(
    state: &BridgeState,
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

    if matches!(event_type, "pull_request" | "pull_request_review")
        && delivery_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
    {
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

    let (owner, repo) = split_owner_repo(payload.repository.as_ref());

    match event_type {
        "issues" => {
            let Some(issue) = payload.issue else {
                return Ok(json!({ "ok": true, "ignored": "missing_issue" }));
            };
            let issue_body = issue.body.as_deref().unwrap_or("");
            if issue_body.contains(GITHUB_BRIDGE_MARKER) {
                return Ok(json!({ "ok": true, "ignored": "bridge_marker" }));
            }
            let trigger_matched = match payload.action.as_str() {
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
                fingerprint: WorkItemEnvelope::github_fingerprint(&owner, &repo, issue.number),
                idempotency_key: format!("github:{external_id}:{delivery_suffix}"),
                target: WorkItemTarget {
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
            let res: IngestionSubmitResult = {
                let client = state.client.lock().await;
                let res: IngestionSubmitResult = client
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
                        .run_to_issue
                        .lock()
                        .await
                        .insert(run_id.clone(), issue.number);
                    state
                        .issue_to_run
                        .lock()
                        .await
                        .insert((repo_key(&owner, &repo), issue.number), run_id.clone());
                }
                res
            };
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
            let Some(cmd) = parse_bridge_command(&comment.body)? else {
                return Ok(json!({ "ok": true, "ignored": "no_command" }));
            };

            let actor = comment
                .user
                .as_ref()
                .or(payload.sender.as_ref())
                .map_or_else(|| "unknown".to_string(), GhActor::account_id);
            if let BridgeCommand::Run { workflow, prompt } = cmd {
                let is_pr = issue.pull_request.is_some();
                let issue_trust = classify_github_trust(&issue.author_association, is_pr);
                let comment_trust = classify_github_trust(&comment.author_association, is_pr);
                let content_trust = if issue_trust == ContentTrust::Internal
                    && comment_trust == ContentTrust::Internal
                {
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
                    fingerprint: WorkItemEnvelope::github_fingerprint(&owner, &repo, issue.number),
                    idempotency_key: format!("github:{external_id}:{event_suffix}"),
                    target: WorkItemTarget {
                        project_id: state.config.default_project_id.clone(),
                        workflow: wf,
                        priority: WorkItemPriority::default(),
                    },
                    trigger_actor: WorkItemTriggerActor {
                        external_account_id: actor,
                    },
                    content_trust,
                    payload: WorkItemPayload {
                        title: issue.title,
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
                let res: IngestionSubmitResult = {
                    let client = state.client.lock().await;
                    let res: IngestionSubmitResult = client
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
                            .run_to_issue
                            .lock()
                            .await
                            .insert(run_id.clone(), issue.number);
                        state
                            .issue_to_run
                            .lock()
                            .await
                            .insert((repo_key(&owner, &repo), issue.number), run_id.clone());
                    }
                    res
                };
                return Ok(json!({ "ok": true, "ingested": res }));
            }

            let Some(run_id) = resolve_run_for_issue_or_pr(
                state,
                &owner,
                &repo,
                issue.number,
                issue.body.as_deref(),
            )
            .await?
            else {
                return Err(ProtocolError::not_found(
                    "run",
                    &format!("{owner}/{repo}#{}", issue.number),
                ));
            };
            let event_id = delivery_id
                .map(|d| format!("github:{d}"))
                .or_else(|| comment.id.map(|id| format!("github:comment-{id}")))
                .ok_or_else(|| {
                    ProtocolError::invalid(
                        "missing_delivery_id",
                        "GitHub comment webhook requires X-GitHub-Delivery header or comment.id",
                    )
                })?;
            let delegated = DelegatedActor {
                provider: "github".to_string(),
                external_account_id: actor,
                webhook_event_id: event_id,
            };
            let client = state.client.lock().await;
            execute_bridge_command(&client, &run_id, cmd, Some(delegated), None).await?;
            Ok(json!({ "ok": true, "relayed": true, "run_id": run_id }))
        }
        "pull_request_review" | "pull_request" => {
            let delivery = delivery_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ProtocolError::invalid(
                        "missing_delivery_id",
                        "GitHub pull_request webhook requires a non-empty X-GitHub-Delivery header",
                    )
                })?;
            if !state.seen_deliveries.lock().await.try_begin(delivery) {
                return Err(ProtocolError::new(
                    yunta_protocol::error::ErrorCode::Conflict,
                    Some("duplicate_webhook_delivery"),
                    format!("GitHub delivery `{delivery}` was already processed or is in flight"),
                ));
            }
            let Some(pr) = payload.pull_request else {
                state
                    .seen_deliveries
                    .lock()
                    .await
                    .commit(delivery.to_string())?;
                return Ok(json!({ "ok": true, "ignored": "missing_pull_request" }));
            };
            let expected_repo = repo_key(&owner, &repo);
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
                state
                    .seen_deliveries
                    .lock()
                    .await
                    .commit(delivery.to_string())?;
                return Ok(json!({ "ok": true, "ignored": "fork_pull_request" }));
            }
            let resolved = match resolve_run_for_issue_or_pr(
                state,
                &owner,
                &repo,
                pr.number,
                pr.body.as_deref(),
            )
            .await
            {
                Ok(r) => r,
                Err(err) => {
                    state.seen_deliveries.lock().await.abort(delivery);
                    return Err(err);
                }
            };
            let Some(run_id) = resolved else {
                state
                    .seen_deliveries
                    .lock()
                    .await
                    .commit(delivery.to_string())?;
                return Ok(json!({ "ok": true, "ignored": "untracked_pr", "fork": false }));
            };
            let sync_res: Result<RunView, ProtocolError> = {
                let client = state.client.lock().await;
                client
                    .call(
                        "run.sync",
                        &RunIdParams {
                            run_id: run_id.clone(),
                        },
                    )
                    .await
            };
            if let Err(err) = sync_res {
                state.seen_deliveries.lock().await.abort(delivery);
                return Err(err);
            }
            // Commit durably ONLY after run.sync succeeds so transient failures remain retryable.
            state
                .seen_deliveries
                .lock()
                .await
                .commit(delivery.to_string())?;
            Ok(json!({ "ok": true, "synced": true, "run_id": run_id }))
        }
        _ => Ok(json!({ "ok": true, "ignored": "unsupported_event" })),
    }
}
