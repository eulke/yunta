//! Core storage traits (`EventStore`, `BlobStore`), projection rows, and typed errors.

use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use yunta_domain::event::{DecisionKind, Event, PublicEvent, RunOutcome, RunStatus, TaskRef};
use yunta_domain::id::{
    DecisionId, Digest, NodePath, ProjectId, RunId, Seq, Timestamp, WorkflowName,
};

pub(crate) fn check_deletable(
    run: &RunId,
    status: &str,
    allow_stopped: bool,
) -> Result<(), StoreError> {
    if matches!(status, "closed" | "finished") || (allow_stopped && status == "stopped") {
        Ok(())
    } else {
        Err(StoreError::RunActive { run: run.clone() })
    }
}

/// The worker protocol carries one final external usage receipt per session.
/// It cannot authorize provider turns or settle allocations held by the driver.
/// Both stores check the receipt under the lease and run lock, including prior
/// entries in the same batch.
pub(crate) fn check_worker_usage(
    events: &[Event],
    body: &yunta_domain::event::EventBody,
) -> Result<(), StoreError> {
    use yunta_domain::event::EventBody;
    match body {
        EventBody::TurnStarted { .. } => Err(StoreError::WorkerTurnUnsupported),
        EventBody::TurnFinished {
            session, metrics, ..
        } => {
            if metrics.is_some()
                || events.iter().any(|e| match &e.body {
                    EventBody::RunCreated { config, .. } => config.limits.strict_budget,
                    EventBody::TurnStarted { session: id, .. }
                    | EventBody::TurnFinished { session: id, .. } => id == session,
                    _ => false,
                })
            {
                return Err(StoreError::WorkerTurnUnsupported);
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Error returned by storage and blob operations.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("the delivery of the bridge was used by an earlier request")]
    DeliveryUsed,
    #[error("worker cannot authorize provider turns or replace a recorded usage receipt")]
    WorkerTurnUnsupported,
    #[error("parallel running limit reached")]
    ParallelRuns,
    #[error("run {run} is no longer eligible for deletion")]
    RunActive { run: RunId },
    #[error("database schema version {found} is newer than this binary (supports up to {supported}); upgrade yunta")]
    NewerDatabase { found: u32, supported: u32 },
    #[error("database schema drift detected: {detail}")]
    SchemaDrift {
        detail: String,
        missing_tables: Vec<String>,
        missing_columns: Vec<String>,
        missing_indexes: Vec<String>,
    },
    #[error("migration {migration} checksum mismatch: expected `{expected}`, found `{found}`")]
    ChecksumMismatch {
        migration: usize,
        expected: String,
        found: String,
    },
    #[error("storage maintenance required: {reason}")]
    MaintenanceRequired {
        reason: String,
        pending_rebuild_events: u64,
    },
    #[error("cannot append event to finalized run `{run}`")]
    RunFinalized { run: RunId },
    #[error("worker retry authorization missing or already consumed: {0}")]
    RetryAuthorizationConsumed(String),
    #[error("sequence mismatch for run `{run}`: expected {expected}, got {got}")]
    SequenceMismatch { run: RunId, expected: u64, got: u64 },
    #[error("object exceeds size limit ({size} bytes > {limit} bytes)")]
    ObjectTooLarge { size: u64, limit: u64 },
    #[error("object `{digest}` not found")]
    ObjectNotFound { digest: Digest },
    #[error("object `{digest}` failed integrity check (computed `{actual}`)")]
    DigestMismatch { digest: Digest, actual: Digest },
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("migration error: {0}")]
    Migration(String),
    #[error("postgres error: {0}")]
    Postgres(String),
    #[error("s3 error: {0}")]
    S3(String),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("domain id error: {0}")]
    Id(#[from] yunta_domain::id::IdError),
}

impl StoreError {
    /// Returns `true` when this error represents lock contention on the database file or SQLite handle.
    #[must_use]
    pub fn is_locked(&self) -> bool {
        match self {
            Self::Sqlite(sq) => matches!(
                sq.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            ),
            Self::Io(io_err) => io_err.kind() == std::io::ErrorKind::WouldBlock,
            _ => false,
        }
    }
}

/// Owner category for content-addressed GC roots in `object_refs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectRefOwner {
    /// Derived from run events (`rebuild_projections` clears and re-derives these).
    Run,
    /// Pre-run work-item ingestion artifacts (preserved across `rebuild_projections`).
    Ingestion,
    /// Post-finish merge queue receipts (preserved across `rebuild_projections`).
    MergeQueue,
    /// Presigned worker upload authorization scoped to one run before `checkpoint_saved` commits.
    WorkerUpload,
}

impl ObjectRefOwner {
    /// Canonical database string for `object_refs.owner_kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Ingestion => "ingestion",
            Self::MergeQueue => "merge_queue",
            Self::WorkerUpload => "worker_upload",
        }
    }
}

/// Summary row maintained in the derived `runs` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSummary {
    pub run: RunId,
    pub project: ProjectId,
    pub workflow: WorkflowName,
    pub status: RunStatus,
    pub outcome: Option<RunOutcome>,
    pub last_seq: u64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// Open decision row maintained in the derived `decisions` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenDecisionRow {
    pub decision: DecisionId,
    pub run: RunId,
    pub kind: DecisionKind,
    pub node: NodePath,
    pub opened_at: Timestamp,
    pub expires_at: Option<Timestamp>,
}

/// A step of a live run whose time came, maintained in the derived `held_tasks` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueTask {
    pub run: RunId,
    /// The `task_held` event, which `deadline_reached` names.
    pub held: Seq,
    pub task: TaskRef,
    pub until: Timestamp,
}

/// Coarse public event row served by `events.since` in strictly ordered `position` sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicEventRow {
    pub position: u64,
    pub at: Timestamp,
    pub run: RunId,
    pub event: PublicEvent,
}

/// Pending webhook delivery row in `outbox`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxEntry {
    pub id: i64,
    pub topic: String,
    pub payload: String,
    pub created_at: Timestamp,
    pub attempts: u32,
}

/// Persisted work item queued for WFQ worker dispatch in `worker_queue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerQueueRow {
    pub run_id: String,
    pub project_id: String,
    pub pool: String,
    pub priority: yunta_domain::cluster::QueuePriority,
    pub enqueued_at_ms: i64,
    pub is_merge_repair: bool,
    #[serde(default)]
    pub source_bundle_digest: Option<Digest>,
    #[serde(default)]
    pub base_sha: Option<String>,
    #[serde(default)]
    pub work_spec_json: Option<String>,
}

impl WorkerQueueRow {
    /// Checks the whole queued payload before ranking so a corrupt winner cannot
    /// starve healthy runs. Leave rejected rows intact for inspection and repair.
    pub(crate) fn scheduling_priority(
        priority: &str,
        bundle: Option<&str>,
        work: Option<&str>,
    ) -> Result<yunta_domain::cluster::QueuePriority, StoreError> {
        if let Some(raw) = work {
            serde_json::from_str::<yunta_domain::cluster::WorkerWorkSpec>(raw)?;
        }
        if let Some(raw) = bundle {
            Digest::parse(raw)?;
        }
        Ok(serde_json::from_str(priority)?)
    }
}

/// Result of atomically dequeuing a run from `worker_queue` and claiming its lease in
/// `worker_leases` within a single store transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedQueuedRun {
    pub run_id: String,
    pub project_id: String,
    pub lease: yunta_domain::cluster::WorkerLeaseRecord,
    pub source_bundle_digest: Option<Digest>,
    pub base_sha: Option<String>,
    pub work_spec: Option<yunta_domain::cluster::WorkerWorkSpec>,
    /// Exact row removed from `worker_queue` (if any), preserved so failed post-claim event
    /// commits can restore the queue entry atomically alongside lease rollback.
    pub dequeued_row: Option<WorkerQueueRow>,
}

/// Outcome of an atomic explicit-run worker claim (`worker.claim` with explicit `run_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplicitClaimOutcome {
    /// Run was claimed and removed from `worker_queue` inside the transaction.
    Claimed(Box<ClaimedQueuedRun>),
    /// Run already holds an active lease and stealing is disallowed.
    AlreadyLeased,
    /// Run does not exist in `runs`.
    RunNotFound,
    /// Run is already in a terminal status (`finished` or `closed`).
    RunTerminal(String),
    /// Run has an unresolved failure decision or inactive non-repeatable lease awaiting human review.
    RunAwaitingHumanAuthorization,
    /// Owning project already reached its `max_concurrent_runs_per_repo` lease limit.
    ProjectConcurrencyLimitReached {
        project_id: String,
        active: u32,
        limit: u32,
    },
}

/// Outcome of atomically inserting/updating a merge queue item while enforcing exclusive
/// `(project_id, run_id) -> pr_number` parent binding and persisting `tracked_prs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueueMergeQueueOutcome {
    /// Item was committed (inserted or CAS-updated) along with its `tracked_prs` binding.
    Committed,
    /// Concurrent writer already created or mutated `item_id` (caller should retry/reload).
    CasConflict,
    /// Parent run is already bound in `tracked_prs` or `merge_queue_items` to another PR number.
    ParentPrMismatch(u64),
}

/// The observed lease (including absence) and log position bind the decision,
/// any interruption and the stop to the same transaction.
pub struct WorkerStopFence {
    /// What names the delivery of a bridge that asks for the stop, used up with it.
    pub delivery_key: Option<String>,
    pub lease_epoch: Option<u64>,
    pub last_seq: u64,
    pub events: Vec<(yunta_domain::event::Actor, yunta_domain::event::EventBody)>,
}

impl WorkerStopFence {
    pub(crate) fn matches(&self, active: Option<i64>, seq: i64) -> bool {
        active.map(u64::try_from).transpose() == Ok(self.lease_epoch)
            && u64::try_from(seq) == Ok(self.last_seq)
    }
}

/// Outcome of an atomic sequence-fenced worker lease release or stale-lease reap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicLeaseTransition {
    /// Lease matched, expected run revision matched, and events/requeue committed atomically.
    Applied,
    /// Lease was no longer active, owned by another worker, at a different epoch, or refreshed.
    NotMatched,
    /// Concurrent run events committed since `expected_last_seq` (caller must re-read and re-classify).
    SequenceChanged,
}

/// Active worker lease record including optional source bundle and work metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveWorkerLeaseRow {
    pub run_id: String,
    pub worker_id: String,
    pub lease_epoch: u64,
    pub leased_at_ms: i64,
    #[serde(default)]
    pub last_heartbeat_ms: i64,
    #[serde(default)]
    pub source_bundle_digest: Option<Digest>,
    #[serde(default)]
    pub base_sha: Option<String>,
    #[serde(default)]
    pub work_spec_json: Option<String>,
}

/// Trait abstracting append-only event storage and projections (local SQLite or shared PostgreSQL).
pub trait EventStore {
    /// Appends one event to `events` and updates derived tables atomically in one transaction.
    fn append(&self, event: &Event) -> Result<(), StoreError>;

    /// Reads all events for `run` strictly ordered by `seq`.
    fn events_for_run(&self, run: &RunId) -> Result<Vec<Event>, StoreError>;

    /// Reads public events strictly after `since_position`, ordered by `position`.
    fn public_events_since(
        &self,
        since_position: u64,
        limit: u32,
    ) -> Result<Vec<PublicEventRow>, StoreError>;

    /// The position of the last public event, 0 before there is any.
    fn last_public_event(&self) -> Result<u64, StoreError>;

    /// Lists all run summaries from the derived `runs` table.
    fn list_runs(&self) -> Result<Vec<RunSummary>, StoreError>;

    /// Counts the runs that hold one of the `parallel_runs` places without deserializing full
    /// rows.
    fn count_places_taken(&self) -> Result<usize, StoreError>;

    /// The steps of live runs whose time is `now` or before, oldest first. A stopped run has
    /// nobody to go on with its steps, and what came meanwhile is due once it resumes.
    fn due_tasks(&self, now: Timestamp) -> Result<Vec<DueTask>, StoreError>;

    /// Lists all currently open decisions from the derived `decisions` table.
    fn list_open_decisions(&self) -> Result<Vec<OpenDecisionRow>, StoreError>;

    /// Resolves the owning [`RunId`] for any decision (open or resolved) in `O(1)` via the
    /// derived `decision_runs` index table.
    fn decision_run_id(&self, decision: &DecisionId) -> Result<Option<RunId>, StoreError>;

    /// Records a content-addressed object GC root in `object_refs`.
    fn record_object_ref(
        &self,
        owner: ObjectRefOwner,
        owner_id: &str,
        digest: &Digest,
    ) -> Result<(), StoreError>;

    /// Returns all currently referenced object digests across all owners.
    fn referenced_objects(&self) -> Result<Vec<Digest>, StoreError>;

    /// Reads a named reader cursor (`stream`, `reader`), `None` for a reader nobody has heard of.
    fn get_cursor(&self, stream: &str, reader: &str) -> Result<Option<u64>, StoreError>;

    /// Advances a named reader cursor (`stream`, `reader`).
    fn set_cursor(&self, stream: &str, reader: &str, cursor: u64) -> Result<(), StoreError>;

    /// Enqueues a pending delivery into `outbox`.
    fn enqueue_outbox(&self, topic: &str, payload: &str, at: Timestamp) -> Result<i64, StoreError>;

    /// Lists pending outbox rows ordered by id.
    fn pending_outbox(&self, limit: u32) -> Result<Vec<OutboxEntry>, StoreError>;

    /// Marks an outbox delivery complete and removes it.
    fn complete_outbox(&self, id: i64) -> Result<(), StoreError>;

    /// Empties run-derived tables (`runs`, `run_snapshots`, `decisions`, and `run` `object_refs`)
    /// and rebuilds them from `events` while preserving `ingestion` and `merge_queue` `object_refs`.
    fn rebuild_projections(&self) -> Result<(), StoreError>;

    /// Writes a consistent point-in-time backup to `destination`.
    fn backup(&self, destination: &Path) -> Result<(), StoreError>;
}

/// Trait abstracting content-addressed object storage (local filesystem or S3-compatible object store).
pub trait BlobStore {
    /// Stores `bytes` under its SHA-256 [`Digest`], enforcing `max_size`.
    fn put(&self, bytes: &[u8], max_size: u64) -> Result<Digest, StoreError>;

    /// Reads and verifies the bytes for `digest`.
    fn get(&self, digest: &Digest) -> Result<Vec<u8>, StoreError>;

    /// Returns whether `digest` exists in storage.
    fn exists(&self, digest: &Digest) -> bool;

    /// Deletes an unreferenced object if present.
    fn delete(&self, digest: &Digest) -> Result<bool, StoreError>;

    /// Lists all stored object digests.
    fn list(&self) -> Result<Vec<Digest>, StoreError>;
}

/// Checks a store's deletion list against `with_run_id`, the tables of its live schema that have
/// a `run_id` column.
#[cfg(test)]
pub(crate) fn assert_every_table_of_a_run_is_deleted(with_run_id: &[String], deleted: &[&str]) {
    /// Tables that keep naming a run after it is gone, each with what still reads it.
    const OUTLIVES_ITS_RUN: &[(&str, &str)] = &[
        (
            "public_events",
            "a feed subscribers read by position, where the deletion of a run is itself an entry",
        ),
        (
            "schedule_firings",
            "says that a schedule fired at its hour; the deletion clears the run it names",
        ),
        (
            "side_chat_spending",
            "what a person was charged for asking, which counts in their day after the run is gone",
        ),
        (
            "tracked_prs",
            "follows a pull request, which goes on in the forge without its run",
        ),
    ];
    for table in with_run_id {
        let outlives = OUTLIVES_ITS_RUN.iter().any(|(name, _)| name == table);
        assert!(
            deleted.contains(&table.as_str()) != outlives,
            "`{table}` has a run_id: add it to DELETED_WITH_RUN of its store, or say in \
             OUTLIVES_ITS_RUN what reads it once the run is gone, never both"
        );
    }
    for table in deleted {
        assert!(
            with_run_id.iter().any(|name| name == table),
            "DELETED_WITH_RUN names `{table}`, which the schema does not have"
        );
    }
}
