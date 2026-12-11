//! Separate protocol command audit log recording every RPC call and policy
//! decision without mixing operational audit trails into per-run event logs.
//!
//! Backed durably by the SQLite `audit` table when constructed via
//! [`AuditLog::with_store`], surviving daemon restarts cleanly.

use std::sync::{Arc, Mutex};

use yunta_domain::event::Surface;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{AuditExportPage, AuditExportParams, AuditRecord, Role};
use yunta_store::sqlite::SqliteStore;

/// Default maximum audit records returned per `audit.export` page.
const DEFAULT_AUDIT_PAGE_LIMIT: usize = 200;

/// Append-only protocol command audit log exportable as JSON Lines.
#[derive(Default)]
pub struct AuditLog {
    store: Option<Arc<Mutex<SqliteStore>>>,
    inner: Mutex<AuditInner>,
}

#[derive(Default)]
struct AuditInner {
    next_seq: u64,
    records: Vec<AuditRecord>,
}

impl AuditLog {
    /// Creates an in-memory audit log (primarily for unit tests).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a SQLite-backed durable audit log persisting to the `audit` table.
    #[must_use]
    pub fn with_store(store: Arc<Mutex<SqliteStore>>) -> Self {
        Self {
            store: Some(store),
            inner: Mutex::new(AuditInner::default()),
        }
    }

    /// Records one protocol command execution or rejection.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        timestamp_ms: i64,
        actor_id: &str,
        role: Role,
        surface: Surface,
        method: &str,
        allowed: bool,
        error_code: Option<ErrorCode>,
        rule: Option<String>,
    ) {
        if let Some(ref db) = self.store {
            let rec = AuditRecord {
                seq: 0,
                timestamp_ms,
                actor_id: actor_id.to_string(),
                role,
                surface,
                method: method.to_string(),
                allowed,
                error_code,
                rule,
            };
            if let Ok(detail_json) = serde_json::to_string(&rec) {
                if let Ok(guard) = db.lock() {
                    // best-effort: append protocol audit record to SQLite.
                    let _ = guard.append_audit(timestamp_ms, actor_id, method, &detail_json);
                }
            }
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        guard.next_seq = guard.next_seq.saturating_add(1);
        let seq = guard.next_seq;
        guard.records.push(AuditRecord {
            seq,
            timestamp_ms,
            actor_id: actor_id.to_string(),
            role,
            surface,
            method: method.to_string(),
            allowed,
            error_code,
            rule,
        });
    }

    /// Exports a page of audit records after `since_seq` alongside a JSON Lines string.
    pub fn export(&self, params: &AuditExportParams) -> Result<AuditExportPage, ProtocolError> {
        let after = params.since_seq.unwrap_or(0);
        let limit = params.limit.unwrap_or(DEFAULT_AUDIT_PAGE_LIMIT).max(1);
        let records: Vec<AuditRecord> = if let Some(ref db) = self.store {
            let rows = db
                .lock()
                .map_err(|_| lock_err())?
                .list_audit_since(after, limit)
                .map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("store"), e.to_string())
                })?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                if let Ok(mut rec) = serde_json::from_str::<AuditRecord>(&row.detail_json) {
                    rec.seq = row.seq;
                    out.push(rec);
                }
            }
            out
        } else {
            let guard = self.inner.lock().map_err(|_| lock_err())?;
            guard
                .records
                .iter()
                .filter(|r| r.seq > after)
                .take(limit)
                .cloned()
                .collect()
        };

        let next_seq = records.last().map_or(after, |r| r.seq);
        let mut lines = Vec::with_capacity(records.len());
        for rec in &records {
            if let Ok(line) = serde_json::to_string(rec) {
                lines.push(line);
            }
        }
        let jsonl = if lines.is_empty() {
            String::new()
        } else {
            format!("{}\n", lines.join("\n"))
        };
        Ok(AuditExportPage {
            records,
            jsonl,
            next_seq,
        })
    }
}

fn lock_err() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Internal,
        Some("lock"),
        "audit log mutex poisoned",
    )
}
