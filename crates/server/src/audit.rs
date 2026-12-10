//! Separate protocol command audit log recording every RPC call and policy
//! decision without mixing operational audit trails into per-run event logs.

use std::sync::Mutex;

use yunta_domain::event::Surface;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{AuditExportPage, AuditExportParams, AuditRecord, Role};

/// Default maximum audit records returned per `audit.export` page.
const DEFAULT_AUDIT_PAGE_LIMIT: usize = 200;

/// In-memory append-only protocol command audit log exportable as JSON Lines.
#[derive(Default)]
pub struct AuditLog {
    inner: Mutex<AuditInner>,
}

#[derive(Default)]
struct AuditInner {
    next_seq: u64,
    records: Vec<AuditRecord>,
}

impl AuditLog {
    /// Creates an empty audit log.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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
        let guard = self.inner.lock().map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("lock"),
                "audit log mutex poisoned",
            )
        })?;
        let after = params.since_seq.unwrap_or(0);
        let limit = params.limit.unwrap_or(DEFAULT_AUDIT_PAGE_LIMIT).max(1);
        let records: Vec<AuditRecord> = guard
            .records
            .iter()
            .filter(|r| r.seq > after)
            .take(limit)
            .cloned()
            .collect();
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
