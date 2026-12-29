//! Control-store-backed public outward event stream (`events.since` / `events.ack`),
//! named reader cursors, and asynchronous HMAC-SHA256 signed HTTP webhook
//! delivery with exponential backoff and dead-lettering.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tokio::sync::{broadcast, Notify};
use url::{Host, Url};
use yunta_domain::id::{BridgeName, RunId};
use yunta_domain::network_address::{is_cloud_metadata_ip, is_non_global_ip};
use yunta_domain::spend::Prices;
use yunta_engine::limit_stops;
use yunta_engine::trust::{http_client_builder, DaemonCaBundle};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    EventsSincePage, EventsSinceParams, PublicEventRecord, WebhookEntry, WebhookSetParams,
};
use yunta_sandbox::ca_bundle::CaBundle;
use yunta_sandbox::env::SecretRedactor;
use yunta_store::backend::ControlStore;
use yunta_store::server_state::{mirror_decision_id_field, PersistedOutboxDelivery};
use yunta_store::traits::EventStore;
use zeroize::Zeroizing;

type HmacSha256 = Hmac<Sha256>;

/// Callback returning the cached active [`SecretRedactor`] applied to every outbound webhook payload.
pub type RedactorFn = Arc<dyn Fn() -> Arc<SecretRedactor> + Send + Sync>;

/// Callback telling whether people see what things cost now, for what an event says of a limit.
pub type PricesFn = Arc<dyn Fn() -> Prices + Send + Sync>;

/// Named cursor stream for global outward public events (`events.since` / `events.ack`).
const PUBLIC_EVENTS_STREAM: &str = "public_events";

/// Maximum public events returned per `events.since` page when limit is omitted.
const DEFAULT_EVENTS_PAGE_LIMIT: usize = 100;

/// Maximum webhook delivery attempts before marking a delivery dead-lettered.
pub const MAX_WEBHOOK_ATTEMPTS: usize = 3;

/// Maximum webhook delivery attempts as `u32` for outbox retry accounting.
pub const MAX_WEBHOOK_ATTEMPTS_U32: u32 = 3;

/// Default base retry delay in milliseconds (`1_000` ms -> 1s, 2s, 4s exponential backoff).
pub const DEFAULT_WEBHOOK_BASE_BACKOFF_MS: u64 = 1_000;

/// Upper bound on retry delay between webhook delivery attempts (60 seconds).
const MAX_WEBHOOK_BACKOFF_MS: u64 = 60_000;

/// Default background poll interval in milliseconds for checking due webhook retries.
pub const DEFAULT_WEBHOOK_POLL_INTERVAL_MS: u64 = 500;

/// Default per-attempt HTTP timeout in seconds for outbound webhook delivery requests.
pub const DEFAULT_WEBHOOK_REQUEST_TIMEOUT_SECS: u64 = 10;

/// Maximum due webhook outbox rows processed in one background worker batch.
const WEBHOOK_BATCH_LIMIT: usize = 50;

/// Configuration for the background HTTP webhook delivery worker.
#[derive(Debug, Clone)]
pub struct WebhookWorkerConfig {
    /// Base backoff duration for retry #1 (doubles on subsequent attempts up to 60s).
    pub base_backoff: Duration,
    /// Periodic wake interval to retry delayed outbox entries.
    pub poll_interval: Duration,
    /// Per-request HTTP timeout.
    pub request_timeout: Duration,
    /// Maximum attempts before marking an outbox row `dead_letter`.
    pub max_attempts: u32,
    /// Permits outbound webhook delivery to loopback or private RFC 1918/ULA networks.
    /// Cloud metadata addresses (`169.254.169.254`, `fd00:ec2::254`, etc.) remain blocked unconditionally.
    pub allow_private_ips: bool,
}

impl Default for WebhookWorkerConfig {
    fn default() -> Self {
        Self {
            base_backoff: Duration::from_millis(DEFAULT_WEBHOOK_BASE_BACKOFF_MS),
            poll_interval: Duration::from_millis(DEFAULT_WEBHOOK_POLL_INTERVAL_MS),
            request_timeout: Duration::from_secs(DEFAULT_WEBHOOK_REQUEST_TIMEOUT_SECS),
            max_attempts: MAX_WEBHOOK_ATTEMPTS_U32,
            allow_private_ips: false,
        }
    }
}

/// Computes lowercase hex HMAC-SHA256 over `"{timestamp_ms}.{body}"` using `secret`.
#[must_use]
pub fn sign_webhook_payload(secret: &str, timestamp_ms: i64, body: &[u8]) -> String {
    let mut mac = match HmacSha256::new_from_slice(secret.as_bytes()) {
        Ok(m) => m,
        Err(_) => return String::new(),
    };
    mac.update(format!("{timestamp_ms}.").as_bytes());
    mac.update(body);
    const_hex::encode(mac.finalize().into_bytes())
}

/// Verifies a `sha256=<hex>` (or raw lowercase hex) webhook signature in constant time.
#[must_use]
pub fn verify_webhook_signature(
    secret: &str,
    timestamp_ms: i64,
    body: &[u8],
    provided_sig: &str,
) -> bool {
    if secret.is_empty() {
        return false;
    }
    let candidate = provided_sig.strip_prefix("sha256=").unwrap_or(provided_sig);
    let expected = sign_webhook_payload(secret, timestamp_ms, body);
    expected.len() == candidate.len() && bool::from(expected.as_bytes().ct_eq(candidate.as_bytes()))
}

/// Validates a literal IP host (if present) on `url` against SSRF rules.
///
/// Cloud metadata IPs are always refused; non-global private/loopback IPs are refused unless
/// `allow_private_ips` is enabled.
fn validate_webhook_literal_ip(url: &Url, allow_private_ips: bool) -> Result<(), ProtocolError> {
    let ip = match url.host() {
        Some(Host::Ipv4(v4)) => Some(IpAddr::V4(v4)),
        Some(Host::Ipv6(v6)) => Some(IpAddr::V6(v6)),
        _ => None,
    };
    if let Some(addr) = ip {
        if is_cloud_metadata_ip(addr) {
            return Err(ProtocolError::invalid(
                "blocked_webhook_ip",
                format!("webhook target IP `{addr}` is a blocked cloud metadata address"),
            ));
        }
        if !allow_private_ips && is_non_global_ip(addr) {
            return Err(ProtocolError::invalid(
                "blocked_webhook_ip",
                format!("webhook target IP `{addr}` is a private or non-global address"),
            ));
        }
    }
    Ok(())
}

/// Outward public event log, named reader cursors, and registered webhook receivers
/// backed durably by a [`ControlStore`].
pub struct OutboxHub {
    store: Arc<ControlStore>,
    failed_deliveries: Arc<std::sync::atomic::AtomicU64>,
    notify: Arc<Notify>,
    redactor_fn: Mutex<Option<RedactorFn>>,
    prices_fn: Mutex<Option<PricesFn>>,
}

impl OutboxHub {
    /// Creates a durable outward event and webhook hub backed by `store`.
    #[must_use]
    pub fn with_store(store: Arc<ControlStore>) -> Self {
        let failed_deliveries = store.failed_webhook_deliveries_handle();
        Self {
            store,
            failed_deliveries,
            notify: Arc::new(Notify::new()),
            redactor_fn: Mutex::new(None),
            prices_fn: Mutex::new(None),
        }
    }

    /// Installs a callback providing the active [`SecretRedactor`] used to scrub outbound webhook payloads.
    pub fn set_redactor_fn(&self, f: RedactorFn) {
        if let Ok(mut guard) = self.redactor_fn.lock() {
            *guard = Some(f);
        }
    }

    pub(crate) fn active_redactor(&self) -> Arc<SecretRedactor> {
        self.redactor_fn
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .map_or_else(|| Arc::new(SecretRedactor::default()), |f| f())
    }

    /// Installs a callback telling whether people see what things cost.
    pub fn set_prices_fn(&self, f: PricesFn) {
        if let Ok(mut guard) = self.prices_fn.lock() {
            *guard = Some(f);
        }
    }

    fn prices(&self) -> Prices {
        let prices = (self.prices_fn.lock().ok()).and_then(|guard| guard.clone());
        prices.map_or(Prices::Shown, |prices| prices())
    }

    /// Returns `true` (all outbox hubs persist durably to a [`ControlStore`]).
    #[must_use]
    pub fn is_persistent(&self) -> bool {
        true
    }

    /// Wakes the background HTTP webhook delivery worker immediately.
    pub fn notify_deliveries(&self) {
        self.notify.notify_one();
    }

    /// Appends one outward public event, atomically enqueues pending webhook deliveries,
    /// wakes any background worker, and returns the monotonic global `position`.
    pub fn record(&self, kind: &str, run_id: RunId, payload: serde_json::Value) -> u64 {
        self.record_checked(kind, run_id, payload).unwrap_or(0)
    }

    /// Appends one outward public event, atomically enqueues pending webhook deliveries,
    /// wakes any background worker, and returns an error if persistence fails.
    pub fn record_checked(
        &self,
        kind: &str,
        run_id: RunId,
        mut payload: serde_json::Value,
    ) -> Result<u64, ProtocolError> {
        mirror_decision_id_field(&mut payload);
        let payload_json = serde_json::to_string(&payload).map_err(|e| {
            tracing::error!(error = %e, "failed to serialize outbox payload");
            ProtocolError::new(
                ErrorCode::Internal,
                Some("outbox_serialize"),
                "failed to serialize outbox payload",
            )
        })?;
        let pos = self
            .store
            .append_public_event_and_enqueue_webhooks(
                current_epoch_ms(),
                kind,
                run_id.as_str(),
                &payload_json,
            )
            .map_err(store_err)?;
        self.notify_deliveries();
        Ok(pos)
    }

    /// Reads a page of public events after `params.since` or the cursor saved for `params.reader`.
    pub fn since(&self, params: &EventsSinceParams) -> Result<EventsSincePage, ProtocolError> {
        self.since_filtered(params, &Readers::of(None, None), |_| true)
    }

    /// Reads a page of public events filtered by `include_run`, after `params.since` or where
    /// `params.reader`, one of `readers`, goes on.
    pub fn since_filtered<F>(
        &self,
        params: &EventsSinceParams,
        readers: &Readers,
        include_run: F,
    ) -> Result<EventsSincePage, ProtocolError>
    where
        F: Fn(&RunId) -> bool,
    {
        /// Hard upper bound on events returned per `events.since` page to prevent allocation DoS.
        const MAX_EVENTS_PAGE_LIMIT: usize = 1_000;
        /// Multiplier bounding scanned outbox rows per filtered `events.since` page.
        const FILTERED_SCAN_MULTIPLIER: usize = 20;
        /// Floor on scanned outbox rows per filtered `events.since` page for small limits.
        const MIN_FILTERED_SCAN_ROWS: usize = 500;

        let limit = params
            .limit
            .unwrap_or(DEFAULT_EVENTS_PAGE_LIMIT)
            .clamp(1, MAX_EVENTS_PAGE_LIMIT);
        let max_scan = limit
            .saturating_mul(FILTERED_SCAN_MULTIPLIER)
            .max(MIN_FILTERED_SCAN_ROWS);
        let last = self.last_event()?;
        // A server that went back to an earlier copy of its store has fewer events than its readers
        // were told of, so a position past the last one says nothing here. What this server keeps of
        // a reader is of the same copy.
        let start_after = match (params.since, &params.reader) {
            (Some(position), _) if position <= last => position,
            (_, Some(reader)) => self.place_of(readers, reader)?,
            (Some(_), None) => last,
            (None, None) => 0,
        };
        let redactor = self.active_redactor();
        let prices = self.prices();
        let mut items = Vec::new();
        let mut cursor = start_after;
        let mut scanned: usize = 0;
        let mut run_cache: std::collections::BTreeMap<RunId, bool> =
            std::collections::BTreeMap::new();
        while scanned < max_scan {
            let remaining = max_scan.saturating_sub(scanned);
            let fetch_limit = limit.min(remaining).max(1);
            let rows = self
                .store
                .list_public_event_records_since(cursor, fetch_limit)
                .map_err(store_err)?;
            if rows.is_empty() {
                break;
            }
            let batch_len = rows.len();
            for row in rows {
                scanned = scanned.saturating_add(1);
                cursor = row.position;
                let run_id = RunId::parse(&row.run_id).unwrap_or_else(|_| RunId::example());
                let allowed = if let Some(&cached) = run_cache.get(&run_id) {
                    cached
                } else {
                    let decision = include_run(&run_id);
                    run_cache.insert(run_id.clone(), decision);
                    decision
                };
                if !allowed {
                    continue;
                }
                let payload = if redactor.is_fail_closed() {
                    serde_json::Value::String("[REDACTED]".to_string())
                } else {
                    let mut value: serde_json::Value = serde_json::from_str(&row.body_json)
                        .unwrap_or_else(|_| serde_json::json!({}));
                    say_its_limit(&mut value, prices);
                    mirror_decision_id_field(&mut value);
                    redact_json_value(&mut value, &redactor);
                    value
                };
                items.push(PublicEventRecord {
                    position: row.position,
                    at_ms: row.at_ms,
                    kind: row.kind,
                    run_id,
                    payload,
                });
                if items.len() >= limit {
                    return Ok(EventsSincePage {
                        events: items,
                        next_cursor: cursor,
                    });
                }
            }
            if batch_len < fetch_limit {
                break;
            }
        }
        Ok(EventsSincePage {
            events: items,
            next_cursor: cursor,
        })
    }

    /// Where `reader`, one of `readers`, goes on.
    ///
    /// One nobody has heard of starts at the first event there is, and one of a bridge at the next:
    /// a bridge that comes to a server with a history would write all of it in its tool. That place
    /// is kept from its first call, so what happens before the second is not missed.
    fn place_of(&self, readers: &Readers, reader: &str) -> Result<u64, ProtocolError> {
        let known = self.store.get_cursor(&readers.stream, reader);
        if let Some(place) = known.map_err(store_err)? {
            return Ok(place);
        }
        if !readers.of_a_bridge {
            return Ok(0);
        }
        let now = self.last_event()?;
        self.ack(readers, reader, now)?;
        Ok(now)
    }

    fn last_event(&self) -> Result<u64, ProtocolError> {
        self.store.last_public_event().map_err(store_err)
    }

    /// Keeps `cursor` as the last event that `reader`, one of `readers`, is done with. One past the
    /// last event there is changes nothing: it is of a later copy of the store than this one, and the
    /// reader would miss what comes until then.
    pub fn ack(&self, readers: &Readers, reader: &str, cursor: u64) -> Result<(), ProtocolError> {
        if cursor > self.last_event()? {
            return Ok(());
        }
        let kept = self.store.set_cursor(&readers.stream, reader, cursor);
        kept.map_err(store_err)
    }

    /// Lists all configured webhooks without revealing signing secrets.
    pub fn list_webhooks(&self) -> Result<Vec<WebhookEntry>, ProtocolError> {
        let rows = self.store.list_webhooks().map_err(store_err)?;
        Ok(rows
            .into_iter()
            .map(|r| WebhookEntry {
                name: r.name,
                url: r.url,
                failed_deliveries: r.failed_deliveries,
            })
            .collect())
    }

    /// Registers or replaces a webhook endpoint.
    pub fn set_webhook(&self, params: &WebhookSetParams) -> Result<WebhookEntry, ProtocolError> {
        if params.name.trim().is_empty() {
            return Err(ProtocolError::invalid(
                "invalid_webhook_name",
                "webhook name cannot be empty",
            ));
        }
        let trimmed_url = params.url.trim();
        let parsed_url = Url::parse(trimmed_url).map_err(|err| {
            tracing::warn!(url = trimmed_url, error = %err, "invalid webhook URL");
            ProtocolError::invalid(
                "invalid_webhook_url",
                format!("invalid webhook URL `{trimmed_url}`"),
            )
            .with_fix("Provide a valid `http://` or `https://` URL.")
        })?;
        if !matches!(parsed_url.scheme(), "http" | "https") || parsed_url.host_str().is_none() {
            return Err(ProtocolError::invalid(
                "invalid_webhook_url",
                format!(
                    "webhook URL `{trimmed_url}` must use `http://` or `https://` with a valid host"
                ),
            ));
        }
        // Always reject cloud metadata IP literals immediately at registration time.
        validate_webhook_literal_ip(&parsed_url, true)?;
        self.store
            .upsert_webhook(&params.name, trimmed_url, &params.secret)
            .map_err(store_err)?;
        let row = self.store.get_webhook(&params.name).map_err(store_err)?;
        self.notify_deliveries();
        Ok(WebhookEntry {
            name: params.name.clone(),
            url: trimmed_url.to_string(),
            failed_deliveries: row.map_or(0, |r| r.failed_deliveries),
        })
    }

    /// Removes a configured webhook by name.
    pub fn remove_webhook(&self, name: &str) -> Result<(), ProtocolError> {
        let removed = self.store.remove_webhook(name).map_err(store_err)?;
        if !removed {
            return Err(ProtocolError::not_found("webhook", name));
        }
        Ok(())
    }

    /// Total dead-lettered webhook deliveries across all receivers.
    #[must_use]
    pub fn total_failed_deliveries(&self) -> u64 {
        self.failed_deliveries
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Processes one batch of due pending outbox rows over HTTP/HTTPS with HMAC-SHA256 signing,
    /// SSRF IP/DNS validation, exponential backoff on transient failures, and dead-lettering
    /// after `cfg.max_attempts`. Uses the fixed caller-supplied `now_ms` clock for deterministic tests.
    pub async fn deliver_due_once(
        &self,
        client: &reqwest::Client,
        cfg: &WebhookWorkerConfig,
        now_ms: i64,
    ) -> Result<usize, ProtocolError> {
        self.deliver_due_once_with_clock(client, cfg, || now_ms)
            .await
    }

    /// Processes one batch of due pending outbox rows, reading a fresh timestamp from `now_fn`
    /// for each individual delivery so slow receivers cannot cause stale HMAC timestamps on
    /// subsequent items in the same batch.
    pub async fn deliver_due_once_with_clock<F>(
        &self,
        client: &reqwest::Client,
        cfg: &WebhookWorkerConfig,
        now_fn: F,
    ) -> Result<usize, ProtocolError>
    where
        F: Fn() -> i64,
    {
        let db = &self.store;
        let due: Vec<PersistedOutboxDelivery> = db
            .due_webhook_deliveries(now_fn(), WEBHOOK_BATCH_LIMIT)
            .map_err(store_err)?;

        let mut processed = 0usize;
        for row in due {
            let now_ms = now_fn();
            let webhook = db.get_webhook(&row.webhook_name).map_err(store_err)?;
            let Some(wh) = webhook else {
                // Webhook was removed after this event was queued; drop stale outbox row.
                db.complete_outbox(row.id).map_err(store_err)?;
                processed += 1;
                continue;
            };

            let parsed_url = match Url::parse(wh.url.trim()) {
                Ok(u) => u,
                Err(err) => {
                    record_failed_attempt(db, &row, cfg, now_ms, &format!("invalid URL: {err}"))?;
                    processed += 1;
                    continue;
                }
            };
            if let Err(err) = validate_webhook_literal_ip(&parsed_url, cfg.allow_private_ips) {
                record_failed_attempt(
                    db,
                    &row,
                    cfg,
                    now_ms,
                    &format!("ssrf_blocked: {}", err.problem),
                )?;
                processed += 1;
                continue;
            }

            let redactor = self.active_redactor();
            let told = with_its_limit_said(&row.payload, self.prices());
            let clean_payload = redact_json_payload(&told, &redactor);
            let secret = Zeroizing::new(wh.secret);
            let timestamp_ms = now_ms;
            let body_bytes = clean_payload.as_bytes();
            let sig = sign_webhook_payload(&secret, timestamp_ms, body_bytes);
            let delivery_res = client
                .post(&wh.url)
                .header("content-type", "application/json")
                .header("x-yunta-timestamp", timestamp_ms.to_string())
                .header("x-yunta-signature", format!("sha256={sig}"))
                .header("x-yunta-event-id", row.event_position.to_string())
                .header("x-yunta-event", &row.topic)
                .body(clean_payload)
                .send()
                .await;

            match delivery_res {
                Ok(resp) if resp.status().is_success() => {
                    db.complete_outbox(row.id).map_err(store_err)?;
                }
                Ok(resp) => {
                    let err_msg = format!("HTTP {}", resp.status().as_u16());
                    record_failed_attempt(db, &row, cfg, now_ms, &err_msg)?;
                }
                Err(err) => {
                    let err_msg = format!("transport error: {err}");
                    record_failed_attempt(db, &row, cfg, now_ms, &err_msg)?;
                }
            }
            processed += 1;
        }
        Ok(processed)
    }

    /// Records one failed attempt, with `reason`, on every due pending outbox row: what the
    /// delivery worker does while the daemon has no trust store to build its client from, so a
    /// delivery shows why it did not leave instead of waiting without a cause.
    pub fn refuse_due_once(
        &self,
        cfg: &WebhookWorkerConfig,
        now_ms: i64,
        reason: &str,
    ) -> Result<usize, ProtocolError> {
        let db = &self.store;
        let due = db
            .due_webhook_deliveries(now_ms, WEBHOOK_BATCH_LIMIT)
            .map_err(store_err)?;
        for row in &due {
            if db
                .get_webhook(&row.webhook_name)
                .map_err(store_err)?
                .is_some()
            {
                record_failed_attempt(db, row, cfg, now_ms, reason)?;
            } else {
                // The webhook was removed after this event was queued: drop the stale row.
                db.complete_outbox(row.id).map_err(store_err)?;
            }
        }
        Ok(due.len())
    }

    /// Spawns the background HTTP webhook delivery worker tied to `shutdown_rx`, trusting the
    /// roots of `ca_bundle` for HTTPS endpoints.
    pub fn spawn_delivery_worker(
        self: &Arc<Self>,
        cfg: WebhookWorkerConfig,
        ca_bundle: &DaemonCaBundle,
        shutdown_rx: broadcast::Receiver<()>,
    ) -> Result<tokio::task::JoinHandle<()>, ProtocolError> {
        self.spawn_delivery_worker_with_gate(cfg, ca_bundle, shutdown_rx, Arc::new(|| true))
    }

    /// Spawns the background HTTP webhook delivery worker gated by `is_active` so only
    /// the Active Control Plane leader dispatches outbound deliveries in multi-pod clusters.
    /// A daemon whose `ca_bundle` holds a refusal still runs the worker: each due delivery
    /// fails with that refusal.
    pub fn spawn_delivery_worker_with_gate(
        self: &Arc<Self>,
        cfg: WebhookWorkerConfig,
        ca_bundle: &DaemonCaBundle,
        mut shutdown_rx: broadcast::Receiver<()>,
        is_active: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<tokio::task::JoinHandle<()>, ProtocolError> {
        let client = match ca_bundle.bundle() {
            Ok(bundle) => Ok(build_webhook_http_client(&cfg, bundle)?),
            Err(refusal) => Err(refusal.into_inner().problem),
        };
        let hub = Arc::clone(self);
        let notify = Arc::clone(&self.notify);
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(cfg.poll_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                if is_active() {
                    // Drain any currently due deliveries before sleeping.
                    loop {
                        if !is_active() {
                            break;
                        }
                        let processed = match &client {
                            Ok(client) => {
                                hub.deliver_due_once_with_clock(client, &cfg, current_epoch_ms)
                                    .await
                            }
                            Err(reason) => hub.refuse_due_once(&cfg, current_epoch_ms(), reason),
                        };
                        match processed {
                            Ok(n) if n >= WEBHOOK_BATCH_LIMIT => continue,
                            _ => break,
                        }
                    }
                }
                tokio::select! {
                    _ = shutdown_rx.recv() => break,
                    () = notify.notified() => {}
                    _ = ticker.tick() => {}
                }
            }
        });
        Ok(handle)
    }
}

fn record_failed_attempt(
    db: &Arc<ControlStore>,
    row: &PersistedOutboxDelivery,
    cfg: &WebhookWorkerConfig,
    now_ms: i64,
    err_msg: &str,
) -> Result<(), ProtocolError> {
    let next_attempt = row.attempts.saturating_add(1);
    let max_attempts = cfg.max_attempts.max(1);
    if next_attempt >= max_attempts {
        db.mark_webhook_delivery_dead_letter(row.id, &row.webhook_name, next_attempt, err_msg)
            .map_err(store_err)?;
    } else {
        let mut backoff = ExponentialBuilder::default()
            .with_min_delay(cfg.base_backoff.max(Duration::from_millis(1)))
            .with_max_delay(Duration::from_millis(MAX_WEBHOOK_BACKOFF_MS))
            .with_max_times(usize::try_from(max_attempts).unwrap_or(MAX_WEBHOOK_ATTEMPTS))
            .build();
        let delay = (0..next_attempt)
            .filter_map(|_| backoff.next())
            .last()
            .unwrap_or_else(|| Duration::from_millis(MAX_WEBHOOK_BACKOFF_MS));
        let delay_ms = i64::try_from(delay.as_millis()).unwrap_or(i64::MAX);
        let next_at = now_ms.saturating_add(delay_ms);
        db.reschedule_webhook_delivery(row.id, next_attempt, next_at, err_msg)
            .map_err(store_err)?;
    }
    Ok(())
}

/// DNS resolver enforcing SSRF protections against cloud metadata endpoints and (by default)
/// private/loopback/link-local IP ranges for outbound webhook deliveries.
struct SsrfGuardedDnsResolver {
    allow_private_ips: bool,
}

impl reqwest::dns::Resolve for SsrfGuardedDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allow_private = self.allow_private_ips;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|err| Box::new(err) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            let mut filtered = Vec::with_capacity(addrs.len());
            for addr in addrs {
                let ip = addr.ip();
                if is_cloud_metadata_ip(ip) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "webhook host `{host}` resolved to blocked cloud metadata IP `{ip}`"
                        ),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                if !allow_private && is_non_global_ip(ip) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("webhook host `{host}` resolved to blocked private/non-global IP `{ip}`"),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                filtered.push(addr);
            }
            if filtered.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("webhook host `{host}` resolved to zero addresses"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let iter: reqwest::dns::Addrs = Box::new(filtered.into_iter());
            Ok(iter)
        })
    }
}

/// Builds a pooled HTTP/HTTPS `reqwest::Client` configured for outbound webhook delivery
/// with SSRF DNS/IP filtering and disabled redirects, trusting the roots of `ca_bundle`.
pub fn build_webhook_http_client(
    cfg: &WebhookWorkerConfig,
    ca_bundle: &CaBundle,
) -> Result<reqwest::Client, ProtocolError> {
    http_client_builder(ca_bundle)
        .and_then(|builder| {
            builder
                .connect_timeout(cfg.request_timeout)
                .timeout(cfg.request_timeout)
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .dns_resolver(Arc::new(SsrfGuardedDnsResolver {
                    allow_private_ips: cfg.allow_private_ips,
                }))
                .build()
        })
        .map_err(|err| {
            tracing::error!(error = %err, "failed to initialize webhook HTTP client");
            ProtocolError::new(
                ErrorCode::Internal,
                Some("webhook_http_init"),
                "failed to initialize webhook HTTP client",
            )
        })
}

/// The named readers of one caller. Somebody else's reader with the same name keeps another place,
/// so nobody makes a bridge or a project miss events, or get them twice.
pub struct Readers {
    /// Where the store keeps their cursors.
    stream: String,
    of_a_bridge: bool,
}

impl Readers {
    /// The readers of `bridge`, or of whoever is no bridge, with a token for `project` alone when it
    /// is one of those.
    #[must_use]
    pub fn of(bridge: Option<&BridgeName>, project: Option<&str>) -> Self {
        let mut stream = PUBLIC_EVENTS_STREAM.to_owned();
        if let Some(bridge) = bridge {
            stream.push_str(&format!(":bridge:{bridge}"));
        }
        if let Some(project) = project {
            stream.push_str(&format!(":project:{project}"));
        }
        Self {
            stream,
            of_a_bridge: bridge.is_some(),
        }
    }
}

fn current_epoch_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn store_err(err: yunta_store::traits::StoreError) -> ProtocolError {
    yunta_engine::engine::store_error_to_protocol(err)
}

/// Has `event`, a public event as the store keeps it, say who reached the limit it is about, for
/// whoever sees `prices`. The store has the figures alone, because who reads can differ by then.
fn say_its_limit(event: &mut serde_json::Value, prices: Prices) {
    let read = serde_json::from_value(event.clone()).ok();
    let said = read.and_then(|event| limit_stops::notice(event, prices));
    if let Some(said) = said.and_then(|said| serde_json::to_value(said).ok()) {
        *event = said;
    }
}

/// `record`, the body of a webhook, with what [`say_its_limit`] does to the event in it.
fn with_its_limit_said(record: &str, prices: Prices) -> String {
    let mut read = serde_json::from_str::<serde_json::Value>(record).unwrap_or_default();
    match read.get_mut("payload") {
        Some(event) => {
            say_its_limit(event, prices);
            read.to_string()
        }
        None => record.to_owned(),
    }
}

/// Redacts a webhook JSON payload while guaranteeing the returned body remains valid JSON,
/// including when `redactor` is in fail-closed regex-error mode (returning `"\"[REDACTED]\""`).
pub(crate) fn redact_json_payload(payload: &str, redactor: &SecretRedactor) -> String {
    if redactor.is_fail_closed() {
        return "\"[REDACTED]\"".to_string();
    }
    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(payload) {
        redact_json_value(&mut value, redactor);
        if let Ok(serialized) = serde_json::to_string(&value) {
            return serialized;
        }
    }
    serde_json::to_string(&redactor.redact(payload))
        .unwrap_or_else(|_| "\"[REDACTED]\"".to_string())
}

/// Redacts every text of `value`, the names of its fields included.
pub(crate) fn redact_json_value(value: &mut serde_json::Value, redactor: &SecretRedactor) {
    match value {
        serde_json::Value::String(s) => {
            *s = redactor.redact(s);
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_value(item, redactor);
            }
        }
        serde_json::Value::Object(map) => {
            let old = std::mem::take(map);
            for (k, mut v) in old {
                let clean_k = redactor.redact(&k);
                redact_json_value(&mut v, redactor);
                map.insert(clean_k, v);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn webhook_ssrf_guard_blocks_imds_and_private_ips_and_uses_injected_clock() {
        let td = tempfile::tempdir().expect("tempdir");
        let store =
            Arc::new(ControlStore::open_sqlite(td.path().join("wh-ssrf.db")).expect("open sqlite"));
        let hub = OutboxHub::with_store(Arc::clone(&store));

        // 1. Cloud metadata IP literal is rejected immediately at webhook.set time.
        let imds_err = hub
            .set_webhook(&WebhookSetParams {
                name: "imds".into(),
                url: "http://169.254.169.254/latest/meta-data/".into(),
                secret: "sec".into(),
            })
            .expect_err("IMDS IP must be rejected at registration");
        assert_eq!(imds_err.rule.as_deref(), Some("blocked_webhook_ip"));

        // 2. Private loopback IP is rejected during delivery when allow_private_ips is false,
        //    and rescheduling uses the injected deterministic `now_ms` clock.
        hub.set_webhook(&WebhookSetParams {
            name: "loopback".into(),
            url: "http://127.0.0.1:1/hook".into(),
            secret: "sec".into(),
        })
        .expect("register loopback");
        hub.record("run_started", RunId::example(), serde_json::json!({}));

        let cfg = WebhookWorkerConfig {
            base_backoff: Duration::from_millis(500),
            max_attempts: 2,
            allow_private_ips: false,
            ..WebhookWorkerConfig::default()
        };
        let client = build_webhook_http_client(&cfg, &CaBundle::default()).expect("client");
        let t0 = jiff::Timestamp::now().as_millisecond() + 1_000;
        assert_eq!(
            hub.deliver_due_once(&client, &cfg, t0)
                .await
                .expect("attempt 1"),
            1
        );
        // Must not be due again before t0 + 500 ms (proves injected `now_ms` drove backoff).
        assert_eq!(
            hub.deliver_due_once(&client, &cfg, t0 + 100)
                .await
                .expect("too early"),
            0
        );
        // At t0 + 600 ms, attempt 2 exhausts max_attempts and marks dead-letter.
        assert_eq!(
            hub.deliver_due_once(&client, &cfg, t0 + 600)
                .await
                .expect("attempt 2"),
            1
        );
        assert_eq!(hub.total_failed_deliveries(), 1);
    }

    #[tokio::test]
    async fn a_worker_without_a_trust_store_fails_each_due_delivery_with_the_refusal() {
        let td = tempfile::tempdir().expect("tempdir");
        let data = td.path().join("data");
        std::fs::create_dir_all(&data).expect("data dir");
        // An organization layer that does not parse: the daemon cannot know its roots.
        std::fs::write(data.join("org-config.yaml"), "version: 1\nnetwork: [\n").expect("layer");
        let no_trust_store = DaemonCaBundle::load(
            &yunta_testkit::host::host_paths(td.path().join("home")),
            &data,
            None,
            td.path(),
            false,
        )
        .await;
        let refusal = no_trust_store
            .bundle()
            .expect_err("no trust store")
            .into_inner()
            .problem;

        let hub_with_delivery = |db: &str| {
            let store = Arc::new(ControlStore::open_sqlite(td.path().join(db)).expect("sqlite"));
            let hub = Arc::new(OutboxHub::with_store(Arc::clone(&store)));
            hub.set_webhook(&WebhookSetParams {
                name: "audit".into(),
                url: "http://127.0.0.1:1/hook".into(),
                secret: "sec".into(),
            })
            .expect("register");
            hub.record("run_started", RunId::example(), serde_json::json!({}));
            (store, hub)
        };

        // The batch a worker runs: a failed attempt that carries the refusal and keeps the
        // delivery's remaining retries.
        let (store, hub) = hub_with_delivery("wh-retry.db");
        let cfg = WebhookWorkerConfig {
            base_backoff: Duration::from_millis(500),
            max_attempts: 2,
            ..WebhookWorkerConfig::default()
        };
        let t0 = jiff::Timestamp::now().as_millisecond() + 1_000;
        assert_eq!(hub.refuse_due_once(&cfg, t0, &refusal).expect("refuse"), 1);
        let retried = store.due_webhook_deliveries(t0 + 600, 10).expect("due");
        assert_eq!(retried.len(), 1);
        assert_eq!(retried[0].attempts, 1);
        assert_eq!(retried[0].last_error.as_deref(), Some(refusal.as_str()));

        // The worker itself starts without a trust store and spends the delivery's only attempt.
        let (_store, hub) = hub_with_delivery("wh-worker.db");
        let (shutdown, _) = broadcast::channel(1);
        let worker = hub
            .spawn_delivery_worker(
                WebhookWorkerConfig {
                    max_attempts: 1,
                    ..WebhookWorkerConfig::default()
                },
                &no_trust_store,
                shutdown.subscribe(),
            )
            .expect("a worker starts without a trust store");
        for _ in 0..1_000 {
            if hub.total_failed_deliveries() == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            hub.total_failed_deliveries(),
            1,
            "the worker must dead-letter the delivery it cannot send"
        );
        worker.abort();
    }

    /// A reader of the events and the server a webhook names hear who reached a limit in the same
    /// words, with the prices people may see as the event goes out and not as it was written.
    ///
    /// Reached by: `crates/engine/src/limit_stops.rs`, `crates/domain/src/event.rs`, `crates/server/src/dispatch.rs`
    #[tokio::test]
    async fn an_event_about_a_limit_says_who_reached_it() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use yunta_domain::event::{CapKind, FailureKind, LimitStop, PublicEvent};

        let td = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(ControlStore::open_sqlite(td.path().join("limit.db")).expect("db"));
        let hub = OutboxHub::with_store(store);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a port");
        let port = listener.local_addr().expect("its address").port();
        hub.set_webhook(&WebhookSetParams {
            name: "chat".into(),
            url: format!("http://127.0.0.1:{port}/hook"),
            secret: "sec".into(),
        })
        .expect("register");
        let stopped = PublicEvent::NodeFailed {
            node: yunta_domain::id::NodePath::parse("sort").expect("a step"),
            visit: 1,
            failure_kind: FailureKind::Cap,
            limit: Some(LimitStop::at(CapKind::Cost, 26_450_000, 25_000_000)),
            says: None,
        };
        let payload = serde_json::to_value(&stopped).expect("json");
        hub.record("node_failed", RunId::example(), payload);
        hub.record(
            "run_closed",
            RunId::example(),
            serde_json::json!({ "kind": "run_closed" }),
        );

        let read = || {
            let page = hub.since(&EventsSinceParams::default()).expect("events");
            serde_json::to_value(&page.events[0]).expect("json")
        };
        let shown = read();
        assert_eq!(
            shown["payload"]["says"],
            "The run reached its limit: $26.45, over the run's limit of $25"
        );
        assert_eq!(shown["payload"]["limit"]["used"], 26_450_000);

        hub.set_prices_fn(Arc::new(|| Prices::Hidden));
        let hidden = read();
        assert_eq!(
            hidden["payload"]["says"],
            "The run reached its limit: 105% of the run's limit"
        );
        assert_eq!(hidden["payload"]["limit"], serde_json::Value::Null);

        let hears = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for _ in 0..2 {
                let (mut caller, _) = listener.accept().await.expect("a delivery");
                let mut heard = String::new();
                while !heard.ends_with("}}") {
                    let mut part = [0; 1024];
                    let read = caller.read(&mut part).await.expect("its body");
                    assert!(read > 0, "it ended early: {heard}");
                    heard.push_str(&String::from_utf8_lossy(&part[..read]));
                }
                let ok = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                caller.write_all(ok).await.expect("the answer");
                let (_, body) = heard.split_once("\r\n\r\n").expect("a body");
                bodies.push(serde_json::from_str::<serde_json::Value>(body).expect("json"));
            }
            bodies
        });
        let cfg = WebhookWorkerConfig {
            allow_private_ips: true,
            ..WebhookWorkerConfig::default()
        };
        let client = build_webhook_http_client(&cfg, &CaBundle::default()).expect("client");
        let now = jiff::Timestamp::now().as_millisecond() + 1_000;
        assert_eq!(
            hub.deliver_due_once(&client, &cfg, now)
                .await
                .expect("sent"),
            2
        );
        let mut bodies = hears.await.expect("both");
        bodies.sort_by_key(|body| body["position"].as_u64());
        assert_eq!(bodies[0], hidden);
        assert_eq!(bodies[1]["payload"]["kind"], "run_closed");
    }

    #[test]
    fn redact_json_payload_preserves_valid_json_for_literals_and_fail_closed_redactor() {
        let lit = SecretRedactor::new(["tok\"quote\\val".to_string()]);
        let raw =
            r#"{"run_id":"r1","detail":"seen tok\"quote\\val here","nested":["tok\"quote\\val"]}"#;
        let clean = redact_json_payload(raw, &lit);
        let parsed: serde_json::Value =
            serde_json::from_str(&clean).expect("redacted webhook payload must remain valid JSON");
        assert_eq!(parsed["detail"], "seen [REDACTED] here");
        assert_eq!(parsed["nested"][0], "[REDACTED]");

        let fail_closed = SecretRedactor::with_patterns(Vec::new(), &["[unclosed".to_string()]);
        assert!(fail_closed.is_fail_closed());
        let closed_body = redact_json_payload(raw, &fail_closed);
        let closed_parsed: serde_json::Value = serde_json::from_str(&closed_body)
            .expect("fail-closed webhook payload must remain valid JSON");
        assert_eq!(
            closed_parsed,
            serde_json::Value::String("[REDACTED]".into())
        );

        // `events.since` must apply the active redactor (both literals and fail-closed regexes).
        let td = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(ControlStore::open_sqlite(td.path().join("since-redact.db")).unwrap());
        let hub = OutboxHub::with_store(store);
        hub.record(
            "run_note",
            RunId::example(),
            serde_json::json!({ "note": "secret tok\"quote\\val exposed" }),
        );
        hub.set_redactor_fn(Arc::new(move || Arc::new(lit.clone())));
        let page = hub
            .since(&EventsSinceParams {
                since: Some(0),
                reader: None,
                limit: Some(10),
            })
            .unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].payload["note"], "secret [REDACTED] exposed");

        hub.set_redactor_fn(Arc::new(move || Arc::new(fail_closed.clone())));
        let closed_page = hub
            .since(&EventsSinceParams {
                since: Some(0),
                reader: None,
                limit: Some(10),
            })
            .unwrap();
        assert_eq!(
            closed_page.events[0].payload,
            serde_json::Value::String("[REDACTED]".into())
        );
    }
}
