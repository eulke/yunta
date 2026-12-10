//! Public outward event stream (`events.since` / `events.ack`), named reader
//! cursors, and HMAC-SHA256 signed webhook delivery with retry tracking.

use std::collections::BTreeMap;
use std::sync::Mutex;

use sha2::{Digest as Sha2Digest, Sha256};
use yunta_domain::id::RunId;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    EventsSincePage, EventsSinceParams, PublicEventRecord, WebhookEntry, WebhookSetParams,
};

/// SHA-256 block size in bytes for RFC 2104 HMAC calculation.
const SHA256_BLOCK_BYTES: usize = 64;

/// Maximum public events returned per `events.since` page when limit is omitted.
const DEFAULT_EVENTS_PAGE_LIMIT: usize = 100;

/// Maximum webhook delivery attempts before marking a delivery failed.
pub const MAX_WEBHOOK_ATTEMPTS: usize = 3;

/// Computes lowercase hex HMAC-SHA256 over `"{timestamp_ms}.{body}"` using `secret`.
#[must_use]
pub fn sign_webhook_payload(secret: &str, timestamp_ms: i64, body: &[u8]) -> String {
    let key_bytes = secret.as_bytes();
    let mut key_block = [0u8; SHA256_BLOCK_BYTES];
    if key_bytes.len() > SHA256_BLOCK_BYTES {
        let hashed = Sha256::digest(key_bytes);
        for (dst, src) in key_block.iter_mut().zip(hashed.iter()) {
            *dst = *src;
        }
    } else {
        for (dst, src) in key_block.iter_mut().zip(key_bytes.iter()) {
            *dst = *src;
        }
    }

    let mut o_key_pad = [0x5cu8; SHA256_BLOCK_BYTES];
    let mut i_key_pad = [0x36u8; SHA256_BLOCK_BYTES];
    for i in 0..SHA256_BLOCK_BYTES {
        if let Some(kb) = key_block.get(i) {
            if let Some(o) = o_key_pad.get_mut(i) {
                *o ^= *kb;
            }
            if let Some(inn) = i_key_pad.get_mut(i) {
                *inn ^= *kb;
            }
        }
    }

    let mut inner = Sha256::new();
    inner.update(i_key_pad);
    inner.update(format!("{timestamp_ms}.").as_bytes());
    inner.update(body);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(o_key_pad);
    outer.update(inner_hash);
    let mac = outer.finalize();

    let mut hex = String::with_capacity(mac.len() * 2);
    for b in mac {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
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
#[derive(Default)]
pub struct OutboxHub {
    inner: Mutex<OutboxInner>,
}

impl OutboxHub {
    /// Creates an empty outward event and webhook hub.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends one outward public event and returns its monotonic global `position`.
    pub fn record(&self, kind: &str, run_id: RunId, payload: serde_json::Value) -> u64 {
        let Ok(mut guard) = self.inner.lock() else {
            return 0;
        };
        guard.next_position = guard.next_position.saturating_add(1);
        let pos = guard.next_position;
        guard.events.push(PublicEventRecord {
            position: pos,
            kind: kind.to_string(),
            run_id,
            payload,
        });
        pos
    }

    /// Reads a page of public events after `params.since` or the cursor saved for `params.reader`.
    pub fn since(&self, params: &EventsSinceParams) -> Result<EventsSincePage, ProtocolError> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let start_after = if let Some(c) = params.since {
            c
        } else if let Some(reader) = &params.reader {
            guard.cursors.get(reader).copied().unwrap_or(0)
        } else {
            0
        };
        let limit = params.limit.unwrap_or(DEFAULT_EVENTS_PAGE_LIMIT).max(1);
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
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        guard.cursors.insert(reader.to_string(), cursor);
        Ok(())
    }

    /// Lists all configured webhooks without revealing signing secrets.
    pub fn list_webhooks(&self) -> Result<Vec<WebhookEntry>, ProtocolError> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        Ok(guard.webhooks.values().map(|w| w.entry.clone()).collect())
    }

    /// Registers or replaces a webhook endpoint.
    pub fn set_webhook(&self, params: &WebhookSetParams) -> Result<WebhookEntry, ProtocolError> {
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let entry = WebhookEntry {
            name: params.name.clone(),
            url: params.url.clone(),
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
        let (url, secret) = {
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
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        if let Some(wh) = guard.webhooks.get_mut(name) {
            wh.entry.failed_deliveries = wh.entry.failed_deliveries.saturating_add(1);
        }
        Ok(false)
    }

    /// Total dead-lettered webhook deliveries across all receivers.
    #[must_use]
    pub fn total_failed_deliveries(&self) -> u64 {
        let Ok(guard) = self.inner.lock() else {
            return 0;
        };
        guard
            .webhooks
            .values()
            .map(|w| w.entry.failed_deliveries)
            .sum()
    }
}

fn lock_err() -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("lock"), "outbox mutex poisoned")
}
