//! WAL-mode SQLite implementation of [`EventStore`].
//!
//! Every appended event updates `events`, `public_events`, `runs`, `decisions`,
//! and run-owned `object_refs` atomically inside one immediate transaction.
//! [`SqliteStore::rebuild_projections`] reconstructs all run-derived tables from
//! `events` while leaving pre-run `ingestion` and post-finish `merge_queue`
//! object roots intact.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rusqlite::config::DbConfig;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use yunta_domain::bridges::AccountLink;
use yunta_domain::event::{
    Actor, DecisionKind, Event, EventBody, PublicEvent, RunOutcome, TaskRef,
};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{
    BridgeName, DecisionId, Digest, NodePath, ProjectId, RunId, RunRef, Seq, TaskId, Timestamp,
    WorkflowName,
};
use yunta_domain::ingestion::{Cooldown, IncidentKey};
use yunta_domain::visits::RepeatVisits;

use crate::migrations::{
    check_and_advance_sqlite_projection_version, migrate, write_projection_version,
    PROJECTION_VERSION,
};
use crate::server_state::account_link;
use crate::spend::{economics_of_runs, RunTurns};
use crate::standing::{
    a_step_waits, moves_a_run, needs_the_fold, read_status, HeldColumns, LIVE, MOVES_A_RUN,
};
use crate::traits::{
    DueTask, EventStore, ObjectRefOwner, OpenDecisionRow, OutboxEntry, PublicEventRow, RunSummary,
    StoreError,
};

use yunta_domain::cluster::worker_project;

/// The tables whose rows go with their run, by their `run_id`. A table that holds one and is not
/// here outlives the run on purpose, with its reason in the test that reads the schema.
const DELETED_WITH_RUN: &[&str] = &[
    "events",
    "runs",
    "run_snapshots",
    "run_voice",
    "side_chat",
    "decisions",
    "decision_runs",
    "held_tasks",
    "run_open_findings",
    "run_starters",
    "run_external_refs",
    "incident_requests",
    "worker_leases",
    "worker_queue",
    "active_worktrees",
    "opened_places",
    "gateway_run_usage",
];

fn active_worker_slots(
    tx: &rusqlite::Transaction<'_>,
) -> Result<BTreeMap<String, u32>, StoreError> {
    let mut stmt = tx.prepare_cached(ACTIVE_WORKER_SLOTS)?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?))
    })?;
    let mut counts = BTreeMap::new();
    for row in rows {
        let (proj, count) = row?;
        add_worker_slots(&mut counts, proj.as_deref(), count);
    }
    Ok(counts)
}

/// How many runs go on and how many wait, read from the index of their status. One pass over the
/// table would read every run that ended as well.
pub(crate) const LIVE_AND_WAITING_RUNS: &str = "SELECT
    (SELECT COUNT(*) FROM runs WHERE status IN ('running', 'held')),
    (SELECT COUNT(*) FROM runs WHERE status = 'waiting')";

pub(crate) const ACTIVE_WORKER_SLOTS: &str = "SELECT rs.project_id, COUNT(*)
    FROM worker_leases wl LEFT JOIN run_starters rs ON rs.run_id = wl.run_id
    WHERE wl.active GROUP BY rs.project_id";

pub(crate) fn add_worker_slots(
    counts: &mut BTreeMap<String, u32>,
    starter: Option<&str>,
    count: i64,
) {
    let slots = counts
        .entry(worker_project(starter).to_owned())
        .or_default();
    *slots = slots.saturating_add(u32::try_from(count).unwrap_or(u32::MAX));
}

/// What became of an event that asked for the work of an [`IncidentKey`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncidentCheck {
    /// Nothing was doing that work, or what did is over and its cooldown passed: the event's own run
    /// does it.
    Accepted,
    /// `active_run_id` does that work, or did it a moment ago, or is what the same request got when
    /// it came before.
    Deduplicated {
        active_run_id: RunId,
        /// What the run does, which the key does not always say.
        workflow: String,
        /// Which of the events that asked for the work of that run this one is. The first one
        /// started it.
        occurrence_count: u64,
    },
}

impl IncidentCheck {
    /// The answer to the event that is the `nth` to ask for the work of `run`.
    pub(crate) fn nth_of(run: &str, workflow: String, nth: i64) -> Result<Self, StoreError> {
        Ok(Self::Deduplicated {
            active_run_id: RunId::parse(run)?,
            workflow,
            occurrence_count: u64::try_from(nth).unwrap_or(1),
        })
    }
}

/// Outcome for one item committed inside [`SqliteStore::ingest_incident_and_create_run_batch`].
pub type IngestItemOutcome = Result<(IncidentCheck, Vec<Event>), StoreError>;

/// `key` as the columns of the primary key of `incidents`, in their order. What a key leaves out is
/// the empty string there, because two `NULL`s never are the same row.
pub(crate) fn incident_columns(key: &IncidentKey) -> [&str; 5] {
    [
        &key.fingerprint,
        &key.project_id,
        key.workspace.as_deref().unwrap_or_default(),
        key.workflow.as_deref().unwrap_or_default(),
        key.words.as_ref().map(Digest::as_str).unwrap_or_default(),
    ]
}

/// Pre-serialized payload for one work item participating in a group-committed
/// [`SqliteStore::ingest_incident_and_create_run_batch`] transaction.
pub struct PreparedIngestItem {
    pub(crate) key: IncidentKey,
    pub(crate) request_key: Option<String>,
    pub(crate) now_ms: i64,
    pub(crate) cooldown: Cooldown,
    pub(crate) created: Event,
    pub(crate) created_ser: SerializedEvent,
    pub(crate) follow_events: Vec<Event>,
    pub(crate) follow_ser: Vec<SerializedEvent>,
    pub(crate) audit_row: Option<(i64, String, String, String)>,
}

impl PreparedIngestItem {
    /// Validates follow-up event ordering and pre-serializes event JSON outside the
    /// SQLite connection lock. `request_key` is [`WorkItemEnvelope::request_key`].
    ///
    /// [`WorkItemEnvelope::request_key`]: yunta_domain::ingestion::WorkItemEnvelope::request_key
    pub fn prepare(
        key: IncidentKey,
        request_key: Option<String>,
        now_ms: i64,
        cooldown: Cooldown,
        mut created: Event,
        follow_up: &[(Actor, EventBody)],
    ) -> Result<Self, StoreError> {
        if let EventBody::RunCreated {
            ref mut spend_project,
            ..
        } = created.body
        {
            spend_project.get_or_insert_with(|| key.project_id.clone());
        }
        let created_ser = SerializedEvent::from_event(&created)?;
        let mut next_seq = created.seq.get().saturating_add(1);
        let mut finalized = false;
        let mut follow_events = Vec::with_capacity(follow_up.len());
        let mut follow_ser = Vec::with_capacity(follow_up.len());
        for (actor, body) in follow_up {
            if finalized {
                return Err(StoreError::RunFinalized {
                    run: created.run.clone(),
                });
            }
            if matches!(body, EventBody::RunFinished { .. } | EventBody::RunClosed) {
                finalized = true;
            }
            let ev = Event {
                run: created.run.clone(),
                seq: Seq::new(next_seq)?,
                at: created.at,
                actor: actor.clone(),
                body: body.clone(),
            };
            follow_ser.push(SerializedEvent::from_event(&ev)?);
            follow_events.push(ev);
            next_seq = next_seq.saturating_add(1);
        }
        Ok(Self {
            key,
            request_key,
            now_ms,
            cooldown,
            created,
            created_ser,
            follow_events,
            follow_ser,
            audit_row: None,
        })
    }

    /// Attaches an allowed protocol audit row `(at_ms, actor_id, method, detail_json)` to be
    /// committed atomically inside the same database transaction as the incident and run.
    #[must_use]
    pub fn with_audit_row(mut self, row: (i64, String, String, String)) -> Self {
        self.audit_row = Some(row);
        self
    }
}

/// How many compiled statements a connection keeps: more than the store has, which together take
/// less than 2 MiB. Work from outside runs more than the 16 that `rusqlite` keeps, so each one would
/// be dropped right before the next work item asks for it, and compiled under the write lock.
const KEPT_STATEMENTS: usize = 512;

/// Bit shift packing `(running: u32, waiting: u32)` into one tear-free `AtomicU64`.
const RUN_COUNTS_HIGH_SHIFT: u32 = 32;

/// Bit mask extracting the low 32-bit `waiting` run count from [`RunStatusCounts`].
const RUN_COUNTS_LOW_MASK: u64 = 0xffff_ffff;

/// Lock-free atomic snapshot of live (`running`) and `waiting` run counts maintained by [`SqliteStore`].
#[derive(Debug, Default)]
pub struct RunStatusCounts {
    packed: AtomicU64,
}

impl RunStatusCounts {
    /// Returns the latest committed `(running, waiting)` counts atomically without locking SQLite.
    #[must_use]
    pub fn snapshot(&self) -> (usize, usize) {
        let raw = self.packed.load(Ordering::Acquire);
        let running = usize::try_from(raw >> RUN_COUNTS_HIGH_SHIFT).unwrap_or(usize::MAX);
        let waiting = usize::try_from(raw & RUN_COUNTS_LOW_MASK).unwrap_or(usize::MAX);
        (running, waiting)
    }

    pub(crate) fn store(&self, running: usize, waiting: usize) {
        let hi = u64::from(u32::try_from(running).unwrap_or(u32::MAX));
        let lo = u64::from(u32::try_from(waiting).unwrap_or(u32::MAX));
        self.packed
            .store((hi << RUN_COUNTS_HIGH_SHIFT) | lo, Ordering::Release);
    }
}

/// SQLite-backed [`EventStore`] running in WAL mode with cached prepared statements
/// and an optional read-only WAL reader connection so analytical reads never stall
/// behind writer commits or WAL autocheckpoints.
pub struct SqliteStore {
    /// Where the database is, or `None` for one kept in memory.
    path: Option<PathBuf>,
    conn: Mutex<Connection>,
    read_conn: Option<Mutex<Connection>>,
    run_counts: Arc<RunStatusCounts>,
    pub(crate) failed_webhook_deliveries: Arc<AtomicU64>,
}

impl SqliteStore {
    /// Reads the live `(schema_version, projection_version)` metadata stored in SQLite.
    pub fn schema_and_projection_versions(&self) -> Result<(u32, u32), StoreError> {
        let conn = self.lock()?;
        let schema_v = crate::migrations::read_schema_version(&conn)?
            .max(crate::migrations::read_user_version(&conn)?);
        let proj_v = crate::migrations::read_projection_version(&conn)?;
        Ok((schema_v, proj_v))
    }

    /// Opens or creates a SQLite store at `path` in WAL mode and runs forward migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // best-effort: restrict SQLite database file permissions at rest to owner read/write.
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        configure_connection(&conn)?;
        migrate(&mut conn, Some(path))?;
        if check_and_advance_sqlite_projection_version(&mut conn)? {
            rebuild_projections_on_conn(&mut conn)?;
        }
        let read_conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()
        .and_then(|rc| {
            keep_statements_compiled(&rc).ok()?;
            rc.execute_batch(
                "PRAGMA query_only = ON;
                 PRAGMA busy_timeout = 5000;
                 PRAGMA temp_store = MEMORY;",
            )
            .ok()?;
            Some(Mutex::new(rc))
        });
        let (running, waiting) = count_live_and_waiting_on_conn(&conn)?;
        let run_counts = Arc::new(RunStatusCounts::default());
        run_counts.store(running, waiting);
        let failed_total = crate::server_state::total_failed_webhook_deliveries_on_conn(&conn)?;
        let failed_webhook_deliveries = Arc::new(AtomicU64::new(failed_total));
        Ok(Self {
            path: Some(path.to_path_buf()),
            conn: Mutex::new(conn),
            read_conn,
            run_counts,
            failed_webhook_deliveries,
        })
    }

    /// Opens an in-memory SQLite store for fast unit tests.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let mut conn = Connection::open_in_memory()?;
        configure_connection(&conn)?;
        migrate(&mut conn, None)?;
        if check_and_advance_sqlite_projection_version(&mut conn)? {
            rebuild_projections_on_conn(&mut conn)?;
        }
        let (running, waiting) = count_live_and_waiting_on_conn(&conn)?;
        let run_counts = Arc::new(RunStatusCounts::default());
        run_counts.store(running, waiting);
        let failed_total = crate::server_state::total_failed_webhook_deliveries_on_conn(&conn)?;
        let failed_webhook_deliveries = Arc::new(AtomicU64::new(failed_total));
        Ok(Self {
            path: None,
            conn: Mutex::new(conn),
            read_conn: None,
            run_counts,
            failed_webhook_deliveries,
        })
    }

    /// Returns a lock-free handle to committed `(running, waiting)` run counts.
    #[must_use]
    pub fn run_counts(&self) -> Arc<RunStatusCounts> {
        Arc::clone(&self.run_counts)
    }

    /// Returns a lock-free handle to committed dead-lettered webhook delivery counts.
    #[must_use]
    pub fn failed_webhook_deliveries_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.failed_webhook_deliveries)
    }

    /// Records an active worktree relative path bound to `run_id`.
    pub fn record_active_worktree(
        &self,
        worktree_rel_path: &str,
        run: &RunId,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "INSERT OR REPLACE INTO active_worktrees (worktree_rel_path, run_id) VALUES (?1, ?2)",
        )?
        .execute(params![worktree_rel_path, run.as_str()])?;
        Ok(())
    }

    /// Lists all active worktree relative paths bound to `run_id`.
    pub fn active_worktrees_for_run(&self, run: &RunId) -> Result<Vec<String>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT worktree_rel_path FROM active_worktrees
             WHERE run_id = ?1 ORDER BY worktree_rel_path ASC",
        )?;
        let rows = stmt.query_map([run.as_str()], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Finds every recorded [`RunId`] whose canonical string matches `run_ref` (exact or suffix).
    pub fn find_run_ids_by_suffix(&self, run_ref: &RunRef) -> Result<Vec<RunId>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT run_id FROM runs WHERE run_id LIKE '%' || ?1 ORDER BY run_id ASC",
        )?;
        let rows = stmt.query_map([run_ref.as_str()], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let id = RunId::parse(row?)?;
            if run_ref.matches(&id) {
                out.push(id);
            }
        }
        Ok(out)
    }

    /// The runs that any of `external_refs` names, the one that changed last first.
    pub fn runs_named(&self, external_refs: &[String]) -> Result<Vec<RunId>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT run_id FROM runs WHERE run_id IN (
                 SELECT run_id FROM run_external_refs
                 WHERE external_ref IN (SELECT value FROM json_each(?1))
             ) ORDER BY updated_at_ms DESC, run_id DESC",
        )?;
        let external_refs = serde_json::to_string(external_refs)?;
        let rows = stmt.query_map([external_refs], |row| row.get::<_, String>(0))?;
        rows.map(|run| Ok(RunId::parse(run?)?)).collect()
    }

    /// Lists all distinct content digests owned by `run` (`owner_kind IN ('run', 'worker_upload')`).
    pub fn list_run_object_refs(&self, run: &RunId) -> Result<Vec<Digest>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT DISTINCT digest FROM object_refs
             WHERE (owner_kind = 'run' OR owner_kind = 'worker_upload') AND owner_id = ?1
             ORDER BY digest ASC",
        )?;
        let rows = stmt.query_map([run.as_str()], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(Digest::parse(row?)?);
        }
        Ok(out)
    }

    /// Returns the set of all object digests that remain referenced in `object_refs` if
    /// run-owned rows (`owner_kind IN ('run', 'worker_upload')`) for `excluded_runs` were removed.
    pub fn referenced_objects_excluding_runs(
        &self,
        excluded_runs: &[RunId],
    ) -> Result<BTreeSet<Digest>, StoreError> {
        let excluded: BTreeSet<&str> = excluded_runs.iter().map(RunId::as_str).collect();
        let conn = self.lock()?;
        let mut stmt =
            conn.prepare_cached("SELECT owner_kind, owner_id, digest FROM object_refs")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut out = BTreeSet::new();
        for row in rows {
            let (kind, owner_id, digest_s) = row?;
            let owned_by_excluded = (kind == ObjectRefOwner::Run.as_str()
                || kind == ObjectRefOwner::WorkerUpload.as_str())
                && excluded.contains(owner_id.as_str());
            if !owned_by_excluded {
                out.insert(Digest::parse(digest_s)?);
            }
        }
        Ok(out)
    }

    /// Rechecks eligibility in the deletion transaction, before deleting any
    /// lease or history. A concurrent resume cancels deletion.
    pub fn delete_runs_records_with_public_event(
        &self,
        run_ids: &[RunId],
        allow_stopped: bool,
        event_meta: Option<(i64, &str, serde_json::Value)>,
    ) -> Result<(Vec<RunId>, Option<u64>), StoreError> {
        if run_ids.is_empty() && event_meta.is_none() {
            return Ok((Vec::new(), None));
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut deleted = Vec::new();
        for run_id in run_ids {
            let rid = run_id.as_str();
            let status: Option<String> = tx
                .prepare_cached("SELECT status FROM runs WHERE run_id = ?1")?
                .query_row([rid], |r| r.get(0))
                .optional()?;
            let Some(status) = status else {
                continue;
            };
            crate::traits::check_deletable(run_id, &status, allow_stopped)?;
            tx.prepare_cached(
                "DELETE FROM gateway_run_usage
                 WHERE run_id IN (SELECT ledger FROM side_chat WHERE run_id = ?1)",
            )?
            .execute([rid])?;
            for table in DELETED_WITH_RUN {
                tx.prepare_cached(&format!("DELETE FROM {table} WHERE run_id = ?1"))?
                    .execute([rid])?;
            }
            tx.prepare_cached(
                "DELETE FROM object_refs
                 WHERE (owner_kind = 'run' OR owner_kind = 'worker_upload') AND owner_id = ?1",
            )?
            .execute([rid])?;
            tx.prepare_cached("DELETE FROM incidents WHERE active_run_id = ?1")?
                .execute([rid])?;
            tx.prepare_cached("UPDATE schedule_firings SET run_id = NULL WHERE run_id = ?1")?
                .execute([rid])?;
            deleted.push(run_id.clone());
        }
        let public_pos = if let Some((at_ms, kind, mut payload)) = event_meta {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("deleted_runs".to_string(), serde_json::json!(deleted));
            }
            crate::server_state::mirror_decision_id_field(&mut payload);
            let payload_json = serde_json::to_string(&payload)?;
            let primary_run = deleted.first().cloned().unwrap_or_else(RunId::example);
            Some(crate::server_state::append_public_event_in_tx(
                &tx,
                at_ms,
                kind,
                primary_run.as_str(),
                &payload_json,
            )?)
        } else {
            None
        };
        let counts = count_live_and_waiting_on_conn(&tx)?;
        tx.commit()?;
        self.run_counts.store(counts.0, counts.1);
        Ok((deleted, public_pos))
    }

    /// Upserts one indexed document row into `knowledge_index`.
    pub fn upsert_knowledge_doc(
        &self,
        canonical_source_key: &str,
        commit_sha: &str,
        doc_path: &str,
        source_precedence: u16,
        content: &str,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "INSERT OR REPLACE INTO knowledge_index
             (canonical_source_key, commit_sha, doc_path, source_precedence, content)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?
        .execute(params![
            canonical_source_key,
            commit_sha,
            doc_path,
            i64::from(source_precedence),
            content,
        ])?;
        Ok(())
    }

    /// Flushes and truncates the SQLite write-ahead log so shutdown leaves a clean database file.
    pub fn checkpoint_wal(&self) -> Result<(), StoreError> {
        let _reader_guard = self
            .read_conn
            .as_ref()
            .map(|rc| {
                rc.lock().map_err(|_| {
                    StoreError::Sqlite(rusqlite::Error::InvalidParameterName(
                        "sqlite reader connection lock poisoned".to_string(),
                    ))
                })
            })
            .transpose()?;
        let conn = self.lock()?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }

    /// Returns the highest persisted SQLite `rowid` in `events` (`0` when empty),
    /// used on startup to seed monotonic identifier counters strictly above prior runs.
    pub fn max_event_rowid(&self) -> Result<u64, StoreError> {
        let conn = self.lock()?;
        let row: i64 = conn
            .prepare_cached("SELECT COALESCE(MAX(rowid), 0) FROM events")?
            .query_row([], |r| r.get(0))?;
        Ok(u64::try_from(row).unwrap_or(0))
    }

    /// Returns the latest recorded sequence number for `run` in O(1) directly
    /// from the authoritative `events` table without deserializing event payloads.
    pub fn last_seq_for_run(&self, run: &RunId) -> Result<Option<Seq>, StoreError> {
        let conn = self.lock()?;
        let row: Option<i64> = conn
            .prepare_cached("SELECT MAX(seq) FROM events WHERE run_id = ?1")?
            .query_row([run.as_str()], |r| r.get(0))?;
        match row {
            Some(seq_i) if seq_i > 0 => Ok(Some(Seq::new(u64::try_from(seq_i).unwrap_or(1))?)),
            _ => Ok(None),
        }
    }

    /// Returns all leased worktree paths recorded for `run` from newest to oldest without
    /// deserializing unrelated events or probing the host filesystem under the SQLite lock.
    pub fn leased_trees_for_run(&self, run: &RunId) -> Result<Vec<String>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT body_json FROM events
             WHERE run_id = ?1 AND kind = 'tree_leased'
             ORDER BY seq DESC",
        )?;
        let rows = stmt.query_map([run.as_str()], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let body = deserialize_event_body(&row?)?;
            if let EventBody::TreeLeased { tree, .. } = body {
                out.push(tree);
            }
        }
        Ok(out)
    }

    /// Returns the latest bound or rebound branch name recorded for `run` without
    /// deserializing unrelated events.
    pub fn latest_branch_for_run(&self, run: &RunId) -> Result<Option<String>, StoreError> {
        let conn = self.lock()?;
        let row: Option<String> = conn
            .prepare_cached(
                "SELECT body_json FROM events
                 WHERE run_id = ?1 AND kind IN ('branch_bound', 'branch_rebound')
                 ORDER BY seq DESC LIMIT 1",
            )?
            .query_row([run.as_str()], |r| r.get(0))
            .optional()?;
        let Some(body_json) = row else {
            return Ok(None);
        };
        let body = deserialize_event_body(&body_json)?;
        Ok(match body {
            EventBody::BranchRebound { new_branch, .. } => Some(new_branch),
            EventBody::BranchBound { branch_name, .. } => Some(branch_name),
            _ => None,
        })
    }

    /// Commits a batch of pre-serialized ingestion items inside one immediate SQLite
    /// transaction, using per-item savepoints for fault isolation while preserving exact
    /// serializable deduplication order across items in the same batch.
    pub fn ingest_incident_and_create_run_batch(
        &self,
        items: Vec<PreparedIngestItem>,
    ) -> Result<Vec<IngestItemOutcome>, StoreError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.lock()?;
        let mut tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut outcomes = Vec::with_capacity(items.len());
        for item in items {
            let sp = tx.savepoint()?;
            match apply_prepared_ingest_in_tx(&sp, item) {
                Ok(pair) => {
                    sp.commit()?;
                    outcomes.push(Ok(pair));
                }
                Err(err) => {
                    sp.finish()?;
                    outcomes.push(Err(err));
                }
            }
        }
        let counts = count_live_and_waiting_on_conn(&tx)?;
        tx.commit()?;
        self.run_counts.store(counts.0, counts.1);
        Ok(outcomes)
    }

    /// Appends one or more consecutive events for an existing run inside a single immediate
    /// transaction, assigning gap-free sequence numbers atomically. Returns `Ok(Some(Vec::new()))`
    /// when `items` is empty, and `Ok(None)` when `run` does not exist yet.
    pub fn append_next_batch(
        &self,
        run: &RunId,
        at: Timestamp,
        items: Vec<(Actor, EventBody)>,
    ) -> Result<Option<Vec<Event>>, StoreError> {
        self.append_batch_internal(run, None, at, items, None, None, None)
    }

    /// Atomically verifies that `run`'s latest sequence equals `expected_last_seq` and
    /// appends `items` inside the same immediate transaction. Returns `StoreError::SequenceMismatch`
    /// if any concurrent event landed since `expected_last_seq`.
    pub fn append_checked_batch(
        &self,
        run: &RunId,
        expected_last_seq: u64,
        at: Timestamp,
        items: Vec<(Actor, EventBody)>,
    ) -> Result<Option<Vec<Event>>, StoreError> {
        self.append_batch_internal(run, Some(expected_last_seq), at, items, None, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn append_batch_internal(
        &self,
        run: &RunId,
        expected_last_seq: Option<u64>,
        at: Timestamp,
        items: Vec<(Actor, EventBody)>,
        enqueue_worker: Option<crate::traits::WorkerQueueRow>,
        parallel_runs: Option<u32>,
        delivery_key: Option<String>,
    ) -> Result<Option<Vec<Event>>, StoreError> {
        if items.is_empty() && delivery_key.is_none() {
            return Ok(Some(Vec::new()));
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        use_delivery_in(&tx, delivery_key.as_deref(), at)?;
        let existing: Option<(String, i64, bool)> = tx
            .prepare_cached("SELECT status, last_seq, holds_place FROM runs WHERE run_id = ?1")?
            .query_row([run.as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?;
        let (status_s, last_seq_i, held_a_place) = match existing {
            Some(existing) => existing,
            None if parallel_runs.is_some() && expected_last_seq == Some(0) => {
                (String::new(), 0, false)
            }
            None => return Ok(None),
        };
        if status_s == "finished" || status_s == "closed" {
            return Err(StoreError::RunFinalized { run: run.clone() });
        }
        let current_last_seq = u64::try_from(last_seq_i).unwrap_or(0);
        if let Some(expected_seq) = expected_last_seq {
            if current_last_seq != expected_seq {
                return Err(StoreError::SequenceMismatch {
                    run: run.clone(),
                    expected: current_last_seq.saturating_add(1),
                    got: expected_seq.saturating_add(1),
                });
            }
        }
        let mut next_seq = current_last_seq.saturating_add(1);
        let mut finalized = false;
        let mut appended = Vec::with_capacity(items.len());
        for (actor, body) in items {
            if finalized {
                return Err(StoreError::RunFinalized { run: run.clone() });
            }
            if matches!(body, EventBody::RunFinished { .. } | EventBody::RunClosed) {
                finalized = true;
            }
            let ev = Event {
                run: run.clone(),
                seq: Seq::new(next_seq)?,
                at,
                actor,
                body,
            };
            append_event_unchecked_in_tx(&tx, &ev)?;
            appended.push(ev);
            next_seq = next_seq.saturating_add(1);
        }
        if let Some(limit) = parallel_runs {
            check_its_place(&tx, run, held_a_place, limit)?;
        }
        if let Some(ref wq_row) = enqueue_worker {
            let active_lease: Option<i64> = tx
                .prepare_cached("SELECT 1 FROM worker_leases WHERE run_id = ?1 AND active = 1")?
                .query_row([wq_row.run_id.as_str()], |r| r.get(0))
                .optional()?;
            if active_lease.is_none() {
                let prio_s = serde_json::to_string(&wq_row.priority)?;
                tx.prepare_cached(
                    "INSERT INTO worker_queue
                     (run_id, project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                      source_bundle_digest, base_sha, work_spec_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(run_id) DO UPDATE SET
                       project_id = excluded.project_id,
                       pool = excluded.pool,
                       priority = excluded.priority,
                       enqueued_at_ms = excluded.enqueued_at_ms,
                       is_merge_repair = excluded.is_merge_repair,
                       source_bundle_digest = excluded.source_bundle_digest,
                       base_sha = excluded.base_sha,
                       work_spec_json = excluded.work_spec_json",
                )?
                .execute(params![
                    wq_row.run_id.as_str(),
                    wq_row.project_id.as_str(),
                    wq_row.pool.as_str(),
                    prio_s,
                    wq_row.enqueued_at_ms,
                    i64::from(wq_row.is_merge_repair),
                    wq_row.source_bundle_digest.as_ref().map(Digest::as_str),
                    wq_row.base_sha.as_deref(),
                    wq_row.work_spec_json.as_deref(),
                ])?;
            }
        }
        let status_changed = appended.iter().any(|ev| moves_a_run(&ev.body));
        let counts = if status_changed {
            Some(count_live_and_waiting_on_conn(&tx)?)
        } else {
            None
        };
        tx.commit()?;
        if let Some((running, waiting)) = counts {
            self.run_counts.store(running, waiting);
        }
        Ok(Some(appended))
    }

    /// Atomically verifies the active worker lease `(run, worker_id, expected_epoch)`
    /// inside an immediate write transaction and appends `bodies`.
    ///
    /// Returns `Ok(None)` when the lease is missing, inactive, owned by another
    /// worker, or superseded by a newer epoch.
    pub fn append_fenced_worker_events(
        &self,
        run: &RunId,
        worker_id: &str,
        expected_epoch: u64,
        actor: &Actor,
        at: Timestamp,
        bodies: &[EventBody],
    ) -> Result<Option<Vec<Event>>, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let lease_valid: bool = tx
            .prepare_cached(
                "SELECT 1 FROM worker_leases
                 WHERE run_id = ?1 AND worker_id = ?2 AND lease_epoch = ?3 AND active = 1",
            )?
            .query_row(
                params![
                    run.as_str(),
                    worker_id,
                    i64::try_from(expected_epoch).unwrap_or(i64::MAX)
                ],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !lease_valid {
            return Ok(None);
        }
        let existing: Option<(String, i64)> = tx
            .prepare_cached("SELECT status, last_seq FROM runs WHERE run_id = ?1")?
            .query_row([run.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((status_s, last_seq_i)) = existing else {
            return Ok(None);
        };
        if status_s == "stopped" {
            return Ok(None);
        }
        if status_s == "finished" || status_s == "closed" {
            return Err(StoreError::RunFinalized { run: run.clone() });
        }
        if bodies.is_empty() {
            tx.commit()?;
            return Ok(Some(Vec::new()));
        }
        let needs_validation = bodies.iter().any(|b| {
            matches!(
                b,
                EventBody::WorkerRetryConsumed { .. }
                    | EventBody::TurnStarted { .. }
                    | EventBody::TurnFinished { .. }
            )
        });
        if needs_validation {
            if !read_status(&status_s).is_live() {
                return Err(StoreError::RetryAuthorizationConsumed(format!(
                    "cannot consume worker retry authorization for `{status_s}` run `{run}`"
                )));
            }
            let mut existing_events = {
                let mut stmt = tx.prepare_cached(
                    "SELECT seq, at_ms, actor_json, body_json
                     FROM events WHERE run_id = ?1 ORDER BY seq ASC",
                )?;
                let rows = stmt.query_map([run.as_str()], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?;
                let mut out = Vec::new();
                for row in rows {
                    let (seq_i, at_ms, actor_json, body_json) = row?;
                    out.push(Event {
                        run: run.clone(),
                        seq: Seq::new(u64::try_from(seq_i).unwrap_or(1))?,
                        at: Timestamp::from_millis(at_ms),
                        actor: serde_json::from_str(&actor_json)?,
                        body: deserialize_event_body(&body_json)?,
                    });
                }
                out
            };
            let mut sim_seq = u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1);
            for body in bodies {
                crate::traits::check_worker_usage(&existing_events, body)?;
                if let EventBody::WorkerRetryConsumed {
                    worker_id: ev_wid,
                    lease_epoch: ev_ep,
                    decision,
                    checkpoint_digest,
                } = body
                {
                    if ev_wid.as_str() != worker_id || ev_ep.0 != expected_epoch {
                        return Err(StoreError::RetryAuthorizationConsumed(format!(
                            "retry consumption worker/epoch mismatch for run `{run}`"
                        )));
                    }
                    yunta_domain::cluster::validate_worker_retry_consumption(
                        &existing_events,
                        expected_epoch,
                        decision,
                        checkpoint_digest.as_ref(),
                    )
                    .map_err(StoreError::RetryAuthorizationConsumed)?;
                }
                existing_events.push(Event {
                    run: run.clone(),
                    seq: Seq::new(sim_seq)?,
                    at,
                    actor: actor.clone(),
                    body: body.clone(),
                });
                sim_seq = sim_seq.saturating_add(1);
            }
        }
        let mut next_seq = u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1);
        let mut finalized = false;
        let mut appended = Vec::with_capacity(bodies.len());
        for body in bodies {
            if finalized {
                return Err(StoreError::RunFinalized { run: run.clone() });
            }
            if matches!(body, EventBody::RunFinished { .. } | EventBody::RunClosed) {
                finalized = true;
            }
            let ev = Event {
                run: run.clone(),
                seq: Seq::new(next_seq)?,
                at,
                actor: actor.clone(),
                body: body.clone(),
            };
            append_event_unchecked_in_tx(&tx, &ev)?;
            appended.push(ev);
            next_seq = next_seq.saturating_add(1);
        }
        let status_changed = appended.iter().any(|ev| moves_a_run(&ev.body));
        let counts = if status_changed {
            Some(count_live_and_waiting_on_conn(&tx)?)
        } else {
            None
        };
        tx.commit()?;
        if let Some((running, waiting)) = counts {
            self.run_counts.store(running, waiting);
        }
        Ok(Some(appended))
    }

    /// See [`ControlStore::link_account`](crate::backend::ControlStore::link_account). The update that
    /// changes nothing is what makes the statement answer with a row that was there.
    pub fn link_account(&self, link: &AccountLink) -> Result<String, StoreError> {
        let conn = self.lock()?;
        let subject = conn
            .prepare_cached(
                "INSERT INTO identity_mappings (provider, external_account_id, oidc_subject)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT (provider, external_account_id)
                 DO UPDATE SET provider = excluded.provider
                 RETURNING oidc_subject",
            )?
            .query_row(
                params![link.bridge.as_str(), link.account, link.subject],
                |r| r.get(0),
            )?;
        Ok(subject)
    }

    pub fn unlink_account(&self, bridge: &BridgeName, account: &str) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let gone = conn
            .prepare_cached(
                "DELETE FROM identity_mappings WHERE provider = ?1 AND external_account_id = ?2",
            )?
            .execute(params![bridge.as_str(), account])?;
        Ok(gone > 0)
    }

    pub fn unlink_accounts_of(&self, bridge: &BridgeName) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let gone = conn
            .prepare_cached("DELETE FROM identity_mappings WHERE provider = ?1")?
            .execute([bridge.as_str()])?;
        Ok(gone > 0)
    }

    pub fn account_links(
        &self,
        bridge: Option<&BridgeName>,
        subject: Option<&str>,
    ) -> Result<Vec<AccountLink>, StoreError> {
        let conn = self.lock()?;
        let mut statement = conn.prepare_cached(
            "SELECT provider, external_account_id, oidc_subject FROM identity_mappings
             WHERE (?1 IS NULL OR provider = ?1) AND (?2 IS NULL OR oidc_subject = ?2)
             ORDER BY provider, external_account_id",
        )?;
        let rows = statement.query_map(params![bridge.map(BridgeName::as_str), subject], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        let rows: Vec<_> = rows.collect::<Result<_, _>>()?;
        Ok(rows.into_iter().filter_map(account_link).collect())
    }

    pub fn linked_subject(
        &self,
        bridge: &BridgeName,
        account: &str,
    ) -> Result<Option<String>, StoreError> {
        let conn = self.lock()?;
        let row = conn
            .prepare_cached(
                "SELECT oidc_subject FROM identity_mappings
                 WHERE provider = ?1 AND external_account_id = ?2",
            )?
            .query_row(params![bridge.as_str(), account], |r| r.get(0))
            .optional()?;
        Ok(row)
    }

    pub fn delivery_used(&self, key: &str) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let found: Option<i64> = conn
            .prepare_cached("SELECT 1 FROM delegated_approvals WHERE webhook_event_id = ?1")?
            .query_row(params![key], |r| r.get(0))
            .optional()?;
        Ok(found.is_some())
    }

    pub fn use_delivery(&self, key: &str, at_ms: i64) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let changed = conn
            .prepare_cached(
                "INSERT OR IGNORE INTO delegated_approvals (webhook_event_id, at_ms)
                 VALUES (?1, ?2)",
            )?
            .execute(params![key, at_ms])?;
        Ok(changed > 0)
    }

    /// Reads the current persisted adoption level (`0` by default) for `(project_id, pack_ref)`.
    pub fn get_adoption_level(&self, project_id: &str, pack_ref: &str) -> Result<u8, StoreError> {
        let conn = self.lock()?;
        let val: Option<i64> = conn
            .prepare_cached(
                "SELECT level FROM adoption_state WHERE project_id = ?1 AND pack_ref = ?2",
            )?
            .query_row(params![project_id, pack_ref], |r| r.get(0))
            .optional()?;
        Ok(val.and_then(|v| u8::try_from(v).ok()).unwrap_or(0))
    }

    /// Persists a new adoption level in `adoption_state` and appends a row to `adoption_events`.
    pub fn set_adoption_level(
        &self,
        project_id: &str,
        pack_ref: &str,
        level: u8,
        at_ms: i64,
    ) -> Result<(), StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.prepare_cached(
            "INSERT OR REPLACE INTO adoption_state (project_id, pack_ref, level)
             VALUES (?1, ?2, ?3)",
        )?
        .execute(params![project_id, pack_ref, i64::from(level)])?;
        tx.prepare_cached(
            "INSERT INTO adoption_events (project_id, pack_ref, at_ms, level)
             VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute(params![project_id, pack_ref, at_ms, i64::from(level)])?;
        tx.commit()?;
        Ok(())
    }

    /// Appends a learning signal into `learning_events`, returning its monotonic `signal_seq`.
    pub fn record_learning_signal(
        &self,
        signal: &yunta_domain::learning::LearningSignal,
    ) -> Result<u64, StoreError> {
        let conn = self.lock()?;
        let kind = serde_json::to_string(&signal.kind)?
            .trim_matches('"')
            .to_string();
        let body_json = serde_json::to_string(signal)?;
        conn.prepare_cached(
            "INSERT INTO learning_events (at_ms, kind, body_json) VALUES (?1, ?2, ?3)",
        )?
        .execute(params![signal.at_ms, kind, body_json])?;
        let seq = conn.last_insert_rowid();
        Ok(u64::try_from(seq).unwrap_or(1))
    }

    /// Lists persisted learning signals after `since_seq` ordered by `signal_seq ASC`,
    /// optionally filtering by `project_id` in SQL BEFORE `LIMIT` so busy tenants cannot starve others.
    pub fn list_learning_signals_for_project(
        &self,
        project_id: Option<&str>,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<yunta_domain::learning::LearningSignal>, StoreError> {
        let conn = self.lock()?;
        let since_i = i64::try_from(since_seq).unwrap_or(i64::MAX);
        let limit_i = i64::try_from(limit).unwrap_or(200);
        let mut out = Vec::new();
        if let Some(proj) = project_id {
            let mut stmt = conn.prepare_cached(
                "SELECT signal_seq, body_json FROM learning_events
                 WHERE signal_seq > ?1
                   AND json_extract(body_json, '$.project_id') = ?2
                 ORDER BY signal_seq ASC LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![since_i, proj, limit_i], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (seq_i, raw) = row?;
                match serde_json::from_str::<yunta_domain::learning::LearningSignal>(&raw) {
                    Ok(mut sig) => {
                        sig.signal_seq = u64::try_from(seq_i).unwrap_or(0);
                        out.push(sig);
                    }
                    Err(err) => {
                        tracing::warn!(
                            signal_seq = seq_i,
                            error = %err,
                            "skipping unreadable learning_events row"
                        );
                    }
                }
            }
        } else {
            let mut stmt = conn.prepare_cached(
                "SELECT signal_seq, body_json FROM learning_events
                 WHERE signal_seq > ?1 ORDER BY signal_seq ASC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![since_i, limit_i], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (seq_i, raw) = row?;
                match serde_json::from_str::<yunta_domain::learning::LearningSignal>(&raw) {
                    Ok(mut sig) => {
                        sig.signal_seq = u64::try_from(seq_i).unwrap_or(0);
                        out.push(sig);
                    }
                    Err(err) => {
                        tracing::warn!(
                            signal_seq = seq_i,
                            error = %err,
                            "skipping unreadable learning_events row"
                        );
                    }
                }
            }
        }
        Ok(out)
    }

    /// Lists persisted learning signals after `since_seq` ordered by `signal_seq ASC`.
    pub fn list_learning_signals(
        &self,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<yunta_domain::learning::LearningSignal>, StoreError> {
        self.list_learning_signals_for_project(None, since_seq, limit)
    }

    /// Deletes all `learning_events` rows referencing `run_id`, matching untyped JSON so
    /// evolved or unknown signal payloads never retain PII.
    pub fn purge_learning_by_run(&self, run_id: &str) -> Result<usize, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let to_delete: Vec<i64> = {
            let mut stmt =
                tx.prepare_cached("SELECT signal_seq, body_json FROM learning_events")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            let mut ids = Vec::new();
            for row in rows {
                let (seq, raw) = row?;
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if val.get("run_id").and_then(serde_json::Value::as_str) == Some(run_id) {
                        ids.push(seq);
                    }
                }
            }
            ids
        };
        for seq in &to_delete {
            tx.execute("DELETE FROM learning_events WHERE signal_seq = ?1", [seq])?;
        }
        tx.commit()?;
        Ok(to_delete.len())
    }

    /// Deletes all `learning_events` rows attributed to `actor_id`, matching untyped JSON so
    /// evolved or unknown signal payloads never retain PII.
    pub fn purge_learning_by_actor(&self, actor_id: &str) -> Result<usize, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let to_delete: Vec<i64> = {
            let mut stmt =
                tx.prepare_cached("SELECT signal_seq, body_json FROM learning_events")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            let mut ids = Vec::new();
            for row in rows {
                let (seq, raw) = row?;
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if val.get("actor_id").and_then(serde_json::Value::as_str) == Some(actor_id) {
                        ids.push(seq);
                    }
                }
            }
            ids
        };
        for seq in &to_delete {
            tx.execute("DELETE FROM learning_events WHERE signal_seq = ?1", [seq])?;
        }
        tx.commit()?;
        Ok(to_delete.len())
    }

    /// Prunes `learning_events` rows older than `cutoff_ms` per organization retention policy.
    pub fn prune_learning_before(&self, cutoff_ms: i64) -> Result<usize, StoreError> {
        let conn = self.lock()?;
        let deleted = conn
            .prepare_cached("DELETE FROM learning_events WHERE at_ms < ?1")?
            .execute([cutoff_ms])?;
        Ok(deleted)
    }

    /// Prunes `flaky_tests` observations older than `cutoff_ms` per organization metrics retention policy.
    pub fn prune_metrics_before(&self, cutoff_ms: i64) -> Result<usize, StoreError> {
        let conn = self.lock()?;
        let deleted = conn
            .prepare_cached("DELETE FROM flaky_tests WHERE last_seen_ms < ?1")?
            .execute([cutoff_ms])?;
        Ok(deleted)
    }

    /// Persists or updates one [`yunta_domain::learning::LearningProposal`] in `learning_proposals`.
    pub fn upsert_learning_proposal(
        &self,
        proposal: &yunta_domain::learning::LearningProposal,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        let status = serde_json::to_string(&proposal.status)?
            .trim_matches('"')
            .to_string();
        let body_json = serde_json::to_string(proposal)?;
        conn.prepare_cached(
            "INSERT OR REPLACE INTO learning_proposals (proposal_id, status, cooldown_until_ms, body_json)
             VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute(params![
            proposal.proposal_id,
            status,
            proposal.cooldown_until_ms,
            body_json,
        ])?;
        Ok(())
    }

    /// Lists all persisted learning proposals ordered by `proposal_id ASC`.
    pub fn list_learning_proposals(
        &self,
    ) -> Result<Vec<yunta_domain::learning::LearningProposal>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare_cached("SELECT body_json FROM learning_proposals ORDER BY proposal_id ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let raw = row?;
            match serde_json::from_str::<yunta_domain::learning::LearningProposal>(&raw) {
                Ok(proposal) => out.push(proposal),
                Err(err) => {
                    tracing::warn!(error = %err, "skipping unreadable learning_proposals row");
                }
            }
        }
        Ok(out)
    }

    /// Records or updates one flaky test observation in `flaky_tests` using a 7-day rolling
    /// window and the shared quarantine rule (`failures >= 3` and `rate >= 5%`).
    pub fn upsert_flaky_test(
        &self,
        project_id: &str,
        test_id: &str,
        last_seen_ms: i64,
        quarantined: bool,
    ) -> Result<(), StoreError> {
        /// Rolling 7-day window in milliseconds for flaky test failure-rate calculation.
        const FLAKY_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1_000;

        let conn = self.lock()?;
        let existing: Option<(i64, i64, i64, i64)> = conn
            .prepare_cached(
                "SELECT failures, total_runs, window_started_ms, quarantined
                 FROM flaky_tests WHERE project_id = ?1 AND test_id = ?2",
            )?
            .query_row(params![project_id, test_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;

        let (failures, total_runs, window_started_ms, prev_q) = match existing {
            Some((prev_f, prev_t, prev_win, prev_q))
                if prev_win > 0 && last_seen_ms.saturating_sub(prev_win) <= FLAKY_WINDOW_MS =>
            {
                (
                    prev_f.saturating_add(1),
                    prev_t.saturating_add(1),
                    prev_win,
                    prev_q != 0,
                )
            }
            _ => (1, 1, last_seen_ms, false),
        };

        // Include recent project finished runs in the rolling window so failure rate reflects real volume.
        let window_runs: i64 = conn
            .prepare_cached(
                "SELECT COUNT(*) FROM runs WHERE project_id = ?1 AND updated_at_ms >= ?2",
            )?
            .query_row(params![project_id, window_started_ms], |r| r.get(0))
            .unwrap_or(0);
        let eff_total = total_runs.max(window_runs).max(failures);
        let f_u32 = u32::try_from(failures).unwrap_or(u32::MAX);
        let t_u32 = u32::try_from(eff_total).unwrap_or(u32::MAX);
        let (rule_quarantined, _) = yunta_domain::metrics::qualifies_for_quarantine(f_u32, t_u32);
        let is_quarantined = quarantined || prev_q || rule_quarantined;

        conn.prepare_cached(
            "INSERT INTO flaky_tests (project_id, test_id, last_seen_ms, quarantined, failures, total_runs, window_started_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(project_id, test_id) DO UPDATE SET
               last_seen_ms = excluded.last_seen_ms,
               quarantined = excluded.quarantined,
               failures = excluded.failures,
               total_runs = excluded.total_runs,
               window_started_ms = excluded.window_started_ms",
        )?
        .execute(params![
            project_id,
            test_id,
            last_seen_ms,
            i64::from(u8::from(is_quarantined)),
            failures,
            eff_total,
            window_started_ms,
        ])?;
        Ok(())
    }

    /// Lists flaky test rows from `flaky_tests` with real persisted failure counts and rates.
    pub fn list_flaky_tests(
        &self,
    ) -> Result<Vec<yunta_domain::metrics::FlakyTestRecord>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT project_id, test_id, last_seen_ms, quarantined, failures, total_runs
             FROM flaky_tests ORDER BY project_id ASC, test_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (project_id, test_id, last_seen_ms, q, failures_i, total_i) = row?;
            let failures = u32::try_from(failures_i.max(0)).unwrap_or(u32::MAX);
            let total_runs = u32::try_from(total_i.max(failures_i).max(1)).unwrap_or(u32::MAX);
            let (rule_q, failure_rate_bps) =
                yunta_domain::metrics::qualifies_for_quarantine(failures, total_runs);
            let quarantined = q != 0 || rule_q;
            out.push(yunta_domain::metrics::FlakyTestRecord {
                project_id,
                test_id,
                failures,
                total_runs,
                failure_rate_bps,
                quarantined,
                last_seen_ms,
            });
        }
        Ok(out)
    }

    /// Summarizes projected runs, flaky tests and audit decisions across projects.
    /// SQLite counts matching rows. Rust selects the median duration of finished runs.
    pub fn compute_metrics_summary(
        &self,
    ) -> Result<yunta_domain::metrics::MetricsSummaryView, StoreError> {
        self.compute_metrics_summary_for_project(None)
    }

    /// Computes a fast SQL-backed four-quadrant [`yunta_domain::metrics::MetricsSummaryView`]
    /// optionally filtered to a single tenant `project_id`.
    pub fn compute_metrics_summary_for_project(
        &self,
        project_id: Option<&str>,
    ) -> Result<yunta_domain::metrics::MetricsSummaryView, StoreError> {
        self.compute_metrics_summary_for_project_since(project_id, None)
    }

    /// Computes a fast SQL-backed four-quadrant [`yunta_domain::metrics::MetricsSummaryView`]
    /// optionally filtered to `project_id` and inclusive `since_ms`.
    pub fn compute_metrics_summary_for_project_since(
        &self,
        project_id: Option<&str>,
        since_ms: Option<i64>,
    ) -> Result<yunta_domain::metrics::MetricsSummaryView, StoreError> {
        self.compute_metrics_summary_for_project_window(project_id, since_ms, None)
    }

    /// Includes the start of the period and excludes its end.
    pub fn compute_metrics_summary_for_project_window(
        &self,
        project_id: Option<&str>,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
    ) -> Result<yunta_domain::metrics::MetricsSummaryView, StoreError> {
        struct RunMetricsAgg {
            total_runs: i64,
            running_runs: i64,
            waiting_runs: i64,
            finished_runs: i64,
            delivered_runs: i64,
            repeat_visits: RepeatVisits,
            open_findings: i64,
            confined_runs: i64,
            untrusted_gated_runs: i64,
            engine_faults: i64,
            spent: [i64; 5],
            priced_runs: i64,
        }

        let conn = self.lock_reader()?;
        let since_floor = since_ms.unwrap_or(i64::MIN);
        let end = until_ms.unwrap_or(i64::MAX);
        let map_agg = |r: &rusqlite::Row<'_>| -> rusqlite::Result<RunMetricsAgg> {
            Ok(RunMetricsAgg {
                total_runs: r.get(0)?,
                running_runs: r.get(1)?,
                waiting_runs: r.get(2)?,
                finished_runs: r.get(3)?,
                delivered_runs: r.get(4)?,
                repeat_visits: RepeatVisits {
                    after_failure: r.get(5)?,
                    sent_back: r.get(6)?,
                },
                open_findings: r.get(7)?,
                confined_runs: r.get(8)?,
                untrusted_gated_runs: r.get(9)?,
                engine_faults: r.get(10)?,
                spent: [r.get(11)?, r.get(12)?, r.get(13)?, r.get(14)?, r.get(15)?],
                priced_runs: r.get(16)?,
            })
        };
        let RunMetricsAgg {
            total_runs,
            running_runs,
            waiting_runs,
            finished_runs,
            delivered_runs,
            repeat_visits,
            open_findings,
            confined_runs,
            untrusted_gated_runs,
            engine_faults,
            spent,
            priced_runs,
        } = if let Some(proj) = project_id {
            conn.prepare_cached(
                "SELECT
                COUNT(*),
                COUNT(*) FILTER (WHERE r.status IN ('running', 'held')),
                COUNT(*) FILTER (WHERE r.status = 'waiting'),
                COUNT(*) FILTER (WHERE r.status = 'finished'),
                COUNT(*) FILTER (WHERE r.outcome = 'delivered'),
                COALESCE(SUM(r.repeat_visits_after_failure), 0),
                COALESCE(SUM(r.repeat_visits_sent_back), 0),
                COALESCE(SUM(r.open_findings), 0),
                COUNT(*) FILTER (WHERE r.confined != 0),
                COUNT(*) FILTER (WHERE r.untrusted_gated != 0),
                COALESCE(SUM(r.engine_faults), 0),
                COALESCE(SUM(r.cost_micros), 0),
                COALESCE(SUM(r.tokens), 0),
                COALESCE(SUM(r.unpriced_tokens), 0),
                COALESCE(SUM(r.input_tokens), 0),
                COALESCE(SUM(r.cache_read_tokens), 0),
                COUNT(*) FILTER (WHERE r.cost_micros > 0 OR r.tokens > r.unpriced_tokens)
             FROM runs r
             LEFT JOIN run_starters rs ON rs.run_id = r.run_id
             WHERE COALESCE(NULLIF(rs.project_id, ''), NULLIF(NULLIF(r.project_id, ''), '01J00000000000000000000000'), 'default') = ?1
               AND r.created_at_ms >= ?2 AND r.created_at_ms < ?3",
            )?
            .query_row(params![proj, since_floor, end], map_agg)?
        } else {
            conn.prepare_cached(
                "SELECT
                COUNT(*),
                COUNT(*) FILTER (WHERE status IN ('running', 'held')),
                COUNT(*) FILTER (WHERE status = 'waiting'),
                COUNT(*) FILTER (WHERE status = 'finished'),
                COUNT(*) FILTER (WHERE outcome = 'delivered'),
                COALESCE(SUM(repeat_visits_after_failure), 0),
                COALESCE(SUM(repeat_visits_sent_back), 0),
                COALESCE(SUM(open_findings), 0),
                COUNT(*) FILTER (WHERE confined != 0),
                COUNT(*) FILTER (WHERE untrusted_gated != 0),
                COALESCE(SUM(engine_faults), 0),
                COALESCE(SUM(cost_micros), 0),
                COALESCE(SUM(tokens), 0),
                COALESCE(SUM(unpriced_tokens), 0),
                COALESCE(SUM(input_tokens), 0),
                COALESCE(SUM(cache_read_tokens), 0),
                COUNT(*) FILTER (WHERE cost_micros > 0 OR tokens > unpriced_tokens)
             FROM runs
             WHERE created_at_ms >= ?1 AND created_at_ms < ?2",
            )?
            .query_row([since_floor, end], map_agg)?
        };

        // True statistical median duration over finished runs using linear-time O(N) selection
        // instead of an unindexed SQLite temp B-tree `ORDER BY` sort.
        let median_dur_ms: u64 = if finished_runs <= 0 {
            0
        } else {
            let cap = usize::try_from(finished_runs).unwrap_or(0);
            let mut durs = Vec::with_capacity(cap);
            if let Some(proj) = project_id {
                let mut stmt = conn.prepare_cached(
                    "SELECT CASE WHEN r.updated_at_ms >= r.created_at_ms THEN r.updated_at_ms - r.created_at_ms ELSE 0 END
                     FROM runs r
                     LEFT JOIN run_starters rs ON rs.run_id = r.run_id
                     WHERE r.status = 'finished'
                       AND COALESCE(NULLIF(rs.project_id, ''), NULLIF(NULLIF(r.project_id, ''), '01J00000000000000000000000'), 'default') = ?1
                       AND r.created_at_ms >= ?2 AND r.created_at_ms < ?3",
                )?;
                let mut rows = stmt.query(params![proj, since_floor, end])?;
                while let Some(row) = rows.next()? {
                    durs.push(row.get::<_, i64>(0)?);
                }
            } else {
                let mut stmt = conn.prepare_cached(
                    "SELECT CASE WHEN updated_at_ms >= created_at_ms THEN updated_at_ms - created_at_ms ELSE 0 END
                     FROM runs WHERE status = 'finished' AND created_at_ms >= ?1 AND created_at_ms < ?2",
                )?;
                let mut rows = stmt.query([since_floor, end])?;
                while let Some(row) = rows.next()? {
                    durs.push(row.get::<_, i64>(0)?);
                }
            }
            let n = durs.len();
            if n == 0 {
                0
            } else if n % 2 == 1 {
                let (_, med, _) = durs.select_nth_unstable(n / 2);
                u64::try_from(*med).unwrap_or(0)
            } else {
                let hi_idx = n / 2;
                let (lo_slice, hi_val, _) = durs.select_nth_unstable(hi_idx);
                let hi = *hi_val;
                let lo = lo_slice.iter().copied().max().unwrap_or(hi);
                u64::try_from(lo.saturating_add(hi) / 2).unwrap_or(0)
            }
        };

        let quarantined_flaky: i64 = if let Some(proj) = project_id {
            conn.prepare_cached(
                "SELECT COUNT(*) FILTER (WHERE quarantined != 0)
                 FROM flaky_tests WHERE project_id = ?1 AND last_seen_ms >= ?2 AND last_seen_ms < ?3",
            )?
            .query_row(params![proj, since_floor, end], |r| r.get(0))?
        } else {
            conn.prepare_cached(
                "SELECT COUNT(*) FILTER (WHERE quarantined != 0)
                 FROM flaky_tests WHERE last_seen_ms >= ?1 AND last_seen_ms < ?2",
            )?
            .query_row([since_floor, end], |r| r.get(0))?
        };

        // Audit rows are organization-wide; omit cross-tenant totals when filtered to one project.
        let policy_refusals: i64 = if project_id.is_some() {
            0
        } else {
            conn.prepare_cached(
                "SELECT COUNT(*) FROM audit WHERE allowed = 0 AND at_ms >= ?1 AND at_ms < ?2",
            )?
            .query_row([since_floor, end], |r| r.get(0))?
        };

        let total_u = u64::try_from(total_runs).unwrap_or(0);
        let finished_u = u64::try_from(finished_runs).unwrap_or(0);
        let delivered_u = u64::try_from(delivered_runs).unwrap_or(0);
        let clean_bps = delivered_u
            .saturating_mul(10_000)
            .checked_div(finished_u)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(10_000);

        Ok(yunta_domain::metrics::MetricsSummaryView {
            window: Some(yunta_domain::metrics::MetricsWindow { since_ms, until_ms }),
            flow: Some(yunta_domain::metrics::FlowMetrics {
                total_runs: total_u,
                running_runs: u64::try_from(running_runs).unwrap_or(0),
                waiting_runs: u64::try_from(waiting_runs).unwrap_or(0),
                finished_runs: finished_u,
                delivered_runs: delivered_u,
                median_duration_ms: median_dur_ms,
            }),
            quality_rework: Some(yunta_domain::metrics::QualityReworkMetrics {
                repeat_visits,
                open_findings: u64::try_from(open_findings).unwrap_or(0),
                quarantined_flaky_tests: u64::try_from(quarantined_flaky).unwrap_or(0),
                clean_delivery_rate_bps: clean_bps,
            }),
            harness_health: Some(yunta_domain::metrics::HarnessHealthMetrics {
                confined_runs: u64::try_from(confined_runs).unwrap_or(0),
                untrusted_gated_runs: u64::try_from(untrusted_gated_runs).unwrap_or(0),
                policy_refusals: u64::try_from(policy_refusals).unwrap_or(0),
                engine_faults: u64::try_from(engine_faults).unwrap_or(0),
            }),
            economics: Some(economics_of_runs(spent, priced_runs)),
        })
    }

    /// Publishes an out-of-band [`yunta_domain::event::PublicEvent`] (such as a merge queue
    /// transition) onto the global `public_events` cursor and atomically enqueues pending
    /// webhook deliveries in `outbox`.
    pub fn publish_public_event(
        &self,
        at_ms: i64,
        run_id: &str,
        event: &yunta_domain::event::PublicEvent,
    ) -> Result<i64, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let body_json = serde_json::to_string(event)?;
        let pos = crate::server_state::append_public_event_in_tx(
            &tx,
            at_ms,
            event.kind_name(),
            run_id,
            &body_json,
        )?;
        tx.commit()?;
        Ok(i64::try_from(pos).unwrap_or(0))
    }

    /// Inserts or updates a merge queue item row in `merge_queue_items`.
    pub fn upsert_merge_queue_item(
        &self,
        item: &yunta_domain::merge_queue::MergeQueueItem,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        let body_json = serde_json::to_string(item)?;
        conn.prepare_cached(
            "INSERT INTO merge_queue_items (item_id, project_id, pr_number, state, updated_at_ms, body_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(item_id) DO UPDATE SET
               state = excluded.state,
               updated_at_ms = excluded.updated_at_ms,
               body_json = excluded.body_json",
        )?
        .execute(params![
            item.item_id,
            item.project_id,
            i64::try_from(item.pr_number).unwrap_or(0),
            item.state.as_str(),
            item.updated_at_ms,
            body_json,
        ])?;
        Ok(())
    }

    /// Inserts a new merge queue item row only if `item.item_id` does not already exist.
    /// Returns `true` when inserted or `false` when another row already owns `item_id`.
    pub fn insert_merge_queue_item_if_absent(
        &self,
        item: &yunta_domain::merge_queue::MergeQueueItem,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let body_json = serde_json::to_string(item)?;
        let affected = conn
            .prepare_cached(
                "INSERT OR IGNORE INTO merge_queue_items
                 (item_id, project_id, pr_number, state, updated_at_ms, body_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                item.item_id,
                item.project_id,
                i64::try_from(item.pr_number).unwrap_or(0),
                item.state.as_str(),
                item.updated_at_ms,
                body_json,
            ])?;
        Ok(affected > 0)
    }

    /// Conditionally updates an existing `merge_queue_items` row only when its persisted
    /// `updated_at_ms` equals `expected_updated_at_ms` (and optional `expected_state` matches).
    pub fn cas_upsert_merge_queue_item(
        &self,
        item: &yunta_domain::merge_queue::MergeQueueItem,
        expected_updated_at_ms: i64,
        expected_state: Option<yunta_domain::merge_queue::MergeQueueItemState>,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let body_json = serde_json::to_string(item)?;
        let expected_state_str = expected_state.map(|s| s.as_str());
        let affected = conn
            .prepare_cached(
                "UPDATE merge_queue_items
                 SET project_id = ?2, pr_number = ?3, state = ?4, updated_at_ms = ?5, body_json = ?6
                 WHERE item_id = ?1 AND updated_at_ms = ?7 AND (?8 IS NULL OR state = ?8)",
            )?
            .execute(params![
                item.item_id,
                item.project_id,
                i64::try_from(item.pr_number).unwrap_or(0),
                item.state.as_str(),
                item.updated_at_ms,
                body_json,
                expected_updated_at_ms,
                expected_state_str,
            ])?;
        Ok(affected > 0)
    }

    /// Atomically verifies exclusive `(project_id, run_id) -> pr_number` parent binding across
    /// `tracked_prs` and `merge_queue_items`, inserts or CAS-updates `merge_queue_items`, and
    /// persists the `tracked_prs` binding inside a single immediate SQLite transaction.
    pub fn enqueue_merge_queue_item_with_parent_binding_atomic(
        &self,
        item: &yunta_domain::merge_queue::MergeQueueItem,
        expected_existing: Option<(i64, yunta_domain::merge_queue::MergeQueueItemState)>,
    ) -> Result<crate::traits::EnqueueMergeQueueOutcome, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pr_i = i64::try_from(item.pr_number).unwrap_or(0);
        let tracked_conflict: Option<i64> = tx
            .prepare_cached(
                "SELECT pr_number FROM tracked_prs
                 WHERE project_id = ?1 AND run_id = ?2 AND pr_number != ?3
                 LIMIT 1",
            )?
            .query_row(params![item.project_id, item.run_id, pr_i], |r| r.get(0))
            .optional()?;
        if let Some(bound_pr) = tracked_conflict {
            return Ok(crate::traits::EnqueueMergeQueueOutcome::ParentPrMismatch(
                u64::try_from(bound_pr).unwrap_or(0),
            ));
        }
        let existing_items: Vec<(i64, String)> = {
            let mut stmt = tx.prepare_cached(
                "SELECT pr_number, body_json FROM merge_queue_items
                 WHERE project_id = ?1 AND pr_number != ?2",
            )?;
            let rows = stmt.query_map(params![item.project_id, pr_i], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for (other_pr, raw) in existing_items {
            if let Ok(other) =
                serde_json::from_str::<yunta_domain::merge_queue::MergeQueueItem>(&raw)
            {
                if other.run_id == item.run_id {
                    return Ok(crate::traits::EnqueueMergeQueueOutcome::ParentPrMismatch(
                        u64::try_from(other_pr).unwrap_or(0),
                    ));
                }
            }
        }
        let body_json = serde_json::to_string(item)?;
        let affected = if let Some((exp_rev, exp_state)) = expected_existing {
            tx.prepare_cached(
                "UPDATE merge_queue_items
                 SET project_id = ?2, pr_number = ?3, state = ?4, updated_at_ms = ?5, body_json = ?6
                 WHERE item_id = ?1 AND updated_at_ms = ?7 AND state = ?8",
            )?
            .execute(params![
                item.item_id,
                item.project_id,
                pr_i,
                item.state.as_str(),
                item.updated_at_ms,
                body_json,
                exp_rev,
                exp_state.as_str(),
            ])?
        } else {
            tx.prepare_cached(
                "INSERT OR IGNORE INTO merge_queue_items
                 (item_id, project_id, pr_number, state, updated_at_ms, body_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                item.item_id,
                item.project_id,
                pr_i,
                item.state.as_str(),
                item.updated_at_ms,
                body_json,
            ])?
        };
        if affected == 0 {
            return Ok(crate::traits::EnqueueMergeQueueOutcome::CasConflict);
        }
        tx.prepare_cached(
            "INSERT INTO tracked_prs (project_id, pr_number, run_id, merged_at_ms, branch_name, head_sha, merge_sha)
             VALUES (?1, ?2, ?3, NULL, ?4, ?5, NULL)
             ON CONFLICT(project_id, pr_number) DO UPDATE SET
               run_id = excluded.run_id,
               branch_name = excluded.branch_name,
               head_sha = excluded.head_sha",
        )?
        .execute(params![
            item.project_id,
            pr_i,
            item.run_id,
            item.branch_name,
            item.pr_head_sha,
        ])?;
        tx.commit()?;
        Ok(crate::traits::EnqueueMergeQueueOutcome::Committed)
    }

    /// Atomically transitions a `Rejudging` queue item to `Merged`, upserts `tracked_prs`,
    /// appends the `Merged` audit event, and publishes `PublicEvent::MergeQueueMerged` into
    /// `public_events` + webhook `outbox` inside one immediate SQLite transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn finalize_merge_queue_item_merged_atomic(
        &self,
        item: &yunta_domain::merge_queue::MergeQueueItem,
        expected_rejudging_rev: i64,
        synced_sha: &str,
        merge_sha: &str,
        receipt_digest: Option<&Digest>,
        audit_detail: &str,
        at_ms: i64,
    ) -> Result<bool, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pr_i = i64::try_from(item.pr_number).unwrap_or(0);
        let body_json = serde_json::to_string(item)?;
        let affected = tx
            .prepare_cached(
                "UPDATE merge_queue_items
                 SET project_id = ?2, pr_number = ?3, state = ?4, updated_at_ms = ?5, body_json = ?6
                 WHERE item_id = ?1 AND updated_at_ms = ?7 AND state = ?8",
            )?
            .execute(params![
                item.item_id,
                item.project_id,
                pr_i,
                yunta_domain::merge_queue::MergeQueueItemState::Merged.as_str(),
                item.updated_at_ms,
                body_json,
                expected_rejudging_rev,
                yunta_domain::merge_queue::MergeQueueItemState::Rejudging.as_str(),
            ])?;
        if affected == 0 {
            return Ok(false);
        }
        tx.prepare_cached(
            "INSERT INTO tracked_prs (project_id, pr_number, run_id, merged_at_ms, branch_name, head_sha, merge_sha)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(project_id, pr_number) DO UPDATE SET
               run_id = excluded.run_id,
               merged_at_ms = excluded.merged_at_ms,
               branch_name = excluded.branch_name,
               head_sha = excluded.head_sha,
               merge_sha = excluded.merge_sha",
        )?
        .execute(params![
            item.project_id,
            pr_i,
            item.run_id,
            at_ms,
            item.branch_name,
            synced_sha,
            merge_sha,
        ])?;
        let audit_body = serde_json::to_string(&serde_json::json!({
            "detail": audit_detail,
            "sha": merge_sha,
            "receipt_digest": receipt_digest.map(Digest::as_str),
        }))?;
        tx.prepare_cached(
            "INSERT INTO merge_queue_events (item_id, at_ms, kind, body_json)
             VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute(params![
            item.item_id,
            at_ms,
            yunta_domain::merge_queue::MergeQueueEventKind::Merged.as_str(),
            audit_body,
        ])?;
        let pub_ev = yunta_domain::event::PublicEvent::MergeQueueMerged {
            item_id: item.item_id.clone(),
            pr_number: item.pr_number,
            merge_sha: merge_sha.to_string(),
        };
        let pub_json = serde_json::to_string(&pub_ev)?;
        crate::server_state::append_public_event_in_tx(
            &tx,
            at_ms,
            pub_ev.kind_name(),
            &item.run_id,
            &pub_json,
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Returns `true` when `digest` is currently referenced by any row in `object_refs`.
    pub fn is_object_referenced(&self, digest: &Digest) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let found: Option<i64> = conn
            .prepare_cached("SELECT 1 FROM object_refs WHERE digest = ?1 LIMIT 1")?
            .query_row([digest.as_str()], |r| r.get(0))
            .optional()?;
        Ok(found.is_some())
    }

    /// Loads one merge queue item by `item_id`.
    pub fn get_merge_queue_item(
        &self,
        item_id: &str,
    ) -> Result<Option<yunta_domain::merge_queue::MergeQueueItem>, StoreError> {
        let conn = self.lock()?;
        let raw: Option<String> = conn
            .prepare_cached("SELECT body_json FROM merge_queue_items WHERE item_id = ?1")?
            .query_row([item_id], |r| r.get(0))
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    /// Lists merge queue items ordered by `updated_at_ms` ascending (FIFO reconciliation order).
    pub fn list_merge_queue_items(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<yunta_domain::merge_queue::MergeQueueItem>, StoreError> {
        let conn = self.lock()?;
        let mut out = Vec::new();
        if let Some(pid) = project_id {
            let mut stmt = conn.prepare_cached(
                "SELECT body_json FROM merge_queue_items
                 WHERE project_id = ?1 ORDER BY updated_at_ms ASC, item_id ASC",
            )?;
            let rows = stmt.query_map([pid], |r| r.get::<_, String>(0))?;
            for row in rows {
                let raw = row?;
                match serde_json::from_str::<yunta_domain::merge_queue::MergeQueueItem>(&raw) {
                    Ok(item) => out.push(item),
                    Err(err) => {
                        tracing::warn!(error = %err, "skipping unreadable merge_queue_items row");
                    }
                }
            }
        } else {
            let mut stmt = conn.prepare_cached(
                "SELECT body_json FROM merge_queue_items ORDER BY updated_at_ms ASC, item_id ASC",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for row in rows {
                let raw = row?;
                match serde_json::from_str::<yunta_domain::merge_queue::MergeQueueItem>(&raw) {
                    Ok(item) => out.push(item),
                    Err(err) => {
                        tracing::warn!(error = %err, "skipping unreadable merge_queue_items row");
                    }
                }
            }
        }
        Ok(out)
    }

    /// Looks up the latest merge queue item for `(project_id, run_id)` (optionally filtered by
    /// `pr_number`), propagating deserialization errors instead of silently omitting malformed rows.
    pub fn find_merge_queue_item_for_run_strict(
        &self,
        project_id: &str,
        run_id: &str,
        pr_number: Option<u64>,
    ) -> Result<Option<yunta_domain::merge_queue::MergeQueueItem>, StoreError> {
        let conn = self.lock()?;
        let raws: Vec<String> = if let Some(pr_num) = pr_number {
            let pr_i = i64::try_from(pr_num).unwrap_or(i64::MAX);
            let mut stmt = conn.prepare_cached(
                "SELECT body_json FROM merge_queue_items
                 WHERE project_id = ?1 AND pr_number = ?2
                 ORDER BY updated_at_ms DESC, item_id DESC",
            )?;
            let rows = stmt.query_map(params![project_id, pr_i], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        } else {
            let mut stmt = conn.prepare_cached(
                "SELECT body_json FROM merge_queue_items
                 WHERE project_id = ?1
                 ORDER BY updated_at_ms DESC, item_id DESC",
            )?;
            let rows = stmt.query_map([project_id], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for raw in raws {
            let item: yunta_domain::merge_queue::MergeQueueItem = serde_json::from_str(&raw)?;
            if item.run_id == run_id && pr_number.is_none_or(|num| item.pr_number == num) {
                return Ok(Some(item));
            }
        }
        Ok(None)
    }

    /// Appends one audit event row into `merge_queue_events`.
    pub fn append_merge_queue_event(
        &self,
        item_id: &str,
        at_ms: i64,
        kind: yunta_domain::merge_queue::MergeQueueEventKind,
        detail: &str,
        sha: Option<&str>,
        receipt_digest: Option<&Digest>,
    ) -> Result<yunta_domain::merge_queue::MergeQueueEventRecord, StoreError> {
        let conn = self.lock()?;
        let rec_body = serde_json::json!({
            "detail": detail,
            "sha": sha,
            "receipt_digest": receipt_digest.map(Digest::as_str),
        });
        let body_json = serde_json::to_string(&rec_body)?;
        conn.prepare_cached(
            "INSERT INTO merge_queue_events (item_id, at_ms, kind, body_json)
             VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute(params![item_id, at_ms, kind.as_str(), body_json])?;
        let id = conn.last_insert_rowid();
        Ok(yunta_domain::merge_queue::MergeQueueEventRecord {
            id,
            item_id: item_id.to_string(),
            at_ms,
            kind,
            detail: detail.to_string(),
            sha: sha.map(ToString::to_string),
            receipt_digest: receipt_digest.cloned(),
        })
    }

    /// Lists audit events recorded for `item_id` in chronological order.
    pub fn list_merge_queue_events(
        &self,
        item_id: &str,
    ) -> Result<Vec<yunta_domain::merge_queue::MergeQueueEventRecord>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, at_ms, kind, body_json FROM merge_queue_events
             WHERE item_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([item_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, at_ms, kind_s, body_s) = row?;
            let kind: yunta_domain::merge_queue::MergeQueueEventKind = match serde_json::from_value(
                serde_json::Value::String(kind_s),
            ) {
                Ok(k) => k,
                Err(err) => {
                    tracing::warn!(id, error = %err, "skipping unreadable merge_queue_events kind");
                    continue;
                }
            };
            let val: serde_json::Value = match serde_json::from_str(&body_s) {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!(id, error = %err, "skipping unreadable merge_queue_events body");
                    continue;
                }
            };
            let detail = val
                .get("detail")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let sha = val
                .get("sha")
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            let receipt_digest = val
                .get("receipt_digest")
                .and_then(|v| v.as_str())
                .and_then(|s| Digest::parse(s).ok());
            out.push(yunta_domain::merge_queue::MergeQueueEventRecord {
                id,
                item_id: item_id.to_string(),
                at_ms,
                kind,
                detail,
                sha,
                receipt_digest,
            });
        }
        Ok(out)
    }

    /// Upserts one tracked pull request row in `tracked_prs`.
    pub fn upsert_tracked_pr(
        &self,
        rec: &yunta_domain::merge_queue::TrackedPrRecord,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "INSERT INTO tracked_prs (project_id, pr_number, run_id, merged_at_ms, branch_name, head_sha, merge_sha)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(project_id, pr_number) DO UPDATE SET
               run_id = excluded.run_id,
               merged_at_ms = excluded.merged_at_ms,
               branch_name = excluded.branch_name,
               head_sha = excluded.head_sha,
               merge_sha = excluded.merge_sha",
        )?
        .execute(params![
            rec.project_id,
            i64::try_from(rec.pr_number).unwrap_or(0),
            rec.run_id,
            rec.merged_at_ms,
            rec.branch_name,
            rec.head_sha,
            rec.merge_sha,
        ])?;
        Ok(())
    }

    /// Lists all tracked PRs for `project_id` (or all projects when `None`).
    pub fn list_tracked_prs(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<yunta_domain::merge_queue::TrackedPrRecord>, StoreError> {
        let conn = self.lock()?;
        let sql = if project_id.is_some() {
            "SELECT project_id, pr_number, run_id, branch_name, head_sha, merge_sha, merged_at_ms
             FROM tracked_prs WHERE project_id = ?1 ORDER BY pr_number ASC"
        } else {
            "SELECT project_id, pr_number, run_id, branch_name, head_sha, merge_sha, merged_at_ms
             FROM tracked_prs ORDER BY project_id ASC, pr_number ASC"
        };
        let mut stmt = conn.prepare_cached(sql)?;
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<yunta_domain::merge_queue::TrackedPrRecord> {
            Ok(yunta_domain::merge_queue::TrackedPrRecord {
                project_id: r.get(0)?,
                pr_number: u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                run_id: r.get(2)?,
                branch_name: r.get(3)?,
                head_sha: r.get(4)?,
                merge_sha: r.get(5)?,
                merged_at_ms: r.get(6)?,
            })
        };
        let mut out = Vec::new();
        if let Some(pid) = project_id {
            for row in stmt.query_map([pid], map_row)? {
                out.push(row?);
            }
        } else {
            for row in stmt.query_map([], map_row)? {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// Upserts a standalone worker node heartbeat and capability advertisement in `worker_nodes`.
    pub fn upsert_worker_node(
        &self,
        node: &yunta_domain::cluster::WorkerNodeRecord,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        let caps_json = serde_json::to_string(&node.capabilities)?;
        conn.prepare_cached(
            "INSERT INTO worker_nodes (worker_id, capabilities_json, last_heartbeat_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(worker_id) DO UPDATE SET
               capabilities_json = excluded.capabilities_json,
               last_heartbeat_ms = excluded.last_heartbeat_ms",
        )?
        .execute(params![node.worker_id, caps_json, node.last_heartbeat_ms])?;
        Ok(())
    }

    /// Lists registered standalone worker nodes ordered by `worker_id`.
    pub fn list_worker_nodes(
        &self,
    ) -> Result<Vec<yunta_domain::cluster::WorkerNodeRecord>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT worker_id, capabilities_json, last_heartbeat_ms
             FROM worker_nodes ORDER BY worker_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (worker_id, caps_json, last_heartbeat_ms) = row?;
            let capabilities = match serde_json::from_str(&caps_json) {
                Ok(c) => c,
                Err(err) => {
                    tracing::warn!(
                        worker_id = %worker_id,
                        error = %err,
                        "skipping unreadable worker_nodes row"
                    );
                    continue;
                }
            };
            out.push(yunta_domain::cluster::WorkerNodeRecord {
                worker_id,
                capabilities,
                last_heartbeat_ms,
            });
        }
        Ok(out)
    }

    /// Refreshes a registered worker node's `last_heartbeat_ms`; returns `false` if unknown.
    pub fn touch_worker_heartbeat(&self, worker_id: &str, now_ms: i64) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let affected = conn
            .prepare_cached("UPDATE worker_nodes SET last_heartbeat_ms = ?1 WHERE worker_id = ?2")?
            .execute(params![now_ms, worker_id])?;
        Ok(affected > 0)
    }

    /// Enqueues a run into `worker_queue` for WFQ pool dispatch.
    pub fn enqueue_worker_run(
        &self,
        row: &crate::traits::WorkerQueueRow,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        let priority = serde_json::to_string(&row.priority)?;
        conn.prepare_cached(
            "INSERT INTO worker_queue
             (run_id, project_id, pool, priority, enqueued_at_ms, is_merge_repair,
              source_bundle_digest, base_sha, work_spec_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(run_id) DO UPDATE SET
               project_id = excluded.project_id,
               pool = excluded.pool,
               priority = excluded.priority,
               enqueued_at_ms = excluded.enqueued_at_ms,
               is_merge_repair = excluded.is_merge_repair,
               source_bundle_digest = excluded.source_bundle_digest,
               base_sha = excluded.base_sha,
               work_spec_json = excluded.work_spec_json",
        )?
        .execute(params![
            row.run_id,
            row.project_id,
            row.pool,
            priority,
            row.enqueued_at_ms,
            i64::from(row.is_merge_repair),
            row.source_bundle_digest.as_ref().map(Digest::as_str),
            row.base_sha.as_deref(),
            row.work_spec_json.as_deref(),
        ])?;
        Ok(())
    }

    /// Lists queued worker runs for `pool` (or all pools when `None`), ordered by enqueue timestamp.
    pub fn list_worker_queue(
        &self,
        pool: Option<&str>,
    ) -> Result<Vec<crate::traits::WorkerQueueRow>, StoreError> {
        let conn = self.lock()?;
        let sql = if pool.is_some() {
            "SELECT wq.run_id, rs.project_id, wq.pool, wq.priority, wq.enqueued_at_ms, wq.is_merge_repair,
                    source_bundle_digest, base_sha, work_spec_json
             FROM worker_queue wq LEFT JOIN run_starters rs ON rs.run_id = wq.run_id WHERE pool = ?1 ORDER BY enqueued_at_ms ASC, wq.run_id ASC"
        } else {
            "SELECT wq.run_id, rs.project_id, wq.pool, wq.priority, wq.enqueued_at_ms, wq.is_merge_repair,
                    source_bundle_digest, base_sha, work_spec_json
             FROM worker_queue wq LEFT JOIN run_starters rs ON rs.run_id = wq.run_id ORDER BY enqueued_at_ms ASC, wq.run_id ASC"
        };
        let mut stmt = conn.prepare_cached(sql)?;
        let map_row = |r: &rusqlite::Row<'_>| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
            ))
        };
        let raw_rows: Vec<_> = if let Some(p) = pool {
            stmt.query_map([p], map_row)?
                .collect::<Result<Vec<_>, _>>()?
        } else {
            stmt.query_map([], map_row)?
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut out = Vec::with_capacity(raw_rows.len());
        for (
            run_id,
            project_id,
            pool,
            priority_s,
            enqueued_at_ms,
            is_merge_repair,
            bundle_s,
            base_sha,
            work_spec_json,
        ) in raw_rows
        {
            let priority = match serde_json::from_str(&priority_s) {
                Ok(p) => p,
                Err(err) => {
                    tracing::warn!(
                        run_id = %run_id,
                        error = %err,
                        "skipping unreadable worker_queue priority"
                    );
                    continue;
                }
            };
            let source_bundle_digest = match bundle_s {
                Some(s) => match Digest::parse(s) {
                    Ok(d) => Some(d),
                    Err(err) => {
                        tracing::warn!(
                            run_id = %run_id,
                            error = %err,
                            "skipping unreadable worker_queue source_bundle_digest"
                        );
                        continue;
                    }
                },
                None => None,
            };
            out.push(crate::traits::WorkerQueueRow {
                run_id,
                project_id: worker_project(project_id.as_deref()).to_owned(),
                pool,
                priority,
                enqueued_at_ms,
                is_merge_repair: is_merge_repair != 0,
                source_bundle_digest,
                base_sha,
                work_spec_json,
            });
        }
        Ok(out)
    }

    /// Atomically removes an explicitly requested `run_id` from `worker_queue` (if queued) and
    /// claims its lease in `worker_leases` inside one immediate SQLite transaction, enforcing
    /// active lease exclusivity and optional per-project `max_concurrent_runs_per_repo`.
    pub fn claim_explicit_queued_run_atomic(
        &self,
        run_id: &str,
        worker_id: &str,
        leased_at_ms: i64,
        max_concurrent_for_project: Option<u32>,
    ) -> Result<crate::traits::ExplicitClaimOutcome, StoreError> {
        struct ExistingLeaseRow {
            active: i64,
            lease_epoch: i64,
            source_bundle_digest: Option<String>,
            base_sha: Option<String>,
            work_spec_json: Option<String>,
        }
        struct QueuedMetaRow {
            project_id: String,
            pool: String,
            priority_json: String,
            enqueued_at_ms: i64,
            is_merge_repair: i64,
            source_bundle_digest: Option<String>,
            base_sha: Option<String>,
            work_spec_json: Option<String>,
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run_status: Option<String> = tx
            .prepare_cached("SELECT status FROM runs WHERE run_id = ?1")?
            .query_row([run_id], |r| r.get(0))
            .optional()?;
        let Some(status) = run_status else {
            return Ok(crate::traits::ExplicitClaimOutcome::RunNotFound);
        };
        if !read_status(&status).is_live() {
            return Ok(crate::traits::ExplicitClaimOutcome::RunTerminal(status));
        }
        let existing: Option<ExistingLeaseRow> = tx
            .prepare_cached(
                "SELECT active, lease_epoch, source_bundle_digest, base_sha, work_spec_json
                 FROM worker_leases WHERE run_id = ?1",
            )?
            .query_row([run_id], |r| {
                Ok(ExistingLeaseRow {
                    active: r.get(0)?,
                    lease_epoch: r.get(1)?,
                    source_bundle_digest: r.get(2)?,
                    base_sha: r.get(3)?,
                    work_spec_json: r.get(4)?,
                })
            })
            .optional()?;
        let was_active = existing.as_ref().is_some_and(|row| row.active != 0);
        if was_active {
            return Ok(crate::traits::ExplicitClaimOutcome::AlreadyLeased);
        }
        let queued: Option<QueuedMetaRow> = tx
            .prepare_cached(
                "SELECT project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                        source_bundle_digest, base_sha, work_spec_json
                 FROM worker_queue WHERE run_id = ?1",
            )?
            .query_row([run_id], |r| {
                Ok(QueuedMetaRow {
                    project_id: r.get(0)?,
                    pool: r.get(1)?,
                    priority_json: r.get(2)?,
                    enqueued_at_ms: r.get(3)?,
                    is_merge_repair: r.get(4)?,
                    source_bundle_digest: r.get(5)?,
                    base_sha: r.get(6)?,
                    work_spec_json: r.get(7)?,
                })
            })
            .optional()?;
        {
            let has_open_failure_decision: Option<i64> = tx
                .prepare_cached(
                    "SELECT 1 FROM decisions WHERE run_id = ?1 AND kind = 'failure' LIMIT 1",
                )?
                .query_row([run_id], |r| r.get(0))
                .optional()?;
            if has_open_failure_decision.is_some() {
                return Ok(crate::traits::ExplicitClaimOutcome::RunAwaitingHumanAuthorization);
            }
            if queued.is_none() {
                let inactive_non_repeatable = existing
                    .as_ref()
                    .and_then(|e| e.work_spec_json.as_deref())
                    .is_some_and(|raw| {
                        serde_json::from_str::<yunta_domain::cluster::WorkerWorkSpec>(raw)
                            .map_or(true, |spec| spec.has_network_or_secrets && !spec.repeatable)
                    });
                if inactive_non_repeatable {
                    return Ok(crate::traits::ExplicitClaimOutcome::RunAwaitingHumanAuthorization);
                }
            }
        }
        let starter_project: Option<String> = tx
            .prepare_cached("SELECT project_id FROM run_starters WHERE run_id = ?1")?
            .query_row([run_id], |r| r.get(0))
            .optional()?;
        let project_id = worker_project(starter_project.as_deref()).to_string();
        if let Some(limit) = max_concurrent_for_project {
            let active = active_worker_slots(&tx)?
                .get(&project_id)
                .copied()
                .unwrap_or(0);
            if active >= limit.max(1) {
                return Ok(
                    crate::traits::ExplicitClaimOutcome::ProjectConcurrencyLimitReached {
                        project_id,
                        active,
                        limit: limit.max(1),
                    },
                );
            }
        }
        if queued.is_some() {
            tx.prepare_cached("DELETE FROM worker_queue WHERE run_id = ?1")?
                .execute([run_id])?;
        }
        let (bundle_s, base_sha, work_spec_json) = match (&queued, &existing) {
            (Some(q), _) => (
                q.source_bundle_digest.clone(),
                q.base_sha.clone(),
                q.work_spec_json.clone(),
            ),
            (None, Some(e)) => (e.source_bundle_digest.clone(), e.base_sha.clone(), None),
            (None, None) => (None, None, None),
        };
        let work_spec = work_spec_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        let source_bundle_digest = match bundle_s {
            Some(s) => Some(Digest::parse(s)?),
            None => None,
        };
        let next_epoch = u64::try_from(existing.map_or(0, |e| e.lease_epoch))
            .unwrap_or(0)
            .saturating_add(1);
        tx.prepare_cached(
            "INSERT INTO worker_leases
             (run_id, worker_id, lease_epoch, active, source_bundle_digest, base_sha, work_spec_json, leased_at_ms, last_heartbeat_ms)
             VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, ?7)
             ON CONFLICT(run_id) DO UPDATE SET
               worker_id = excluded.worker_id,
               lease_epoch = excluded.lease_epoch,
               active = 1,
               source_bundle_digest = excluded.source_bundle_digest,
               base_sha = excluded.base_sha,
               work_spec_json = excluded.work_spec_json,
               leased_at_ms = excluded.leased_at_ms,
               last_heartbeat_ms = excluded.last_heartbeat_ms",
        )?
        .execute(params![
            run_id,
            worker_id,
            i64::try_from(next_epoch).unwrap_or(i64::MAX),
            source_bundle_digest.as_ref().map(Digest::as_str),
            base_sha.as_deref(),
            work_spec_json.as_deref(),
            leased_at_ms,
        ])?;
        let dequeued_row = match &queued {
            Some(q) => {
                let prio: yunta_domain::cluster::QueuePriority =
                    serde_json::from_str(&q.priority_json)?;
                let q_bundle = match q.source_bundle_digest.as_deref() {
                    Some(s) => Some(Digest::parse(s)?),
                    None => None,
                };
                Some(crate::traits::WorkerQueueRow {
                    run_id: run_id.to_string(),
                    project_id: q.project_id.clone(),
                    pool: q.pool.clone(),
                    priority: prio,
                    enqueued_at_ms: q.enqueued_at_ms,
                    is_merge_repair: q.is_merge_repair != 0,
                    source_bundle_digest: q_bundle,
                    base_sha: q.base_sha.clone(),
                    work_spec_json: q.work_spec_json.clone(),
                })
            }
            None => None,
        };
        tx.commit()?;
        Ok(crate::traits::ExplicitClaimOutcome::Claimed(Box::new(
            crate::traits::ClaimedQueuedRun {
                run_id: run_id.to_string(),
                project_id,
                lease: yunta_domain::cluster::WorkerLeaseRecord {
                    run_id: run_id.to_string(),
                    worker_id: worker_id.to_string(),
                    lease_epoch: next_epoch,
                },
                source_bundle_digest,
                base_sha,
                work_spec,
                dequeued_row,
            },
        )))
    }

    /// Atomically evaluates per-project concurrency limits + WFQ selection, removes the selected
    /// run from `worker_queue`, and inserts its active lease in `worker_leases` inside a single
    /// immediate SQLite transaction so concurrent workers cannot exceed per-repo limits or strand
    /// dequeued runs on crash.
    pub fn claim_next_queued_run_atomic(
        &self,
        pool: &str,
        project_scope: Option<&str>,
        worker_id: &str,
        leased_at_ms: i64,
        per_project_limits: &std::collections::BTreeMap<String, u32>,
        fallback_max_concurrent: Option<u32>,
    ) -> Result<Option<crate::traits::ClaimedQueuedRun>, StoreError> {
        struct CandidateQueueRow {
            run_id: String,
            project_id: String,
            pool: String,
            priority_json: String,
            enqueued_at_ms: i64,
            is_merge_repair: i64,
            q_bundle: Option<String>,
            q_base: Option<String>,
            q_spec: Option<String>,
            lease_epoch: i64,
            queue_label: String,
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let raw_queue: Vec<CandidateQueueRow> = {
            let mut stmt = tx.prepare_cached(&format!(
                "SELECT wq.run_id,
                        COALESCE(rs.project_id, ''),
                        wq.pool, wq.priority, wq.enqueued_at_ms,
                        wq.is_merge_repair, wq.source_bundle_digest, wq.base_sha, wq.work_spec_json,
                        COALESCE(wl.lease_epoch, 0), wq.project_id
                 FROM worker_queue wq
                 JOIN runs r ON r.run_id = wq.run_id
                 LEFT JOIN run_starters rs ON rs.run_id = wq.run_id
                 LEFT JOIN worker_leases wl ON wl.run_id = wq.run_id
                 WHERE wq.pool = ?1
                   AND r.status IN {LIVE}
                   AND COALESCE(wl.active, 0) = 0
                   AND NOT EXISTS (
                       SELECT 1 FROM decisions d
                       WHERE d.run_id = wq.run_id AND d.kind = 'failure'
                   )
                 ORDER BY wq.enqueued_at_ms ASC, wq.run_id ASC",
            ))?;
            let rows = stmt.query_map([pool], |r| {
                Ok(CandidateQueueRow {
                    run_id: r.get(0)?,
                    project_id: r.get(1)?,
                    pool: r.get(2)?,
                    priority_json: r.get(3)?,
                    enqueued_at_ms: r.get(4)?,
                    is_merge_repair: r.get(5)?,
                    q_bundle: r.get(6)?,
                    q_base: r.get(7)?,
                    q_spec: r.get(8)?,
                    lease_epoch: r.get(9)?,
                    queue_label: r.get(10)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        let mut candidates = Vec::new();
        let mut invalid = None;
        for row in raw_queue {
            let norm_proj = worker_project(Some(&row.project_id)).to_string();
            if let Some(scoped) = project_scope {
                if norm_proj != scoped {
                    continue;
                }
            }
            let priority = match crate::traits::WorkerQueueRow::scheduling_priority(
                &row.priority_json,
                row.q_bundle.as_deref(),
                row.q_spec.as_deref(),
            ) {
                Ok(priority) => priority,
                Err(err) => {
                    invalid = Some(err);
                    continue;
                }
            };
            candidates.push((norm_proj, priority, row));
        }
        if candidates.is_empty() {
            return invalid.map_or(Ok(None), Err);
        }

        let active_per_project = active_worker_slots(&tx)?;
        let entries: Vec<yunta_domain::cluster::PoolQueueEntry> = candidates
            .iter()
            .map(|(proj, prio, row)| yunta_domain::cluster::PoolQueueEntry {
                run_id: row.run_id.clone(),
                project_id: proj.clone(),
                pool: row.pool.clone(),
                priority: *prio,
                enqueued_at_ms: row.enqueued_at_ms,
                is_merge_repair: row.is_merge_repair != 0,
            })
            .collect();
        let Some(best_idx) = yunta_domain::cluster::select_next_wfq_with_limits(
            &entries,
            &active_per_project,
            per_project_limits,
            fallback_max_concurrent,
        ) else {
            return Ok(None);
        };
        let Some((chosen_proj, chosen_prio, chosen)) = candidates.into_iter().nth(best_idx) else {
            return Ok(None);
        };

        let deleted = tx
            .prepare_cached("DELETE FROM worker_queue WHERE run_id = ?1")?
            .execute([chosen.run_id.as_str()])?;
        if deleted == 0 {
            return Ok(None);
        }
        let q_bundle_digest = match chosen.q_bundle.as_deref() {
            Some(s) => Some(Digest::parse(s)?),
            None => None,
        };
        let dequeued_row = Some(crate::traits::WorkerQueueRow {
            run_id: chosen.run_id.clone(),
            project_id: chosen.queue_label.clone(),
            pool: chosen.pool.clone(),
            priority: chosen_prio,
            enqueued_at_ms: chosen.enqueued_at_ms,
            is_merge_repair: chosen.is_merge_repair != 0,
            source_bundle_digest: q_bundle_digest,
            base_sha: chosen.q_base.clone(),
            work_spec_json: chosen.q_spec.clone(),
        });
        let bundle_s = chosen.q_bundle;
        let base_sha = chosen.q_base;
        let work_spec_json = chosen.q_spec;
        let work_spec = work_spec_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        let source_bundle_digest = match bundle_s {
            Some(s) => Some(Digest::parse(s)?),
            None => None,
        };
        let next_epoch = u64::try_from(chosen.lease_epoch)
            .unwrap_or(0)
            .saturating_add(1);
        tx.prepare_cached(
            "INSERT INTO worker_leases
             (run_id, worker_id, lease_epoch, active, source_bundle_digest, base_sha, work_spec_json, leased_at_ms, last_heartbeat_ms)
             VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, ?7)
             ON CONFLICT(run_id) DO UPDATE SET
               worker_id = excluded.worker_id,
               lease_epoch = excluded.lease_epoch,
               active = 1,
               source_bundle_digest = excluded.source_bundle_digest,
               base_sha = excluded.base_sha,
               work_spec_json = excluded.work_spec_json,
               leased_at_ms = excluded.leased_at_ms,
               last_heartbeat_ms = excluded.last_heartbeat_ms",
        )?
        .execute(params![
            chosen.run_id.as_str(),
            worker_id,
            i64::try_from(next_epoch).unwrap_or(i64::MAX),
            source_bundle_digest.as_ref().map(Digest::as_str),
            base_sha.as_deref(),
            work_spec_json.as_deref(),
            leased_at_ms,
        ])?;
        tx.commit()?;
        Ok(Some(crate::traits::ClaimedQueuedRun {
            run_id: chosen.run_id.clone(),
            project_id: chosen_proj,
            lease: yunta_domain::cluster::WorkerLeaseRecord {
                run_id: chosen.run_id,
                worker_id: worker_id.to_string(),
                lease_epoch: next_epoch,
            },
            source_bundle_digest,
            base_sha,
            work_spec,
            dequeued_row,
        }))
    }

    /// Atomically deactivates a freshly claimed lease and restores any dequeued `worker_queue`
    /// row when a post-claim event append or checkpoint lookup fails.
    pub fn rollback_worker_claim_atomic(
        &self,
        run_id: &str,
        lease_epoch: u64,
        restore_row: Option<&crate::traits::WorkerQueueRow>,
    ) -> Result<(), StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx
            .prepare_cached(
                "UPDATE worker_leases SET active = 0
                 WHERE run_id = ?1 AND lease_epoch = ?2 AND active = 1",
            )?
            .execute(params![
                run_id,
                i64::try_from(lease_epoch).unwrap_or(i64::MAX),
            ])?;
        if changed > 0 {
            if let Some(wq_row) = restore_row {
                let run_active: bool = tx
                    .prepare_cached("SELECT status FROM runs WHERE run_id = ?1")?
                    .query_row([run_id], |r| r.get::<_, String>(0))
                    .optional()?
                    .is_some_and(|s| read_status(&s).is_live());
                if run_active {
                    let prio_s = serde_json::to_string(&wq_row.priority)?;
                    tx.prepare_cached(
                        "INSERT OR IGNORE INTO worker_queue
                         (run_id, project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                          source_bundle_digest, base_sha, work_spec_json)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    )?
                    .execute(params![
                        wq_row.run_id.as_str(),
                        wq_row.project_id.as_str(),
                        wq_row.pool.as_str(),
                        prio_s,
                        wq_row.enqueued_at_ms,
                        i64::from(wq_row.is_merge_repair),
                        wq_row.source_bundle_digest.as_ref().map(Digest::as_str),
                        wq_row.base_sha.as_deref(),
                        wq_row.work_spec_json.as_deref(),
                    ])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Atomically releases a stale active worker lease (fenced by `lease_epoch` and
    /// `stale_cutoff_ms`), appends `events` when the run is still non-terminal, and optionally
    /// re-enqueues `requeue_row` inside one immediate SQLite transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn reap_stale_worker_lease_atomic(
        &self,
        run: &RunId,
        lease_epoch: u64,
        stale_cutoff_ms: i64,
        expected_last_seq: Option<u64>,
        at: Timestamp,
        events: Vec<(Actor, EventBody)>,
        requeue_row: Option<crate::traits::WorkerQueueRow>,
    ) -> Result<crate::traits::AtomicLeaseTransition, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let lease_matches: bool = tx
            .prepare_cached(
                "SELECT 1 FROM worker_leases
                 WHERE run_id = ?1 AND lease_epoch = ?2 AND active = 1
                   AND MAX(last_heartbeat_ms, leased_at_ms) < ?3",
            )?
            .query_row(
                params![
                    run.as_str(),
                    i64::try_from(lease_epoch).unwrap_or(i64::MAX),
                    stale_cutoff_ms,
                ],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !lease_matches {
            return Ok(crate::traits::AtomicLeaseTransition::NotMatched);
        }
        let existing: Option<(String, i64)> = tx
            .prepare_cached("SELECT status, last_seq FROM runs WHERE run_id = ?1")?
            .query_row([run.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        if let (Some(exp_seq), Some((_, last_seq_i))) = (expected_last_seq, existing.as_ref()) {
            let live_seq = u64::try_from(*last_seq_i).unwrap_or(0);
            if live_seq != exp_seq {
                return Ok(crate::traits::AtomicLeaseTransition::SequenceChanged);
            }
        }
        let released = tx
            .prepare_cached(
                "UPDATE worker_leases SET active = 0
                 WHERE run_id = ?1 AND lease_epoch = ?2 AND active = 1
                   AND MAX(last_heartbeat_ms, leased_at_ms) < ?3",
            )?
            .execute(params![
                run.as_str(),
                i64::try_from(lease_epoch).unwrap_or(i64::MAX),
                stale_cutoff_ms,
            ])?;
        if released == 0 {
            return Ok(crate::traits::AtomicLeaseTransition::NotMatched);
        }
        let mut status_changed = false;
        if let Some((status_s, last_seq_i)) = existing {
            if read_status(&status_s).is_live() {
                let mut next_seq = u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1);
                for (actor, body) in events {
                    if moves_a_run(&body) {
                        status_changed = true;
                    }
                    let ev = Event {
                        run: run.clone(),
                        seq: Seq::new(next_seq)?,
                        at,
                        actor,
                        body,
                    };
                    append_event_unchecked_in_tx(&tx, &ev)?;
                    next_seq = next_seq.saturating_add(1);
                }
                if let Some(ref wq_row) = requeue_row {
                    let prio_s = serde_json::to_string(&wq_row.priority)?;
                    tx.prepare_cached(
                        "INSERT INTO worker_queue
                         (run_id, project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                          source_bundle_digest, base_sha, work_spec_json)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                         ON CONFLICT(run_id) DO UPDATE SET
                           project_id = excluded.project_id,
                           pool = excluded.pool,
                           priority = excluded.priority,
                           enqueued_at_ms = excluded.enqueued_at_ms,
                           is_merge_repair = excluded.is_merge_repair,
                           source_bundle_digest = excluded.source_bundle_digest,
                           base_sha = excluded.base_sha,
                           work_spec_json = excluded.work_spec_json",
                    )?
                    .execute(params![
                        wq_row.run_id.as_str(),
                        wq_row.project_id.as_str(),
                        wq_row.pool.as_str(),
                        prio_s,
                        wq_row.enqueued_at_ms,
                        i64::from(wq_row.is_merge_repair),
                        wq_row.source_bundle_digest.as_ref().map(Digest::as_str),
                        wq_row.base_sha.as_deref(),
                        wq_row.work_spec_json.as_deref(),
                    ])?;
                }
            } else {
                tx.prepare_cached("DELETE FROM worker_queue WHERE run_id = ?1")?
                    .execute([run.as_str()])?;
            }
        }
        let counts = if status_changed {
            Some(count_live_and_waiting_on_conn(&tx)?)
        } else {
            None
        };
        tx.commit()?;
        if let Some((running, waiting)) = counts {
            self.run_counts.store(running, waiting);
        }
        Ok(crate::traits::AtomicLeaseTransition::Applied)
    }

    /// Atomically releases an active worker lease, appends `always_events` (for non-final runs),
    /// and when the run is still `running` or `waiting`, appends `active_only_events` and
    /// optionally re-enqueues `requeue_row` inside a single immediate SQLite transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn release_worker_lease_atomic(
        &self,
        run: &RunId,
        worker_id: &str,
        lease_epoch: u64,
        expected_last_seq: Option<u64>,
        at: Timestamp,
        always_events: Vec<(Actor, EventBody)>,
        active_only_events: Vec<(Actor, EventBody)>,
        requeue_row: Option<crate::traits::WorkerQueueRow>,
    ) -> Result<crate::traits::AtomicLeaseTransition, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let lease_matches: bool = tx
            .prepare_cached(
                "SELECT 1 FROM worker_leases
                 WHERE run_id = ?1 AND worker_id = ?2 AND lease_epoch = ?3 AND active = 1",
            )?
            .query_row(
                params![
                    run.as_str(),
                    worker_id,
                    i64::try_from(lease_epoch).unwrap_or(i64::MAX),
                ],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !lease_matches {
            return Ok(crate::traits::AtomicLeaseTransition::NotMatched);
        }
        let existing: Option<(String, i64)> = tx
            .prepare_cached("SELECT status, last_seq FROM runs WHERE run_id = ?1")?
            .query_row([run.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        if let (Some(exp_seq), Some((_, last_seq_i))) = (expected_last_seq, existing.as_ref()) {
            let live_seq = u64::try_from(*last_seq_i).unwrap_or(0);
            if live_seq != exp_seq {
                return Ok(crate::traits::AtomicLeaseTransition::SequenceChanged);
            }
        }
        let released = tx
            .prepare_cached(
                "UPDATE worker_leases SET active = 0
                 WHERE run_id = ?1 AND worker_id = ?2 AND lease_epoch = ?3 AND active = 1",
            )?
            .execute(params![
                run.as_str(),
                worker_id,
                i64::try_from(lease_epoch).unwrap_or(i64::MAX),
            ])?;
        if released == 0 {
            return Ok(crate::traits::AtomicLeaseTransition::NotMatched);
        }
        let mut status_changed = false;
        if let Some((status_s, last_seq_i)) = existing {
            let mut next_seq = u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1);
            if status_s != "finished" && status_s != "closed" {
                for (actor, body) in always_events {
                    if moves_a_run(&body) {
                        status_changed = true;
                    }
                    let ev = Event {
                        run: run.clone(),
                        seq: Seq::new(next_seq)?,
                        at,
                        actor,
                        body,
                    };
                    append_event_unchecked_in_tx(&tx, &ev)?;
                    next_seq = next_seq.saturating_add(1);
                }
            }
            if read_status(&status_s).is_live() {
                for (actor, body) in active_only_events {
                    if moves_a_run(&body) {
                        status_changed = true;
                    }
                    let ev = Event {
                        run: run.clone(),
                        seq: Seq::new(next_seq)?,
                        at,
                        actor,
                        body,
                    };
                    append_event_unchecked_in_tx(&tx, &ev)?;
                    next_seq = next_seq.saturating_add(1);
                }
                if let Some(ref wq_row) = requeue_row {
                    let prio_s = serde_json::to_string(&wq_row.priority)?;
                    tx.prepare_cached(
                        "INSERT INTO worker_queue
                         (run_id, project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                          source_bundle_digest, base_sha, work_spec_json)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                         ON CONFLICT(run_id) DO UPDATE SET
                           project_id = excluded.project_id,
                           pool = excluded.pool,
                           priority = excluded.priority,
                           enqueued_at_ms = excluded.enqueued_at_ms,
                           is_merge_repair = excluded.is_merge_repair,
                           source_bundle_digest = excluded.source_bundle_digest,
                           base_sha = excluded.base_sha,
                           work_spec_json = excluded.work_spec_json",
                    )?
                    .execute(params![
                        wq_row.run_id.as_str(),
                        wq_row.project_id.as_str(),
                        wq_row.pool.as_str(),
                        prio_s,
                        wq_row.enqueued_at_ms,
                        i64::from(wq_row.is_merge_repair),
                        wq_row.source_bundle_digest.as_ref().map(Digest::as_str),
                        wq_row.base_sha.as_deref(),
                        wq_row.work_spec_json.as_deref(),
                    ])?;
                }
            } else {
                tx.prepare_cached("DELETE FROM worker_queue WHERE run_id = ?1")?
                    .execute([run.as_str()])?;
            }
        }
        let counts = if status_changed {
            Some(count_live_and_waiting_on_conn(&tx)?)
        } else {
            None
        };
        tx.commit()?;
        if let Some((running, waiting)) = counts {
            self.run_counts.store(running, waiting);
        }
        Ok(crate::traits::AtomicLeaseTransition::Applied)
    }

    /// Appends `WorkerLeased` only while `(run, worker_id, lease_epoch)` remains the active lease
    /// AND `runs.status` is still `running` or `waiting`, preventing publication onto stopped runs.
    pub fn append_worker_leased_if_active_atomic(
        &self,
        run: &RunId,
        worker_id: &str,
        lease_epoch: u64,
        at: Timestamp,
        body: EventBody,
    ) -> Result<bool, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let lease_valid: bool = tx
            .prepare_cached(
                "SELECT 1 FROM worker_leases
                 WHERE run_id = ?1 AND worker_id = ?2 AND lease_epoch = ?3 AND active = 1",
            )?
            .query_row(
                params![
                    run.as_str(),
                    worker_id,
                    i64::try_from(lease_epoch).unwrap_or(i64::MAX)
                ],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !lease_valid {
            return Ok(false);
        }
        let existing: Option<(String, i64)> = tx
            .prepare_cached("SELECT status, last_seq FROM runs WHERE run_id = ?1")?
            .query_row([run.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((status_s, last_seq_i)) = existing else {
            return Ok(false);
        };
        if !read_status(&status_s).is_live() {
            return Ok(false);
        }
        let next_seq = u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1);
        let ev = Event {
            run: run.clone(),
            seq: Seq::new(next_seq)?,
            at,
            actor: Actor::engine(),
            body,
        };
        append_event_unchecked_in_tx(&tx, &ev)?;
        tx.commit()?;
        Ok(true)
    }

    /// Stops the run and fences its active lease in one transaction. Both claim
    /// paths check status, so unclaimed work stays queued until resume.
    pub fn stop_run_and_fence_workers_atomic(
        &self,
        run: &RunId,
        at: Timestamp,
        actor: Actor,
        reason: yunta_domain::event::StopReason,
        fence: crate::traits::WorkerStopFence,
    ) -> Result<crate::traits::AtomicLeaseTransition, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        use_delivery_in(&tx, fence.delivery_key.as_deref(), at)?;
        let existing: Option<(String, i64)> = tx
            .prepare_cached("SELECT status, last_seq FROM runs WHERE run_id = ?1")?
            .query_row([run.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((status_s, last_seq_i)) = existing else {
            return Ok(crate::traits::AtomicLeaseTransition::NotMatched);
        };
        if status_s == "finished" || status_s == "closed" {
            return Err(StoreError::RunFinalized { run: run.clone() });
        }
        let active_lease: Option<(String, i64)> = tx
            .prepare_cached(
                "SELECT worker_id, lease_epoch FROM worker_leases
                 WHERE run_id = ?1 AND active = 1",
            )?
            .query_row([run.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if !fence.matches(active_lease.as_ref().map(|row| row.1), last_seq_i) {
            return Ok(crate::traits::AtomicLeaseTransition::SequenceChanged);
        }
        tx.prepare_cached("UPDATE worker_leases SET active = 0 WHERE run_id = ?1 AND active = 1")?
            .execute([run.as_str()])?;
        let mut next_seq = u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1);
        if let Some((wid_s, epoch_i)) = active_lease {
            let epoch_u = u64::try_from(epoch_i).unwrap_or(1);
            let wid = yunta_domain::id::WorkerId::parse(&wid_s)
                .unwrap_or_else(|_| yunta_domain::id::WorkerId::example());
            let rel_ev = Event {
                run: run.clone(),
                seq: Seq::new(next_seq)?,
                at,
                actor: Actor::engine(),
                body: EventBody::WorkerReleased {
                    worker_id: wid,
                    lease_epoch: yunta_domain::id::LeaseEpoch(epoch_u),
                    reason: yunta_domain::event::WorkerReleaseReason::Parked,
                },
            };
            append_event_unchecked_in_tx(&tx, &rel_ev)?;
            next_seq = next_seq.saturating_add(1);
        }
        for (actor, body) in fence.events {
            let event = Event {
                run: run.clone(),
                seq: Seq::new(next_seq)?,
                at,
                actor,
                body,
            };
            append_event_unchecked_in_tx(&tx, &event)?;
            next_seq = next_seq.saturating_add(1);
        }
        let mut status_changed = false;
        if status_s != "stopped" {
            status_changed = true;
            let stop_ev = Event {
                run: run.clone(),
                seq: Seq::new(next_seq)?,
                at,
                actor,
                body: EventBody::RunStopped { reason },
            };
            append_event_unchecked_in_tx(&tx, &stop_ev)?;
        }
        let counts = if status_changed {
            Some(count_live_and_waiting_on_conn(&tx)?)
        } else {
            None
        };
        tx.commit()?;
        if let Some((running, waiting)) = counts {
            self.run_counts.store(running, waiting);
        }
        Ok(crate::traits::AtomicLeaseTransition::Applied)
    }

    /// Atomically closes a non-final run, deactivates any active worker lease, removes any
    /// `worker_queue` entry, and appends `WorkerReleased` (when active) + `RunClosed` in a
    /// single immediate SQLite transaction so concurrent `worker.claim` cannot slip in.
    pub fn close_run_and_fence_workers_atomic(
        &self,
        run: &RunId,
        at: Timestamp,
        actor: Actor,
        delivery_key: Option<String>,
    ) -> Result<Option<(String, u64)>, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        use_delivery_in(&tx, delivery_key.as_deref(), at)?;
        let existing: Option<(String, i64)> = tx
            .prepare_cached("SELECT status, last_seq FROM runs WHERE run_id = ?1")?
            .query_row([run.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((status_s, last_seq_i)) = existing else {
            return Ok(None);
        };
        if status_s == "finished" || status_s == "closed" {
            return Err(StoreError::RunFinalized { run: run.clone() });
        }
        let active_lease: Option<(String, i64)> = tx
            .prepare_cached(
                "SELECT worker_id, lease_epoch FROM worker_leases
                 WHERE run_id = ?1 AND active = 1",
            )?
            .query_row([run.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let mut next_seq = u64::try_from(last_seq_i).unwrap_or(0).saturating_add(1);
        let fenced_lease = if let Some((wid_s, epoch_i)) = active_lease {
            let epoch_u = u64::try_from(epoch_i).unwrap_or(1);
            let wid = yunta_domain::id::WorkerId::parse(&wid_s)
                .unwrap_or_else(|_| yunta_domain::id::WorkerId::example());
            let rel_ev = Event {
                run: run.clone(),
                seq: Seq::new(next_seq)?,
                at,
                actor: Actor::engine(),
                body: EventBody::WorkerReleased {
                    worker_id: wid,
                    lease_epoch: yunta_domain::id::LeaseEpoch(epoch_u),
                    reason: yunta_domain::event::WorkerReleaseReason::Preempted,
                },
            };
            append_event_unchecked_in_tx(&tx, &rel_ev)?;
            next_seq = next_seq.saturating_add(1);
            Some((wid_s, epoch_u))
        } else {
            None
        };
        let close_ev = Event {
            run: run.clone(),
            seq: Seq::new(next_seq)?,
            at,
            actor,
            body: EventBody::RunClosed,
        };
        append_event_unchecked_in_tx(&tx, &close_ev)?;
        let counts = count_live_and_waiting_on_conn(&tx)?;
        tx.commit()?;
        self.run_counts.store(counts.0, counts.1);
        Ok(fenced_lease)
    }

    /// Returns the active [`yunta_domain::cluster::WorkerLeaseRecord`] for `run_id`, if any.
    pub fn get_worker_lease(
        &self,
        run_id: &str,
    ) -> Result<Option<yunta_domain::cluster::WorkerLeaseRecord>, StoreError> {
        let conn = self.lock()?;
        let row: Option<(String, i64)> = conn
            .prepare_cached(
                "SELECT worker_id, lease_epoch FROM worker_leases
                 WHERE run_id = ?1 AND active = 1",
            )?
            .query_row([run_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        Ok(row.map(
            |(worker_id, epoch)| yunta_domain::cluster::WorkerLeaseRecord {
                run_id: run_id.to_string(),
                worker_id,
                lease_epoch: u64::try_from(epoch).unwrap_or(0),
            },
        ))
    }

    /// Refreshes the per-lease heartbeat timestamp for an active worker lease `(run_id, worker_id, lease_epoch)`.
    pub fn touch_worker_lease_heartbeat(
        &self,
        run_id: &str,
        worker_id: &str,
        expected_epoch: u64,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let affected = conn
            .prepare_cached(
                "UPDATE worker_leases SET last_heartbeat_ms = ?1
                 WHERE run_id = ?2 AND worker_id = ?3 AND lease_epoch = ?4 AND active = 1",
            )?
            .execute(params![
                now_ms,
                run_id,
                worker_id,
                i64::try_from(expected_epoch).unwrap_or(i64::MAX),
            ])?;
        Ok(affected > 0)
    }

    /// Returns the active [`crate::traits::ActiveWorkerLeaseRow`] for `run_id`, if any.
    pub fn get_worker_lease_with_meta(
        &self,
        run_id: &str,
    ) -> Result<Option<crate::traits::ActiveWorkerLeaseRow>, StoreError> {
        self.get_worker_lease_row_inner(run_id, true)
    }

    /// Returns the most recent worker lease row (active or inactive) for `run_id`, if any.
    pub fn get_worker_lease_row(
        &self,
        run_id: &str,
    ) -> Result<Option<crate::traits::ActiveWorkerLeaseRow>, StoreError> {
        self.get_worker_lease_row_inner(run_id, false)
    }

    fn get_worker_lease_row_inner(
        &self,
        run_id: &str,
        active_only: bool,
    ) -> Result<Option<crate::traits::ActiveWorkerLeaseRow>, StoreError> {
        let conn = self.lock()?;
        let sql = if active_only {
            "SELECT worker_id, lease_epoch, leased_at_ms, last_heartbeat_ms,
                    source_bundle_digest, base_sha, work_spec_json
             FROM worker_leases WHERE run_id = ?1 AND active = 1"
        } else {
            "SELECT worker_id, lease_epoch, leased_at_ms, last_heartbeat_ms,
                    source_bundle_digest, base_sha, work_spec_json
             FROM worker_leases WHERE run_id = ?1"
        };
        let row = conn
            .prepare_cached(sql)?
            .query_row([run_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            })
            .optional()?;
        let Some((
            worker_id,
            epoch,
            leased_at_ms,
            last_heartbeat_ms,
            bundle_s,
            base_sha,
            work_spec_json,
        )) = row
        else {
            return Ok(None);
        };
        let source_bundle_digest = match bundle_s {
            Some(s) => Some(Digest::parse(s)?),
            None => None,
        };
        Ok(Some(crate::traits::ActiveWorkerLeaseRow {
            run_id: run_id.to_string(),
            worker_id,
            lease_epoch: u64::try_from(epoch).unwrap_or(0),
            leased_at_ms,
            last_heartbeat_ms,
            source_bundle_digest,
            base_sha,
            work_spec_json,
        }))
    }

    /// Returns whether `digest` is referenced in `object_refs` as a committed run artifact
    /// for `run_id` (or matches the run's active worker source bundle digest).
    pub fn is_object_scoped_to_run(
        &self,
        run_id: &str,
        digest: &Digest,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let has_ref: bool = conn
            .prepare_cached(
                "SELECT 1 FROM object_refs
                 WHERE owner_kind = 'run' AND owner_id = ?1 AND digest = ?2 LIMIT 1",
            )?
            .query_row(params![run_id, digest.as_str()], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        if has_ref {
            return Ok(true);
        }
        let has_bundle: bool = conn
            .prepare_cached(
                "SELECT 1 FROM worker_leases
                 WHERE run_id = ?1 AND source_bundle_digest = ?2 LIMIT 1",
            )?
            .query_row(params![run_id, digest.as_str()], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        Ok(has_bundle)
    }

    /// Returns whether `digest` is authorized to be referenced by a worker checkpoint for
    /// `run_id` (either already owned by `run_id` or presigned for upload by `run_id`).
    pub fn is_worker_upload_authorized(
        &self,
        run_id: &str,
        digest: &Digest,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let has_ref: bool = conn
            .prepare_cached(
                "SELECT 1 FROM object_refs
                 WHERE owner_kind IN ('run', 'worker_upload') AND owner_id = ?1 AND digest = ?2
                 LIMIT 1",
            )?
            .query_row(params![run_id, digest.as_str()], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        if has_ref {
            return Ok(true);
        }
        let has_bundle: bool = conn
            .prepare_cached(
                "SELECT 1 FROM worker_leases
                 WHERE run_id = ?1 AND source_bundle_digest = ?2 LIMIT 1",
            )?
            .query_row(params![run_id, digest.as_str()], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        Ok(has_bundle)
    }

    /// Returns whether `digest` is referenced by any owner other than `run_id`
    /// (including another run's committed/in-flight artifacts, ingestion, merge queue,
    /// or another run's active worker source bundle).
    pub fn is_object_owned_by_other_run(
        &self,
        run_id: &str,
        digest: &Digest,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let owned_ref: bool = conn
            .prepare_cached(
                "SELECT 1 FROM object_refs
                 WHERE digest = ?2
                   AND NOT (owner_kind IN ('run', 'worker_upload') AND owner_id = ?1)
                 LIMIT 1",
            )?
            .query_row(params![run_id, digest.as_str()], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        if owned_ref {
            return Ok(true);
        }
        let owned_lease: bool = conn
            .prepare_cached(
                "SELECT 1 FROM worker_leases
                 WHERE run_id != ?1 AND source_bundle_digest = ?2
                 LIMIT 1",
            )?
            .query_row(params![run_id, digest.as_str()], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        Ok(owned_lease)
    }

    /// Returns all currently active worker leases with metadata.
    pub fn list_active_worker_leases(
        &self,
    ) -> Result<Vec<crate::traits::ActiveWorkerLeaseRow>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT run_id, worker_id, lease_epoch, leased_at_ms, last_heartbeat_ms,
                    source_bundle_digest, base_sha, work_spec_json
             FROM worker_leases WHERE active = 1 ORDER BY run_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                run_id,
                worker_id,
                epoch,
                leased_at_ms,
                last_heartbeat_ms,
                bundle_s,
                base_sha,
                work_spec_json,
            ) = row?;
            let source_bundle_digest = match bundle_s {
                Some(s) => Some(Digest::parse(s)?),
                None => None,
            };
            out.push(crate::traits::ActiveWorkerLeaseRow {
                run_id,
                worker_id,
                lease_epoch: u64::try_from(epoch).unwrap_or(0),
                leased_at_ms,
                last_heartbeat_ms,
                source_bundle_digest,
                base_sha,
                work_spec_json,
            });
        }
        Ok(out)
    }

    /// Persists an initiative specification and runtime view in `initiatives`.
    pub fn upsert_initiative(
        &self,
        spec: &yunta_domain::initiative::InitiativeSpec,
        view: &yunta_domain::initiative::InitiativeView,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        let payload = serde_json::json!({ "spec": spec, "view": view });
        let json_str = serde_json::to_string(&payload)?;
        conn.prepare_cached(
            "INSERT INTO initiatives (initiative_id, spec_json)
             VALUES (?1, ?2)
             ON CONFLICT(initiative_id) DO UPDATE SET spec_json = excluded.spec_json",
        )?
        .execute(params![spec.id, json_str])?;
        Ok(())
    }

    /// Loads one `(InitiativeSpec, InitiativeView)` pair from `initiatives`.
    pub fn get_initiative(
        &self,
        initiative_id: &str,
    ) -> Result<
        Option<(
            yunta_domain::initiative::InitiativeSpec,
            yunta_domain::initiative::InitiativeView,
        )>,
        StoreError,
    > {
        let conn = self.lock()?;
        let raw: Option<String> = conn
            .prepare_cached("SELECT spec_json FROM initiatives WHERE initiative_id = ?1")?
            .query_row([initiative_id], |r| r.get(0))
            .optional()?;
        let Some(s) = raw else { return Ok(None) };
        let val: serde_json::Value = serde_json::from_str(&s)?;
        let spec = serde_json::from_value(val.get("spec").cloned().unwrap_or_default())?;
        let view = serde_json::from_value(val.get("view").cloned().unwrap_or_default())?;
        Ok(Some((spec, view)))
    }

    /// Lists all initiative runtime views ordered by `initiative_id`.
    pub fn list_initiatives(
        &self,
    ) -> Result<Vec<yunta_domain::initiative::InitiativeView>, StoreError> {
        let conn = self.lock()?;
        let mut stmt =
            conn.prepare_cached("SELECT spec_json FROM initiatives ORDER BY initiative_id ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let raw = row?;
            let val: serde_json::Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!(error = %err, "skipping unreadable initiatives row");
                    continue;
                }
            };
            match serde_json::from_value(val.get("view").cloned().unwrap_or_default()) {
                Ok(view) => out.push(view),
                Err(err) => {
                    tracing::warn!(error = %err, "skipping unreadable initiative view");
                }
            }
        }
        Ok(out)
    }

    /// Appends an initiative audit event into `initiative_events`.
    pub fn append_initiative_event(
        &self,
        initiative_id: &str,
        at_ms: i64,
        detail: &str,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        let body = serde_json::to_string(&serde_json::json!({ "detail": detail }))?;
        conn.prepare_cached(
            "INSERT INTO initiative_events (initiative_id, at_ms, body_json)
             VALUES (?1, ?2, ?3)",
        )?
        .execute(params![initiative_id, at_ms, body])?;
        Ok(())
    }

    /// Records a `deployment.status` event in `deployment_events`.
    pub fn record_deployment_event(
        &self,
        rec: &yunta_domain::cluster::DeploymentStatusRecord,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        let outcome_s = serde_json::to_string(&rec.outcome)?
            .trim_matches('"')
            .to_string();
        conn.prepare_cached(
            "INSERT INTO deployment_events (project_id, environment, merge_sha, outcome, recorded_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?
        .execute(params![
            rec.project_id,
            rec.environment,
            rec.merge_sha,
            outcome_s,
            rec.recorded_at_ms,
        ])?;
        Ok(())
    }

    /// Returns whether at least one `deployed` event exists for `project_id`.
    pub fn has_active_deployment_telemetry(&self, project_id: &str) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let count: i64 = conn
            .prepare_cached(
                "SELECT COUNT(*) FROM deployment_events WHERE project_id = ?1 AND outcome = 'deployed'",
            )?
            .query_row([project_id], |r| r.get(0))?;
        Ok(count > 0)
    }

    /// Reads the consecutive clean PR streak for `(project_id, pack_ref)`.
    pub fn get_clean_pr_streak(&self, project_id: &str, pack_ref: &str) -> Result<u32, StoreError> {
        let conn = self.lock()?;
        let val: Option<i64> = conn
            .prepare_cached(
                "SELECT consecutive_clean_prs FROM adoption_clean_streak
                 WHERE project_id = ?1 AND pack_ref = ?2",
            )?
            .query_row(params![project_id, pack_ref], |r| r.get(0))
            .optional()?;
        Ok(val.and_then(|v| u32::try_from(v).ok()).unwrap_or(0))
    }

    /// Updates the consecutive clean PR streak for `(project_id, pack_ref)`.
    pub fn set_clean_pr_streak(
        &self,
        project_id: &str,
        pack_ref: &str,
        streak: u32,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "INSERT INTO adoption_clean_streak (project_id, pack_ref, consecutive_clean_prs)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(project_id, pack_ref) DO UPDATE SET
               consecutive_clean_prs = excluded.consecutive_clean_prs",
        )?
        .execute(params![project_id, pack_ref, i64::from(streak)])?;
        Ok(())
    }

    /// Demotes any pack in `project_id` currently at Adoption Level 3 back down to Level 2
    /// and resets clean PR streaks (called immediately on `rolled_back` or `pr_reverted`).
    pub fn demote_level_3_to_2(&self, project_id: &str, now_ms: i64) -> Result<usize, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let packs: Vec<String> = {
            let mut stmt = tx.prepare_cached(
                "SELECT pack_ref FROM adoption_state WHERE project_id = ?1 AND level >= 3",
            )?;
            let rows = stmt.query_map([project_id], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for pack_ref in &packs {
            tx.prepare_cached(
                "UPDATE adoption_state SET level = 2 WHERE project_id = ?1 AND pack_ref = ?2",
            )?
            .execute(params![project_id, pack_ref])?;
            tx.prepare_cached(
                "INSERT INTO adoption_events (project_id, pack_ref, at_ms, level)
                 VALUES (?1, ?2, ?3, 2)",
            )?
            .execute(params![project_id, pack_ref, now_ms])?;
        }
        tx.prepare_cached(
            "UPDATE adoption_clean_streak SET consecutive_clean_prs = 0 WHERE project_id = ?1",
        )?
        .execute([project_id])?;
        tx.commit()?;
        Ok(packs.len())
    }

    /// Bulk-inserts synthetic run summary rows inside a single transaction for scale benchmarks.
    pub fn seed_benchmark_runs(&self, count: usize) -> Result<(), StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO runs (run_id, project_id, workflow, status, outcome, last_seq, created_at_ms, updated_at_ms)
                 VALUES (?1, 'default', 'fragua', 'finished', 'delivered', 5, ?2, ?3)",
            )?;
            for i in 0..count {
                let start = 1_700_000_000_000i64 + i64::try_from(i).unwrap_or(0) * 1000;
                let end = start + 12_000;
                stmt.execute(params![format!("BENCHRUN{i:018}"), start, end])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Returns `(running_count, waiting_count)` directly from the indexed `runs` table
    /// without loading or replaying per-run event logs.
    pub fn count_live_and_waiting_runs(&self) -> Result<(usize, usize), StoreError> {
        let conn = self.lock()?;
        count_live_and_waiting_on_conn(&conn)
    }

    pub(crate) fn lock_reader(&self) -> Result<std::sync::MutexGuard<'_, Connection>, StoreError> {
        if let Some(ref rc) = self.read_conn {
            rc.lock().map_err(|_| {
                StoreError::Sqlite(rusqlite::Error::InvalidParameterName(
                    "sqlite reader connection lock poisoned".to_string(),
                ))
            })
        } else {
            self.lock()
        }
    }

    pub(crate) fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, StoreError> {
        self.conn.lock().map_err(|_| {
            StoreError::Sqlite(rusqlite::Error::InvalidParameterName(
                "sqlite connection lock poisoned".to_string(),
            ))
        })
    }
}

/// Counts the runs that go on and the ones a person is asked in. One that waits for a day goes on
/// by itself, so it is no run that needs somebody.
fn count_live_and_waiting_on_conn(conn: &Connection) -> Result<(usize, usize), StoreError> {
    let (running, waiting): (i64, i64) = conn
        .prepare_cached(LIVE_AND_WAITING_RUNS)?
        .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok((
        usize::try_from(running).unwrap_or(0),
        usize::try_from(waiting).unwrap_or(0),
    ))
}

/// Refuses what was just written when it gave `run` a place with every one of `parallel_runs`
/// taken by others. A run that waits, rests or stops needs none, and one that `held_one` before
/// keeps it, also when the limit was lowered under the runs that go on.
fn check_its_place(
    tx: &Connection,
    run: &RunId,
    held_one: bool,
    parallel_runs: u32,
) -> Result<(), StoreError> {
    if held_one {
        return Ok(());
    }
    let (holds_one, taken): (bool, i64) = tx
        .prepare_cached(
            "SELECT COALESCE(MAX(run_id = ?1), 0), COUNT(*) FROM runs WHERE holds_place",
        )?
        .query_row([run.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))?;
    if holds_one && taken > i64::from(parallel_runs) {
        return Err(StoreError::ParallelRuns);
    }
    Ok(())
}

/// Makes `conn` compile each statement once.
fn keep_statements_compiled(conn: &Connection) -> rusqlite::Result<()> {
    conn.set_prepared_statement_cache_capacity(KEPT_STATEMENTS);
    // Without this, SQLite compiles a kept statement again when another value could give it a
    // better plan, which it believes of most that sort, join or take a limit. None has one here,
    // because the store gathers no statistics to weigh a value with.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG, true)?;
    Ok(())
}

fn configure_connection(conn: &Connection) -> Result<(), StoreError> {
    keep_statements_compiled(conn)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;",
    )?;
    Ok(())
}

impl EventStore for SqliteStore {
    fn append(&self, event: &Event) -> Result<(), StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        append_event_in_tx(&tx, event)?;
        let counts = if moves_a_run(&event.body) {
            Some(count_live_and_waiting_on_conn(&tx)?)
        } else {
            None
        };
        tx.commit()?;
        if let Some((running, waiting)) = counts {
            self.run_counts.store(running, waiting);
        }
        Ok(())
    }

    fn events_for_run(&self, run: &RunId) -> Result<Vec<Event>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT seq, at_ms, actor_json, body_json
             FROM events WHERE run_id = ?1 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map([run.as_str()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq_i, at_ms, actor_json, body_json) = row?;
            let seq = Seq::new(u64::try_from(seq_i).unwrap_or(1))?;
            let actor: Actor = serde_json::from_str(&actor_json)?;
            let body = deserialize_event_body(&body_json)?;
            out.push(Event {
                run: run.clone(),
                seq,
                at: Timestamp::from_millis(at_ms),
                actor,
                body,
            });
        }
        Ok(out)
    }

    fn public_events_since(
        &self,
        since_position: u64,
        limit: u32,
    ) -> Result<Vec<PublicEventRow>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT position, at_ms, run_id, body_json
             FROM public_events WHERE position > ?1 ORDER BY position ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![
                i64::try_from(since_position).unwrap_or(i64::MAX),
                i64::from(limit)
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (pos, at_ms, run_s, body_json) = row?;
            let event: PublicEvent = serde_json::from_str(&body_json)?;
            out.push(PublicEventRow {
                position: u64::try_from(pos).unwrap_or(0),
                at: Timestamp::from_millis(at_ms),
                run: RunId::parse(run_s)?,
                event,
            });
        }
        Ok(out)
    }

    fn last_public_event(&self) -> Result<u64, StoreError> {
        let conn = self.lock()?;
        let last: Option<i64> = conn
            .prepare_cached("SELECT MAX(position) FROM public_events")?
            .query_row([], |row| row.get(0))?;
        Ok(last.and_then(|at| u64::try_from(at).ok()).unwrap_or(0))
    }

    fn list_runs(&self) -> Result<Vec<RunSummary>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT run_id, project_id, workflow, status, outcome, last_seq, created_at_ms, updated_at_ms
             FROM runs ORDER BY updated_at_ms DESC, run_id DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (run_s, proj_s, wf_s, status_s, outcome_s, last_seq, created, updated) = row?;
            out.push(RunSummary {
                run: RunId::parse(run_s)?,
                project: ProjectId::parse(proj_s)?,
                workflow: WorkflowName::parse(wf_s)?,
                status: read_status(&status_s),
                outcome: outcome_s.as_deref().and_then(parse_run_outcome),
                last_seq: u64::try_from(last_seq).unwrap_or(0),
                created_at: Timestamp::from_millis(created),
                updated_at: Timestamp::from_millis(updated),
            });
        }
        Ok(out)
    }

    fn count_places_taken(&self) -> Result<usize, StoreError> {
        let conn = self.lock()?;
        let count: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM runs WHERE holds_place")?
            .query_row([], |row| row.get(0))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    fn due_tasks(&self, now: Timestamp) -> Result<Vec<DueTask>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT h.run_id, h.seq, h.node_path, h.task_id, h.plan_seq, h.until_ms
             FROM held_tasks h JOIN runs r ON r.run_id = h.run_id
             WHERE h.until_ms <= ?1 AND r.status IN {LIVE}
             ORDER BY h.until_ms ASC, h.run_id ASC, h.seq ASC",
        ))?;
        let rows = stmt.query_map([now.as_millis()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?;
        let mut due = Vec::new();
        for row in rows {
            let (run, held, node, task, plan, until) = row?;
            due.push(DueTask {
                run: RunId::parse(run)?,
                held: Seq::new(held.unsigned_abs())?,
                task: TaskRef {
                    node: NodePath::parse(&node)?,
                    task: TaskId::parse(&task)?,
                    plan: Seq::new(plan.unsigned_abs())?,
                },
                until: Timestamp::from_millis(until),
            });
        }
        Ok(due)
    }

    fn list_open_decisions(&self) -> Result<Vec<OpenDecisionRow>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT decision_id, run_id, kind, node_path, opened_at_ms, expires_at_ms
             FROM decisions ORDER BY decision_id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<i64>>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (dec_s, run_s, kind_s, node_s, opened, expires) = row?;
            let kind: DecisionKind = match serde_json::from_str(&format!("\"{kind_s}\"")) {
                Ok(k) => k,
                Err(err) => {
                    tracing::warn!(
                        decision_id = %dec_s,
                        kind = %kind_s,
                        error = %err,
                        "skipping unreadable decisions row"
                    );
                    continue;
                }
            };
            let (Ok(decision), Ok(run), Ok(node)) = (
                DecisionId::parse(&dec_s),
                RunId::parse(&run_s),
                NodePath::parse(&node_s),
            ) else {
                tracing::warn!(
                    decision_id = %dec_s,
                    run_id = %run_s,
                    "skipping decisions row with invalid identifiers"
                );
                continue;
            };
            out.push(OpenDecisionRow {
                decision,
                run,
                kind,
                node,
                opened_at: Timestamp::from_millis(opened),
                expires_at: expires.map(Timestamp::from_millis),
            });
        }
        Ok(out)
    }

    fn decision_run_id(&self, decision: &DecisionId) -> Result<Option<RunId>, StoreError> {
        let conn = self.lock()?;
        let row: Option<String> = conn
            .prepare_cached("SELECT run_id FROM decision_runs WHERE decision_id = ?1")?
            .query_row([decision.as_str()], |r| r.get(0))
            .optional()?;
        match row {
            Some(rid) => Ok(Some(RunId::parse(rid)?)),
            None => Ok(None),
        }
    }

    fn record_object_ref(
        &self,
        owner: ObjectRefOwner,
        owner_id: &str,
        digest: &Digest,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "INSERT OR IGNORE INTO object_refs (owner_kind, owner_id, digest)
             VALUES (?1, ?2, ?3)",
        )?
        .execute(params![owner.as_str(), owner_id, digest.as_str()])?;
        Ok(())
    }

    fn referenced_objects(&self) -> Result<Vec<Digest>, StoreError> {
        let conn = self.lock()?;
        let mut stmt =
            conn.prepare_cached("SELECT DISTINCT digest FROM object_refs ORDER BY digest ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(Digest::parse(row?)?);
        }
        Ok(out)
    }

    fn get_cursor(&self, stream: &str, reader: &str) -> Result<Option<u64>, StoreError> {
        let conn = self.lock()?;
        let val: Option<i64> = conn
            .prepare_cached("SELECT cursor FROM cursors WHERE stream = ?1 AND reader = ?2")?
            .query_row(params![stream, reader], |row| row.get(0))
            .optional()?;
        Ok(val.map(|v| u64::try_from(v).unwrap_or(0)))
    }

    fn set_cursor(&self, stream: &str, reader: &str, cursor: u64) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "INSERT INTO cursors (stream, reader, cursor) VALUES (?1, ?2, ?3)
             ON CONFLICT(stream, reader) DO UPDATE SET cursor = excluded.cursor",
        )?
        .execute(params![
            stream,
            reader,
            i64::try_from(cursor).unwrap_or(i64::MAX)
        ])?;
        Ok(())
    }

    fn enqueue_outbox(&self, topic: &str, payload: &str, at: Timestamp) -> Result<i64, StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "INSERT INTO outbox (topic, payload, created_at_ms, attempts)
             VALUES (?1, ?2, ?3, 0)",
        )?
        .execute(params![topic, payload, at.as_millis()])?;
        Ok(conn.last_insert_rowid())
    }

    fn pending_outbox(&self, limit: u32) -> Result<Vec<OutboxEntry>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, topic, payload, created_at_ms, attempts
             FROM outbox ORDER BY id ASC LIMIT ?1",
        )?;
        let rows = stmt.query_map([i64::from(limit)], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, topic, payload, created_at_ms, attempts) = row?;
            out.push(OutboxEntry {
                id,
                topic,
                payload,
                created_at: Timestamp::from_millis(created_at_ms),
                attempts: u32::try_from(attempts).unwrap_or(0),
            });
        }
        Ok(out)
    }

    fn complete_outbox(&self, id: i64) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached("DELETE FROM outbox WHERE id = ?1")?
            .execute([id])?;
        Ok(())
    }

    fn rebuild_projections(&self) -> Result<(), StoreError> {
        let mut conn = self.lock()?;
        let counts = rebuild_projections_on_conn(&mut conn)?;
        self.run_counts
            .store(counts.running_runs, counts.waiting_runs);
        Ok(())
    }

    fn backup(&self, destination: &Path) -> Result<(), StoreError> {
        let Some(path) = &self.path else {
            return crate::migrations::write_private_vacuum_backup(&*self.lock()?, destination);
        };
        // The copy takes as long as the database is large, and the runs go on writing meanwhile.
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        crate::migrations::write_private_vacuum_backup(&conn, destination)
    }
}

/// Summary counts returned by [`rebuild_projections_on_conn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RebuildProjectionsCounts {
    pub running_runs: usize,
    pub waiting_runs: usize,
    pub events_replayed: usize,
}

/// Rebuilds all run-derived SQLite tables (`runs`, `run_snapshots`, `decisions`,
/// `decision_runs`, `run_open_findings`, `run_starters`, `run_external_refs`,
/// `active_worktrees`, `held_tasks`, and `run`-owned `object_refs`) transactionally from `events`
/// while preserving pre-attribution `run_starters.project_id` entries and stamping
/// `meta.projection_version = PROJECTION_VERSION`.
pub fn rebuild_projections_on_conn(
    conn: &mut Connection,
) -> Result<RebuildProjectionsCounts, StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Preserve prior non-default `run_starters.project_id` entries for historical runs
    // whose `RunCreated` event did not record `spend_project`.
    let prior_starter_projects: BTreeMap<String, String> = {
        let mut stmt = tx.prepare_cached(
            "SELECT run_id, project_id FROM run_starters
             WHERE project_id != '' AND project_id != 'default'",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut map = BTreeMap::new();
        for row in rows {
            let (rid, proj) = row?;
            map.insert(rid, proj);
        }
        map
    };

    // Empty ONLY run-derived tables, preserving ingestion and merge_queue object_refs.
    tx.execute("DELETE FROM runs", [])?;
    tx.execute("DELETE FROM run_snapshots", [])?;
    tx.execute("DELETE FROM decisions", [])?;
    tx.execute("DELETE FROM decision_runs", [])?;
    tx.execute("DELETE FROM held_tasks", [])?;
    tx.execute("DELETE FROM run_open_findings", [])?;
    tx.execute("DELETE FROM run_starters", [])?;
    tx.execute("DELETE FROM run_external_refs", [])?;
    tx.execute("DELETE FROM active_worktrees", [])?;
    tx.execute("DELETE FROM object_refs WHERE owner_kind = 'run'", [])?;

    let mut all_events: Vec<Event> = Vec::new();
    {
        let mut stmt = tx.prepare_cached(
            "SELECT run_id, seq, at_ms, actor_json, body_json
             FROM events ORDER BY run_id ASC, seq ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (run_s, seq_i, at_ms, actor_json, body_json) = row?;
            all_events.push(Event {
                run: RunId::parse(run_s)?,
                seq: Seq::new(u64::try_from(seq_i).unwrap_or(1))?,
                at: Timestamp::from_millis(at_ms),
                actor: serde_json::from_str(&actor_json)?,
                body: deserialize_event_body(&body_json)?,
            });
        }
    }

    let mut folded_by_run: BTreeMap<RunId, RunState> = BTreeMap::new();
    for ev in &all_events {
        let prev = folded_by_run.remove(&ev.run).unwrap_or_default();
        let state = fold(prev, ev);
        apply_event_to_projections(&tx, ev, || Ok(RunTurns::of(&state)))?;
        if let EventBody::RunCreated {
            spend_project: None,
            ..
        } = &ev.body
        {
            if let Some(prior_proj) = prior_starter_projects.get(ev.run.as_str()) {
                tx.prepare_cached("UPDATE run_starters SET project_id = ?2 WHERE run_id = ?1")?
                    .execute(params![ev.run.as_str(), prior_proj])?;
            }
        }
        folded_by_run.insert(ev.run.clone(), state);
    }
    let snap_ver = i64::from(PROJECTION_VERSION);
    for (run_id, state) in folded_by_run {
        let state_json = serde_json::to_string(&state)?;
        tx.execute(
            "INSERT INTO run_snapshots (run_id, seq, state_json, snapshot_version)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                run_id.as_str(),
                i64::try_from(state.last_seq).unwrap_or(0),
                state_json,
                snap_ver,
            ],
        )?;
        write_repeat_visits(&tx, &run_id, &state)?;
    }

    write_projection_version(&tx, PROJECTION_VERSION)?;
    let (running_runs, waiting_runs) = count_live_and_waiting_on_conn(&tx)?;
    let events_replayed = all_events.len();
    tx.commit()?;
    Ok(RebuildProjectionsCounts {
        running_runs,
        waiting_runs,
        events_replayed,
    })
}

pub(crate) fn deserialize_event_body(json: &str) -> Result<EventBody, StoreError> {
    match serde_json::from_str::<EventBody>(json) {
        Ok(body) => Ok(body),
        Err(_) => {
            let raw: serde_json::Value = serde_json::from_str(json)?;
            let original_kind = raw
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            Ok(EventBody::Unknown {
                original_kind,
                payload: raw,
            })
        }
    }
}

fn apply_prepared_ingest_in_tx(
    tx: &Connection,
    item: PreparedIngestItem,
) -> Result<(IncidentCheck, Vec<Event>), StoreError> {
    let res = check_or_record_incident_in_tx(tx, &item)?;
    if res == IncidentCheck::Accepted {
        append_preserialized_checked_in_tx(tx, &item.created, &item.created_ser)?;
        for (ev, ser) in item.follow_events.iter().zip(item.follow_ser.iter()) {
            append_preserialized_in_tx(tx, ev, ser)?;
        }
        if let EventBody::RunCreated { config, .. } = &item.created.body {
            check_its_place(tx, &item.created.run, false, config.limits.parallel_runs)?;
        }
        if let Some((at_ms, actor_id, method, detail_json)) = item.audit_row {
            tx.prepare_cached(
                "INSERT INTO audit (at_ms, actor_json, action, detail_json, allowed)
                 VALUES (?1, ?2, ?3, ?4, 1)",
            )?
            .execute(params![at_ms, actor_id, method, detail_json])?;
        }
        Ok((res, item.follow_events))
    } else {
        if let Some((at_ms, actor_id, method, detail_json)) = item.audit_row {
            tx.prepare_cached(
                "INSERT INTO audit (at_ms, actor_json, action, detail_json, allowed)
                 VALUES (?1, ?2, ?3, ?4, 1)",
            )?
            .execute(params![at_ms, actor_id, method, detail_json])?;
        }
        Ok((res, Vec::new()))
    }
}

fn check_or_record_incident_in_tx(
    tx: &Connection,
    item: &PreparedIngestItem,
) -> Result<IncidentCheck, StoreError> {
    let [fingerprint, project, workspace, workflow, words] = incident_columns(&item.key);
    let known = |row: &rusqlite::Row<'_>| -> rusqlite::Result<(String, String, i64)> {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    };
    // No key is `NULL`, which equals nothing.
    let before = tx
        .prepare_cached(
            "SELECT q.run_id, r.workflow, q.nth
             FROM incident_requests q JOIN runs r ON r.run_id = q.run_id
             WHERE q.request_key = ?1 AND q.fingerprint = ?2 AND q.project_id = ?3
               AND q.workspace = ?4 AND q.workflow = ?5 AND q.words = ?6",
        )?
        .query_row(
            params![
                item.request_key,
                fingerprint,
                project,
                workspace,
                workflow,
                words
            ],
            known,
        )
        .optional()?;
    if let Some((run, workflow, nth)) = before {
        return IncidentCheck::nth_of(&run, workflow, nth);
    }
    let found = tx
        .prepare_cached(
            "UPDATE incidents
             SET occurrence_count = occurrence_count + 1
             WHERE fingerprint = ?1 AND project_id = ?2 AND workspace = ?3 AND workflow = ?4
               AND words = ?5
               AND EXISTS (
                   SELECT 1 FROM runs r WHERE r.run_id = incidents.active_run_id
                     AND (r.status IN ('running', 'waiting', 'held', 'stopped')
                          OR CASE WHEN ?7 IS NULL THEN incidents.cooldown_until_ms > ?6
                                  ELSE r.created_at_ms > ?7 END))
             RETURNING active_run_id,
                       (SELECT r.workflow FROM runs r WHERE r.run_id = incidents.active_run_id),
                       occurrence_count",
        )?
        .query_row(
            params![
                fingerprint,
                project,
                workspace,
                workflow,
                words,
                item.now_ms,
                item.cooldown.held_if_started_after_ms(item.now_ms),
            ],
            known,
        )
        .optional()?;
    if found.is_none() {
        tx.prepare_cached(
            "INSERT INTO incidents (fingerprint, project_id, workspace, workflow, words,
                                    active_run_id, cooldown_until_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (fingerprint, project_id, workspace, workflow, words) DO UPDATE
             SET active_run_id = excluded.active_run_id,
                 occurrence_count = 1,
                 cooldown_until_ms = excluded.cooldown_until_ms",
        )?
        .execute(params![
            fingerprint,
            project,
            workspace,
            workflow,
            words,
            item.created.run.as_str(),
            item.now_ms.saturating_add(item.cooldown.given_ms()),
        ])?;
    }
    if let Some(request) = &item.request_key {
        let its_own = (item.created.run.as_str(), 1);
        let (run, nth) = found.as_ref().map_or(its_own, |(run, _, nth)| (run, *nth));
        tx.prepare_cached(
            "INSERT INTO incident_requests (request_key, fingerprint, project_id, workspace,
                                            workflow, words, run_id, nth)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?
        .execute(params![
            request,
            fingerprint,
            project,
            workspace,
            workflow,
            words,
            run,
            nth
        ])?;
    }
    match found {
        Some((run, workflow, nth)) => IncidentCheck::nth_of(&run, workflow, nth),
        None => Ok(IncidentCheck::Accepted),
    }
}

pub(crate) struct SerializedEvent {
    actor_json: String,
    body_json: String,
    public_event: Option<(&'static str, String)>,
}

impl SerializedEvent {
    fn from_event(event: &Event) -> Result<Self, StoreError> {
        let actor_json = serde_json::to_string(&event.actor)?;
        let body_json = serde_json::to_string(&event.body)?;
        let public_event = match event.body.to_public_event() {
            Some(pub_ev) => Some((pub_ev.kind_name(), serde_json::to_string(&pub_ev)?)),
            None => None,
        };
        Ok(Self {
            actor_json,
            body_json,
            public_event,
        })
    }
}

fn append_event_in_tx(tx: &Connection, event: &Event) -> Result<(), StoreError> {
    let ser = SerializedEvent::from_event(event)?;
    append_preserialized_checked_in_tx(tx, event, &ser)
}

fn append_preserialized_checked_in_tx(
    tx: &Connection,
    event: &Event,
    ser: &SerializedEvent,
) -> Result<(), StoreError> {
    // Check existing run state (enforce gap-free seq and forbid appends to finished/closed runs).
    let existing: Option<(String, i64)> = tx
        .prepare_cached("SELECT status, last_seq FROM runs WHERE run_id = ?1")?
        .query_row([event.run.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;

    let expected_seq = match existing {
        Some((status_s, last_seq)) => {
            if status_s == "finished" || status_s == "closed" {
                return Err(StoreError::RunFinalized {
                    run: event.run.clone(),
                });
            }
            u64::try_from(last_seq).unwrap_or(0).saturating_add(1)
        }
        None => 1,
    };
    if event.seq.get() != expected_seq {
        return Err(StoreError::SequenceMismatch {
            run: event.run.clone(),
            expected: expected_seq,
            got: event.seq.get(),
        });
    }
    if expected_seq == 1 && !matches!(event.body, EventBody::RunCreated { .. }) {
        return Err(StoreError::SequenceMismatch {
            run: event.run.clone(),
            expected: 0,
            got: event.seq.get(),
        });
    }
    append_preserialized_in_tx(tx, event, ser)
}

fn append_event_unchecked_in_tx(tx: &Connection, event: &Event) -> Result<(), StoreError> {
    let ser = SerializedEvent::from_event(event)?;
    append_preserialized_in_tx(tx, event, &ser)
}

fn append_preserialized_in_tx(
    tx: &Connection,
    event: &Event,
    ser: &SerializedEvent,
) -> Result<(), StoreError> {
    tx.prepare_cached(
        "INSERT INTO events (run_id, seq, at_ms, kind, actor_json, body_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        event.run.as_str(),
        i64::try_from(event.seq.get()).unwrap_or(i64::MAX),
        event.at.as_millis(),
        event.body.kind_name(),
        &ser.actor_json,
        &ser.body_json,
    ])?;

    // Only live terminal appends fence leases. Projection rebuilds replay history.
    if matches!(
        event.body,
        EventBody::RunFinished { .. } | EventBody::RunClosed
    ) {
        let run = &event.run;
        tx.prepare_cached("UPDATE worker_leases SET active = 0 WHERE run_id = ?1 AND active = 1")?
            .execute([run.as_str()])?;
        tx.prepare_cached("DELETE FROM worker_queue WHERE run_id = ?1")?
            .execute([run.as_str()])?;
    }
    if let Some((pub_kind, ref pub_json)) = ser.public_event {
        crate::server_state::append_public_event_in_tx(
            tx,
            event.at.as_millis(),
            pub_kind,
            event.run.as_str(),
            pub_json,
        )?;
    }

    apply_event_to_projections(tx, event, || turns_with(tx, event))?;
    if RepeatVisits::may_rise_with(&event.body) {
        let state = crate::server_state::run_state(tx, &event.run)?;
        write_repeat_visits(tx, &event.run, &state)?;
    }
    Ok(())
}

/// Only the visits before one say whether it repeats, so the count comes from the state of the run
/// and never from one event.
fn write_repeat_visits(tx: &Connection, run: &RunId, state: &RunState) -> Result<(), StoreError> {
    let repeats = state.visits.repeats();
    tx.prepare_cached(
        "UPDATE runs SET repeat_visits_after_failure = ?2, repeat_visits_sent_back = ?3
         WHERE run_id = ?1",
    )?
    .execute(params![
        run.as_str(),
        repeats.after_failure,
        repeats.sent_back
    ])?;
    Ok(())
}

/// What the turns of the run of `event` say once it is in the log.
fn turns_with(tx: &Connection, event: &Event) -> Result<RunTurns, StoreError> {
    let before: Option<String> = tx
        .prepare_cached("SELECT turns_json FROM runs WHERE run_id = ?1")?
        .query_row([event.run.as_str()], |row| row.get(0))
        .optional()?
        .flatten();
    let before = match before {
        Some(json) => serde_json::from_str(&json)?,
        None => RunTurns::default(),
    };
    Ok(before.then(event))
}

/// `turns` answers what the turns of the run say once `event` is in its log. Only the start and
/// the end of a turn ask.
fn apply_event_to_projections(
    tx: &Connection,
    event: &Event,
    turns: impl FnOnce() -> Result<RunTurns, StoreError>,
) -> Result<(), StoreError> {
    let run_id = event.run.as_str();
    let seq = i64::try_from(event.seq.get()).unwrap_or(i64::MAX);
    let at_ms = event.at.as_millis();

    if matches!(
        event.body,
        EventBody::TurnStarted { .. } | EventBody::TurnFinished { .. }
    ) {
        let turns = turns()?;
        let [cost_micros, tokens, unpriced_tokens, input_tokens, cache_read_tokens] =
            turns.columns();
        tx.prepare_cached(
            "UPDATE runs SET cost_micros = ?2, tokens = ?3, unpriced_tokens = ?4,
             input_tokens = ?5, cache_read_tokens = ?6, turns_json = ?7 WHERE run_id = ?1",
        )?
        .execute(params![
            run_id,
            cost_micros,
            tokens,
            unpriced_tokens,
            input_tokens,
            cache_read_tokens,
            serde_json::to_string(&turns)?,
        ])?;
    }

    if let Some(external_ref) = event.body.external_ref() {
        tx.prepare_cached(
            "INSERT OR IGNORE INTO run_external_refs (external_ref, run_id) VALUES (?1, ?2)",
        )?
        .execute([external_ref, run_id])?;
    }
    match &event.body {
        EventBody::RunCreated {
            project,
            workflow,
            spend_project,
            ..
        } => {
            tx.prepare_cached(
                "INSERT INTO runs (run_id, project_id, workflow, status, outcome, last_seq, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, 'running', NULL, ?4, ?5, ?5)",
            )?
            .execute(params![run_id, project.as_str(), workflow.as_str(), seq, at_ms])?;
            let starter_project = spend_project
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("default");
            crate::server_state::record_run_starter_in_conn(
                tx,
                run_id,
                &event.actor.id,
                starter_project,
                at_ms,
            )?;
            for digest in event_digests(&event.body) {
                insert_run_object_ref(tx, run_id, digest)?;
            }
        }
        EventBody::RunStopped { .. } => {
            tx.prepare_cached(
                "UPDATE runs SET status = 'stopped', last_seq = ?2, updated_at_ms = ?3 WHERE run_id = ?1",
            )?
            .execute(params![run_id, seq, at_ms])?;
        }
        EventBody::RunResumed { .. } => {
            let open_cnt: i64 = tx
                .prepare_cached("SELECT COUNT(*) FROM decisions WHERE run_id = ?1")?
                .query_row([run_id], |r| r.get(0))?;
            let status = if open_cnt == 0 { "running" } else { "waiting" };
            tx.prepare_cached(
                "UPDATE runs SET status = ?2, last_seq = ?3, updated_at_ms = ?4 WHERE run_id = ?1",
            )?
            .execute(params![run_id, status, seq, at_ms])?;
        }
        EventBody::RunFinished { outcome, receipt } => {
            let outcome_s = match outcome {
                RunOutcome::Delivered => "delivered",
                RunOutcome::NoChanges => "no_changes",
            };
            tx.prepare_cached(
                "UPDATE runs SET status = 'finished', outcome = ?2, last_seq = ?3, updated_at_ms = ?4 WHERE run_id = ?1",
            )?
            .execute(params![run_id, outcome_s, seq, at_ms])?;
            tx.prepare_cached("DELETE FROM decisions WHERE run_id = ?1")?
                .execute([run_id])?;
            tx.prepare_cached("DELETE FROM active_worktrees WHERE run_id = ?1")?
                .execute([run_id])?;
            insert_run_object_ref(tx, run_id, receipt)?;
        }
        EventBody::RunClosed => {
            tx.prepare_cached(
                "UPDATE runs SET status = 'closed', last_seq = ?2, updated_at_ms = ?3 WHERE run_id = ?1",
            )?
            .execute(params![run_id, seq, at_ms])?;
            tx.prepare_cached("DELETE FROM decisions WHERE run_id = ?1")?
                .execute([run_id])?;
            tx.prepare_cached("DELETE FROM active_worktrees WHERE run_id = ?1")?
                .execute([run_id])?;
        }
        EventBody::TreeLeased { tree, .. } => {
            tx.prepare_cached(
                "INSERT OR REPLACE INTO active_worktrees (worktree_rel_path, run_id)
                 VALUES (?1, ?2)",
            )?
            .execute(params![tree, run_id])?;
            tx.prepare_cached(
                "UPDATE runs SET last_seq = ?2, updated_at_ms = ?3 WHERE run_id = ?1",
            )?
            .execute(params![run_id, seq, at_ms])?;
        }
        EventBody::DecisionOpened {
            decision,
            decision_kind,
            node,
            expires_at,
            ..
        } => {
            let kind_s = serde_json::to_string(decision_kind)?
                .trim_matches('"')
                .to_string();
            tx.prepare_cached(
                "INSERT INTO decisions (decision_id, run_id, kind, node_path, opened_at_ms, expires_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                decision.as_str(),
                run_id,
                kind_s,
                node.as_str(),
                at_ms,
                expires_at.map(Timestamp::as_millis),
            ])?;
            tx.prepare_cached(
                "INSERT OR REPLACE INTO decision_runs (decision_id, run_id) VALUES (?1, ?2)",
            )?
            .execute(params![decision.as_str(), run_id])?;
            let is_untrusted_gate = i64::from(u8::from(
                node.as_str() == yunta_domain::ingestion::UNTRUSTED_ENTRY_NODE_PATH,
            ));
            tx.prepare_cached(
                "UPDATE runs SET status = CASE WHEN status = 'running' THEN 'waiting' ELSE status END,
                 untrusted_gated = CASE WHEN ?4 != 0 THEN 1 ELSE untrusted_gated END,
                 last_seq = ?2, updated_at_ms = ?3 WHERE run_id = ?1",
            )?
            .execute(params![run_id, seq, at_ms, is_untrusted_gate])?;
        }
        EventBody::DecisionResolved { decision, text, .. } => {
            tx.prepare_cached("DELETE FROM decisions WHERE decision_id = ?1")?
                .execute([decision.as_str()])?;
            let open_cnt: i64 = tx
                .prepare_cached("SELECT COUNT(*) FROM decisions WHERE run_id = ?1")?
                .query_row([run_id], |r| r.get(0))?;
            let next_status = if open_cnt == 0 { "running" } else { "waiting" };
            tx.prepare_cached(
                "UPDATE runs SET status = CASE WHEN status = 'waiting' THEN ?2 ELSE status END,
                 last_seq = ?3, updated_at_ms = ?4 WHERE run_id = ?1",
            )?
            .execute(params![run_id, next_status, seq, at_ms])?;
            if let Some(d) = text {
                insert_run_object_ref(tx, run_id, d)?;
            }
        }
        EventBody::EngineFault { .. } => {
            tx.prepare_cached(
                "UPDATE runs SET status = 'stopped', engine_faults = engine_faults + 1,
                 last_seq = ?2, updated_at_ms = ?3 WHERE run_id = ?1",
            )?
            .execute(params![run_id, seq, at_ms])?;
        }
        EventBody::FindingPosted { id, .. } => {
            tx.prepare_cached(
                "INSERT OR IGNORE INTO run_open_findings (run_id, finding_id) VALUES (?1, ?2)",
            )?
            .execute(params![run_id, id.as_str()])?;
            tx.prepare_cached(
                "UPDATE runs SET open_findings = (SELECT COUNT(*) FROM run_open_findings WHERE run_id = ?1),
                 last_seq = ?2, updated_at_ms = ?3 WHERE run_id = ?1",
            )?
            .execute(params![run_id, seq, at_ms])?;
            for digest in event_digests(&event.body) {
                insert_run_object_ref(tx, run_id, digest)?;
            }
        }
        EventBody::FindingWithdrawn { id, .. } | EventBody::FindingSettled { id, .. } => {
            tx.prepare_cached(
                "DELETE FROM run_open_findings WHERE run_id = ?1 AND finding_id = ?2",
            )?
            .execute(params![run_id, id.as_str()])?;
            tx.prepare_cached(
                "UPDATE runs SET open_findings = (SELECT COUNT(*) FROM run_open_findings WHERE run_id = ?1),
                 last_seq = ?2, updated_at_ms = ?3 WHERE run_id = ?1",
            )?
            .execute(params![run_id, seq, at_ms])?;
            for digest in event_digests(&event.body) {
                insert_run_object_ref(tx, run_id, digest)?;
            }
        }
        // A run is confined while every session it opens runs in the OS sandbox.
        EventBody::SessionOpened { launch, .. }
            if launch.sandbox == yunta_domain::launch::SandboxBackend::External =>
        {
            tx.prepare_cached(
                "UPDATE runs SET confined = 0, last_seq = ?2, updated_at_ms = ?3 WHERE run_id = ?1",
            )?
            .execute(params![run_id, seq, at_ms])?;
        }
        other => {
            tx.prepare_cached(
                "UPDATE runs SET last_seq = ?2, updated_at_ms = ?3 WHERE run_id = ?1",
            )?
            .execute(params![run_id, seq, at_ms])?;
            for digest in event_digests(other) {
                insert_run_object_ref(tx, run_id, digest)?;
            }
        }
    }
    if moves_a_run(&event.body) {
        write_how_it_goes_on(tx, event)?;
    }
    Ok(())
}

/// Writes whether the run holds a place after `event`. While a step of it waits, the rest and the
/// status come from the fold too: a question about a step stops nothing, and what works beside it
/// decides the rest.
fn write_how_it_goes_on(tx: &Connection, event: &Event) -> Result<(), StoreError> {
    let run_id = event.run.as_str();
    let folds = needs_the_fold(&event.body)
        || tx
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM runs WHERE run_id = ?1 AND step_waits)")?
            .query_row([run_id], |row| row.get(0))?;
    if !folds {
        tx.prepare_cached("UPDATE runs SET holds_place = (status = 'running') WHERE run_id = ?1")?
            .execute([run_id])?;
        return Ok(());
    }
    let state = fold_what_moves_it(tx, event)?;
    tx.prepare_cached(
        "UPDATE runs SET status = ?2, holds_place = ?3, step_waits = ?4 WHERE run_id = ?1",
    )?
    .execute(params![
        run_id,
        state.status.as_str(),
        state.holds_place(),
        a_step_waits(&state)
    ])?;
    tx.prepare_cached("DELETE FROM held_tasks WHERE run_id = ?1")?
        .execute([run_id])?;
    for held in HeldColumns::of(&state) {
        tx.prepare_cached(
            "INSERT INTO held_tasks (run_id, seq, node_path, task_id, plan_seq, until_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?
        .execute(params![
            run_id,
            held.seq,
            held.node,
            held.task,
            held.plan,
            held.until_ms
        ])?;
    }
    Ok(())
}

/// The run after `event`, from the events that move one. A rebuild reads events past this one.
fn fold_what_moves_it(tx: &Connection, event: &Event) -> Result<RunState, StoreError> {
    let mut stmt = tx.prepare_cached(&format!(
        "SELECT seq, body_json FROM events
         WHERE run_id = ?1 AND seq <= ?2 AND kind IN ('{}') ORDER BY seq",
        MOVES_A_RUN.join("', '")
    ))?;
    let last = i64::try_from(event.seq.get()).unwrap_or(i64::MAX);
    let rows = stmt.query_map(params![event.run.as_str(), last], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut state = RunState::default();
    for row in rows {
        let (seq, body) = row?;
        let moved = Event {
            seq: Seq::new(seq.unsigned_abs())?,
            body: deserialize_event_body(&body)?,
            ..event.clone()
        };
        state = fold(state, &moved);
    }
    Ok(state)
}

fn insert_run_object_ref(tx: &Connection, run_id: &str, digest: &Digest) -> Result<(), StoreError> {
    tx.prepare_cached(
        "INSERT OR IGNORE INTO object_refs (owner_kind, owner_id, digest)
         VALUES ('run', ?1, ?2)",
    )?
    .execute(params![run_id, digest.as_str()])?;
    Ok(())
}

pub(crate) fn event_digests(body: &EventBody) -> Vec<&Digest> {
    let mut out = Vec::new();
    match body {
        EventBody::RunCreated {
            workflow_digest,
            project_config_blob,
            ..
        } => {
            out.push(workflow_digest);
            if let Some(d) = project_config_blob {
                out.push(d);
            }
        }
        EventBody::CallEntered {
            workflow_digest,
            input_documents,
            prompt_files,
            ..
        } => {
            out.push(workflow_digest);
            for doc in input_documents.values() {
                out.push(&doc.digest);
            }
            for d in prompt_files.values() {
                out.push(d);
            }
        }
        EventBody::RunFinished { receipt, .. } | EventBody::PullRequestOpened { receipt, .. } => {
            out.push(receipt);
        }
        EventBody::NodeStarted {
            reads,
            run_changed_digest,
            ..
        } => {
            for r in reads {
                out.push(&r.digest);
            }
            if let Some(d) = run_changed_digest {
                out.push(d);
            }
        }
        EventBody::NodeFailed {
            failure:
                yunta_domain::event::Failure::Command {
                    output: Some(d), ..
                },
            ..
        } => out.push(d),
        EventBody::NodeFailed { .. } => {}
        EventBody::TurnStarted {
            carried_messages, ..
        } => {
            for d in carried_messages {
                out.push(d);
            }
        }
        EventBody::DocumentAccepted { digest, .. } => {
            out.push(digest);
        }
        EventBody::CheckpointSaved { digest, refs } => {
            out.push(digest);
            for sub in refs {
                out.push(sub);
            }
        }
        EventBody::CriteriaJudged { results, .. } | EventBody::DeliveryJudged { results, .. } => {
            for r in results {
                if let Some(ref d) = r.output {
                    out.push(d);
                }
            }
        }
        EventBody::MessageAccepted { text, .. }
        | EventBody::FindingAnswered { answer: text, .. }
        | EventBody::NoteAnswered { text, .. }
        | EventBody::ChangeRecorded { change: text, .. } => out.push(text),
        EventBody::DecisionNoted { text: Some(d), .. }
        | EventBody::DecisionResolved { text: Some(d), .. }
        | EventBody::PullRequestChanged {
            receipt: Some(d), ..
        } => out.push(d),
        EventBody::KnowledgeConsulted {
            query_digest,
            result_digest,
            ..
        } => {
            out.push(query_digest);
            out.push(result_digest);
        }
        EventBody::TaskClosed {
            plan_digest,
            spec_digest,
            ..
        }
        | EventBody::CriterionContested {
            plan_digest,
            spec_digest,
            ..
        } => {
            if let Some(d) = plan_digest {
                out.push(d);
            }
            if let Some(d) = spec_digest {
                out.push(d);
            }
        }
        EventBody::RunStopped { .. }
        | EventBody::RunFollows { .. }
        | EventBody::RunLinked { .. }
        | EventBody::RunResumed { .. }
        | EventBody::RunClosed
        | EventBody::GrantRecorded { .. }
        | EventBody::AgentProfileRebound { .. }
        | EventBody::ModelPicked { .. }
        | EventBody::NodeFinished { .. }
        | EventBody::NodeRouted { .. }
        | EventBody::SessionOpened { .. }
        | EventBody::ReviewCompleted { .. }
        | EventBody::SessionModelResolved { .. }
        | EventBody::TurnFinished { .. }
        | EventBody::SessionClosed { .. }
        | EventBody::SessionLost { .. }
        | EventBody::CapabilityDegraded { .. }
        | EventBody::ToolRefused { .. }
        | EventBody::TaskStarted { .. }
        | EventBody::TaskHeld { .. }
        | EventBody::TaskLeftOut { .. }
        | EventBody::TasksRested { .. }
        | EventBody::TasksTakenUp { .. }
        | EventBody::JudgmentStarted { .. }
        | EventBody::ContestResolved { .. }
        | EventBody::OutsideAsked { .. }
        | EventBody::OutsideDecided { .. }
        | EventBody::TreeAudited { .. }
        | EventBody::FindingPosted { .. }
        | EventBody::FindingUpdated { .. }
        | EventBody::FindingWithdrawn { .. }
        | EventBody::FindingSettled { .. }
        | EventBody::DecisionOpened { .. }
        | EventBody::DecisionNoted { text: None, .. }
        | EventBody::DecisionResolved { text: None, .. }
        | EventBody::TreeLeased { .. }
        | EventBody::TreeReleased { .. }
        | EventBody::BranchBound { .. }
        | EventBody::BranchRebound { .. }
        | EventBody::CommitRecorded { .. }
        | EventBody::TestAnswered { .. }
        | EventBody::WorkerLeased { .. }
        | EventBody::WorkerReleased { .. }
        | EventBody::WorkerLost { .. }
        | EventBody::WorkerInterruptionRecorded { .. }
        | EventBody::WorkerRetryConsumed { .. }
        | EventBody::EnvironmentProvisioned { .. }
        | EventBody::EnvironmentReleased { .. }
        | EventBody::FlakeDiagnosed { .. }
        | EventBody::PullRequestChanged { receipt: None, .. }
        | EventBody::PullRequestObserved { .. }
        | EventBody::HookStarted { .. }
        | EventBody::HookRan { .. }
        | EventBody::HostSuspended { .. }
        | EventBody::DeadlineReached { .. }
        | EventBody::EngineFault { .. }
        | EventBody::Unknown { .. } => {}
    }
    out
}

fn parse_run_outcome(s: &str) -> Option<RunOutcome> {
    match s {
        "delivered" => Some(RunOutcome::Delivered),
        "no_changes" => Some(RunOutcome::NoChanges),
        _ => None,
    }
}

/// Uses up the delivery that brings what `tx` writes, before anything is checked of its run: an
/// order sent again hears that it was applied, whatever became of the run since.
fn use_delivery_in(tx: &Connection, key: Option<&str>, at: Timestamp) -> Result<(), StoreError> {
    if let Some(key) = key {
        if tx.execute(
            "INSERT OR IGNORE INTO delegated_approvals (webhook_event_id,at_ms) VALUES (?1,?2)",
            params![key, at.as_millis()],
        )? == 0
        {
            return Err(StoreError::DeliveryUsed);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::document::DocumentKind;
    use yunta_domain::event::{DecisionOption, DecisionResolutionHow, RunStatus};
    use yunta_domain::id::{OptionId, OutputName};

    /// Reached by: `crates/store/src/migrations.rs`
    #[test]
    fn deleting_a_run_covers_every_table_that_names_one() {
        let store = SqliteStore::open_in_memory().unwrap();
        let conn = store.lock().unwrap();
        let tables: Vec<String> = conn
            .prepare(
                "SELECT t.name FROM sqlite_schema t JOIN pragma_table_info(t.name) c
                 WHERE t.type = 'table' AND c.name = 'run_id'",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        crate::traits::assert_every_table_of_a_run_is_deleted(&tables, DELETED_WITH_RUN);
    }

    #[test]
    fn metrics_count_matching_rows_in_each_scope_and_return_zero_for_empty_windows() {
        use yunta_domain::metrics::{FlowMetrics, HarnessHealthMetrics};

        let store = SqliteStore::open_in_memory().unwrap();
        store
            .lock()
            .unwrap()
            .execute_batch(
                "INSERT INTO runs (run_id, project_id, workflow, status, outcome, last_seq,
                               created_at_ms, updated_at_ms, confined, untrusted_gated) VALUES
                ('a', 'shop', 'build', 'running', NULL, 1, 10, 10, 0, 0),
                ('b', 'shop', 'build', 'waiting', NULL, 2, 11, 11, 1, 1),
                ('c', 'shop', 'build', 'finished', 'delivered', 3, 12, 18, 1, 0),
                ('d', 'shop', 'build', 'finished', NULL, 3, 13, 15, 1, 0),
                ('e', 'docs', 'build', 'running', NULL, 1, 20, 20, 0, 0);",
            )
            .unwrap();
        store.upsert_flaky_test("shop", "held", 11, true).unwrap();
        store
            .upsert_flaky_test("shop", "observed", 12, false)
            .unwrap();

        for project in [None, Some("shop")] {
            let report = store
                .compute_metrics_summary_for_project_window(project, Some(10), Some(20))
                .unwrap();
            assert_eq!(
                report.flow.unwrap(),
                FlowMetrics {
                    total_runs: 4,
                    running_runs: 1,
                    waiting_runs: 1,
                    finished_runs: 2,
                    delivered_runs: 1,
                    median_duration_ms: 4,
                }
            );
            let health = report.harness_health.unwrap();
            assert_eq!((health.confined_runs, health.untrusted_gated_runs), (3, 1));
            assert_eq!(report.quality_rework.unwrap().quarantined_flaky_tests, 1);
            let empty = store
                .compute_metrics_summary_for_project_window(project, Some(0), Some(10))
                .unwrap();
            assert_eq!(empty.flow.unwrap(), FlowMetrics::default());
            assert_eq!(
                empty.harness_health.unwrap(),
                HarnessHealthMetrics::default()
            );
            assert_eq!(empty.quality_rework.unwrap().quarantined_flaky_tests, 0);
        }
        let shop = store
            .compute_metrics_summary_for_project(Some("shop"))
            .unwrap();
        assert_eq!(shop.flow.unwrap().running_runs, 1);
        assert_eq!(
            store
                .compute_metrics_summary()
                .unwrap()
                .flow
                .unwrap()
                .running_runs,
            2
        );
    }

    #[test]
    fn rebuild_matches_live_tables_and_preserves_non_run_object_refs() {
        let store = SqliteStore::open_in_memory().unwrap();
        let run = RunId::example();
        let wf_digest = Digest::of_bytes(b"workflow");
        let doc_digest = Digest::of_bytes(b"plan-doc");
        let ing_digest = Digest::of_bytes(b"attachment");
        let mq_digest = Digest::of_bytes(b"rejudgment-receipt");

        // Pre-run ingestion root and post-finish merge_queue root.
        store
            .record_object_ref(ObjectRefOwner::Ingestion, "item-1", &ing_digest)
            .unwrap();
        store
            .record_object_ref(ObjectRefOwner::MergeQueue, "mq-1", &mq_digest)
            .unwrap();

        let dec_id = DecisionId::example();
        let events = vec![
            Event {
                run: run.clone(),
                seq: Seq::new(1).unwrap(),
                at: Timestamp::from_millis(1000),
                actor: Actor::engine(),
                body: EventBody::RunCreated {
                    target: None,
                    project: ProjectId::example(),
                    workflow: WorkflowName::example(),
                    workflow_digest: wf_digest.clone(),
                    config: Box::default(),
                    base_sha: "abc".to_string(),
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                    spend_project: None,
                    ask_always: false,
                    agent_profile_overrides: BTreeMap::new(),
                    models: Default::default(),
                    merge_repair_item_id: None,
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    project_config_blob: None,
                    remote_caller: false,
                },
            },
            Event {
                run: run.clone(),
                seq: Seq::new(2).unwrap(),
                at: Timestamp::from_millis(2000),
                actor: Actor::engine(),
                body: EventBody::DocumentAccepted {
                    node: NodePath::parse("plan").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: doc_digest.clone(),
                    session: None,
                    origin_seq: None,
                },
            },
            Event {
                run: run.clone(),
                seq: Seq::new(3).unwrap(),
                at: Timestamp::from_millis(3000),
                actor: Actor::engine(),
                body: EventBody::DecisionOpened {
                    decision: dec_id.clone(),
                    decision_kind: DecisionKind::Gate,
                    node: NodePath::parse("approve").unwrap(),
                    menu: vec![DecisionOption {
                        id: OptionId::example(),
                        label: "Approve".to_string(),
                        offered: true,
                        withheld_reason: None,
                        to: None,
                    }],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            },
        ];

        for ev in &events {
            store.append(ev).unwrap();
        }

        let live_runs = store.list_runs().unwrap();
        let live_decisions = store.list_open_decisions().unwrap();
        let live_refs = store.referenced_objects().unwrap();
        assert_eq!(live_runs.len(), 1);
        assert_eq!(live_runs[0].status, RunStatus::Waiting);
        assert_eq!(live_decisions.len(), 1);
        assert_eq!(live_refs.len(), 4);

        // Rebuild and verify bit-for-bit identical derived tables AND preserved non-run roots.
        store.rebuild_projections().unwrap();
        assert_eq!(store.list_runs().unwrap(), live_runs);
        assert_eq!(store.list_open_decisions().unwrap(), live_decisions);
        assert_eq!(store.referenced_objects().unwrap(), live_refs);

        // Resolve decision and finish run; further appends must fail.
        store
            .append(&Event {
                run: run.clone(),
                seq: Seq::new(4).unwrap(),
                at: Timestamp::from_millis(4000),
                actor: Actor::person("alice", yunta_domain::event::Surface::Cli),
                body: EventBody::DecisionResolved {
                    decision: dec_id,
                    option: OptionId::example(),
                    text: None,
                    checked_revision: None,
                    how: DecisionResolutionHow::Person,
                    outside_plan: None,
                },
            })
            .unwrap();
        store
            .append(&Event {
                run: run.clone(),
                seq: Seq::new(5).unwrap(),
                at: Timestamp::from_millis(5000),
                actor: Actor::engine(),
                body: EventBody::RunFinished {
                    outcome: RunOutcome::Delivered,
                    receipt: Digest::example(),
                },
            })
            .unwrap();

        let err = store
            .append(&Event {
                run: run.clone(),
                seq: Seq::new(6).unwrap(),
                at: Timestamp::from_millis(6000),
                actor: Actor::engine(),
                body: EventBody::RunClosed,
            })
            .unwrap_err();
        assert!(matches!(err, StoreError::RunFinalized { .. }));

        // Verify outbox, cursors, and public events.
        let pubs = store.public_events_since(0, 50).unwrap();
        assert_eq!(pubs.len(), 4);
        assert_eq!(pubs[0].position, 1);
        assert_eq!(store.last_public_event().unwrap(), pubs[3].position);
        assert_eq!(store.get_cursor("public_events", "tracker").unwrap(), None);
        store
            .set_cursor("public_events", "tracker", pubs[3].position)
            .unwrap();
        assert_eq!(
            store.get_cursor("public_events", "tracker").unwrap(),
            Some(4)
        );

        let oid = store
            .enqueue_outbox("pr.opened", "{}", Timestamp::from_millis(7000))
            .unwrap();
        assert_eq!(store.pending_outbox(10).unwrap().len(), 1);
        store.complete_outbox(oid).unwrap();
        assert!(store.pending_outbox(10).unwrap().is_empty());
    }

    #[test]
    fn a_backup_leaves_the_store_free_to_write() {
        /// How long a backup may take here: a green test takes no time, and a red one ends.
        const ENDS_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(SqliteStore::open(dir.path().join("yunta.db")).unwrap());
        store.set_cursor("public_events", "tracker", 7).unwrap();
        let writer = store.lock().unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        writer
            .execute(
                "UPDATE meta SET value = '999' WHERE key = 'schema_version'",
                [],
            )
            .unwrap();

        let (tell, told) = std::sync::mpsc::channel();
        let copy = dir.path().join("backup.db");
        std::thread::spawn({
            let (store, copy) = (Arc::clone(&store), copy.clone());
            move || tell.send(store.backup(&copy))
        });
        told.recv_timeout(ENDS_WITHIN)
            .expect("a backup waited for whoever writes")
            .unwrap();
        writer.execute_batch("ROLLBACK").unwrap();

        let copy = SqliteStore::open(copy).expect("a copy holds what was committed");
        assert_eq!(
            copy.get_cursor("public_events", "tracker").unwrap(),
            Some(7)
        );
    }

    #[test]
    fn newer_database_version_refuses_to_open_and_backup_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("yunta.db");
        let store = SqliteStore::open(&db_path).unwrap();
        let backup_path = dir.path().join("backup.db");
        store.backup(&backup_path).unwrap();
        assert!(backup_path.is_file());
        drop(store);

        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE meta SET value = '999' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        drop(conn);

        let err = SqliteStore::open(&db_path).err().unwrap();
        assert!(matches!(
            err,
            StoreError::NewerDatabase {
                found: 999,
                supported: crate::migrations::SCHEMA_VERSION
            }
        ));
    }

    fn run_of_an_item(run: &RunId, seq: u64) -> Event {
        Event {
            run: run.clone(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(1_700_000_000_000),
            actor: Actor::person("alice", yunta_domain::event::Surface::Bridge),
            body: EventBody::RunCreated {
                target: None,
                project: ProjectId::example(),
                workflow: WorkflowName::example(),
                workflow_digest: Digest::of_bytes(b"wf"),
                config: Box::default(),
                base_sha: "abc123".to_string(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: Some("fp-shared".to_string()),
                effective_level: Some(1),
                spend_project: None,
                ask_always: false,
                agent_profile_overrides: BTreeMap::new(),
                models: Default::default(),
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
            },
        }
    }

    fn question_about_an_item(decision: DecisionId) -> (Actor, EventBody) {
        let question = EventBody::DecisionOpened {
            decision,
            decision_kind: DecisionKind::Gate,
            node: NodePath::parse("gate-entry").unwrap(),
            menu: vec![DecisionOption {
                id: OptionId::example(),
                label: "Approve".to_string(),
                offered: true,
                withheld_reason: None,
                to: None,
            }],
            commit: Some("abc123".to_string()),
            expires_at: None,
            parked_session: None,
            discarded_auto: None,
            allowed_approvers: None,
            about: None,
        };
        (Actor::engine(), question)
    }

    /// Item `nth` from outside, whose `run` opens with a question.
    fn item_from_outside(run: &RunId, nth: u128) -> PreparedIngestItem {
        let now_ms = 1_700_000_000_000;
        let work = IncidentKey {
            fingerprint: format!("tracker:cart-{nth}"),
            project_id: "shop".into(),
            workspace: None,
            workflow: Some("fix".into()),
            words: None,
        };
        PreparedIngestItem::prepare(
            work,
            Some(format!("event-{nth}")),
            now_ms,
            Cooldown::AsGiven,
            run_of_an_item(run, 1),
            &[question_about_an_item(DecisionId::from_parts(
                now_ms as u64,
                nth,
            ))],
        )
        .unwrap()
        .with_audit_row((
            now_ms,
            "tracker".into(),
            "ingestion.submit".into(),
            "{}".into(),
        ))
    }

    /// What a run costs the store as it starts and as it ends, in steps of SQLite, does not grow
    /// with the runs that ended before it.
    #[test]
    fn a_run_costs_the_same_however_many_ended() {
        let steps_after = |ended: usize| {
            let store = SqliteStore::open_in_memory().unwrap();
            store.seed_benchmark_runs(ended).unwrap();
            let steps = Arc::new(AtomicU64::new(0));
            let counted = Arc::clone(&steps);
            let count_each_step = move || {
                counted.fetch_add(1, Ordering::Relaxed);
                false
            };
            store
                .lock()
                .unwrap()
                .progress_handler(1, Some(count_each_step))
                .unwrap();

            let run = RunId::from_parts(1_700_000_000_000, 1);
            let started = store
                .ingest_incident_and_create_run_batch(vec![item_from_outside(&run, 1)])
                .unwrap();
            assert_eq!(started[0].as_ref().unwrap().0, IncidentCheck::Accepted);
            assert_eq!(store.run_counts().snapshot(), (0, 1));
            let closed = vec![(Actor::engine(), EventBody::RunClosed)];
            store
                .append_next_batch(&run, Timestamp::from_millis(1_700_000_000_000), closed)
                .unwrap();
            assert_eq!(store.run_counts().snapshot(), (0, 0));
            steps.load(Ordering::Relaxed)
        };
        assert_eq!(steps_after(1_000), steps_after(1));
    }

    /// A connection compiles each statement once, also one that sorts, joins or takes a limit. So
    /// an item from outside pays for what it writes and reads, and for no compilation.
    /// Reached by: `crates/store/src/server_state.rs`
    #[test]
    fn a_second_item_compiles_nothing() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("yunta.db")).unwrap();
        let compiled = Arc::new(Mutex::new(Vec::new()));
        for conn in [&store.conn, store.read_conn.as_ref().unwrap()] {
            let compiled = Arc::clone(&compiled);
            let record = move |statement: AuthContext<'_>| {
                // Nobody keeps the text that opens or ends a transaction.
                if !matches!(
                    statement.action,
                    AuthAction::Transaction { .. } | AuthAction::Savepoint { .. }
                ) {
                    compiled
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", statement.action));
                }
                Authorization::Allow
            };
            conn.lock().unwrap().authorizer(Some(record)).unwrap();
        }

        for nth in 1..=2 {
            compiled.lock().unwrap().clear();
            let run = RunId::from_parts(1_700_000_000_000, nth);
            let started = store
                .ingest_incident_and_create_run_batch(vec![item_from_outside(&run, nth)])
                .unwrap();
            assert_eq!(started[0].as_ref().unwrap().0, IncidentCheck::Accepted);
            store.events_for_run_page(&run, 0, Some(10)).unwrap();
            store.workspace_head("item:acme/app#1").unwrap();
        }
        assert_eq!(*compiled.lock().unwrap(), Vec::<String>::new());
    }

    #[test]
    fn ingest_batch_deduplicates_within_same_transaction_and_isolates_savepoint_errors() {
        let store = SqliteStore::open_in_memory().unwrap();
        let r1 = RunId::from_parts(1_700_000_000_000, 1);
        let r2 = RunId::from_parts(1_700_000_000_000, 2);
        let r3 = RunId::from_parts(1_700_000_000_000, 3);

        let follow = [question_about_an_item(DecisionId::from_parts(
            1_700_000_000_000,
            10,
        ))];

        let work = |fingerprint: &str| IncidentKey {
            fingerprint: fingerprint.to_string(),
            project_id: "proj-a".to_string(),
            workspace: None,
            workflow: Some(WorkflowName::example().as_str().to_string()),
            words: None,
        };
        // Item 1 (accepted) + Item 2 (same fingerprint -> deduplicated in same tx)
        // + Item 3 (invalid seq 2 -> savepoint rolled back without harming Item 1 or Item 2).
        let items = vec![
            PreparedIngestItem::prepare(
                work("fp-shared"),
                None,
                1_700_000_000_000,
                Cooldown::AsGiven,
                run_of_an_item(&r1, 1),
                &follow,
            )
            .unwrap(),
            PreparedIngestItem::prepare(
                work("fp-shared"),
                None,
                1_700_000_000_000,
                Cooldown::AsGiven,
                run_of_an_item(&r2, 1),
                &[],
            )
            .unwrap(),
            PreparedIngestItem::prepare(
                work("fp-bad-seq"),
                None,
                1_700_000_000_000,
                Cooldown::AsGiven,
                run_of_an_item(&r3, 2),
                &[],
            )
            .unwrap(),
        ];

        let outcomes = store.ingest_incident_and_create_run_batch(items).unwrap();
        assert_eq!(outcomes.len(), 3);
        let (c1, evs1) = outcomes[0].as_ref().unwrap();
        assert_eq!(*c1, IncidentCheck::Accepted);
        assert_eq!(evs1.len(), 1);
        let (c2, evs2) = outcomes[1].as_ref().unwrap();
        assert_eq!(
            *c2,
            IncidentCheck::Deduplicated {
                active_run_id: r1.clone(),
                workflow: WorkflowName::example().as_str().to_string(),
                occurrence_count: 2,
            }
        );
        assert!(evs2.is_empty());
        assert!(matches!(
            outcomes[2],
            Err(StoreError::SequenceMismatch {
                expected: 1,
                got: 2,
                ..
            })
        ));

        // Verify persisted tables match: r1 has 2 events + run_starter, r2/r3 absent,
        // and fp-bad-seq was rolled back by its savepoint.
        assert_eq!(store.events_for_run(&r1).unwrap().len(), 2);
        assert_eq!(
            store.get_run_starter(r1.as_str()).unwrap().as_deref(),
            Some("alice")
        );
        assert_eq!(
            store.get_run_project(r1.as_str()).unwrap().as_deref(),
            Some("proj-a")
        );
        assert!(store.events_for_run(&r2).unwrap().is_empty());
        assert!(store.events_for_run(&r3).unwrap().is_empty());
        let again = PreparedIngestItem::prepare(
            work("fp-bad-seq"),
            None,
            1_700_000_000_000,
            Cooldown::AsGiven,
            run_of_an_item(&r3, 1),
            &[],
        )
        .unwrap();
        let outcomes = store
            .ingest_incident_and_create_run_batch(vec![again])
            .unwrap();
        assert_eq!(outcomes[0].as_ref().unwrap().0, IncidentCheck::Accepted);
    }

    #[test]
    fn append_next_batch_assigns_sequential_seqs_and_enforces_finalization() {
        let store = SqliteStore::open_in_memory().unwrap();
        let run = RunId::from_parts(1_700_000_000_000, 99);
        let at = Timestamp::from_millis(1_700_000_000_000);
        store
            .append(&Event {
                run: run.clone(),
                seq: Seq::FIRST,
                at,
                actor: Actor::engine(),
                body: EventBody::RunCreated {
                    target: None,
                    project: ProjectId::example(),
                    workflow: WorkflowName::example(),
                    workflow_digest: Digest::of_bytes(b"wf"),
                    config: Box::default(),
                    base_sha: "abc".to_string(),
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                    spend_project: None,
                    ask_always: false,
                    agent_profile_overrides: BTreeMap::new(),
                    models: Default::default(),
                    merge_repair_item_id: None,
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    project_config_blob: None,
                    remote_caller: false,
                },
            })
            .unwrap();

        let appended = store
            .append_next_batch(
                &run,
                at,
                vec![
                    (
                        Actor::engine(),
                        EventBody::NodeStarted {
                            node: NodePath::parse("gate").unwrap(),
                            visit: 1,
                            base_commit: "abc".to_string(),
                            reads: Vec::new(),
                            run_changed_digest: None,
                        },
                    ),
                    (Actor::engine(), EventBody::RunClosed),
                ],
            )
            .unwrap()
            .unwrap();
        assert_eq!(appended.len(), 2);
        assert_eq!(appended[0].seq.get(), 2);
        assert_eq!(appended[1].seq.get(), 3);

        let err = store
            .append_next_batch(&run, at, vec![(Actor::engine(), EventBody::RunClosed)])
            .unwrap_err();
        assert!(matches!(err, StoreError::RunFinalized { .. }));
    }

    #[test]
    fn atomic_run_and_webhook_counters_track_every_committed_transition() {
        let store = SqliteStore::open_in_memory().unwrap();
        let run_counts = store.run_counts();
        let failed_wh = store.failed_webhook_deliveries_handle();
        assert_eq!(run_counts.snapshot(), (0, 0));
        assert_eq!(failed_wh.load(Ordering::Acquire), 0);

        let run = RunId::example();
        let at = Timestamp::from_millis(1_700_000_000_000);
        store
            .append(&Event {
                run: run.clone(),
                seq: Seq::FIRST,
                at,
                actor: Actor::engine(),
                body: EventBody::RunCreated {
                    target: None,
                    project: ProjectId::example(),
                    workflow: WorkflowName::parse("fragua").unwrap(),
                    workflow_digest: Digest::of_bytes(b"wf"),
                    config: Box::default(),
                    base_sha: "abc".to_string(),
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                    spend_project: None,
                    ask_always: false,
                    agent_profile_overrides: BTreeMap::new(),
                    models: Default::default(),
                    merge_repair_item_id: None,
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    project_config_blob: None,
                    remote_caller: false,
                },
            })
            .unwrap();
        assert_eq!(run_counts.snapshot(), (1, 0));

        let dec = DecisionId::example();
        store
            .append_next_batch(
                &run,
                at,
                vec![(
                    Actor::engine(),
                    EventBody::DecisionOpened {
                        decision: dec.clone(),
                        decision_kind: DecisionKind::Gate,
                        node: NodePath::parse("review").unwrap(),
                        menu: vec![DecisionOption {
                            id: OptionId::parse("ok").unwrap(),
                            label: "Ok".to_string(),
                            offered: true,
                            withheld_reason: None,
                            to: None,
                        }],
                        commit: None,
                        expires_at: None,
                        parked_session: None,
                        discarded_auto: None,
                        allowed_approvers: None,
                        about: None,
                    },
                )],
            )
            .unwrap();
        assert_eq!(run_counts.snapshot(), (0, 1));

        store.rebuild_projections().unwrap();
        assert_eq!(run_counts.snapshot(), (0, 1));

        store
            .append_next_batch(
                &run,
                at,
                vec![(
                    Actor::engine(),
                    EventBody::DecisionResolved {
                        decision: dec,
                        option: OptionId::parse("ok").unwrap(),
                        text: None,
                        checked_revision: None,
                        how: DecisionResolutionHow::Person,
                        outside_plan: None,
                    },
                )],
            )
            .unwrap();
        assert_eq!(run_counts.snapshot(), (1, 0));

        store
            .append_next_batch(&run, at, vec![(Actor::engine(), EventBody::RunClosed)])
            .unwrap();
        assert_eq!(run_counts.snapshot(), (0, 0));

        // Webhook dead-letter and removal must keep atomic failed_webhook_deliveries exact.
        store
            .upsert_webhook("ops", "https://example.invalid/hook", "secret")
            .unwrap();
        store.increment_webhook_failed_deliveries("ops").unwrap();
        assert_eq!(failed_wh.load(Ordering::Acquire), 1);
        store
            .append_public_event_and_enqueue_webhooks(10, "run.created", run.as_str(), "{}")
            .unwrap();
        let due = store.due_webhook_deliveries(10, 10).unwrap();
        assert_eq!(due.len(), 1);
        store
            .mark_webhook_delivery_dead_letter(due[0].id, "ops", 5, "boom")
            .unwrap();
        assert_eq!(failed_wh.load(Ordering::Acquire), 2);
        assert!(store.remove_webhook("ops").unwrap());
        assert_eq!(failed_wh.load(Ordering::Acquire), 0);
    }

    #[test]
    fn snapshot_version_mismatch_or_corrupt_json_falls_back_to_replay_and_preserves_run_starters() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("snap.db");
        let store = SqliteStore::open(&db_path).unwrap();
        let at = Timestamp::from_millis(1_700_000_000_000);

        // Run A carries spend_project in RunCreated.
        let run_a = RunId::from_parts(1_700_000_000_001, 1);
        store
            .append(&Event {
                run: run_a.clone(),
                seq: Seq::FIRST,
                at,
                actor: Actor::person("alice", yunta_domain::event::Surface::Cli),
                body: EventBody::RunCreated {
                    target: None,
                    project: ProjectId::example(),
                    workflow: WorkflowName::parse("fragua").unwrap(),
                    workflow_digest: Digest::of_bytes(b"wf"),
                    config: Box::default(),
                    base_sha: "abc".to_string(),
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                    spend_project: Some("alpha-spend".to_string()),
                    ask_always: false,
                    agent_profile_overrides: BTreeMap::new(),
                    models: Default::default(),
                    merge_repair_item_id: None,
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    project_config_blob: None,
                    remote_caller: false,
                },
            })
            .unwrap();

        // Run B simulates a pre-attribution historical RunCreated (spend_project: None) with an
        // existing non-default `run_starters.project_id` row.
        let run_b = RunId::from_parts(1_700_000_000_002, 2);
        store
            .append(&Event {
                run: run_b.clone(),
                seq: Seq::FIRST,
                at,
                actor: Actor::person("bob", yunta_domain::event::Surface::Cli),
                body: EventBody::RunCreated {
                    target: None,
                    project: ProjectId::example(),
                    workflow: WorkflowName::parse("fragua").unwrap(),
                    workflow_digest: Digest::of_bytes(b"wf"),
                    config: Box::default(),
                    base_sha: "def".to_string(),
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                    spend_project: None,
                    ask_always: false,
                    agent_profile_overrides: BTreeMap::new(),
                    models: Default::default(),
                    merge_repair_item_id: None,
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    project_config_blob: None,
                    remote_caller: false,
                },
            })
            .unwrap();
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE run_starters SET project_id = 'pre-existing-project' WHERE run_id = ?1",
                [run_b.as_str()],
            )
            .unwrap();
        }

        assert_eq!(
            store.get_run_project(run_a.as_str()).unwrap().as_deref(),
            Some("alpha-spend")
        );
        assert_eq!(
            store.get_run_project(run_b.as_str()).unwrap().as_deref(),
            Some("pre-existing-project")
        );

        // Save snapshot and verify current PROJECTION_VERSION loads cleanly.
        let evs = store.events_for_run(&run_a).unwrap();
        let state = evs
            .iter()
            .fold(RunState::default(), yunta_domain::fold::fold);
        store.save_run_snapshot(&run_a, &state).unwrap();
        assert!(store.load_run_snapshot(&run_a).unwrap().is_some());

        // Downgrade snapshot_version to 0 -> load_run_snapshot must return Ok(None) (clean replay fallback).
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE run_snapshots SET snapshot_version = 0 WHERE run_id = ?1",
                [run_a.as_str()],
            )
            .unwrap();
        }
        assert!(
            store.load_run_snapshot(&run_a).unwrap().is_none(),
            "stale snapshot_version must fall back to full replay"
        );

        // Corrupt JSON payload at current snapshot_version -> must return Ok(None) instead of hard error.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE run_snapshots SET snapshot_version = ?2, state_json = '{corrupt' WHERE run_id = ?1",
                rusqlite::params![run_a.as_str(), i64::from(crate::migrations::PROJECTION_VERSION)],
            )
            .unwrap();
        }
        assert!(
            store.load_run_snapshot(&run_a).unwrap().is_none(),
            "corrupt snapshot JSON must fall back to full replay"
        );

        // Full rebuild_projections reconstructs run_starters from spend_project AND preserves pre-existing non-default project_id.
        store.rebuild_projections().unwrap();
        assert_eq!(
            store.get_run_project(run_a.as_str()).unwrap().as_deref(),
            Some("alpha-spend")
        );
        assert_eq!(
            store.get_run_project(run_b.as_str()).unwrap().as_deref(),
            Some("pre-existing-project")
        );
        assert!(
            store.load_run_snapshot(&run_a).unwrap().is_some(),
            "rebuild_projections stamps snapshot_version = PROJECTION_VERSION"
        );

        // Backup writes restrictive 0600 permissions on Unix.
        let backup_dest = dir.path().join("manual-backup.db");
        store.backup(&backup_dest).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&backup_dest)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "SqliteStore::backup must enforce mode 0600");
        }
    }

    /// A store of an earlier release rebuilds its snapshots when it opens, so a run loads from its
    /// snapshot again instead of replaying its whole log on every read.
    #[test]
    fn a_store_of_an_earlier_release_rebuilds_its_snapshots_when_it_opens() {
        /// What the release that wrote a projection version kept in another way.
        type WroteIt = fn(&mut serde_json::Value);
        let earlier: [(u32, WroteIt); 3] = [
            (1, |state| {
                state["grants"] = serde_json::json!({ "session_tokens": 5 });
            }),
            (2, |state| {
                let step = state["nodes"]["check"].as_object_mut().unwrap();
                step.remove("stopped").unwrap();
            }),
            (3, |state| {
                let state = state.as_object_mut().unwrap();
                state.remove("sessions").unwrap();
                state.insert("tokens".into(), serde_json::json!({ "weighted_tokens": 5 }));
            }),
        ];
        for (version, wrote_it) in earlier {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("earlier.db");
            let run = RunId::from_parts(1_760_000_000_001, 9);
            let store = SqliteStore::open(&db_path).unwrap();
            for (seq, body) in [
                EventBody::RunCreated {
                    target: None,
                    project: ProjectId::example(),
                    workflow: WorkflowName::parse("fragua").unwrap(),
                    workflow_digest: Digest::of_bytes(b"wf"),
                    config: Box::default(),
                    base_sha: "abc".to_string(),
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                    spend_project: None,
                    ask_always: false,
                    agent_profile_overrides: BTreeMap::new(),
                    models: Default::default(),
                    merge_repair_item_id: None,
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    project_config_blob: None,
                    remote_caller: false,
                },
                EventBody::GrantRecorded {
                    cap: yunta_domain::event::CapKind::SessionTokens,
                    amount: 5,
                    node: None,
                },
                EventBody::NodeStarted {
                    node: NodePath::parse("check").unwrap(),
                    visit: 1,
                    base_commit: "abc".to_string(),
                    reads: Vec::new(),
                    run_changed_digest: None,
                },
            ]
            .into_iter()
            .enumerate()
            {
                store
                    .append(&Event {
                        run: run.clone(),
                        seq: Seq::new(u64::try_from(seq).unwrap() + 1).unwrap(),
                        at: Timestamp::from_millis(1_760_000_000_000),
                        actor: Actor::engine(),
                        body,
                    })
                    .unwrap();
            }
            let log = store.events_for_run(&run).unwrap();
            let state = log.iter().fold(RunState::default(), fold);
            drop(store);

            let mut kept = serde_json::to_value(&state).unwrap();
            wrote_it(&mut kept);
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO run_snapshots (run_id, seq, state_json, snapshot_version)
                 VALUES (?1, 3, ?2, ?3)
                 ON CONFLICT(run_id) DO UPDATE SET
                   seq = excluded.seq,
                   state_json = excluded.state_json,
                   snapshot_version = excluded.snapshot_version",
                params![run.as_str(), kept.to_string(), version],
            )
            .unwrap();
            write_projection_version(&conn, version).unwrap();
            drop(conn);

            let reopened = SqliteStore::open(&db_path).unwrap();
            let loaded = reopened.load_run_snapshot(&run).unwrap();
            assert_eq!(loaded, Some(state), "written at version {version}");
        }
    }

    #[test]
    fn project_config_blob_stays_referenced_so_launches_can_read_it() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("cfg-events.db");
        let store = SqliteStore::open(&db_path).unwrap();
        let at = Timestamp::from_millis(1_760_000_000_000);
        let run = RunId::from_parts(1_760_000_000_001, 7);
        let wf_digest = Digest::of_bytes(b"wf-body");
        let proj_digest = Digest::of_bytes(b"version: 1\n");

        store
            .append(&Event {
                run: run.clone(),
                seq: Seq::FIRST,
                at,
                actor: Actor::person("alice", yunta_domain::event::Surface::Cli),
                body: EventBody::RunCreated {
                    target: None,
                    project: ProjectId::example(),
                    workflow: WorkflowName::parse("demo").unwrap(),
                    workflow_digest: wf_digest.clone(),
                    config: Box::default(),
                    base_sha: "abc".to_string(),
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                    spend_project: None,
                    ask_always: false,
                    agent_profile_overrides: BTreeMap::new(),
                    models: Default::default(),
                    merge_repair_item_id: None,
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    project_config_blob: Some(proj_digest.clone()),
                    remote_caller: false,
                },
            })
            .unwrap();
        let refs = store.referenced_objects().unwrap();
        assert!(refs.contains(&wf_digest));
        assert!(
            refs.contains(&proj_digest),
            "project_config_blob must be tracked in object_refs: every launch of the run resolves its host config from it"
        );
    }
}
