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

/// Hard upper bound on audit records returned per `audit.export` page.
const MAX_AUDIT_PAGE_LIMIT: usize = 1_000;

/// Maximum buffered read-only audit entries queued ahead of the background flusher
/// before callers automatically apply backpressure by awaiting the durable batch commit.
const MAX_BUFFERED_AUDIT_ROWS: usize = 4096;

/// Maximum failed audit rows retained in memory for retry after a transient store error
/// so audit trails survive brief database outages without unbounded memory growth.
const MAX_RETAINED_FAILED_AUDIT_ROWS: usize = 4096;

/// Append-only protocol command audit log backed durably by a [`ControlStore`] and exportable as JSON Lines.
pub struct AuditLog {
    store: Arc<ControlStore>,
    group_queue: Arc<Mutex<AuditGroupQueue>>,
    flushed_cv: Arc<Condvar>,
}

#[derive(Default)]
struct AuditGroupQueue {
    flushing: bool,
    enqueued_seq: u64,
    committed_seq: u64,
    fail_epoch: u64,
    pending: Vec<PendingAuditItem>,
    flush_waiters: Vec<(u64, tokio::sync::oneshot::Sender<bool>)>,
    runtime_handle: Option<tokio::runtime::Handle>,
}

struct PendingAuditItem {
    row: (i64, String, String, String),
    done: Option<tokio::sync::oneshot::Sender<bool>>,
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
                q.fail_epoch = q.fail_epoch.saturating_add(1);
                let mut waiters: Vec<tokio::sync::oneshot::Sender<bool>> =
                    std::mem::take(&mut q.flush_waiters)
                        .into_iter()
                        .map(|(_, done)| done)
                        .collect();
                for item in &mut q.pending {
                    if let Some(done) = item.done.take() {
                        waiters.push(done);
                    }
                }
                self.cv.notify_all();
                waiters
            } else {
                Vec::new()
            };
            for done in orphaned_waiters {
                // best-effort: unblock async waiters if the flusher panicked or aborted.
                let _ = done.send(false);
            }
        }
    }
}

impl Drop for AuditLog {
    fn drop(&mut self) {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| self.flush());
            }
            Ok(_) => {
                // Never block a current_thread async worker on `Condvar::wait`; flush
                // unowned pending rows synchronously without blocking on an active flusher.
                flush_non_blocking(&self.store, &self.group_queue, &self.flushed_cv);
            }
            Err(_) => {
                self.flush();
            }
        }
    }
}

impl AuditLog {
    /// Creates a store-backed durable audit log persisting to the `audit` table.
    #[must_use]
    pub fn with_store(store: Arc<ControlStore>) -> Self {
        Self {
            store,
            group_queue: Arc::new(Mutex::new(AuditGroupQueue::default())),
            flushed_cv: Arc::new(Condvar::new()),
        }
    }

    /// Prepares a serialized allowed protocol audit row `(at_ms, actor_id, method, detail_json)`
    /// so callers can fold it into an existing atomic database transaction without an extra
    /// SQLite/PostgreSQL commit round-trip.
    #[must_use]
    pub fn prepare_allowed_store_row(
        &self,
        timestamp_ms: i64,
        actor_id: &str,
        role: Role,
        surface: Surface,
        method: &str,
    ) -> Option<(i64, String, String, String)> {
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
        // best-effort: durable failure is logged and failed rows stay queued for retry.
        let _ = self
            .record_async_checked(
                timestamp_ms,
                actor_id,
                role,
                surface,
                method,
                allowed,
                error_code,
                rule,
            )
            .await;
    }

    /// Records one protocol command execution or rejection asynchronously and returns
    /// `true` when the batch was durably committed or `false` when retained for retry after
    /// a store failure.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_async_checked(
        &self,
        timestamp_ms: i64,
        actor_id: &str,
        role: Role,
        surface: Surface,
        method: &str,
        allowed: bool,
        error_code: Option<ErrorCode>,
        rule: Option<String>,
    ) -> bool {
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
        .await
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
        // best-effort: buffered read-only audit records flush in the background.
        let _ = self
            .record_async_inner(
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
    ) -> bool {
        let db = &self.store;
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
            return false;
        };
        let (rx, spawn_flusher) = {
            let Ok(mut q) = self.group_queue.lock() else {
                return false;
            };
            if q.runtime_handle.is_none() {
                q.runtime_handle = tokio::runtime::Handle::try_current().ok();
            }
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
            rx.await.unwrap_or(false)
        } else {
            true
        }
    }

    /// Synchronously flushes all audit entries queued at the time of the call up to a
    /// point-in-time sequence barrier, handing off rows enqueued concurrently by async
    /// callers to the background Tokio flusher (or draining synchronously when no async
    /// runtime is present) so no waiter is ever stranded.
    pub fn flush(&self) {
        flush_store(&self.store, &self.group_queue, &self.flushed_cv);
    }

    /// Asynchronously awaits durability for all audit entries queued at the time of the call
    /// without parking a blocking pool thread or starving under continuous concurrent traffic.
    pub async fn flush_async(&self) {
        // best-effort: store errors leave failed rows retained for the next flush attempt.
        let _ = self.flush_async_checked().await;
    }

    /// Asynchronously flushes queued audit rows, returning `true` when durable or `false`
    /// when a store error occurred (leaving failed rows queued for retry).
    pub async fn flush_async_checked(&self) -> bool {
        let db = &self.store;
        let (rx, spawn_flusher) = {
            let Ok(mut q) = self.group_queue.lock() else {
                return false;
            };
            if q.runtime_handle.is_none() {
                q.runtime_handle = tokio::runtime::Handle::try_current().ok();
            }
            let target = q.enqueued_seq;
            if q.committed_seq >= target || (!q.flushing && q.pending.is_empty()) {
                return true;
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
        rx.await.unwrap_or(false)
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
            let _ = self.store.append_audit_batch(&rows);
        }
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
        let limit = params
            .limit
            .unwrap_or(DEFAULT_AUDIT_PAGE_LIMIT)
            .clamp(1, MAX_AUDIT_PAGE_LIMIT);
        let rows = self
            .store
            .list_audit_since(after, limit)
            .map_err(yunta_engine::engine::store_error_to_protocol)?;
        let mut records = Vec::with_capacity(rows.len());
        let mut max_seq = after;
        for row in rows {
            max_seq = max_seq.max(row.seq);
            match serde_json::from_str::<AuditRecord>(&row.detail_json) {
                Ok(mut rec) => {
                    rec.seq = row.seq;
                    records.push(rec);
                }
                Err(err) => {
                    tracing::warn!(
                        seq = row.seq,
                        method = %row.method,
                        error = %err,
                        "audit row JSON failed deserialization; preserving fallback record"
                    );
                    records.push(AuditRecord {
                        seq: row.seq,
                        timestamp_ms: row.at_ms,
                        actor_id: row.actor_id,
                        role: Role::Viewer,
                        surface: Surface::Cli,
                        method: row.method,
                        allowed: false,
                        error_code: Some(ErrorCode::Internal),
                        rule: Some("audit_row_corrupt".to_string()),
                    });
                }
            }
        }

        let next_seq = max_seq;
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
    waiters: &mut Vec<(u64, tokio::sync::oneshot::Sender<bool>)>,
    committed_seq: u64,
) -> Vec<tokio::sync::oneshot::Sender<bool>> {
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

fn requeue_failed_audit_rows_and_collect_waiters(
    q: &mut AuditGroupQueue,
    failed_rows: Vec<(i64, String, String, String)>,
) -> Vec<tokio::sync::oneshot::Sender<bool>> {
    q.fail_epoch = q.fail_epoch.saturating_add(1);
    let mut waiters_to_fail: Vec<tokio::sync::oneshot::Sender<bool>> =
        std::mem::take(&mut q.flush_waiters)
            .into_iter()
            .map(|(_, done)| done)
            .collect();
    let existing = std::mem::take(&mut q.pending);
    let mut combined = Vec::with_capacity(failed_rows.len().saturating_add(existing.len()));
    for row in failed_rows {
        combined.push(PendingAuditItem { row, done: None });
    }
    for mut item in existing {
        // Wake concurrent callers parked on `record_async` so they never deadlock when
        // the flusher exits after a store error, while retaining their rows for retry.
        if let Some(done) = item.done.take() {
            waiters_to_fail.push(done);
        }
        combined.push(item);
    }
    if combined.len() > MAX_RETAINED_FAILED_AUDIT_ROWS {
        let drop_count = combined
            .len()
            .saturating_sub(MAX_RETAINED_FAILED_AUDIT_ROWS);
        tracing::warn!(
            dropped = drop_count,
            retained = MAX_RETAINED_FAILED_AUDIT_ROWS,
            "retained failed audit queue exceeded ceiling; dropping oldest failed rows"
        );
        combined.drain(0..drop_count);
    }
    q.pending = combined;
    q.flushing = false;
    waiters_to_fail
}

fn spawn_flusher_task(
    db_arc: Arc<ControlStore>,
    queue_arc: Arc<Mutex<AuditGroupQueue>>,
    cv_arc: Arc<Condvar>,
) {
    let handle = tokio::runtime::Handle::current();
    spawn_flusher_task_on(&handle, db_arc, queue_arc, cv_arc);
}

fn spawn_flusher_task_on(
    handle: &tokio::runtime::Handle,
    db_arc: Arc<ControlStore>,
    queue_arc: Arc<Mutex<AuditGroupQueue>>,
    cv_arc: Arc<Condvar>,
) {
    let mut guard = FlushingResetGuard {
        queue: Arc::clone(&queue_arc),
        cv: Arc::clone(&cv_arc),
        armed: true,
    };
    handle.spawn_blocking(move || loop {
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
                    let _ = done.send(true);
                }
                break;
            }
            (std::mem::take(&mut q.pending), q.enqueued_seq)
        };
        let (committed_ok, failed_rows) = commit_audit_batch(&db_arc, batch);
        let ready = {
            let Ok(mut q) = queue_arc.lock() else {
                break;
            };
            if committed_ok {
                q.committed_seq = q.committed_seq.max(batch_max_seq);
                let committed = q.committed_seq;
                let ready = take_ready_waiters(&mut q.flush_waiters, committed);
                cv_arc.notify_all();
                ready
            } else {
                // Retain failed rows at the front of `pending`, wake all flush waiters and
                // concurrently-arrived `record_async` waiters with `false` so nothing deadlocks,
                // and terminate this flusher pass without advancing `committed_seq`.
                let waiters_to_fail =
                    requeue_failed_audit_rows_and_collect_waiters(&mut q, failed_rows);
                guard.disarm();
                cv_arc.notify_all();
                drop(q);
                for done in waiters_to_fail {
                    // best-effort: report durable store error to all parked callers.
                    let _ = done.send(false);
                }
                break;
            }
        };
        for done in ready {
            // best-effort: wake async flush barrier whose target sequence is now durable.
            let _ = done.send(true);
        }
    });
}

fn commit_audit_batch(
    db: &Arc<ControlStore>,
    batch: Vec<PendingAuditItem>,
) -> (bool, Vec<(i64, String, String, String)>) {
    let mut rows = Vec::with_capacity(batch.len());
    let mut waiters = Vec::with_capacity(batch.len());
    for item in batch {
        rows.push(item.row);
        if let Some(done) = item.done {
            waiters.push(done);
        }
    }
    let committed_ok = match db.append_audit_batch(&rows) {
        Ok(()) => true,
        Err(err) => {
            tracing::error!(
                row_count = rows.len(),
                error = %err,
                "failed to commit coalesced audit batch to durable store"
            );
            false
        }
    };
    for done in waiters {
        // best-effort: report durable commit outcome to caller waiting on this batch.
        let _ = done.send(committed_ok);
    }
    if committed_ok {
        (true, Vec::new())
    } else {
        (false, rows)
    }
}

fn flush_non_blocking(
    db: &Arc<ControlStore>,
    queue: &Arc<Mutex<AuditGroupQueue>>,
    cv: &Arc<Condvar>,
) {
    let Ok(mut q) = queue.lock() else {
        return;
    };
    if q.flushing || q.pending.is_empty() {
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
    let (committed_ok, failed_rows) = commit_audit_batch(db, batch);

    let Ok(mut next_q) = queue.lock() else {
        return;
    };
    let (ready, outcome, handoff): (
        Vec<tokio::sync::oneshot::Sender<bool>>,
        bool,
        Option<tokio::runtime::Handle>,
    ) = if committed_ok {
        next_q.committed_seq = next_q.committed_seq.max(batch_max_seq);
        let committed = next_q.committed_seq;
        let mut ready = take_ready_waiters(&mut next_q.flush_waiters, committed);
        if next_q.pending.is_empty() {
            for (_, done) in std::mem::take(&mut next_q.flush_waiters) {
                ready.push(done);
            }
            next_q.flushing = false;
            (ready, true, None)
        } else if let Some(handle) = tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| next_q.runtime_handle.clone())
        {
            // Keep `flushing = true` and hand off newly arrived async rows to the flusher
            // task so concurrent `record_async` / `flush_async` callers are never stranded.
            (ready, true, Some(handle))
        } else {
            next_q.flushing = false;
            (ready, true, None)
        }
    } else {
        let waiters = requeue_failed_audit_rows_and_collect_waiters(&mut next_q, failed_rows);
        (waiters, false, None)
    };
    guard.disarm();
    cv.notify_all();
    drop(next_q);
    if let Some(handle) = handoff {
        spawn_flusher_task_on(&handle, Arc::clone(db), Arc::clone(queue), Arc::clone(cv));
    }
    for done in ready {
        // best-effort: wake async waiters after non-blocking drain.
        let _ = done.send(outcome);
    }
}

fn flush_store(db: &Arc<ControlStore>, queue: &Arc<Mutex<AuditGroupQueue>>, cv: &Arc<Condvar>) {
    let Ok(mut q) = queue.lock() else {
        return;
    };
    let target = q.enqueued_seq;
    let start_fail_epoch = q.fail_epoch;
    loop {
        if q.committed_seq >= target && q.pending.is_empty() {
            return;
        }
        if q.flushing {
            if q.committed_seq >= target {
                return;
            }
            let Ok(next) = cv.wait(q) else {
                return;
            };
            q = next;
            if !q.flushing && q.fail_epoch != start_fail_epoch && q.committed_seq < target {
                // Background flusher stopped after a durable store error without advancing committed_seq.
                return;
            }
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
        let (committed_ok, failed_rows) = commit_audit_batch(db, batch);

        let Ok(mut next_q) = queue.lock() else {
            return;
        };
        let (ready, outcome, handoff, done_flushing): (
            Vec<tokio::sync::oneshot::Sender<bool>>,
            bool,
            Option<tokio::runtime::Handle>,
            bool,
        ) = if committed_ok {
            next_q.committed_seq = next_q.committed_seq.max(batch_max_seq);
            let committed = next_q.committed_seq;
            let mut ready = take_ready_waiters(&mut next_q.flush_waiters, committed);
            if next_q.pending.is_empty() {
                for (_, done) in std::mem::take(&mut next_q.flush_waiters) {
                    ready.push(done);
                }
                next_q.flushing = false;
                (ready, true, None, true)
            } else if committed >= target {
                if let Some(handle) = tokio::runtime::Handle::try_current()
                    .ok()
                    .or_else(|| next_q.runtime_handle.clone())
                {
                    // Hand off rows enqueued during our sync commit to a background flusher
                    // while keeping `flushing = true` so concurrent async callers never deadlock.
                    (ready, true, Some(handle), true)
                } else {
                    // Pure sync environment with no Tokio runtime: keep draining remaining rows.
                    next_q.flushing = false;
                    (ready, true, None, false)
                }
            } else {
                next_q.flushing = false;
                (ready, true, None, false)
            }
        } else {
            let waiters = requeue_failed_audit_rows_and_collect_waiters(&mut next_q, failed_rows);
            (waiters, false, None, true)
        };
        guard.disarm();
        cv.notify_all();
        drop(next_q);
        if let Some(handle) = handoff {
            spawn_flusher_task_on(&handle, Arc::clone(db), Arc::clone(queue), Arc::clone(cv));
        }
        for done in ready {
            // best-effort: wake async waiters satisfied by this synchronous flush batch.
            let _ = done.send(outcome);
        }
        if done_flushing {
            return;
        }
        let Ok(re_q) = queue.lock() else {
            return;
        };
        q = re_q;
    }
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
        let progress = Arc::new(tokio::sync::Notify::new());
        let prefix_rows = 32usize;
        let (prefix_done_tx, prefix_done_rx) = tokio::sync::oneshot::channel::<()>();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel::<()>();

        let writer_audit = Arc::clone(&audit);
        let writer_stop = Arc::clone(&stop);
        let writer_progress = Arc::clone(&progress);
        let writer = tokio::spawn(async move {
            let mut n = 0i64;
            for _ in 0..prefix_rows {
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
            let _ = prefix_done_tx.send(());
            if resume_rx.await.is_err() {
                return n;
            }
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
                writer_progress.notify_waiters();
                tokio::task::yield_now().await;
            }
            n
        });

        let total_written = tokio::time::timeout(Duration::from_secs(5), async {
            prefix_done_rx.await.unwrap();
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
            resume_tx.send(()).unwrap();
            // Confirm background buffered traffic is active before flushing.
            progress.notified().await;

            audit.flush_async().await;

            // Assert the marker is durable in the backing store while traffic continues.
            let persisted = store.list_audit_since(0, prefix_rows + 1).unwrap();
            assert!(
                persisted.iter().any(|r| r.actor_id == "marker"),
                "marker row must be durably persisted immediately after flush_async"
            );

            // Confirm the writer keeps running past flush_async before stopping it.
            progress.notified().await;
            stop.store(true, Ordering::Relaxed);
            writer.await.unwrap()
        })
        .await
        .expect("flush_async must not starve under continuous buffered traffic");

        assert!(
            total_written >= i64::try_from(prefix_rows + 2).unwrap(),
            "background writer must enqueue buffered traffic before and after flush_async"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn current_thread_drop_does_not_deadlock_and_export_preserves_corrupt_rows() {
        let store = Arc::new(ControlStore::open_in_memory().unwrap());
        {
            let audit = AuditLog::with_store(Arc::clone(&store));
            audit
                .record_async_buffered(
                    1_700_000_000_001,
                    "viewer-1",
                    Role::Viewer,
                    Surface::Cli,
                    "daemon.status",
                    true,
                    None,
                    None,
                )
                .await;
            // Dropping inside a `current_thread` Tokio runtime must not block or panic.
            drop(audit);
        }

        // Inject a malformed JSON row directly into `audit_log` alongside a valid row.
        store
            .append_audit_batch(&[
                (
                    1_700_000_000_002,
                    "corrupt-actor".to_string(),
                    "daemon.status".to_string(),
                    "{not valid json".to_string(),
                ),
                (
                    1_700_000_000_003,
                    "ok-actor".to_string(),
                    "daemon.status".to_string(),
                    serde_json::to_string(&AuditRecord {
                        seq: 0,
                        timestamp_ms: 1_700_000_000_003,
                        actor_id: "ok-actor".to_string(),
                        role: Role::Viewer,
                        surface: Surface::Cli,
                        method: "daemon.status".to_string(),
                        allowed: true,
                        error_code: None,
                        rule: None,
                    })
                    .unwrap(),
                ),
            ])
            .unwrap();

        let audit = AuditLog::with_store(Arc::clone(&store));
        let page = audit
            .export_async(&AuditExportParams {
                since_seq: Some(0),
                limit: Some(10),
            })
            .await
            .unwrap();
        assert!(
            page.records
                .iter()
                .any(|r| r.rule.as_deref() == Some("audit_row_corrupt")),
            "corrupt audit rows must be preserved with synthetic audit_row_corrupt marker: {:?}",
            page.records
        );
        assert!(
            page.records.iter().any(|r| r.actor_id == "ok-actor"),
            "valid rows after corrupt rows must still export cleanly"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn audit_store_error_retains_rows_and_never_deadlocks_concurrent_waiters() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("audit-fail.db");
        let store = Arc::new(ControlStore::open_sqlite(&db_path).unwrap());
        let audit = Arc::new(AuditLog::with_store(Arc::clone(&store)));

        // Inject a transient SQLite failure on `audit` inserts.
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_audit_insert BEFORE INSERT ON audit
             BEGIN SELECT RAISE(ABORT, 'simulated transient disk error'); END;",
        )
        .unwrap();

        let barrier = Arc::new(tokio::sync::Barrier::new(16));
        let mut handles = Vec::with_capacity(16);
        for i in 0..16i64 {
            let log = Arc::clone(&audit);
            let b = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                b.wait().await;
                log.record_async_checked(
                    1_700_000_000_100 + i,
                    &format!("actor-{i}"),
                    Role::Admin,
                    Surface::Cli,
                    "policy.save",
                    true,
                    None,
                    None,
                )
                .await
            }));
        }

        // Every concurrent waiter MUST complete promptly with `false` (zero deadlock).
        let results = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut out = Vec::with_capacity(handles.len());
            for h in handles {
                out.push(h.await.unwrap());
            }
            out
        })
        .await
        .expect("concurrent audit waiters must never deadlock when store commit fails");
        assert!(
            results.iter().all(|&ok| !ok),
            "failed commit must report false rather than false success: {results:?}"
        );

        // Clear transient outage and flush: ALL 16 retained rows MUST persist durably!
        conn.execute_batch("DROP TRIGGER fail_audit_insert;")
            .unwrap();
        assert!(
            audit.flush_async_checked().await,
            "subsequent flush after recovery must succeed"
        );
        let exported = audit
            .export_async(&AuditExportParams {
                since_seq: Some(0),
                limit: Some(64),
            })
            .await
            .unwrap();
        assert_eq!(
            exported.records.len(),
            16,
            "all 16 failed audit rows must be retained and committed upon recovery"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sync_flush_racing_record_async_never_deadlocks_and_clamps_export_limit() {
        let store = Arc::new(ControlStore::open_in_memory().unwrap());
        let audit = Arc::new(AuditLog::with_store(Arc::clone(&store)));
        let iterations = 64usize;

        // Race synchronous `flush()` on a dedicated non-Tokio OS thread against concurrent
        // `record_async()` and `flush_async()` tasks to verify handoff never strands waiters.
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            for round in 0..iterations {
                let a_sync = Arc::clone(&audit);
                let sync_thread = std::thread::spawn(move || {
                    a_sync.flush();
                });
                let mut tasks = Vec::with_capacity(4);
                for k in 0..4usize {
                    let a_async = Arc::clone(&audit);
                    let seq = i64::try_from(round * 4 + k).unwrap_or(0);
                    tasks.push(tokio::spawn(async move {
                        assert!(
                            a_async
                                .record_async_checked(
                                    1_700_000_000_000 + seq,
                                    "actor-race",
                                    Role::Admin,
                                    Surface::Cli,
                                    "run.start",
                                    true,
                                    None,
                                    None,
                                )
                                .await
                        );
                    }));
                }
                let a_flush = Arc::clone(&audit);
                let async_flush = tokio::spawn(async move {
                    assert!(a_flush.flush_async_checked().await);
                });
                sync_thread.join().unwrap();
                for t in tasks {
                    t.await.unwrap();
                }
                async_flush.await.unwrap();
            }
        })
        .await;
        result.expect("sync flush racing record_async must never deadlock");

        let exported = audit
            .export_async(&AuditExportParams {
                since_seq: Some(0),
                limit: Some(usize::MAX),
            })
            .await
            .expect("clamped huge limit must succeed without allocation panic");
        assert_eq!(exported.records.len(), iterations * 4);
    }
}
