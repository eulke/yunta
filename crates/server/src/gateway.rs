//! Included key-through-gateway proxy, RFC 7515 EdDSA JWT run tokens,
//! `max_tokens` cap enforcement (with atomic in-flight budget reservation),
//! streaming SSE passthrough, and `/.well-known/jwks.json` public key publishing.
//!
//! When enabled, sessions receive a short-lived RFC 7515 EdDSA JWT encoding
//! [`RunTokenClaims`] instead of raw provider API keys. The gateway verifies
//! the JWT header, Ed25519 signature, expiration, allowed model list, and token
//! cap, injects the server-side provider credential, and forwards HTTP/HTTPS
//! requests (including live `text/event-stream` SSE responses) to the upstream
//! model endpoint without following redirects.
//!
//! A cap counts tokens as the run does: what was sent, what the cache wrote and read, and what
//! was written. A run with no limit in tokens has a token with no cap, which its claims say with
//! a `null`; claims that say nothing of a cap are refused, so one that was lost on the way never
//! reads as none. Under a cap a request sets aside what it may write before it leaves, or all that
//! is left when it does not say, and an answer that never says what it used is charged that. With
//! no cap there is nothing to set aside, and only what an answer says is counted.

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use bytes::Bytes;
use eventsource_stream::{EventStream, Eventsource};
use futures_util::{Stream, StreamExt};
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, StatusCode};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use yunta_domain::config::KnownCli;
use yunta_domain::policy::{token_allows_model, PolicyKeyPair};
use yunta_engine::trust::http_client_builder;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_sandbox::ca_bundle::CaBundle;
use yunta_store::backend::ControlStore;
use zeroize::Zeroizing;

/// TCP/TLS connect timeout in seconds for upstream gateway model calls.
const GATEWAY_CONNECT_TIMEOUT_SECS: u64 = 15;

/// Maximum non-SSE upstream response size buffered to inspect usage and preserve `Content-Length` (16 MiB).
/// Also bounds a single malformed newline-free SSE event fed into the incremental usage parser.
pub const MAX_GATEWAY_BUFFERED_BODY_BYTES: usize = 16 * 1024 * 1024;

/// JWT issuer claim stamped on every issued gateway run token.
const GATEWAY_JWT_ISSUER: &str = "yunta-gateway";

/// JWT audience claim required when verifying gateway run tokens.
const GATEWAY_JWT_AUDIENCE: &str = "yunta-model-gateway";

/// Explicit token-use discriminator preventing confusion with other Ed25519-signed tokens.
const GATEWAY_JWT_TOKEN_USE: &str = "gateway_run";

/// Maximum UTF-8 byte length accepted for an explicit `YUNTA_DIAGNOSIS_MODEL` opt-in pin.
const MAX_DIAGNOSIS_MODEL_LEN: usize = 128;

/// Claims carried inside a short-lived RFC 7515 EdDSA JWT gateway run token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTokenClaims {
    pub run_id: String,
    pub actor_id: String,
    pub project: String,
    pub allowed_models: Vec<String>,
    /// What the run may use in tokens, all its sessions together. `None` when it has no limit in
    /// tokens, which the token says: one without this claim is refused.
    #[serde(deserialize_with = "Option::deserialize")]
    pub max_tokens: Option<u64>,
    pub expires_at_ms: i64,
    pub key_id: String,
}

#[derive(Serialize)]
struct JwtPayload<'a> {
    #[serde(flatten)]
    claims: &'a RunTokenClaims,
    iss: &'static str,
    aud: &'static str,
    token_use: &'static str,
    exp: i64,
    sub: &'a str,
}

#[derive(Deserialize)]
struct VerifiedJwtPayload {
    #[serde(flatten)]
    claims: RunTokenClaims,
    token_use: String,
}

/// Configuration for the optional included model gateway (`off` by default).
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub enabled: bool,
    pub upstream_endpoint: String,
    pub upstream_path: String,
    pub provider_api_key: String,
    pub provider_header: String,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            upstream_endpoint: String::new(),
            upstream_path: "/messages".to_string(),
            provider_api_key: String::new(),
            provider_header: "x-api-key".to_string(),
        }
    }
}

impl GatewayConfig {
    /// The model API this gateway's `upstream_path` speaks (`/messages` or `/v1/messages`,
    /// `/responses` or `/v1/responses`), which decides the CLIs it serves: the provider catalog
    /// states the API each CLI speaks. `None` for a path that names neither.
    #[must_use]
    pub fn api(&self) -> Option<yunta_providers::launch::ModelApi> {
        yunta_providers::launch::ModelApi::of_endpoint_path(&self.upstream_path)
    }

    /// Returns the canonical organization policy provider identifier for this gateway's
    /// configured `upstream_path` (`"claude"` for Anthropic Messages, `"codex"` for OpenAI
    /// Responses or Chat Completions), or `None` for unsupported paths.
    #[must_use]
    pub fn canonical_provider_kind(&self) -> Option<&'static str> {
        match self.api() {
            Some(yunta_providers::launch::ModelApi::AnthropicMessages) => Some("claude"),
            Some(yunta_providers::launch::ModelApi::OpenAiResponses) => Some("codex"),
            None => {
                let p = self.upstream_path.trim().trim_end_matches('/');
                if p.ends_with("/chat/completions") || p == "chat/completions" {
                    Some("codex")
                } else {
                    None
                }
            }
        }
    }

    /// Builds an enabled [`GatewayConfig`] from `YUNTA_GATEWAY_*` environment variables when
    /// `YUNTA_GATEWAY_UPSTREAM` is set and non-empty.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let upstream = std::env::var("YUNTA_GATEWAY_UPSTREAM")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())?;
        let path = std::env::var("YUNTA_GATEWAY_PATH")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/messages".to_string());
        let api_key = std::env::var("YUNTA_GATEWAY_API_KEY").unwrap_or_default();
        let header = std::env::var("YUNTA_GATEWAY_HEADER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "x-api-key".to_string());
        Some(Self {
            enabled: true,
            upstream_endpoint: upstream,
            upstream_path: path,
            provider_api_key: api_key,
            provider_header: header,
        })
    }

    /// Validates that `provider_header` and `provider_api_key` are valid HTTP header tokens
    /// and that `upstream_endpoint` is non-empty when enabled.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if !self.enabled {
            return Ok(());
        }
        if self.upstream_endpoint.trim().is_empty() {
            return Err(ProtocolError::invalid(
                "invalid_gateway_upstream",
                "gateway upstream endpoint must not be empty when gateway is enabled",
            ));
        }
        HeaderName::from_bytes(self.provider_header.as_bytes()).map_err(|err| {
            ProtocolError::invalid(
                "invalid_gateway_header",
                format!(
                    "invalid gateway provider header name `{}`: {err}",
                    self.provider_header
                ),
            )
        })?;
        HeaderValue::from_str(&self.provider_api_key).map_err(|err| {
            ProtocolError::invalid(
                "invalid_gateway_api_key",
                format!("gateway provider API key contains invalid HTTP header bytes: {err}"),
            )
        })?;
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct RunTokenBudget {
    used: u64,
    in_flight: u64,
}

/// RAII reservation preventing concurrent burst overspend and early-disconnect budget bypasses.
struct RunTokenBudgetGuard {
    tracker: Arc<Mutex<BTreeMap<String, RunTokenBudget>>>,
    store: Option<Arc<ControlStore>>,
    run_id: String,
    reserved: u64,
    observed: u64,
    durable_reserved: bool,
    settled: bool,
}

impl RunTokenBudgetGuard {
    fn cancel(mut self) {
        if self.reserved > 0 {
            if self.durable_reserved {
                let now_ms = jiff::Timestamp::now().as_millisecond();
                if let Some(ref db) = self.store {
                    if let Ok(total) =
                        db.settle_gateway_run_usage(&self.run_id, self.reserved, 0, now_ms)
                    {
                        if let Ok(mut g) = self.tracker.lock() {
                            g.entry(self.run_id.clone()).or_default().used = total;
                        }
                    }
                }
            } else if let Ok(mut g) = self.tracker.lock() {
                if let Some(entry) = g.get_mut(&self.run_id) {
                    entry.in_flight = entry.in_flight.saturating_sub(self.reserved);
                }
            }
        }
        self.settled = true;
    }

    fn settle_checked(mut self, observed: u64) -> Result<(), ProtocolError> {
        if self.settled {
            return Ok(());
        }
        let now_ms = jiff::Timestamp::now().as_millisecond();
        if self.durable_reserved {
            let store_res = self.store.as_ref().map(|db| {
                db.settle_gateway_run_usage(&self.run_id, self.reserved, observed, now_ms)
            });
            match store_res {
                Some(Ok(total)) => {
                    if let Ok(mut g) = self.tracker.lock() {
                        let entry = g.entry(self.run_id.clone()).or_default();
                        entry.used = total;
                    }
                }
                Some(Err(err)) => {
                    // Keep the conservative reservation locally and propagate the durable error
                    // so failed accounting cannot silently release the reserved run budget.
                    if let Ok(mut g) = self.tracker.lock() {
                        let entry = g.entry(self.run_id.clone()).or_default();
                        entry.used = entry.used.saturating_add(self.reserved.max(observed));
                    }
                    self.settled = true;
                    return Err(ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("gateway_accounting"),
                        format!("failed settling gateway token usage: {err}"),
                    ));
                }
                None => {
                    if let Ok(mut g) = self.tracker.lock() {
                        let entry = g.entry(self.run_id.clone()).or_default();
                        entry.used = entry.used.saturating_add(observed);
                    }
                }
            }
        } else {
            let store_total = if observed > 0 {
                if let Some(ref db) = self.store {
                    let (total, _) = db
                        .add_gateway_run_usage(&self.run_id, observed, now_ms, None)
                        .map_err(|err| {
                            self.settled = true;
                            ProtocolError::new(
                                ErrorCode::Unavailable,
                                Some("gateway_accounting"),
                                format!("failed recording gateway token usage: {err}"),
                            )
                        })?;
                    Some(total)
                } else {
                    None
                }
            } else {
                None
            };
            if let Ok(mut g) = self.tracker.lock() {
                let entry = g.entry(self.run_id.clone()).or_default();
                entry.in_flight = entry.in_flight.saturating_sub(self.reserved);
                entry.used = entry.used.saturating_add(observed);
                if let Some(total) = store_total {
                    entry.used = entry.used.max(total);
                }
            }
        }
        self.settled = true;
        Ok(())
    }

    fn settle_best_effort(self, observed: u64) {
        // best-effort: stream EOF settlement cannot surface a protocol error after headers were sent.
        let _ = self.settle_checked(observed);
    }

    fn record_observed(&mut self, delta: u64) {
        self.observed = self.observed.saturating_add(delta);
    }
}

impl Drop for RunTokenBudgetGuard {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        // If a stream disconnects before EOF/usage settlement, commit `max(reserved, observed)`
        // so early client disconnects can never bypass the run's token cap.
        let charge = self.reserved.max(self.observed);
        let now_ms = jiff::Timestamp::now().as_millisecond();
        if self.durable_reserved {
            let store_total = self.store.as_ref().and_then(|db| {
                db.settle_gateway_run_usage(&self.run_id, self.reserved, charge, now_ms)
                    .ok()
            });
            if let Ok(mut g) = self.tracker.lock() {
                let entry = g.entry(self.run_id.clone()).or_default();
                if let Some(total) = store_total {
                    entry.used = total;
                } else {
                    entry.used = entry.used.saturating_add(charge);
                }
            }
        } else {
            let store_total = if charge > 0 {
                self.store.as_ref().and_then(|db| {
                    db.add_gateway_run_usage(&self.run_id, charge, now_ms, None)
                        .ok()
                        .map(|(total, _)| total)
                })
            } else {
                None
            };
            if let Ok(mut g) = self.tracker.lock() {
                let entry = g.entry(self.run_id.clone()).or_default();
                entry.in_flight = entry.in_flight.saturating_sub(self.reserved);
                entry.used = entry.used.saturating_add(charge);
                if let Some(total) = store_total {
                    entry.used = entry.used.max(total);
                }
            }
        }
        self.settled = true;
    }
}

/// Streaming upstream response returned by [`GatewayState::forward_request_stream`].
pub struct GatewayUpstreamResponse {
    pub status: StatusCode,
    pub content_type: String,
    pub is_sse: bool,
    response: reqwest::Response,
    budget_guard: RunTokenBudgetGuard,
}

impl GatewayUpstreamResponse {
    /// Reads a non-SSE upstream response body incrementally up to `max_bytes` (handling
    /// both fixed `Content-Length` and chunked/HTTP2 bodies), parses JSON `usage` tokens,
    /// and settles the run's token reservation.
    pub async fn collect_bytes_bounded(self, max_bytes: usize) -> Result<Vec<u8>, ProtocolError> {
        let mut out = Vec::new();
        let mut stream = self.response.bytes_stream();
        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.map_err(|e| {
                ProtocolError::new(ErrorCode::Unavailable, Some("gateway_body"), e.to_string())
            })?;
            if out.len().saturating_add(chunk.len()) > max_bytes {
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("gateway_body_too_large"),
                    format!("gateway upstream response exceeded {max_bytes}-byte limit"),
                ));
            }
            out.extend_from_slice(&chunk);
        }
        let charge = serde_json::from_slice::<Value>(&out)
            .ok()
            .and_then(|parsed| extract_usage_tokens(&parsed))
            .unwrap_or(self.budget_guard.reserved);
        self.budget_guard.settle_checked(charge)?;
        Ok(out)
    }

    /// Converts an SSE upstream body into a zero-buffering pass-through byte stream that
    /// inspects SSE events incrementally via `eventsource-stream` (including multi-line
    /// `data:` frames and payloads larger than 64 KiB) and settles the budget on EOF.
    pub fn into_usage_tracking_stream(
        self,
    ) -> impl Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static {
        SseUsageStream::new(Box::pin(self.response.bytes_stream()), self.budget_guard)
    }
}

#[derive(Default)]
struct SseFeedQueue {
    chunks: VecDeque<Bytes>,
    eof: bool,
}

struct SseFeedStream {
    queue: Arc<Mutex<SseFeedQueue>>,
}

impl Stream for SseFeedStream {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Ok(mut q) = self.queue.lock() else {
            return Poll::Ready(None);
        };
        if let Some(chunk) = q.chunks.pop_front() {
            return Poll::Ready(Some(Ok(chunk)));
        }
        if q.eof {
            Poll::Ready(None)
        } else {
            Poll::Pending
        }
    }
}

struct SseUsageStream {
    inner: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static>>,
    budget_guard: Option<RunTokenBudgetGuard>,
    observed_tokens: u64,
    anthropic_input_tokens: u64,
    anthropic_output_tokens: u64,
    cumulative_total_tokens: u64,
    saw_terminal_usage: bool,
    feed: Arc<Mutex<SseFeedQueue>>,
    sse_parser: Option<Pin<Box<EventStream<SseFeedStream>>>>,
    bytes_since_event: usize,
    inspection_aborted: bool,
}

impl SseUsageStream {
    fn new(
        inner: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static>>,
        budget_guard: RunTokenBudgetGuard,
    ) -> Self {
        let feed = Arc::new(Mutex::new(SseFeedQueue::default()));
        let sse_parser = Box::pin(
            SseFeedStream {
                queue: Arc::clone(&feed),
            }
            .eventsource(),
        );
        Self {
            inner,
            budget_guard: Some(budget_guard),
            observed_tokens: 0,
            anthropic_input_tokens: 0,
            anthropic_output_tokens: 0,
            cumulative_total_tokens: 0,
            saw_terminal_usage: false,
            feed,
            sse_parser: Some(sse_parser),
            bytes_since_event: 0,
            inspection_aborted: false,
        }
    }

    fn inspect_chunk(&mut self, chunk: &Bytes) {
        if self.sse_parser.is_none() || chunk.is_empty() {
            return;
        }
        self.bytes_since_event = self.bytes_since_event.saturating_add(chunk.len());
        if self.bytes_since_event > MAX_GATEWAY_BUFFERED_BODY_BYTES {
            // Abort incremental SSE inspection on pathological unbounded events without
            // interrupting raw byte pass-through, and fail closed on EOF token settlement.
            self.inspection_aborted = true;
            self.sse_parser = None;
            if let Ok(mut q) = self.feed.lock() {
                q.chunks.clear();
                q.eof = true;
            }
            return;
        }
        if let Ok(mut q) = self.feed.lock() {
            q.chunks.push_back(chunk.clone());
        }
        self.drain_events();
    }

    fn finish_sse(&mut self) {
        if self.sse_parser.is_none() {
            return;
        }
        if let Ok(mut q) = self.feed.lock() {
            q.eof = true;
        }
        self.drain_events();
    }

    fn drain_events(&mut self) {
        let waker = futures_util::task::noop_waker_ref();
        let mut cx = Context::from_waker(waker);
        while let Some(parser) = self.sse_parser.as_mut() {
            match parser.as_mut().poll_next(&mut cx) {
                Poll::Ready(Some(Ok(event))) => {
                    self.bytes_since_event = 0;
                    self.record_event_data(&event.event, &event.data);
                }
                Poll::Ready(Some(Err(_))) => {
                    self.inspection_aborted = true;
                    self.bytes_since_event = 0;
                }
                Poll::Ready(None) => {
                    if !self.feed.lock().is_ok_and(|q| q.eof) {
                        self.inspection_aborted = true;
                    }
                    self.sse_parser = None;
                    break;
                }
                Poll::Pending => break,
            }
        }
    }

    fn record_event_data(&mut self, event_name: &str, data: &str) {
        let payload = data.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return;
        }
        let Ok(val) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        let Some(frame) = classify_sse_usage(event_name, &val) else {
            return;
        };
        match frame {
            SseUsageFrame::AnthropicStart {
                input_tokens,
                output_tokens,
            } => {
                // `message_start` reports provisional input tokens only; never mark terminal
                // accounting complete until a `message_delta` (or terminal cumulative) frame arrives.
                self.anthropic_input_tokens = self.anthropic_input_tokens.max(input_tokens);
                self.anthropic_output_tokens = self.anthropic_output_tokens.max(output_tokens);
            }
            SseUsageFrame::AnthropicDelta {
                input_tokens,
                output_tokens,
                terminal,
            } => {
                if let Some(inp) = input_tokens {
                    self.anthropic_input_tokens = self.anthropic_input_tokens.max(inp);
                }
                self.anthropic_output_tokens = self.anthropic_output_tokens.max(output_tokens);
                if terminal {
                    self.saw_terminal_usage = true;
                }
            }
            SseUsageFrame::Cumulative { total, terminal } => {
                self.cumulative_total_tokens = self.cumulative_total_tokens.max(total);
                if terminal {
                    self.saw_terminal_usage = true;
                }
            }
        }
        let effective = self.cumulative_total_tokens.max(
            self.anthropic_input_tokens
                .saturating_add(self.anthropic_output_tokens),
        );
        if effective > self.observed_tokens {
            let delta = effective.saturating_sub(self.observed_tokens);
            self.observed_tokens = effective;
            if let Some(guard) = self.budget_guard.as_mut() {
                guard.record_observed(delta);
            }
        }
    }
}

impl Stream for SseUsageStream {
    type Item = Result<Bytes, reqwest::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                self.inspect_chunk(&chunk);
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(None) => {
                self.finish_sse();
                if let Some(guard) = self.budget_guard.take() {
                    if self.inspection_aborted || !self.saw_terminal_usage {
                        // Fail closed when inspection aborted or no terminal usage frame arrived
                        // (including provisional-only `message_start` or zero-usage frames) so an
                        // upstream cannot release reserved budget with partial accounting.
                        let charge = self.observed_tokens.max(guard.reserved);
                        guard.settle_best_effort(charge);
                    } else {
                        guard.settle_best_effort(self.observed_tokens);
                    }
                }
                Poll::Ready(None)
            }
            other => other,
        }
    }
}

/// Holds gateway configuration, pooled HTTP/HTTPS client, token usage accounting,
/// and signs/verifies short-lived RFC 7515 EdDSA JWT run tokens.
pub struct GatewayState {
    /// `None` until [`Self::configure`] runs.
    configured: Mutex<Option<ConfiguredGateway>>,
    diagnosis_model: Mutex<Option<String>>,
    usage_by_run: Arc<Mutex<BTreeMap<String, RunTokenBudget>>>,
    store: RwLock<Option<Arc<ControlStore>>>,
}

/// The configuration the gateway forwards with and the upstream client built for it, set
/// together so a request never reads one without the other.
struct ConfiguredGateway {
    config: GatewayConfig,
    client: reqwest::Client,
}

impl Default for GatewayState {
    fn default() -> Self {
        Self::new()
    }
}

impl GatewayState {
    /// Creates a disabled gateway state (default).
    #[must_use]
    pub fn new() -> Self {
        Self {
            configured: Mutex::new(None),
            diagnosis_model: Mutex::new(diagnosis_model_from_env()),
            usage_by_run: Arc::new(Mutex::new(BTreeMap::new())),
            store: RwLock::new(None),
        }
    }

    /// Attaches a durable [`ControlStore`] so gateway token budgets are shared across
    /// Control Plane pods and survive daemon restarts.
    pub fn attach_store(&self, store: Arc<ControlStore>) {
        if let Ok(mut slot) = self.store.write() {
            *slot = Some(store);
        }
    }

    fn attached_store(&self) -> Option<Arc<ControlStore>> {
        self.store.read().ok().and_then(|g| g.clone())
    }

    /// Configures and enables (or disables) the included model gateway, whose upstream client
    /// trusts the roots of `ca_bundle`.
    pub fn configure(&self, cfg: GatewayConfig, ca_bundle: &CaBundle) -> Result<(), ProtocolError> {
        cfg.validate()?;
        let client = build_gateway_client(ca_bundle)?;
        let mut configured = self.configured.lock().map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("lock"),
                "gateway configuration mutex poisoned",
            )
        })?;
        *configured = Some(ConfiguredGateway {
            config: cfg,
            client,
        });
        Ok(())
    }

    /// Returns whether the included gateway is currently enabled.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.configured
            .lock()
            .is_ok_and(|g| g.as_ref().is_some_and(|c| c.config.enabled))
    }

    /// Returns a snapshot of the gateway configuration.
    #[must_use]
    pub fn snapshot(&self) -> GatewayConfig {
        self.configured
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.config.clone()))
            .unwrap_or_default()
    }

    /// Sets or clears the explicit operator opt-in model for read-only `work.diagnose`.
    /// Empty, `"auto"`, whitespace-containing, control-character, or oversized values disable opt-in.
    pub fn set_diagnosis_model(&self, model: Option<String>) {
        let normalized = model.as_deref().and_then(normalize_diagnosis_model);
        if let Ok(mut g) = self.diagnosis_model.lock() {
            *g = normalized;
        }
    }

    /// Returns the explicit operator opt-in model configured for read-only `work.diagnose`, if any.
    #[must_use]
    pub fn diagnosis_model(&self) -> Option<String> {
        self.diagnosis_model.lock().ok().and_then(|g| g.clone())
    }

    /// Returns the configured gateway settings and matching HTTP/HTTPS client atomically
    /// so callers never pair one configuration with a client built for another.
    #[must_use]
    pub(crate) fn configured_snapshot(&self) -> Option<(GatewayConfig, reqwest::Client)> {
        self.configured
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| (c.config.clone(), c.client.clone())))
    }

    /// Returns cumulative upstream token usage settled by the gateway for `run_id`.
    #[must_use]
    pub fn recorded_tokens(&self, run_id: &str) -> u64 {
        let local = self
            .usage_by_run
            .lock()
            .ok()
            .and_then(|g| g.get(run_id).map(|b| b.used))
            .unwrap_or(0);
        let durable = self
            .attached_store()
            .and_then(|db| db.get_gateway_run_usage(run_id).ok())
            .unwrap_or(0);
        local.max(durable)
    }

    /// Refresh the observed floor before admission. A late turn receipt can
    /// arrive between requests, even when this daemon already tracks the run.
    pub(crate) fn reconcile_run_usage(
        &self,
        run_id: &str,
        observed: u64,
    ) -> Result<(), ProtocolError> {
        if observed == 0 {
            return Ok(());
        }
        if let Some(db) = self.attached_store() {
            db.seed_gateway_run_usage_floor(
                run_id,
                observed,
                jiff::Timestamp::now().as_millisecond(),
            )
            .map_err(|err| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("gateway_budget_store_unavailable"),
                    err.to_string(),
                )
            })?;
        } else {
            let mut guard = self.usage_by_run.lock().map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("lock"),
                    "gateway token budget mutex poisoned",
                )
            })?;
            let budget = guard.entry(run_id.to_string()).or_default();
            budget.used = budget.used.max(observed);
        }
        Ok(())
    }

    /// Evicts a finished, closed, or deleted run's in-memory token-budget tracker entry
    /// so long-running daemons bound memory across thousands of runs.
    pub fn evict_run(&self, run_id: &str) {
        if let Ok(mut guard) = self.usage_by_run.lock() {
            guard.remove(run_id);
        }
    }

    /// Issues a standard RFC 7515 EdDSA JWT run token via `jsonwebtoken`
    /// (`<base64url(header)>.<base64url(claims)>.<base64url(ed25519_sig)>`).
    #[must_use]
    pub fn issue_run_token(keypair: &PolicyKeyPair, claims: &RunTokenClaims) -> String {
        let kid = if claims.key_id.is_empty() {
            keypair.key_id()
        } else {
            claims.key_id.as_str()
        };
        let mut header = Header::new(Algorithm::EdDSA);
        header.typ = Some("JWT".to_string());
        header.kid = Some(kid.to_string());
        let payload = JwtPayload {
            claims,
            iss: GATEWAY_JWT_ISSUER,
            aud: GATEWAY_JWT_AUDIENCE,
            token_use: GATEWAY_JWT_TOKEN_USE,
            exp: claims.expires_at_ms.div_euclid(1_000),
            sub: &claims.actor_id,
        };
        let pkcs8 = Zeroizing::new(keypair.ed25519_pkcs8_der());
        let encoding_key = EncodingKey::from_ed_der(pkcs8.as_ref());
        jsonwebtoken::encode(&header, &payload, &encoding_key).unwrap_or_default()
    }

    /// Verifies an RFC 7515 EdDSA JWT run token against `public_key_bytes` at `now_ms`
    /// using the shared `jsonwebtoken` verifier.
    pub fn verify_run_token(
        token: &str,
        public_key_bytes: &[u8; 32],
        now_ms: i64,
    ) -> Result<RunTokenClaims, ProtocolError> {
        let header = jsonwebtoken::decode_header(token).map_err(|err| {
            let is_alg = matches!(
                err.kind(),
                jsonwebtoken::errors::ErrorKind::InvalidAlgorithm
                    | jsonwebtoken::errors::ErrorKind::InvalidAlgorithmName
            );
            ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some(if is_alg {
                    "invalid_run_token_alg"
                } else {
                    "invalid_run_token"
                }),
                format!("invalid gateway JWT header: {err}"),
            )
        })?;
        if header.alg != Algorithm::EdDSA {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_run_token_alg"),
                "unsupported gateway JWT alg; expected `EdDSA`",
            ));
        }
        if let Some(ref typ) = header.typ {
            if !typ.eq_ignore_ascii_case("JWT") {
                return Err(ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("invalid_run_token"),
                    format!("unexpected gateway JWT typ `{typ}`"),
                ));
            }
        }

        let x_b64 = URL_SAFE_NO_PAD.encode(public_key_bytes);
        let decoding_key = DecodingKey::from_ed_components(&x_b64).map_err(|err| {
            ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_run_token_signature"),
                format!("invalid gateway verification key: {err}"),
            )
        })?;
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.validate_exp = false;
        validation.set_issuer(&[GATEWAY_JWT_ISSUER]);
        validation.set_audience(&[GATEWAY_JWT_AUDIENCE]);
        validation.required_spec_claims =
            ["iss".to_string(), "aud".to_string()].into_iter().collect();

        let token_data = jsonwebtoken::decode::<VerifiedJwtPayload>(
            token,
            &decoding_key,
            &validation,
        )
        .map_err(|err| {
            let rule = match err.kind() {
                jsonwebtoken::errors::ErrorKind::InvalidSignature => "invalid_run_token_signature",
                jsonwebtoken::errors::ErrorKind::InvalidAlgorithm
                | jsonwebtoken::errors::ErrorKind::InvalidAlgorithmName => "invalid_run_token_alg",
                _ => "invalid_run_token",
            };
            ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some(rule),
                format!("gateway run token verification failed: {err}"),
            )
        })?;
        if token_data.claims.token_use != GATEWAY_JWT_TOKEN_USE {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_run_token"),
                "unexpected gateway JWT token_use claim",
            ));
        }
        let claims = token_data.claims.claims;
        if let Some(ref header_kid) = header.kid {
            if !claims.key_id.is_empty() && header_kid != &claims.key_id {
                return Err(ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("invalid_run_token"),
                    "gateway JWT header kid does not match token claims key_id",
                ));
            }
        }
        if now_ms >= claims.expires_at_ms {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("run_token_expired"),
                "gateway run token has expired",
            ));
        }
        Ok(claims)
    }

    /// Renders the RFC 8037 Ed25519 public key document for `GET /.well-known/jwks.json`.
    #[must_use]
    pub fn jwks_json(keypair: &PolicyKeyPair) -> Value {
        json!({
            "keys": [
                {
                    "kty": "OKP",
                    "crv": "Ed25519",
                    "use": "sig",
                    "alg": "EdDSA",
                    "kid": keypair.key_id(),
                    "x": keypair.public_key_jwk_x(),
                }
            ]
        })
    }

    /// Verifies `bearer_run_token`, validates requested `model` and `max_tokens` against
    /// token claims and reserves in-flight run budget atomically, injects the server-side
    /// provider API key, and returns a live streaming upstream HTTP/HTTPS response.
    pub async fn forward_request_stream(
        &self,
        keypair: &PolicyKeyPair,
        bearer_run_token: &str,
        body: &[u8],
        passthrough_headers: &HeaderMap,
        now_ms: i64,
    ) -> Result<GatewayUpstreamResponse, ProtocolError> {
        let claims = Self::verify_run_token(bearer_run_token, &keypair.public_key_bytes(), now_ms)?;
        self.forward_request_stream_for_claims(&claims, body, passthrough_headers)
            .await
    }

    /// Forwards a gateway request for already-verified [`RunTokenClaims`] after the caller
    /// has confirmed the owning run is still live and seeded any persisted token spend.
    pub async fn forward_request_stream_for_claims(
        &self,
        claims: &RunTokenClaims,
        body: &[u8],
        passthrough_headers: &HeaderMap,
    ) -> Result<GatewayUpstreamResponse, ProtocolError> {
        let (cfg, client) = match self.configured.lock() {
            Ok(g) => match g.as_ref() {
                Some(c) if c.config.enabled => (c.config.clone(), c.client.clone()),
                _ => {
                    return Err(ProtocolError::new(
                        ErrorCode::Refused,
                        Some("gateway_disabled"),
                        "model gateway is disabled on this server",
                    ));
                }
            },
            Err(_) => {
                return Err(ProtocolError::new(
                    ErrorCode::Internal,
                    Some("lock"),
                    "gateway configuration mutex poisoned",
                ));
            }
        };
        cfg.validate()?;
        let budget_guard = self.validate_and_reserve_budget(claims, body)?;

        let url = build_upstream_url(&cfg.upstream_endpoint, &cfg.upstream_path);

        let header_name = match HeaderName::from_bytes(cfg.provider_header.as_bytes()) {
            Ok(name) => name,
            Err(err) => {
                budget_guard.cancel();
                return Err(ProtocolError::invalid(
                    "invalid_gateway_header",
                    format!(
                        "invalid gateway provider header `{}`: {err}",
                        cfg.provider_header
                    ),
                ));
            }
        };
        let header_value = match HeaderValue::from_str(&cfg.provider_api_key) {
            Ok(val) => val,
            Err(err) => {
                budget_guard.cancel();
                return Err(ProtocolError::invalid(
                    "invalid_gateway_api_key",
                    format!("invalid gateway provider API key header value: {err}"),
                ));
            }
        };

        let mut req = client
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(header_name, header_value)
            .body(body.to_vec());

        // Forward safe provider protocol headers (never forwarding the client's run token).
        for name in [
            "accept",
            "anthropic-version",
            "anthropic-beta",
            "openai-beta",
        ] {
            if let Some(val) = passthrough_headers.get(name) {
                req = req.header(name, val);
            }
        }

        let response = match req.send().await {
            Ok(resp) => resp,
            Err(e) => {
                budget_guard.cancel();
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("gateway_upstream"),
                    format!("cannot reach gateway upstream `{url}`: {e}"),
                ));
            }
        };

        let status = response.status();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/json")
            .to_string();
        let is_sse = content_type
            .to_ascii_lowercase()
            .starts_with("text/event-stream");

        Ok(GatewayUpstreamResponse {
            status,
            content_type,
            is_sse,
            response,
            budget_guard,
        })
    }

    fn validate_and_reserve_budget(
        &self,
        claims: &RunTokenClaims,
        body: &[u8],
    ) -> Result<RunTokenBudgetGuard, ProtocolError> {
        let parsed: Value = serde_json::from_slice(body).map_err(|_| {
            ProtocolError::invalid(
                "invalid_gateway_body",
                "gateway request body must be a valid JSON object",
            )
        })?;
        let Some(obj) = parsed.as_object() else {
            return Err(ProtocolError::invalid(
                "invalid_gateway_body",
                "gateway request body must be a JSON object",
            ));
        };

        if !claims.allowed_models.is_empty() {
            let Some(model) = obj.get("model").and_then(Value::as_str) else {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("gateway_model_denied"),
                    "gateway request must specify an allowed string `model` field",
                ));
            };
            let config = self.snapshot();
            let cli = config.canonical_provider_kind().and_then(KnownCli::from_id);
            if !token_allows_model(&claims.allowed_models, cli, model) {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("gateway_model_denied"),
                    format!("run token does not allow model `{model}`"),
                ));
            }
        }

        let requested_max = extract_requested_max_tokens(obj)?;

        let attached_store = self.attached_store();
        let Some(cap) = claims.max_tokens else {
            return Ok(RunTokenBudgetGuard {
                tracker: Arc::clone(&self.usage_by_run),
                store: attached_store,
                run_id: claims.run_id.clone(),
                reserved: 0,
                observed: 0,
                durable_reserved: false,
                settled: false,
            });
        };
        if let Some(ref db) = attached_store {
            let now_ms = jiff::Timestamp::now().as_millisecond();
            let durable_used = db.get_gateway_run_usage(&claims.run_id).map_err(|err| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("gateway_budget_store_unavailable"),
                    format!("failed reading durable gateway run token usage: {err}"),
                )
            })?;
            if durable_used >= cap {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("gateway_token_cap_exceeded"),
                    format!(
                        "run `{}` reached its gateway token cap ({durable_used} / {cap})",
                        claims.run_id
                    ),
                ));
            }
            let remaining = cap.saturating_sub(durable_used);
            if let Some(req_max) = requested_max {
                if req_max > remaining {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("gateway_token_cap_exceeded"),
                        format!(
                            "requested max_tokens ({req_max}) exceeds remaining run token cap ({remaining} / {cap})"
                        ),
                    ));
                }
            }
            let reserve = requested_max.unwrap_or(remaining);
            let (after_total, allowed) = db
                .add_gateway_run_usage(&claims.run_id, reserve, now_ms, Some(cap))
                .map_err(|err| {
                    ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("gateway_budget_store_unavailable"),
                        format!("failed reserving durable gateway run token budget: {err}"),
                    )
                })?;
            if !allowed {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("gateway_token_cap_exceeded"),
                    format!(
                        "run `{}` reached its gateway token cap ({after_total} / {cap})",
                        claims.run_id
                    ),
                ));
            }
            return Ok(RunTokenBudgetGuard {
                tracker: Arc::clone(&self.usage_by_run),
                store: attached_store,
                run_id: claims.run_id.clone(),
                reserved: reserve,
                observed: 0,
                durable_reserved: true,
                settled: false,
            });
        }

        let reserved = {
            let mut guard = self.usage_by_run.lock().map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("lock"),
                    "gateway token budget mutex poisoned",
                )
            })?;
            let entry = guard.entry(claims.run_id.clone()).or_default();
            let committed = entry.used.saturating_add(entry.in_flight);
            if committed >= cap {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("gateway_token_cap_exceeded"),
                    format!(
                        "run `{}` reached its gateway token cap ({committed} / {cap})",
                        claims.run_id
                    ),
                ));
            }
            let remaining = cap.saturating_sub(committed);
            if let Some(req_max) = requested_max {
                if req_max > remaining {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("gateway_token_cap_exceeded"),
                        format!(
                            "requested max_tokens ({req_max}) exceeds remaining run token cap ({remaining} / {cap})"
                        ),
                    ));
                }
            }
            let reserve = requested_max.unwrap_or(remaining);
            entry.in_flight = entry.in_flight.saturating_add(reserve);
            reserve
        };

        Ok(RunTokenBudgetGuard {
            tracker: Arc::clone(&self.usage_by_run),
            store: None,
            run_id: claims.run_id.clone(),
            reserved,
            observed: 0,
            durable_reserved: false,
            settled: false,
        })
    }
}

fn normalize_diagnosis_model(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("auto")
        || trimmed.len() > MAX_DIAGNOSIS_MODEL_LEN
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn diagnosis_model_from_env() -> Option<String> {
    std::env::var("YUNTA_DIAGNOSIS_MODEL")
        .ok()
        .as_deref()
        .and_then(normalize_diagnosis_model)
}

fn build_gateway_client(ca_bundle: &CaBundle) -> Result<reqwest::Client, ProtocolError> {
    http_client_builder(ca_bundle)
        .and_then(|builder| {
            builder
                .connect_timeout(Duration::from_secs(GATEWAY_CONNECT_TIMEOUT_SECS))
                .tcp_nodelay(true)
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .build()
        })
        .map_err(|err| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("gateway_client_init"),
                format!("failed to initialize gateway HTTP client: {err}"),
            )
        })
}

fn build_upstream_url(endpoint: &str, path: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let norm_path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    if let Ok(mut parsed) = url::Url::parse(&candidate) {
        let base_path = parsed.path().trim_end_matches('/');
        let (path_only, query) = match norm_path.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (norm_path.as_str(), None),
        };
        let combined = if base_path.is_empty() {
            path_only.to_string()
        } else {
            format!("{base_path}{path_only}")
        };
        parsed.set_path(&combined);
        if let Some(q) = query {
            parsed.set_query(Some(q));
        }
        return parsed.into();
    }
    format!("{candidate}{norm_path}")
}

fn extract_requested_max_tokens(
    obj: &serde_json::Map<String, Value>,
) -> Result<Option<u64>, ProtocolError> {
    let mut max_seen: Option<u64> = None;
    for field in ["max_tokens", "max_completion_tokens", "max_output_tokens"] {
        let Some(val) = obj.get(field) else {
            continue;
        };
        if val.is_null() {
            continue;
        }
        let Some(n) = val.as_u64() else {
            return Err(ProtocolError::invalid(
                "invalid_max_tokens",
                format!("`{field}` must be a positive integer"),
            ));
        };
        if n == 0 {
            return Err(ProtocolError::invalid(
                "invalid_max_tokens",
                format!("`{field}` must be a positive integer"),
            ));
        }
        max_seen = Some(max_seen.map_or(n, |cur| cur.max(n)));
    }
    Ok(max_seen)
}

enum SseUsageFrame {
    AnthropicStart {
        input_tokens: u64,
        output_tokens: u64,
    },
    AnthropicDelta {
        input_tokens: Option<u64>,
        output_tokens: u64,
        terminal: bool,
    },
    Cumulative {
        total: u64,
        terminal: bool,
    },
}

fn classify_sse_usage(event_name: &str, val: &Value) -> Option<SseUsageFrame> {
    let ev_type = val.get("type").and_then(Value::as_str).or_else(|| {
        let trimmed = event_name.trim();
        (!trimmed.is_empty() && trimmed != "message").then_some(trimmed)
    });
    if ev_type == Some("message_start") {
        let obj = val
            .get("message")
            .and_then(|m| m.get("usage"))
            .or_else(|| val.get("usage"))?
            .as_object()?;
        let input = obj
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .saturating_add(
                obj.get("cache_creation_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            )
            .saturating_add(
                obj.get("cache_read_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            );
        let output = obj
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        return Some(SseUsageFrame::AnthropicStart {
            input_tokens: input,
            output_tokens: output,
        });
    }
    if ev_type == Some("message_delta") {
        let obj = val.get("usage")?.as_object()?;
        let output = obj.get("output_tokens").and_then(Value::as_u64)?;
        let input = obj.get("input_tokens").and_then(Value::as_u64).map(|base| {
            base.saturating_add(
                obj.get("cache_creation_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            )
            .saturating_add(
                obj.get("cache_read_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            )
        });
        let terminal = output > 0 || input.is_some_and(|n| n > 0);
        return Some(SseUsageFrame::AnthropicDelta {
            input_tokens: input,
            output_tokens: output,
            terminal,
        });
    }
    if matches!(ev_type, Some("response.created" | "response.in_progress")) {
        let total = extract_usage_tokens(val).unwrap_or(0);
        return Some(SseUsageFrame::Cumulative {
            total,
            terminal: false,
        });
    }
    if ev_type == Some("response.completed") {
        let total = extract_usage_tokens(val)?;
        return Some(SseUsageFrame::Cumulative {
            total,
            terminal: total > 0,
        });
    }
    let usage = val
        .get("usage")
        .or_else(|| val.get("message").and_then(|m| m.get("usage")))
        .or_else(|| val.get("response").and_then(|r| r.get("usage")))?;
    let obj = usage.as_object()?;
    let total = extract_usage_tokens(val)?;
    let has_total_pos = obj
        .get("total_tokens")
        .and_then(Value::as_u64)
        .is_some_and(|n| n > 0);
    let has_output_pos = obj
        .get("output_tokens")
        .or_else(|| obj.get("completion_tokens"))
        .and_then(Value::as_u64)
        .is_some_and(|n| n > 0);
    Some(SseUsageFrame::Cumulative {
        total,
        terminal: has_total_pos || has_output_pos,
    })
}

fn extract_usage_tokens(val: &Value) -> Option<u64> {
    let usage = val
        .get("usage")
        .or_else(|| val.get("message").and_then(|m| m.get("usage")))
        .or_else(|| val.get("response").and_then(|r| r.get("usage")))?;
    let obj = usage.as_object()?;
    if let Some(total) = obj.get("total_tokens").and_then(Value::as_u64) {
        return Some(total);
    }
    let input = obj
        .get("input_tokens")
        .or_else(|| obj.get("prompt_tokens"))
        .and_then(Value::as_u64);
    let cache_creation = obj
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = obj
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = obj
        .get("output_tokens")
        .or_else(|| obj.get("completion_tokens"))
        .and_then(Value::as_u64);
    if input.is_none() && output.is_none() {
        return None;
    }
    Some(
        input
            .unwrap_or(0)
            .saturating_add(cache_creation)
            .saturating_add(cache_read)
            .saturating_add(output.unwrap_or(0)),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use yunta_providers::launch::ModelApi;

    fn test_claims() -> RunTokenClaims {
        RunTokenClaims {
            run_id: "run-1".into(),
            actor_id: "alice".into(),
            project: "default".into(),
            allowed_models: vec!["claude-sonnet-4-6".into()],
            max_tokens: Some(1_000),
            expires_at_ms: 1_700_000_060_000,
            key_id: "kid-1".into(),
        }
    }

    #[test]
    fn gateway_late_receipts_preserve_in_flight_capacity() {
        let gateway = GatewayState::new();
        let mut claims = test_claims();
        claims.allowed_models.clear();
        let run = &claims.run_id;
        gateway.reconcile_run_usage(run, 950).unwrap();
        let first = gateway
            .validate_and_reserve_budget(&claims, br#"{"max_tokens":20}"#)
            .unwrap();
        gateway.reconcile_run_usage(run, 975).unwrap();
        gateway.reconcile_run_usage(run, 950).unwrap();
        assert!(gateway
            .validate_and_reserve_budget(&claims, br#"{"max_tokens":6}"#)
            .is_err());
        let second = gateway
            .validate_and_reserve_budget(&claims, br#"{"max_tokens":5}"#)
            .unwrap();
        first.settle_checked(8).unwrap();
        second.cancel();
        assert_eq!(gateway.recorded_tokens(run), 983);
    }

    #[test]
    fn jsonwebtoken_eddsa_roundtrip_and_rejection_cases() {
        let kp = PolicyKeyPair::from_seed("kid-1", [7u8; 32]);
        let claims = test_claims();
        let token = GatewayState::issue_run_token(&kp, &claims);
        assert_eq!(token.split('.').count(), 3);

        let verified =
            GatewayState::verify_run_token(&token, &kp.public_key_bytes(), 1_700_000_000_000)
                .unwrap();
        assert_eq!(verified, claims);

        // Wrong signing key rejected with invalid_run_token_signature.
        let other = PolicyKeyPair::from_seed("kid-1", [9u8; 32]);
        let bad_sig =
            GatewayState::verify_run_token(&token, &other.public_key_bytes(), 1_700_000_000_000)
                .unwrap_err();
        assert_eq!(bad_sig.rule.as_deref(), Some("invalid_run_token_signature"));

        // Expired token rejected against injected now_ms.
        let expired =
            GatewayState::verify_run_token(&token, &kp.public_key_bytes(), 1_700_000_060_000)
                .unwrap_err();
        assert_eq!(expired.rule.as_deref(), Some("run_token_expired"));

        // `alg: HS256` rejected with invalid_run_token_alg; `alg: none` rejected unauthenticated.
        let hs_hdr = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT","kid":"kid-1"}"#);
        let payload_seg = token.split('.').nth(1).unwrap();
        let alg_hs = format!("{hs_hdr}.{payload_seg}.AAAA");
        let err_hs =
            GatewayState::verify_run_token(&alg_hs, &kp.public_key_bytes(), 1_700_000_000_000)
                .unwrap_err();
        assert_eq!(err_hs.rule.as_deref(), Some("invalid_run_token_alg"));

        // Ed25519 JWT signed with the same keypair but wrong `iss`/`aud`/`token_use` MUST fail.
        let mut hdr = Header::new(Algorithm::EdDSA);
        hdr.typ = Some("JWT".to_string());
        hdr.kid = Some("kid-1".to_string());
        let pkcs8 = Zeroizing::new(kp.ed25519_pkcs8_der());
        let enc_key = EncodingKey::from_ed_der(pkcs8.as_ref());
        let wrong_use = jsonwebtoken::encode(
            &hdr,
            &json!({
                "run_id": "run-1",
                "actor_id": "alice",
                "project": "default",
                "allowed_models": ["claude-sonnet-4-6"],
                "max_tokens": 1_000,
                "expires_at_ms": 1_700_000_060_000i64,
                "key_id": "kid-1",
                "iss": "other-issuer",
                "aud": "other-audience",
                "token_use": "policy_bundle",
                "exp": 1_700_000_060i64,
                "sub": "alice",
            }),
            &enc_key,
        )
        .unwrap();
        let wrong_err =
            GatewayState::verify_run_token(&wrong_use, &kp.public_key_bytes(), 1_700_000_000_000)
                .unwrap_err();
        assert_eq!(wrong_err.code, ErrorCode::Unauthenticated);

        // A cap of nothing is reached before anything is used.
        let gw = GatewayState::new();
        let mut spent = claims.clone();
        spent.max_tokens = Some(0);
        let refused = gw
            .validate_and_reserve_budget(&spent, br#"{"model":"claude-sonnet-4-6"}"#)
            .err()
            .expect("a run with nothing left must be refused");
        assert_eq!(refused.rule.as_deref(), Some("gateway_token_cap_exceeded"));

        // The API an upstream path speaks is read from its last segments, slash-prefixed or not;
        // a chat-completions upstream speaks no API a catalog CLI speaks.
        for (path, api) in [
            ("/responses", Some(ModelApi::OpenAiResponses)),
            ("responses", Some(ModelApi::OpenAiResponses)),
            ("/v1/responses", Some(ModelApi::OpenAiResponses)),
            ("/messages", Some(ModelApi::AnthropicMessages)),
            ("api/v1/messages/", Some(ModelApi::AnthropicMessages)),
            ("/chat/completions", None),
            ("/v1/chat/completions", None),
        ] {
            let c = GatewayConfig {
                upstream_path: path.to_string(),
                ..GatewayConfig::default()
            };
            assert_eq!(c.api(), api, "{path}");
        }

        let forged_hdr = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT","kid":"kid-1"}"#);
        let alg_none = format!("{forged_hdr}.{payload_seg}.");
        let err =
            GatewayState::verify_run_token(&alg_none, &kp.public_key_bytes(), 1_700_000_000_000)
                .unwrap_err();
        assert_eq!(err.code, ErrorCode::Unauthenticated);
    }

    /// The payload of `token`, changed by `change`, between the header and the signature it had.
    fn altered(token: &str, change: impl FnOnce(&mut serde_json::Map<String, Value>)) -> String {
        let parts: Vec<&str> = token.split('.').collect();
        let [header, payload, signature] = parts.as_slice() else {
            panic!("a token has three parts: {token}");
        };
        let mut claims: serde_json::Map<String, Value> =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
        change(&mut claims);
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
        format!("{header}.{payload}.{signature}")
    }

    /// The cap of a run is part of what is signed, and so is that a run has none.
    #[test]
    fn a_token_is_refused_once_its_cap_was_altered() {
        let kp = PolicyKeyPair::from_seed("kid-1", [7u8; 32]);
        let read = |token: &str| {
            GatewayState::verify_run_token(token, &kp.public_key_bytes(), 1_700_000_000_000)
        };
        let capped = GatewayState::issue_run_token(&kp, &test_claims());
        let uncapped = RunTokenClaims {
            max_tokens: None,
            ..test_claims()
        };
        let uncapped_token = GatewayState::issue_run_token(&kp, &uncapped);
        assert_eq!(read(&uncapped_token).unwrap(), uncapped);
        assert_eq!(read(&altered(&capped, |_| ())).unwrap(), test_claims());

        for (token, cap) in [
            (&capped, json!(2_000_000)),
            (&capped, Value::Null),
            (&uncapped_token, json!(1)),
        ] {
            let refused = read(&altered(token, |claims| {
                claims.insert("max_tokens".into(), cap.clone());
            }));
            let refused = refused.expect_err("an altered cap must be refused");
            assert_eq!(refused.code, ErrorCode::Unauthenticated);
            assert_eq!(
                refused.rule.as_deref(),
                Some("invalid_run_token_signature"),
                "{cap}"
            );
        }
        let refused = read(&altered(&capped, |claims| {
            claims.remove("max_tokens");
        }));
        let refused = refused.expect_err("a cap taken out must be refused");
        assert_eq!(refused.rule.as_deref(), Some("invalid_run_token_signature"));
    }

    /// Even one this daemon's key signed: a cap that is missing or cannot be read is never none.
    #[test]
    fn a_token_that_does_not_say_whether_it_has_a_cap_is_refused() {
        let kp = PolicyKeyPair::from_seed("kid-1", [7u8; 32]);
        let signed = |cap: Option<Value>| {
            let mut claims = json!({
                "run_id": "run-1",
                "actor_id": "alice",
                "project": "default",
                "allowed_models": [],
                "expires_at_ms": 1_700_000_060_000i64,
                "key_id": "kid-1",
                "iss": GATEWAY_JWT_ISSUER,
                "aud": GATEWAY_JWT_AUDIENCE,
                "token_use": GATEWAY_JWT_TOKEN_USE,
                "exp": 1_700_000_060i64,
                "sub": "alice",
            });
            if let (Some(cap), Some(claims)) = (cap, claims.as_object_mut()) {
                claims.insert("max_tokens".into(), cap);
            }
            let mut header = Header::new(Algorithm::EdDSA);
            header.kid = Some("kid-1".to_string());
            let pkcs8 = Zeroizing::new(kp.ed25519_pkcs8_der());
            let key = EncodingKey::from_ed_der(pkcs8.as_ref());
            let token = jsonwebtoken::encode(&header, &claims, &key).unwrap();
            GatewayState::verify_run_token(&token, &kp.public_key_bytes(), 1_700_000_000_000)
                .map(|claims| claims.max_tokens)
                .map_err(|refused| refused.rule)
        };
        assert_eq!(signed(Some(json!(1_000))), Ok(Some(1_000)));
        assert_eq!(signed(Some(Value::Null)), Ok(None));
        for unreadable in [None, Some(json!("none")), Some(json!(-1)), Some(json!(1.5))] {
            let refused = signed(unreadable.clone());
            assert_eq!(
                refused,
                Err(Some("invalid_run_token".into())),
                "{unreadable:?}"
            );
        }
    }

    /// A run with no limit in tokens asks for as much as it wants, sets nothing aside, and counts
    /// what each answer says, with a store and without one.
    #[test]
    fn a_run_with_no_cap_is_never_refused_and_still_counted() {
        let uncapped = RunTokenClaims {
            max_tokens: None,
            allowed_models: Vec::new(),
            ..test_claims()
        };
        let run = &uncapped.run_id;
        let with_store = GatewayState::new();
        let store = yunta_store::sqlite::SqliteStore::open_in_memory().unwrap();
        with_store.attach_store(Arc::new(ControlStore::from(store)));
        for gateway in [GatewayState::new(), with_store] {
            gateway.reconcile_run_usage(run, 90_000_000).unwrap();
            let ask = |body: &[u8]| {
                gateway
                    .validate_and_reserve_budget(&uncapped, body)
                    .unwrap()
            };
            let named = ask(br#"{"max_tokens":64000}"#);
            let unnamed = ask(b"{}");
            let cut = ask(b"{}");
            assert_eq!(gateway.recorded_tokens(run), 90_000_000);
            named.settle_checked(1_200).unwrap();
            unnamed.settle_checked(300).unwrap();
            drop(cut);
            assert_eq!(gateway.recorded_tokens(run), 90_001_500);

            // The limit a person sets later counts what was used without one.
            let capped = RunTokenClaims {
                max_tokens: Some(90_001_600),
                ..uncapped.clone()
            };
            let left = |body: &[u8]| gateway.validate_and_reserve_budget(&capped, body);
            assert!(left(br#"{"max_tokens":101}"#).is_err());
            left(br#"{"max_tokens":100}"#).unwrap().cancel();
        }
    }

    #[test]
    fn gateway_config_validate_rejects_invalid_headers() {
        let mut bad = GatewayConfig {
            enabled: true,
            upstream_endpoint: "https://api.example.invalid".into(),
            upstream_path: GatewayConfig::default().upstream_path,
            provider_api_key: "secret\r\nX-Injected: 1".into(),
            provider_header: "x-api-key".into(),
        };
        assert_eq!(
            bad.validate().unwrap_err().rule.as_deref(),
            Some("invalid_gateway_api_key")
        );
        bad.provider_api_key = "valid-secret".into();
        bad.provider_header = "bad header name".into();
        assert_eq!(
            bad.validate().unwrap_err().rule.as_deref(),
            Some("invalid_gateway_header")
        );
        bad.provider_header = "x-api-key".into();
        assert!(bad.validate().is_ok());
    }

    #[test]
    fn diagnosis_model_opt_in_rejects_invalid_and_maps_canonical_providers() {
        let gw = GatewayState::new();
        gw.set_diagnosis_model(None);
        assert_eq!(gw.diagnosis_model(), None);

        for invalid in ["", "   ", "auto", "AUTO", "bad model", "bad\nmodel"] {
            gw.set_diagnosis_model(Some(invalid.into()));
            assert_eq!(gw.diagnosis_model(), None, "must reject `{invalid}`");
        }
        gw.set_diagnosis_model(Some("x".repeat(MAX_DIAGNOSIS_MODEL_LEN + 1)));
        assert_eq!(gw.diagnosis_model(), None);

        gw.set_diagnosis_model(Some("  claude-sonnet-4-20250514  ".into()));
        assert_eq!(
            gw.diagnosis_model().as_deref(),
            Some("claude-sonnet-4-20250514")
        );

        let claude_cfg = GatewayConfig {
            upstream_path: "/v1/messages".into(),
            ..GatewayConfig::default()
        };
        assert_eq!(claude_cfg.canonical_provider_kind(), Some("claude"));

        let codex_cfg = GatewayConfig {
            upstream_path: "/v1/responses".into(),
            ..GatewayConfig::default()
        };
        assert_eq!(codex_cfg.canonical_provider_kind(), Some("codex"));

        let unknown_cfg = GatewayConfig {
            upstream_path: "/v1/other".into(),
            ..GatewayConfig::default()
        };
        assert_eq!(unknown_cfg.canonical_provider_kind(), None);
    }

    #[tokio::test]
    async fn sse_usage_stream_parses_multiline_and_over_64kib_events_without_buffering() {
        let tracker = Arc::new(Mutex::new(BTreeMap::<String, RunTokenBudget>::new()));
        let guard = RunTokenBudgetGuard {
            tracker: Arc::clone(&tracker),
            store: None,
            run_id: "run-sse".into(),
            reserved: 100,
            observed: 0,
            durable_reserved: false,
            settled: false,
        };
        {
            tracker.lock().unwrap().insert(
                "run-sse".into(),
                RunTokenBudget {
                    used: 0,
                    in_flight: 100,
                },
            );
        }

        // Chunk 1: partial multi-line SSE event (must stream immediately without buffering).
        let big_pad = "x".repeat(72 * 1024);
        let chunk1 = Bytes::from(format!(
            "event: message_delta\r\ndata: {{\"pad\":\"{big_pad}\",\r\n"
        ));
        // Chunk 2: completes the >72 KiB multi-line JSON event with usage = 42.
        let chunk2 =
            Bytes::from("data: \"usage\":{\"input_tokens\":17,\"output_tokens\":25}}\r\n\r\n");
        let chunk3 = Bytes::from("data: [DONE]\n\n");

        let upstream = futures_util::stream::iter(vec![
            Ok::<Bytes, reqwest::Error>(chunk1.clone()),
            Ok(chunk2.clone()),
            Ok(chunk3.clone()),
        ]);
        let mut stream = SseUsageStream::new(Box::pin(upstream), guard);

        let got1 = stream.next().await.unwrap().unwrap();
        assert_eq!(
            got1, chunk1,
            "first SSE chunk must pass through immediately"
        );
        let got2 = stream.next().await.unwrap().unwrap();
        assert_eq!(got2, chunk2);
        let got3 = stream.next().await.unwrap().unwrap();
        assert_eq!(got3, chunk3);
        assert!(stream.next().await.is_none());

        let settled = tracker.lock().unwrap().get("run-sse").copied().unwrap();
        assert_eq!(settled.in_flight, 0);
        assert_eq!(settled.used, 42);
    }

    #[tokio::test]
    async fn sse_usage_stream_fails_closed_when_oversized_event_aborts_inspection() {
        let tracker = Arc::new(Mutex::new(BTreeMap::<String, RunTokenBudget>::new()));
        let guard = RunTokenBudgetGuard {
            tracker: Arc::clone(&tracker),
            store: None,
            run_id: "run-oversize".into(),
            reserved: 250,
            observed: 0,
            durable_reserved: false,
            settled: false,
        };
        tracker.lock().unwrap().insert(
            "run-oversize".into(),
            RunTokenBudget {
                used: 0,
                in_flight: 250,
            },
        );

        let huge_unseparated = Bytes::from(format!(
            "data: {}",
            "a".repeat(MAX_GATEWAY_BUFFERED_BODY_BYTES + 128)
        ));
        let upstream =
            futures_util::stream::iter(vec![Ok::<Bytes, reqwest::Error>(huge_unseparated.clone())]);
        let mut stream = SseUsageStream::new(Box::pin(upstream), guard);
        assert_eq!(stream.next().await.unwrap().unwrap(), huge_unseparated);
        assert!(stream.next().await.is_none());

        let settled = tracker
            .lock()
            .unwrap()
            .get("run-oversize")
            .copied()
            .unwrap();
        assert_eq!(settled.in_flight, 0);
        assert_eq!(
            settled.used, 250,
            "oversized-event inspection abort must fail closed and charge reserved tokens"
        );
    }

    #[tokio::test]
    async fn sse_usage_stream_charges_reservation_when_usage_omitted_and_parses_nested_response_usage(
    ) {
        assert_eq!(extract_usage_tokens(&serde_json::json!({})), None);
        assert_eq!(
            extract_usage_tokens(&serde_json::json!({ "usage": {} })),
            None
        );
        assert_eq!(
            extract_usage_tokens(&serde_json::json!({ "usage": { "total_tokens": 0 } })),
            Some(0)
        );
        assert_eq!(
            extract_usage_tokens(&serde_json::json!({
                "type": "response.completed",
                "response": { "usage": { "input_tokens": 12, "output_tokens": 8 } }
            })),
            Some(20)
        );

        let tracker = Arc::new(Mutex::new(BTreeMap::<String, RunTokenBudget>::new()));
        // Case 1: SSE stream completes cleanly with NO usage event -> must charge full `reserved`.
        let guard_missing = RunTokenBudgetGuard {
            tracker: Arc::clone(&tracker),
            store: None,
            run_id: "run-no-usage".into(),
            reserved: 180,
            observed: 0,
            durable_reserved: false,
            settled: false,
        };
        tracker.lock().unwrap().insert(
            "run-no-usage".into(),
            RunTokenBudget {
                used: 0,
                in_flight: 180,
            },
        );
        let upstream_missing = futures_util::stream::iter(vec![
            Ok::<Bytes, reqwest::Error>(Bytes::from("data: {\"delta\":\"hello\"}\n\n")),
            Ok(Bytes::from("data: [DONE]\n\n")),
        ]);
        let mut s_missing = SseUsageStream::new(Box::pin(upstream_missing), guard_missing);
        while s_missing.next().await.is_some() {}
        let settled_missing = tracker
            .lock()
            .unwrap()
            .get("run-no-usage")
            .copied()
            .unwrap();
        assert_eq!(settled_missing.in_flight, 0);
        assert_eq!(
            settled_missing.used, 180,
            "SSE completion without usage frame must charge reserved tokens rather than refunding to 0"
        );

        // Case 2: SSE stream carries nested `response.usage` -> settles exact observed count.
        let guard_nested = RunTokenBudgetGuard {
            tracker: Arc::clone(&tracker),
            store: None,
            run_id: "run-nested-usage".into(),
            reserved: 180,
            observed: 0,
            durable_reserved: false,
            settled: false,
        };
        tracker.lock().unwrap().insert(
            "run-nested-usage".into(),
            RunTokenBudget {
                used: 0,
                in_flight: 180,
            },
        );
        let upstream_nested = futures_util::stream::iter(vec![
            Ok::<Bytes, reqwest::Error>(Bytes::from(
                "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":8}}}\n\n",
            )),
            Ok(Bytes::from("data: [DONE]\n\n")),
        ]);
        let mut s_nested = SseUsageStream::new(Box::pin(upstream_nested), guard_nested);
        while s_nested.next().await.is_some() {}
        let settled_nested = tracker
            .lock()
            .unwrap()
            .get("run-nested-usage")
            .copied()
            .unwrap();
        assert_eq!(settled_nested.in_flight, 0);
        assert_eq!(settled_nested.used, 20);

        // Case 3: Provisional Anthropic `message_start` without a subsequent `message_delta`
        // must fail closed and charge reserved tokens instead of releasing budget on partial input.
        let guard_prov = RunTokenBudgetGuard {
            tracker: Arc::clone(&tracker),
            store: None,
            run_id: "run-provisional-only".into(),
            reserved: 200,
            observed: 0,
            durable_reserved: false,
            settled: false,
        };
        tracker.lock().unwrap().insert(
            "run-provisional-only".into(),
            RunTokenBudget {
                used: 0,
                in_flight: 200,
            },
        );
        let upstream_prov = futures_util::stream::iter(vec![
            Ok::<Bytes, reqwest::Error>(Bytes::from(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":15,\"output_tokens\":1}}}\n\n",
            )),
        ]);
        let mut s_prov = SseUsageStream::new(Box::pin(upstream_prov), guard_prov);
        while s_prov.next().await.is_some() {}
        let settled_prov = tracker
            .lock()
            .unwrap()
            .get("run-provisional-only")
            .copied()
            .unwrap();
        assert_eq!(settled_prov.in_flight, 0);
        assert_eq!(
            settled_prov.used, 200,
            "provisional message_start without terminal message_delta must charge reserved tokens"
        );

        // Case 4: Full Anthropic `message_start` + `message_delta` combines input + final output cleanly.
        let guard_anth = RunTokenBudgetGuard {
            tracker: Arc::clone(&tracker),
            store: None,
            run_id: "run-anthropic-complete".into(),
            reserved: 200,
            observed: 0,
            durable_reserved: false,
            settled: false,
        };
        tracker.lock().unwrap().insert(
            "run-anthropic-complete".into(),
            RunTokenBudget {
                used: 0,
                in_flight: 200,
            },
        );
        let upstream_anth = futures_util::stream::iter(vec![
            Ok::<Bytes, reqwest::Error>(Bytes::from(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":15,\"output_tokens\":1}}}\n\n",
            )),
            Ok(Bytes::from(
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":25}}\n\n",
            )),
        ]);
        let mut s_anth = SseUsageStream::new(Box::pin(upstream_anth), guard_anth);
        while s_anth.next().await.is_some() {}
        let settled_anth = tracker
            .lock()
            .unwrap()
            .get("run-anthropic-complete")
            .copied()
            .unwrap();
        assert_eq!(settled_anth.in_flight, 0);
        assert_eq!(settled_anth.used, 40);

        // Case 5: Repeated cumulative OpenAI usage frames take max rather than double-counting.
        let guard_cum = RunTokenBudgetGuard {
            tracker: Arc::clone(&tracker),
            store: None,
            run_id: "run-cumulative-dup".into(),
            reserved: 200,
            observed: 0,
            durable_reserved: false,
            settled: false,
        };
        tracker.lock().unwrap().insert(
            "run-cumulative-dup".into(),
            RunTokenBudget {
                used: 0,
                in_flight: 200,
            },
        );
        let upstream_cum = futures_util::stream::iter(vec![
            Ok::<Bytes, reqwest::Error>(Bytes::from(
                "data: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":20,\"total_tokens\":30}}\n\n",
            )),
            Ok(Bytes::from(
                "data: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":20,\"total_tokens\":30}}\n\n",
            )),
            Ok(Bytes::from("data: [DONE]\n\n")),
        ]);
        let mut s_cum = SseUsageStream::new(Box::pin(upstream_cum), guard_cum);
        while s_cum.next().await.is_some() {}
        let settled_cum = tracker
            .lock()
            .unwrap()
            .get("run-cumulative-dup")
            .copied()
            .unwrap();
        assert_eq!(settled_cum.in_flight, 0);
        assert_eq!(
            settled_cum.used, 30,
            "duplicate cumulative usage frames must not be summed"
        );

        // Case 6: Provisional frame identified solely via SSE `event: message_start` (without
        // JSON `type`) with positive provisional output tokens must NOT mark terminal usage;
        // early EOF must still fail closed to the reserved floor (`observed.max(reserved)`).
        let guard_ev_only = RunTokenBudgetGuard {
            tracker: Arc::clone(&tracker),
            store: None,
            run_id: "run-sse-event-name-only".into(),
            reserved: 200,
            observed: 0,
            durable_reserved: false,
            settled: false,
        };
        tracker.lock().unwrap().insert(
            "run-sse-event-name-only".into(),
            RunTokenBudget {
                used: 0,
                in_flight: 200,
            },
        );
        let upstream_ev_only = futures_util::stream::iter(vec![Ok::<Bytes, reqwest::Error>(
            Bytes::from(
                "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":18,\"output_tokens\":2}}}\n\n",
            ),
        )]);
        let mut s_ev_only = SseUsageStream::new(Box::pin(upstream_ev_only), guard_ev_only);
        while s_ev_only.next().await.is_some() {}
        let settled_ev_only = tracker
            .lock()
            .unwrap()
            .get("run-sse-event-name-only")
            .copied()
            .unwrap();
        assert_eq!(settled_ev_only.in_flight, 0);
        assert_eq!(
            settled_ev_only.used, 200,
            "SSE event-name-only provisional message_start must not mark terminal usage"
        );
    }
}
