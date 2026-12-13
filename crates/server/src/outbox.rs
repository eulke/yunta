//! Control-store-backed public outward event stream (`events.since` / `events.ack`),
//! named reader cursors, and asynchronous HMAC-SHA256 signed HTTP webhook
//! delivery with exponential backoff and dead-lettering.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tokio::sync::{broadcast, Notify};
use url::Url;
use yunta_domain::id::RunId;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    EventsSincePage, EventsSinceParams, PublicEventRecord, WebhookEntry, WebhookSetParams,
};
use yunta_sandbox::env::SecretRedactor;
use yunta_store::backend::ControlStore;
use yunta_store::server_state::{mirror_decision_id_field, PersistedOutboxDelivery};
use yunta_store::traits::EventStore;
use zeroize::Zeroizing;

type HmacSha256 = Hmac<Sha256>;

/// Callback building the active [`SecretRedactor`] applied to every outbound webhook payload.
pub type RedactorFn = Arc<dyn Fn() -> SecretRedactor + Send + Sync>;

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
    /// Optional PEM root CA bundle trusted for HTTPS webhook endpoints (e.g., `YUNTA_WEBHOOK_CA_CERT`).
    pub ca_pem: Option<Vec<u8>>,
}

impl Default for WebhookWorkerConfig {
    fn default() -> Self {
        Self {
            base_backoff: Duration::from_millis(DEFAULT_WEBHOOK_BASE_BACKOFF_MS),
            poll_interval: Duration::from_millis(DEFAULT_WEBHOOK_POLL_INTERVAL_MS),
            request_timeout: Duration::from_secs(DEFAULT_WEBHOOK_REQUEST_TIMEOUT_SECS),
            max_attempts: MAX_WEBHOOK_ATTEMPTS_U32,
            ca_pem: None,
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

#[derive(Debug, Clone)]
struct StoredWebhook {
    entry: WebhookEntry,
    secret: String,
}

#[derive(Default)]
struct OutboxInner {
    next_position: u64,
    events: Vec<PublicEventRecord>,
    cursors: BTreeMap<String, u64>,
    webhooks: BTreeMap<String, StoredWebhook>,
}

/// Outward public event log, named reader cursors, and registered webhook receivers.
pub struct OutboxHub {
    store: Option<Arc<ControlStore>>,
    failed_deliveries: Option<Arc<std::sync::atomic::AtomicU64>>,
    inner: Mutex<OutboxInner>,
    notify: Arc<Notify>,
    redactor_fn: Mutex<Option<RedactorFn>>,
}

impl Default for OutboxHub {
    fn default() -> Self {
        Self::new()
    }
}

impl OutboxHub {
    /// Creates an empty in-memory outward event and webhook hub (for unit tests).
    #[must_use]
    pub fn new() -> Self {
        Self {
            store: None,
            failed_deliveries: None,
            inner: Mutex::new(OutboxInner::default()),
            notify: Arc::new(Notify::new()),
            redactor_fn: Mutex::new(None),
        }
    }

    /// Creates a durable outward event and webhook hub backed by `store`.
    #[must_use]
    pub fn with_store(store: Arc<ControlStore>) -> Self {
        let failed_deliveries = Some(store.failed_webhook_deliveries_handle());
        Self {
            store: Some(store),
            failed_deliveries,
            inner: Mutex::new(OutboxInner::default()),
            notify: Arc::new(Notify::new()),
            redactor_fn: Mutex::new(None),
        }
    }

    /// Installs a callback providing the active [`SecretRedactor`] used to scrub outbound webhook payloads.
    pub fn set_redactor_fn(&self, f: RedactorFn) {
        if let Ok(mut guard) = self.redactor_fn.lock() {
            *guard = Some(f);
        }
    }

    fn active_redactor(&self) -> SecretRedactor {
        self.redactor_fn
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .map_or_else(SecretRedactor::default, |f| f())
    }

    /// Returns `true` when this outbox persists events to a durable [`ControlStore`].
    #[must_use]
    pub fn is_persistent(&self) -> bool {
        self.store.is_some()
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
        if let Some(ref db) = self.store {
            let payload_json = serde_json::to_string(&payload).map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("outbox_serialize"),
                    format!("failed to serialize outbox payload: {e}"),
                )
            })?;
            let pos = db
                .append_public_event_and_enqueue_webhooks(
                    current_epoch_ms(),
                    kind,
                    run_id.as_str(),
                    &payload_json,
                )
                .map_err(store_err)?;
            self.notify_deliveries();
            return Ok(pos);
        }
        let mut guard = self.inner.lock().map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("outbox_lock"),
                "outbox mutex poisoned",
            )
        })?;
        guard.next_position = guard.next_position.saturating_add(1);
        let pos = guard.next_position;
        guard.events.push(PublicEventRecord {
            position: pos,
            kind: kind.to_string(),
            run_id,
            payload,
        });
        drop(guard);
        self.notify_deliveries();
        Ok(pos)
    }

    /// Reads a page of public events after `params.since` or the cursor saved for `params.reader`.
    pub fn since(&self, params: &EventsSinceParams) -> Result<EventsSincePage, ProtocolError> {
        let limit = params.limit.unwrap_or(DEFAULT_EVENTS_PAGE_LIMIT).max(1);
        if let Some(ref db) = self.store {
            let start_after = if let Some(c) = params.since {
                c
            } else if let Some(reader) = &params.reader {
                db.get_cursor(PUBLIC_EVENTS_STREAM, reader)
                    .map_err(store_err)?
            } else {
                0
            };
            let rows = db
                .list_public_event_records_since(start_after, limit)
                .map_err(store_err)?;
            let mut items = Vec::with_capacity(rows.len());
            for row in rows {
                let run_id = RunId::parse(&row.run_id).unwrap_or_else(|_| RunId::example());
                let mut payload: serde_json::Value =
                    serde_json::from_str(&row.body_json).unwrap_or_else(|_| serde_json::json!({}));
                mirror_decision_id_field(&mut payload);
                items.push(PublicEventRecord {
                    position: row.position,
                    kind: row.kind,
                    run_id,
                    payload,
                });
            }
            let next_cursor = items.last().map_or(start_after, |e| e.position);
            return Ok(EventsSincePage {
                events: items,
                next_cursor,
            });
        }

        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let start_after = if let Some(c) = params.since {
            c
        } else if let Some(reader) = &params.reader {
            guard.cursors.get(reader).copied().unwrap_or(0)
        } else {
            0
        };
        let items: Vec<PublicEventRecord> = guard
            .events
            .iter()
            .filter(|e| e.position > start_after)
            .take(limit)
            .cloned()
            .collect();
        let next_cursor = items.last().map_or(start_after, |e| e.position);
        Ok(EventsSincePage {
            events: items,
            next_cursor,
        })
    }

    /// Persists the acknowledged cursor for `reader`.
    pub fn ack(&self, reader: &str, cursor: u64) -> Result<(), ProtocolError> {
        if let Some(ref db) = self.store {
            db.set_cursor(PUBLIC_EVENTS_STREAM, reader, cursor)
                .map_err(store_err)?;
            return Ok(());
        }
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        guard.cursors.insert(reader.to_string(), cursor);
        Ok(())
    }

    /// Lists all configured webhooks without revealing signing secrets.
    pub fn list_webhooks(&self) -> Result<Vec<WebhookEntry>, ProtocolError> {
        if let Some(ref db) = self.store {
            let rows = db.list_webhooks().map_err(store_err)?;
            return Ok(rows
                .into_iter()
                .map(|r| WebhookEntry {
                    name: r.name,
                    url: r.url,
                    failed_deliveries: r.failed_deliveries,
                })
                .collect());
        }
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        Ok(guard.webhooks.values().map(|w| w.entry.clone()).collect())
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
            ProtocolError::invalid(
                "invalid_webhook_url",
                format!("invalid webhook URL `{trimmed_url}`: {err}"),
            )
        })?;
        if !matches!(parsed_url.scheme(), "http" | "https") || parsed_url.host_str().is_none() {
            return Err(ProtocolError::invalid(
                "invalid_webhook_url",
                format!(
                    "webhook URL `{trimmed_url}` must use `http://` or `https://` with a valid host"
                ),
            ));
        }
        if let Some(ref db) = self.store {
            db.upsert_webhook(&params.name, trimmed_url, &params.secret)
                .map_err(store_err)?;
            let row = db.get_webhook(&params.name).map_err(store_err)?;
            self.notify_deliveries();
            return Ok(WebhookEntry {
                name: params.name.clone(),
                url: trimmed_url.to_string(),
                failed_deliveries: row.map_or(0, |r| r.failed_deliveries),
            });
        }
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let entry = WebhookEntry {
            name: params.name.clone(),
            url: trimmed_url.to_string(),
            failed_deliveries: 0,
        };
        guard.webhooks.insert(
            params.name.clone(),
            StoredWebhook {
                entry: entry.clone(),
                secret: params.secret.clone(),
            },
        );
        Ok(entry)
    }

    /// Removes a configured webhook by name.
    pub fn remove_webhook(&self, name: &str) -> Result<(), ProtocolError> {
        if let Some(ref db) = self.store {
            let removed = db.remove_webhook(name).map_err(store_err)?;
            if !removed {
                return Err(ProtocolError::not_found("webhook", name));
            }
            return Ok(());
        }
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        if guard.webhooks.remove(name).is_none() {
            return Err(ProtocolError::not_found("webhook", name));
        }
        Ok(())
    }

    /// Attempts at-least-once signed delivery of `event` to webhook `name` using
    /// caller-supplied transport `deliver(url, timestamp_ms, signature, body)` with
    /// up to [`MAX_WEBHOOK_ATTEMPTS`] retries, marking `failed_deliveries` if exhausted.
    pub fn deliver_webhook_with<F>(
        &self,
        name: &str,
        timestamp_ms: i64,
        event: &PublicEventRecord,
        mut deliver: F,
    ) -> Result<bool, ProtocolError>
    where
        F: FnMut(&str, i64, &str, &[u8]) -> bool,
    {
        let (url, secret) = if let Some(ref db) = self.store {
            let row = db
                .get_webhook(name)
                .map_err(store_err)?
                .ok_or_else(|| ProtocolError::not_found("webhook", name))?;
            (row.url, row.secret)
        } else {
            let guard = self.inner.lock().map_err(|_| lock_err())?;
            let Some(wh) = guard.webhooks.get(name) else {
                return Err(ProtocolError::not_found("webhook", name));
            };
            (wh.entry.url.clone(), wh.secret.clone())
        };
        let body = serde_json::to_vec(event)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;
        let sig = sign_webhook_payload(&secret, timestamp_ms, &body);
        for _ in 0..MAX_WEBHOOK_ATTEMPTS {
            if deliver(&url, timestamp_ms, &sig, &body) {
                return Ok(true);
            }
        }
        if let Some(ref db) = self.store {
            db.increment_webhook_failed_deliveries(name)
                .map_err(store_err)?;
        } else {
            let mut guard = self.inner.lock().map_err(|_| lock_err())?;
            if let Some(wh) = guard.webhooks.get_mut(name) {
                wh.entry.failed_deliveries = wh.entry.failed_deliveries.saturating_add(1);
            }
        }
        Ok(false)
    }

    /// Total dead-lettered webhook deliveries across all receivers.
    #[must_use]
    pub fn total_failed_deliveries(&self) -> u64 {
        if let Some(ref counter) = self.failed_deliveries {
            return counter.load(std::sync::atomic::Ordering::Acquire);
        }
        if let Some(ref db) = self.store {
            return db.total_failed_webhook_deliveries().unwrap_or(0);
        }
        let Ok(guard) = self.inner.lock() else {
            return 0;
        };
        guard
            .webhooks
            .values()
            .map(|w| w.entry.failed_deliveries)
            .sum()
    }

    /// Processes one batch of due pending outbox rows over HTTP/HTTPS with HMAC-SHA256 signing,
    /// exponential backoff on transient failures, and dead-lettering after `cfg.max_attempts`.
    pub async fn deliver_due_once(
        &self,
        client: &reqwest::Client,
        cfg: &WebhookWorkerConfig,
        now_ms: i64,
    ) -> Result<usize, ProtocolError> {
        let Some(ref db) = self.store else {
            return Ok(0);
        };
        let due: Vec<PersistedOutboxDelivery> = db
            .due_webhook_deliveries(now_ms, WEBHOOK_BATCH_LIMIT)
            .map_err(store_err)?;

        let mut processed = 0usize;
        for row in due {
            let webhook = db.get_webhook(&row.webhook_name).map_err(store_err)?;
            let Some(wh) = webhook else {
                // Webhook was removed after this event was queued; drop stale outbox row.
                db.complete_outbox(row.id).map_err(store_err)?;
                processed += 1;
                continue;
            };

            let redactor = self.active_redactor();
            let clean_payload = redactor.redact(&row.payload);
            let secret = Zeroizing::new(wh.secret);
            let timestamp_ms = current_epoch_ms();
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
                    let after_ms = current_epoch_ms();
                    record_failed_attempt(db, &row, cfg, after_ms, &err_msg)?;
                }
                Err(err) => {
                    let err_msg = format!("transport error: {err}");
                    let after_ms = current_epoch_ms();
                    record_failed_attempt(db, &row, cfg, after_ms, &err_msg)?;
                }
            }
            processed += 1;
        }
        Ok(processed)
    }

    /// Spawns the background HTTP webhook delivery worker tied to `shutdown_rx`.
    pub fn spawn_delivery_worker(
        self: &Arc<Self>,
        cfg: WebhookWorkerConfig,
        shutdown_rx: broadcast::Receiver<()>,
    ) -> Result<tokio::task::JoinHandle<()>, ProtocolError> {
        self.spawn_delivery_worker_with_gate(cfg, shutdown_rx, Arc::new(|| true))
    }

    /// Spawns the background HTTP webhook delivery worker gated by `is_active` so only
    /// the Active Control Plane leader dispatches outbound deliveries in multi-pod clusters.
    pub fn spawn_delivery_worker_with_gate(
        self: &Arc<Self>,
        cfg: WebhookWorkerConfig,
        mut shutdown_rx: broadcast::Receiver<()>,
        is_active: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<tokio::task::JoinHandle<()>, ProtocolError> {
        let client = build_webhook_http_client(&cfg)?;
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
                        let now_ms = current_epoch_ms();
                        match hub.deliver_due_once(&client, &cfg, now_ms).await {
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

/// Builds a pooled HTTP/HTTPS `reqwest::Client` configured for outbound webhook delivery.
pub fn build_webhook_http_client(
    cfg: &WebhookWorkerConfig,
) -> Result<reqwest::Client, ProtocolError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(cfg.request_timeout)
        .timeout(cfg.request_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if let Some(ref pem) = cfg.ca_pem {
        let certs = reqwest::Certificate::from_pem_bundle(pem).map_err(|err| {
            ProtocolError::invalid(
                "invalid_webhook_ca_cert",
                format!("invalid webhook CA PEM bundle: {err}"),
            )
        })?;
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    builder.build().map_err(|err| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("webhook_http_init"),
            format!("failed to initialize webhook HTTP client: {err}"),
        )
    })
}

fn current_epoch_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn lock_err() -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("lock"), "outbox mutex poisoned")
}

fn store_err(err: yunta_store::traits::StoreError) -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("store"), err.to_string())
}
