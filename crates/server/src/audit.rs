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
    group_queue: Arc<Mutex<AuditGroupQueue>>,
    inner: Mutex<AuditInner>,
}

#[derive(Default)]
struct AuditGroupQueue {
    flushing: bool,
    pending: Vec<PendingAuditItem>,
}

struct PendingAuditItem {
    row: (i64, String, String, String),
    done: tokio::sync::oneshot::Sender<()>,
}

struct FlushingResetGuard {
    queue: Arc<Mutex<AuditGroupQueue>>,
    armed: bool,
}

impl FlushingResetGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for FlushingResetGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Ok(mut q) = self.queue.lock() {
                q.flushing = false;
                q.pending.clear();
            }
        }
    }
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
            group_queue: Arc::new(Mutex::new(AuditGroupQueue::default())),
            inner: Mutex::new(AuditInner::default()),
        }
    }

    /// Records one protocol command execution or rejection asynchronously, coalescing
    /// concurrent SQLite audit inserts into a single group-commit transaction so callers
    /// wait for durable persistence without serializing Tokio workers or per-row commits.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_async(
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
        let Some(ref db) = self.store else {
            self.record(
                timestamp_ms,
                actor_id,
                role,
                surface,
                method,
                allowed,
                error_code,
                rule,
            );
            return;
        };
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
        let Ok(detail_json) = serde_json::to_string(&rec) else {
            return;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let spawn_flusher = {
            let Ok(mut q) = self.group_queue.lock() else {
                return;
            };
            q.pending.push(PendingAuditItem {
                row: (
                    timestamp_ms,
                    actor_id.to_string(),
                    method.to_string(),
                    detail_json,
                ),
                done: tx,
            });
            if q.flushing {
                false
            } else {
                q.flushing = true;
                true
            }
        };
        if spawn_flusher {
            let db_arc = Arc::clone(db);
            let queue_arc = Arc::clone(&self.group_queue);
            let mut guard = FlushingResetGuard {
                queue: Arc::clone(&queue_arc),
                armed: true,
            };
            tokio::task::spawn_blocking(move || loop {
                let batch = {
                    let Ok(mut q) = queue_arc.lock() else {
                        break;
                    };
                    if q.pending.is_empty() {
                        q.flushing = false;
                        guard.disarm();
                        break;
                    }
                    std::mem::take(&mut q.pending)
                };
                let mut rows = Vec::with_capacity(batch.len());
                let mut waiters = Vec::with_capacity(batch.len());
                for item in batch {
                    rows.push(item.row);
                    waiters.push(item.done);
                }
                if let Ok(store) = db_arc.lock() {
                    // best-effort: commit coalesced protocol audit batch to SQLite.
                    let _ = store.append_audit_batch(&rows);
                }
                for done in waiters {
                    // best-effort: wake caller waiting on durable audit commit.
                    let _ = done.send(());
                }
            });
        }
        // best-effort: await durable group-commit confirmation before returning RPC response.
        let _ = rx.await;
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
                    let rows = [(
                        timestamp_ms,
                        actor_id.to_string(),
                        method.to_string(),
                        detail_json,
                    )];
                    // best-effort: append protocol audit record to SQLite.
                    let _ = guard.append_audit_batch(&rows);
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn record_async_group_commit_persists_all_concurrent_entries_durably() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().unwrap()));
        let audit = Arc::new(AuditLog::with_store(Arc::clone(&store)));
        let barrier = Arc::new(tokio::sync::Barrier::new(32));
        let mut handles = Vec::with_capacity(32);
        for i in 0..32i64 {
            let a = Arc::clone(&audit);
            let b = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                b.wait().await;
                a.record_async(
                    1_700_000_000_000 + i,
                    &format!("actor-{i}"),
                    Role::Admin,
                    Surface::Bridge,
                    "ingestion.submit",
                    true,
                    None,
                    None,
                )
                .await;
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let page = audit
            .export(&AuditExportParams {
                since_seq: Some(0),
                limit: Some(100),
            })
            .unwrap();
        assert_eq!(page.records.len(), 32);
    }
}
