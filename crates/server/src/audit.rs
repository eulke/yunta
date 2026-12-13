//! Separate protocol command audit log recording every RPC call and policy
//! decision without mixing operational audit trails into per-run event logs.
//!
//! Backed durably by the control store `audit` table when constructed via
//! [`AuditLog::with_store`], surviving daemon restarts cleanly.

use std::sync::{Arc, Condvar, Mutex};

use yunta_domain::event::Surface;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{AuditExportPage, AuditExportParams, AuditRecord, Role};
use yunta_store::backend::ControlStore;

/// Default maximum audit records returned per `audit.export` page.
const DEFAULT_AUDIT_PAGE_LIMIT: usize = 200;

/// Maximum buffered read-only audit entries queued ahead of the background flusher
/// before callers automatically apply backpressure by awaiting the durable batch commit.
const MAX_BUFFERED_AUDIT_ROWS: usize = 4096;

/// Append-only protocol command audit log exportable as JSON Lines.
#[derive(Default)]
pub struct AuditLog {
    store: Option<Arc<ControlStore>>,
    group_queue: Arc<Mutex<AuditGroupQueue>>,
    flushed_cv: Arc<Condvar>,
    inner: Mutex<AuditInner>,
}

#[derive(Default)]
struct AuditGroupQueue {
    flushing: bool,
    enqueued_seq: u64,
    committed_seq: u64,
    pending: Vec<PendingAuditItem>,
    flush_waiters: Vec<(u64, tokio::sync::oneshot::Sender<()>)>,
}

struct PendingAuditItem {
    row: (i64, String, String, String),
    done: Option<tokio::sync::oneshot::Sender<()>>,
}

struct FlushingResetGuard {
    queue: Arc<Mutex<AuditGroupQueue>>,
    cv: Arc<Condvar>,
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
            let orphaned_waiters = if let Ok(mut q) = self.queue.lock() {
                q.flushing = false;
                self.cv.notify_all();
                std::mem::take(&mut q.flush_waiters)
            } else {
                Vec::new()
            };
            for (_, done) in orphaned_waiters {
                // best-effort: unblock async flush waiters if the flusher panicked or aborted.
                let _ = done.send(());
            }
        }
    }
}

impl Drop for AuditLog {
    fn drop(&mut self) {
        self.flush();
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

    /// Creates a store-backed durable audit log persisting to the `audit` table.
    #[must_use]
    pub fn with_store(store: Arc<ControlStore>) -> Self {
        Self {
            store: Some(store),
            group_queue: Arc::new(Mutex::new(AuditGroupQueue::default())),
            flushed_cv: Arc::new(Condvar::new()),
            inner: Mutex::new(AuditInner::default()),
        }
    }

    /// Prepares a serialized allowed protocol audit row `(at_ms, actor_id, method, detail_json)`
    /// when backed by a durable control store so callers can fold it into an existing atomic
    /// database transaction without an extra SQLite/PostgreSQL commit round-trip.
    #[must_use]
    pub fn prepare_allowed_store_row(
        &self,
        timestamp_ms: i64,
        actor_id: &str,
        role: Role,
        surface: Surface,
        method: &str,
    ) -> Option<(i64, String, String, String)> {
        self.store.as_ref()?;
        let rec = AuditRecord {
            seq: 0,
            timestamp_ms,
            actor_id: actor_id.to_string(),
            role,
            surface,
            method: method.to_string(),
            allowed: true,
            error_code: None,
            rule: None,
        };
        let detail_json = serde_json::to_string(&rec).ok()?;
        Some((
            timestamp_ms,
            actor_id.to_string(),
            method.to_string(),
            detail_json,
        ))
    }

    /// Records one protocol command execution or rejection asynchronously and awaits
    /// durable control-store group-commit confirmation before returning.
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
        self.record_async_inner(
            timestamp_ms,
            actor_id,
            role,
            surface,
            method,
            allowed,
            error_code,
            rule,
            true,
        )
        .await;
    }

    /// Enqueues one read-only allowed protocol audit record into the durable control-store
    /// group-commit flusher without blocking the RPC response on the background thread
    /// wake-up unless queued entries reach the bounded buffer ceiling.
    ///
    /// [`Self::export`], [`Self::flush`], [`Self::flush_async`], and [`Drop`] all drain
    /// pending rows to the control store so exported logs, backups, and restarts remain linearizable.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_async_buffered(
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
        self.record_async_inner(
            timestamp_ms,
            actor_id,
            role,
            surface,
            method,
            allowed,
            error_code,
            rule,
            false,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_async_inner(
        &self,
        timestamp_ms: i64,
        actor_id: &str,
        role: Role,
        surface: Surface,
        method: &str,
        allowed: bool,
        error_code: Option<ErrorCode>,
        rule: Option<String>,
        wait_durable: bool,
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
        let (rx, spawn_flusher) = {
            let Ok(mut q) = self.group_queue.lock() else {
                return;
            };
            let must_wait = wait_durable || q.pending.len() >= MAX_BUFFERED_AUDIT_ROWS;
            let (tx, rx) = if must_wait {
                let (tx, rx) = tokio::sync::oneshot::channel();
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };
            q.enqueued_seq = q.enqueued_seq.saturating_add(1);
            q.pending.push(PendingAuditItem {
                row: (
                    timestamp_ms,
                    actor_id.to_string(),
                    method.to_string(),
                    detail_json,
                ),
                done: tx,
            });
            let spawn = if q.flushing {
                false
            } else {
                q.flushing = true;
                true
            };
            (rx, spawn)
        };
        if spawn_flusher {
            spawn_flusher_task(
                Arc::clone(db),
                Arc::clone(&self.group_queue),
                Arc::clone(&self.flushed_cv),
            );
        }
        if let Some(rx) = rx {
            // best-effort: await durable group-commit confirmation before returning RPC response.
            let _ = rx.await;
        }
    }

    /// Synchronously flushes all audit entries queued at the time of the call up to a
    /// point-in-time sequence barrier, completing in at most two store commits even under
    /// continuous concurrent traffic.
    pub fn flush(&self) {
        if let Some(ref db) = self.store {
            flush_store(db, &self.group_queue, &self.flushed_cv);
        }
    }

    /// Asynchronously awaits durability for all audit entries queued at the time of the call
    /// without parking a blocking pool thread or starving under continuous concurrent traffic.
    pub async fn flush_async(&self) {
        let Some(ref db) = self.store else {
            return;
        };
        let (rx, spawn_flusher) = {
            let Ok(mut q) = self.group_queue.lock() else {
                return;
            };
            let target = q.enqueued_seq;
            if q.committed_seq >= target || (!q.flushing && q.pending.is_empty()) {
                return;
            }
            let (tx, rx) = tokio::sync::oneshot::channel();
            q.flush_waiters.push((target, tx));
            let spawn = if q.flushing {
                false
            } else {
                q.flushing = true;
                true
            };
            (rx, spawn)
        };
        if spawn_flusher {
            spawn_flusher_task(
                Arc::clone(db),
                Arc::clone(&self.group_queue),
                Arc::clone(&self.flushed_cv),
            );
        }
        // best-effort: await point-in-time audit durability barrier before export/backup/shutdown.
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
                let rows = [(
                    timestamp_ms,
                    actor_id.to_string(),
                    method.to_string(),
                    detail_json,
                )];
                // best-effort: append protocol audit record to durable store.
                let _ = db.append_audit_batch(&rows);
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
        self.flush();
        self.export_after_flush(params)
    }

    /// Flushes queued audit rows asynchronously and exports a page after `since_seq`
    /// without blocking the Tokio async worker thread on `Condvar::wait`.
    pub async fn export_async(
        &self,
        params: &AuditExportParams,
    ) -> Result<AuditExportPage, ProtocolError> {
        self.flush_async().await;
        self.export_after_flush(params)
    }

    fn export_after_flush(
        &self,
        params: &AuditExportParams,
    ) -> Result<AuditExportPage, ProtocolError> {
        let after = params.since_seq.unwrap_or(0);
        let limit = params.limit.unwrap_or(DEFAULT_AUDIT_PAGE_LIMIT).max(1);
        let records: Vec<AuditRecord> = if let Some(ref db) = self.store {
            let rows = db.list_audit_since(after, limit).map_err(|e| {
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

fn take_ready_waiters(
    waiters: &mut Vec<(u64, tokio::sync::oneshot::Sender<()>)>,
    committed_seq: u64,
) -> Vec<tokio::sync::oneshot::Sender<()>> {
    let mut ready = Vec::new();
    let mut i = 0;
    while i < waiters.len() {
        if waiters.get(i).is_some_and(|(seq, _)| *seq <= committed_seq) {
            ready.push(waiters.swap_remove(i).1);
        } else {
            i += 1;
        }
    }
    ready
}

fn spawn_flusher_task(
    db_arc: Arc<ControlStore>,
    queue_arc: Arc<Mutex<AuditGroupQueue>>,
    cv_arc: Arc<Condvar>,
) {
    let mut guard = FlushingResetGuard {
        queue: Arc::clone(&queue_arc),
        cv: Arc::clone(&cv_arc),
        armed: true,
    };
    tokio::task::spawn_blocking(move || loop {
        let (batch, batch_max_seq) = {
            let Ok(mut q) = queue_arc.lock() else {
                break;
            };
            if q.pending.is_empty() {
                let ready = std::mem::take(&mut q.flush_waiters);
                q.flushing = false;
                guard.disarm();
                cv_arc.notify_all();
                drop(q);
                for (_, done) in ready {
                    // best-effort: wake flush waiters once the queue is fully drained.
                    let _ = done.send(());
                }
                break;
            }
            (std::mem::take(&mut q.pending), q.enqueued_seq)
        };
        commit_audit_batch(&db_arc, batch);
        let ready = {
            let Ok(mut q) = queue_arc.lock() else {
                break;
            };
            q.committed_seq = q.committed_seq.max(batch_max_seq);
            let committed = q.committed_seq;
            let ready = take_ready_waiters(&mut q.flush_waiters, committed);
            cv_arc.notify_all();
            ready
        };
        for done in ready {
            // best-effort: wake async flush barrier whose target sequence is now durable.
            let _ = done.send(());
        }
    });
}

fn commit_audit_batch(db: &Arc<ControlStore>, batch: Vec<PendingAuditItem>) {
    let mut rows = Vec::with_capacity(batch.len());
    let mut waiters = Vec::with_capacity(batch.len());
    for item in batch {
        rows.push(item.row);
        if let Some(done) = item.done {
            waiters.push(done);
        }
    }
    // best-effort: commit coalesced protocol audit batch to durable store.
    let _ = db.append_audit_batch(&rows);
    for done in waiters {
        // best-effort: wake caller waiting on durable audit commit.
        let _ = done.send(());
    }
}

fn flush_store(db: &Arc<ControlStore>, queue: &Arc<Mutex<AuditGroupQueue>>, cv: &Arc<Condvar>) {
    let Ok(mut q) = queue.lock() else {
        return;
    };
    let target = q.enqueued_seq;
    while q.committed_seq < target {
        if q.flushing {
            let Ok(next) = cv.wait(q) else {
                return;
            };
            q = next;
            continue;
        }
        if q.pending.is_empty() {
            return;
        }
        q.flushing = true;
        let batch_max_seq = q.enqueued_seq;
        let batch = std::mem::take(&mut q.pending);
        drop(q);

        let mut guard = FlushingResetGuard {
            queue: Arc::clone(queue),
            cv: Arc::clone(cv),
            armed: true,
        };
        commit_audit_batch(db, batch);

        let Ok(mut next_q) = queue.lock() else {
            return;
        };
        next_q.committed_seq = next_q.committed_seq.max(batch_max_seq);
        let committed = next_q.committed_seq;
        let ready = take_ready_waiters(&mut next_q.flush_waiters, committed);
        next_q.flushing = false;
        guard.disarm();
        cv.notify_all();
        drop(next_q);
        for done in ready {
            // best-effort: wake async flush waiters satisfied by this synchronous flush batch.
            let _ = done.send(());
        }
        let Ok(re_q) = queue.lock() else {
            return;
        };
        q = re_q;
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
        let store = Arc::new(ControlStore::open_in_memory().unwrap());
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn buffered_audit_records_flush_linearizably_on_export_and_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("audit.db");
        {
            let store = Arc::new(ControlStore::open_sqlite(&db_path).unwrap());
            let audit = AuditLog::with_store(Arc::clone(&store));
            for i in 0..16i64 {
                audit
                    .record_async_buffered(
                        1_700_000_000_000 + i,
                        "viewer",
                        Role::Viewer,
                        Surface::Cli,
                        "daemon.status",
                        true,
                        None,
                        None,
                    )
                    .await;
            }
            let page = audit
                .export(&AuditExportParams {
                    since_seq: Some(0),
                    limit: Some(100),
                })
                .unwrap();
            assert_eq!(page.records.len(), 16);

            // Enqueue more buffered rows and rely strictly on `Drop` to flush before reopen.
            for i in 16..24i64 {
                audit
                    .record_async_buffered(
                        1_700_000_000_000 + i,
                        "viewer",
                        Role::Viewer,
                        Surface::Cli,
                        "initialize",
                        true,
                        None,
                        None,
                    )
                    .await;
            }
        }
        let reopened = Arc::new(ControlStore::open_sqlite(&db_path).unwrap());
        let audit = AuditLog::with_store(reopened);
        let page = audit
            .export(&AuditExportParams {
                since_seq: Some(0),
                limit: Some(100),
            })
            .unwrap();
        assert_eq!(page.records.len(), 24);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flush_async_completes_without_starving_under_continuous_buffered_traffic() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let store = Arc::new(ControlStore::open_in_memory().unwrap());
        let audit = Arc::new(AuditLog::with_store(Arc::clone(&store)));
        let stop = Arc::new(AtomicBool::new(false));

        let writer_audit = Arc::clone(&audit);
        let writer_stop = Arc::clone(&stop);
        let writer = tokio::spawn(async move {
            let mut n = 0i64;
            while !writer_stop.load(Ordering::Relaxed) {
                writer_audit
                    .record_async_buffered(
                        1_700_000_000_000 + n,
                        "viewer",
                        Role::Viewer,
                        Surface::Cli,
                        "daemon.status",
                        true,
                        None,
                        None,
                    )
                    .await;
                n += 1;
                tokio::task::yield_now().await;
            }
            n
        });

        // Enqueue a marker row, then verify `flush_async` completes promptly despite active traffic.
        audit
            .record_async_buffered(
                1_700_000_999_999,
                "marker",
                Role::Viewer,
                Surface::Cli,
                "daemon.status",
                true,
                None,
                None,
            )
            .await;
        tokio::time::timeout(Duration::from_secs(5), audit.flush_async())
            .await
            .expect("flush_async must not starve under continuous buffered traffic");

        stop.store(true, Ordering::Relaxed);
        let _ = writer.await.unwrap();
        let page = audit
            .export_async(&AuditExportParams {
                since_seq: Some(0),
                limit: Some(5000),
            })
            .await
            .unwrap();
        assert!(page.records.iter().any(|r| r.actor_id == "marker"));
    }
}
