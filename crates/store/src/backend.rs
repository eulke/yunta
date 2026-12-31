//! Unified storage backends selecting SQLite vs PostgreSQL for [`ControlStore`]
//! and local filesystem vs S3-compatible object storage for [`BlobBackend`].

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use yunta_domain::bridges::AccountLink;
use yunta_domain::cluster::{DeploymentStatusRecord, WorkerLeaseRecord, WorkerNodeRecord};
use yunta_domain::event::{Actor, Event, EventBody, PublicEvent};
use yunta_domain::fold::RunState;
use yunta_domain::id::{BridgeName, DecisionId, Digest, RunId, RunRef, Seq, Timestamp};
use yunta_domain::initiative::{InitiativeSpec, InitiativeView};
use yunta_domain::learning::{LearningProposal, LearningSignal};
use yunta_domain::merge_queue::{
    MergeQueueEventKind, MergeQueueEventRecord, MergeQueueItem, TrackedPrRecord,
};
use yunta_domain::metrics::{FlakyTestRecord, MetricsSummaryView};
use yunta_domain::project_limit::LimitPeriod;
use yunta_domain::spend::Used;

use crate::blobs::LocalBlobStore;
use crate::postgres::{PgDumpExecutor, PostgresConfig, PostgresStore};
use crate::s3::S3BlobStore;
use crate::server_state::{
    ClaimScheduleSlotResult, PersistedAuditRow, PersistedOutboxDelivery, PersistedPublicEventRow,
    PersistedTokenRow, PersistedWebhookRow, QueuedScheduleSlot,
};
use crate::sqlite::{IngestItemOutcome, PreparedIngestItem, RunStatusCounts, SqliteStore};
use crate::traits::{
    ActiveWorkerLeaseRow, BlobStore, DueTask, EventStore, ObjectRefOwner, OpenDecisionRow,
    OutboxEntry, PublicEventRow, RunSummary, StoreError, WorkerQueueRow,
};

/// Unified Control Plane storage backend (local SQLite or cluster PostgreSQL).
pub enum ControlStore {
    Sqlite(SqliteStore),
    Postgres(PostgresStore),
}

impl From<SqliteStore> for ControlStore {
    fn from(store: SqliteStore) -> Self {
        Self::Sqlite(store)
    }
}

impl From<PostgresStore> for ControlStore {
    fn from(store: PostgresStore) -> Self {
        Self::Postgres(store)
    }
}

macro_rules! dispatch_store {
    ($self:expr, $method:ident ( $($arg:expr),* $(,)? )) => {
        match $self {
            Self::Sqlite(s) => s.$method($($arg),*),
            Self::Postgres(p) => p.$method($($arg),*),
        }
    };
}

impl ControlStore {
    /// One read binds the settings to the owner of this registered project.
    pub fn project_defaults(
        &self,
        project: &str,
        remote: bool,
    ) -> Result<yunta_domain::settings::ProjectDefaults, StoreError> {
        #[derive(serde::Deserialize)]
        struct Directory {
            #[serde(rename = "revision")]
            _revision: i64,
            #[serde(rename = "items")]
            _items: Vec<serde::de::IgnoredAny>,
            #[serde(default)]
            organizations: Vec<yunta_domain::organizations::Organization>,
            #[serde(default)]
            defaults: yunta_domain::settings::SharedSettings,
        }
        let directory = match self.workspace_head("catalog")? {
            Some((_, body)) => serde_json::from_str::<Directory>(&body)?,
            None => {
                return Ok(
                    yunta_domain::settings::SharedSettings::default().for_project(
                        &[],
                        project,
                        remote,
                    ),
                )
            }
        };
        directory
            .defaults
            .validate_directory(&directory.organizations)
            .map_err(|why| std::io::Error::new(std::io::ErrorKind::InvalidData, why))?;
        Ok(directory
            .defaults
            .for_project(&directory.organizations, project, remote))
    }

    /// Returns the current source allowlist for the recorded workspace and project.
    /// A removed binding permits no sources, including on a resumed run.
    pub fn workspace_knowledge(
        &self,
        workspace: &str,
        project: &str,
    ) -> Result<Vec<String>, StoreError> {
        #[derive(serde::Deserialize)]
        struct Catalog {
            items: Vec<yunta_domain::workspaces::Workspace>,
        }
        let Some((_, body)) = self.workspace_head("catalog")? else {
            return Ok(Vec::new());
        };
        let catalog: Catalog = serde_json::from_str(&body)?;
        Ok(catalog
            .items
            .into_iter()
            .find(|w| w.id == workspace && w.projects.iter().any(|p| p == project))
            .map(|w| w.knowledge)
            .unwrap_or_default())
    }

    pub fn workspace_head(&self, stream: &str) -> Result<Option<(i64, String)>, StoreError> {
        dispatch_store!(self, workspace_head(stream))
    }

    pub fn workspace_items(&self) -> Result<Vec<String>, StoreError> {
        dispatch_store!(self, workspace_items())
    }

    /// The stream primary key admits a single writer per revision across control plane replicas.
    pub fn append_workspace_event(
        &self,
        stream: &str,
        revision: i64,
        body: &str,
    ) -> Result<bool, StoreError> {
        dispatch_store!(self, append_workspace_event(stream, revision, body))
    }

    /// Commits the next revision only while the caller holds the PostgreSQL leader lease.
    /// A lost lease or revision conflict returns `false`. SQLite checks only the revision.
    pub fn append_leader_workspace_event(
        &self,
        stream: &str,
        revision: i64,
        body: &str,
        leader_id: &str,
        term: u64,
    ) -> Result<bool, StoreError> {
        match self {
            Self::Sqlite(store) => store.append_workspace_event(stream, revision, body),
            Self::Postgres(store) => {
                store.append_leader_workspace_event(stream, revision, body, leader_id, term)
            }
        }
    }

    /// Opens a local SQLite control store at `path`.
    pub fn open_sqlite(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Ok(Self::Sqlite(SqliteStore::open(path)?))
    }

    /// Opens an in-memory SQLite control store for fast unit tests.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        Ok(Self::Sqlite(SqliteStore::open_in_memory()?))
    }

    /// Connects a PostgreSQL control store using `config`.
    pub fn connect_postgres(config: PostgresConfig) -> Result<Self, StoreError> {
        Ok(Self::Postgres(PostgresStore::connect(config)?))
    }

    /// Returns `true` when backed by PostgreSQL.
    #[must_use]
    pub fn is_postgres(&self) -> bool {
        matches!(self, Self::Postgres(_))
    }

    /// Reads the live `(schema_version, projection_version)` metadata stored in the control store.
    pub fn schema_and_projection_versions(&self) -> Result<(u32, u32), StoreError> {
        match self {
            Self::Sqlite(s) => s.schema_and_projection_versions(),
            Self::Postgres(p) => p.schema_and_projection_versions(),
        }
    }

    /// Returns a reference to the underlying [`PostgresStore`] when active.
    #[must_use]
    pub fn as_postgres(&self) -> Option<&PostgresStore> {
        match self {
            Self::Postgres(p) => Some(p),
            Self::Sqlite(_) => None,
        }
    }

    /// Installs the `pg_dump` subprocess executor when backed by PostgreSQL.
    pub fn set_pg_dump_executor(&self, executor: PgDumpExecutor) {
        if let Self::Postgres(pg) = self {
            pg.set_pg_dump_executor(executor);
        }
    }

    /// Flushes and truncates the SQLite WAL on shutdown (no-op on PostgreSQL).
    pub fn checkpoint_wal(&self) -> Result<(), StoreError> {
        match self {
            Self::Sqlite(s) => s.checkpoint_wal(),
            Self::Postgres(_) => Ok(()),
        }
    }

    /// Verifies storage integrity (`PRAGMA integrity_check` on SQLite, `SELECT 1` on PostgreSQL).
    pub fn verify_integrity(&self) -> Result<(), StoreError> {
        dispatch_store!(self, verify_integrity())
    }

    #[must_use]
    pub fn run_counts(&self) -> Arc<RunStatusCounts> {
        dispatch_store!(self, run_counts())
    }

    #[must_use]
    pub fn failed_webhook_deliveries_handle(&self) -> Arc<AtomicU64> {
        dispatch_store!(self, failed_webhook_deliveries_handle())
    }

    pub fn record_active_worktree(
        &self,
        worktree_rel_path: &str,
        run: &RunId,
    ) -> Result<(), StoreError> {
        dispatch_store!(self, record_active_worktree(worktree_rel_path, run))
    }

    pub fn active_worktrees_for_run(&self, run: &RunId) -> Result<Vec<String>, StoreError> {
        dispatch_store!(self, active_worktrees_for_run(run))
    }

    pub fn find_run_ids_by_suffix(&self, run_ref: &RunRef) -> Result<Vec<RunId>, StoreError> {
        dispatch_store!(self, find_run_ids_by_suffix(run_ref))
    }

    /// The runs that any of `external_refs` names, the one that changed last first. Each is a text
    /// some event of the run gave as its [`external_ref`](yunta_domain::event::EventBody::external_ref).
    pub fn runs_named(&self, external_refs: &[String]) -> Result<Vec<RunId>, StoreError> {
        dispatch_store!(self, runs_named(external_refs))
    }

    pub fn list_run_object_refs(&self, run: &RunId) -> Result<Vec<Digest>, StoreError> {
        dispatch_store!(self, list_run_object_refs(run))
    }

    pub fn is_object_referenced(&self, digest: &Digest) -> Result<bool, StoreError> {
        dispatch_store!(self, is_object_referenced(digest))
    }

    pub fn referenced_objects_excluding_runs(
        &self,
        excluded_runs: &[RunId],
    ) -> Result<BTreeSet<Digest>, StoreError> {
        dispatch_store!(self, referenced_objects_excluding_runs(excluded_runs))
    }

    /// Rechecks eligibility in the deletion transaction, before deleting any
    /// lease or history. A concurrent resume cancels deletion.
    pub fn delete_runs_records_with_public_event(
        &self,
        run_ids: &[RunId],
        allow_stopped: bool,
        event_meta: Option<(i64, &str, serde_json::Value)>,
    ) -> Result<(Vec<RunId>, Option<u64>), StoreError> {
        dispatch_store!(
            self,
            delete_runs_records_with_public_event(run_ids, allow_stopped, event_meta)
        )
    }

    pub fn upsert_knowledge_doc(
        &self,
        canonical_source_key: &str,
        commit_sha: &str,
        doc_path: &str,
        source_precedence: u16,
        content: &str,
    ) -> Result<(), StoreError> {
        dispatch_store!(
            self,
            upsert_knowledge_doc(
                canonical_source_key,
                commit_sha,
                doc_path,
                source_precedence,
                content
            )
        )
    }

    pub fn max_event_rowid(&self) -> Result<u64, StoreError> {
        dispatch_store!(self, max_event_rowid())
    }

    pub fn last_seq_for_run(&self, run: &RunId) -> Result<Option<Seq>, StoreError> {
        dispatch_store!(self, last_seq_for_run(run))
    }

    pub fn leased_trees_for_run(&self, run: &RunId) -> Result<Vec<String>, StoreError> {
        dispatch_store!(self, leased_trees_for_run(run))
    }

    pub fn latest_branch_for_run(&self, run: &RunId) -> Result<Option<String>, StoreError> {
        dispatch_store!(self, latest_branch_for_run(run))
    }

    pub fn ingest_incident_and_create_run_batch(
        &self,
        items: Vec<PreparedIngestItem>,
    ) -> Result<Vec<IngestItemOutcome>, StoreError> {
        dispatch_store!(self, ingest_incident_and_create_run_batch(items))
    }

    /// Serializes admission with starts, resumes and each accepted incident, on the revision the
    /// caller looked at, which is `0` for a run that is created. A batch takes a place when it
    /// sets its run going, so not for a run that goes on already or that goes back to a question.
    /// A failed resume leaves its optional token grant unapplied and the delivery of `delivery_key`
    /// unspent. One that records nothing, of a run that goes on as it is, spends it.
    pub fn append_admitted_batch(
        &self,
        run: &RunId,
        expected_last_seq: u64,
        at: Timestamp,
        items: Vec<(Actor, EventBody)>,
        parallel_runs: u32,
        delivery_key: Option<String>,
    ) -> Result<Option<Vec<Event>>, StoreError> {
        let expected = Some(expected_last_seq);
        dispatch_store!(
            self,
            append_batch_internal(
                run,
                expected,
                at,
                items,
                None,
                Some(parallel_runs),
                delivery_key
            )
        )
    }

    pub fn append_next_batch(
        &self,
        run: &RunId,
        at: Timestamp,
        items: Vec<(Actor, EventBody)>,
    ) -> Result<Option<Vec<Event>>, StoreError> {
        dispatch_store!(self, append_next_batch(run, at, items))
    }

    pub fn append_checked_batch(
        &self,
        run: &RunId,
        expected_last_seq: u64,
        at: Timestamp,
        items: Vec<(Actor, EventBody)>,
    ) -> Result<Option<Vec<Event>>, StoreError> {
        dispatch_store!(
            self,
            append_checked_batch(run, expected_last_seq, at, items)
        )
    }

    /// [`Self::append_checked_batch`] of what somebody asks for through a bridge: the batch uses
    /// up the delivery of `delivery_key`, and one that is not written leaves it for the next try.
    pub fn append_delivered_batch(
        &self,
        run: &RunId,
        expected_last_seq: u64,
        at: Timestamp,
        items: Vec<(Actor, EventBody)>,
        delivery_key: Option<String>,
    ) -> Result<Option<Vec<Event>>, StoreError> {
        let expected = Some(expected_last_seq);
        dispatch_store!(
            self,
            append_batch_internal(run, expected, at, items, None, None, delivery_key)
        )
    }

    /// An answer, its route, admission of newly runnable work and any
    /// authorized retry all commit at the same observed revision.
    #[allow(clippy::too_many_arguments)]
    pub fn append_decision_batch(
        &self,
        run: &RunId,
        expected_last_seq: u64,
        at: Timestamp,
        items: Vec<(Actor, EventBody)>,
        enqueue: Option<WorkerQueueRow>,
        parallel_runs: u32,
        delivery_key: Option<String>,
    ) -> Result<Option<Vec<Event>>, StoreError> {
        dispatch_store!(
            self,
            append_batch_internal(
                run,
                Some(expected_last_seq),
                at,
                items,
                enqueue,
                Some(parallel_runs),
                delivery_key
            )
        )
    }

    pub fn rollback_worker_claim_atomic(
        &self,
        run_id: &str,
        lease_epoch: u64,
        restore_row: Option<&crate::traits::WorkerQueueRow>,
    ) -> Result<(), StoreError> {
        dispatch_store!(
            self,
            rollback_worker_claim_atomic(run_id, lease_epoch, restore_row)
        )
    }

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
        dispatch_store!(
            self,
            reap_stale_worker_lease_atomic(
                run,
                lease_epoch,
                stale_cutoff_ms,
                expected_last_seq,
                at,
                events,
                requeue_row
            )
        )
    }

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
        dispatch_store!(
            self,
            release_worker_lease_atomic(
                run,
                worker_id,
                lease_epoch,
                expected_last_seq,
                at,
                always_events,
                active_only_events,
                requeue_row
            )
        )
    }

    pub fn append_worker_leased_if_active_atomic(
        &self,
        run: &RunId,
        worker_id: &str,
        lease_epoch: u64,
        at: Timestamp,
        body: EventBody,
    ) -> Result<bool, StoreError> {
        dispatch_store!(
            self,
            append_worker_leased_if_active_atomic(run, worker_id, lease_epoch, at, body)
        )
    }

    pub fn stop_run_and_fence_workers_atomic(
        &self,
        run: &RunId,
        at: Timestamp,
        actor: Actor,
        reason: yunta_domain::event::StopReason,
        fence: crate::traits::WorkerStopFence,
    ) -> Result<crate::traits::AtomicLeaseTransition, StoreError> {
        dispatch_store!(
            self,
            stop_run_and_fence_workers_atomic(run, at, actor, reason, fence)
        )
    }

    pub fn close_run_and_fence_workers_atomic(
        &self,
        run: &RunId,
        at: Timestamp,
        actor: Actor,
        delivery_key: Option<String>,
    ) -> Result<Option<(String, u64)>, StoreError> {
        dispatch_store!(
            self,
            close_run_and_fence_workers_atomic(run, at, actor, delivery_key)
        )
    }

    /// Atomically verifies the active worker lease `(run, worker_id, expected_epoch)`
    /// and appends `bodies` in the same database transaction.
    ///
    /// Returns `Ok(None)` when the lease is missing, inactive, owned by another
    /// worker, or at a newer epoch.
    pub fn append_fenced_worker_events(
        &self,
        run: &RunId,
        worker_id: &str,
        expected_epoch: u64,
        actor: &Actor,
        at: Timestamp,
        bodies: &[EventBody],
    ) -> Result<Option<Vec<Event>>, StoreError> {
        dispatch_store!(
            self,
            append_fenced_worker_events(run, worker_id, expected_epoch, actor, at, bodies)
        )
    }

    /// Links an account in the tool of a bridge to a person, and answers with the person who has
    /// it: another one when the account was linked before, and then nothing changes.
    pub fn link_account(&self, link: &AccountLink) -> Result<String, StoreError> {
        dispatch_store!(self, link_account(link))
    }

    /// Whether there was a link to take away.
    pub fn unlink_account(&self, bridge: &BridgeName, account: &str) -> Result<bool, StoreError> {
        dispatch_store!(self, unlink_account(bridge, account))
    }

    /// Whether `bridge` had any link to take away.
    pub fn unlink_accounts_of(&self, bridge: &BridgeName) -> Result<bool, StoreError> {
        dispatch_store!(self, unlink_accounts_of(bridge))
    }

    /// The links of `bridge` and of `subject`, by bridge and account. What is `None` leaves none
    /// out.
    pub fn account_links(
        &self,
        bridge: Option<&BridgeName>,
        subject: Option<&str>,
    ) -> Result<Vec<AccountLink>, StoreError> {
        dispatch_store!(self, account_links(bridge, subject))
    }

    /// The person an account in the tool of a bridge is linked to.
    pub fn linked_subject(
        &self,
        bridge: &BridgeName,
        account: &str,
    ) -> Result<Option<String>, StoreError> {
        dispatch_store!(self, linked_subject(bridge, account))
    }

    /// Whether an earlier request used up the delivery of a bridge that `key` names.
    pub fn delivery_used(&self, key: &str) -> Result<bool, StoreError> {
        dispatch_store!(self, delivery_used(key))
    }

    /// Uses up a delivery of a bridge. `false` when an earlier request did.
    pub fn use_delivery(&self, key: &str, at_ms: i64) -> Result<bool, StoreError> {
        dispatch_store!(self, use_delivery(key, at_ms))
    }

    pub fn get_adoption_level(&self, project_id: &str, pack_ref: &str) -> Result<u8, StoreError> {
        dispatch_store!(self, get_adoption_level(project_id, pack_ref))
    }

    pub fn set_adoption_level(
        &self,
        project_id: &str,
        pack_ref: &str,
        level: u8,
        at_ms: i64,
    ) -> Result<(), StoreError> {
        dispatch_store!(self, set_adoption_level(project_id, pack_ref, level, at_ms))
    }

    pub fn record_learning_signal(&self, signal: &LearningSignal) -> Result<u64, StoreError> {
        dispatch_store!(self, record_learning_signal(signal))
    }

    pub fn list_learning_signals(
        &self,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<LearningSignal>, StoreError> {
        dispatch_store!(self, list_learning_signals(since_seq, limit))
    }

    pub fn list_learning_signals_for_project(
        &self,
        project_id: Option<&str>,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<LearningSignal>, StoreError> {
        dispatch_store!(
            self,
            list_learning_signals_for_project(project_id, since_seq, limit)
        )
    }

    pub fn purge_learning_by_run(&self, run_id: &str) -> Result<usize, StoreError> {
        dispatch_store!(self, purge_learning_by_run(run_id))
    }

    pub fn purge_learning_by_actor(&self, actor_id: &str) -> Result<usize, StoreError> {
        dispatch_store!(self, purge_learning_by_actor(actor_id))
    }

    pub fn prune_learning_before(&self, cutoff_ms: i64) -> Result<usize, StoreError> {
        dispatch_store!(self, prune_learning_before(cutoff_ms))
    }

    pub fn prune_metrics_before(&self, cutoff_ms: i64) -> Result<usize, StoreError> {
        dispatch_store!(self, prune_metrics_before(cutoff_ms))
    }

    pub fn upsert_learning_proposal(&self, proposal: &LearningProposal) -> Result<(), StoreError> {
        dispatch_store!(self, upsert_learning_proposal(proposal))
    }

    pub fn list_learning_proposals(&self) -> Result<Vec<LearningProposal>, StoreError> {
        dispatch_store!(self, list_learning_proposals())
    }

    pub fn upsert_flaky_test(
        &self,
        project_id: &str,
        test_id: &str,
        last_seen_ms: i64,
        quarantined: bool,
    ) -> Result<(), StoreError> {
        dispatch_store!(
            self,
            upsert_flaky_test(project_id, test_id, last_seen_ms, quarantined)
        )
    }

    pub fn list_flaky_tests(&self) -> Result<Vec<FlakyTestRecord>, StoreError> {
        dispatch_store!(self, list_flaky_tests())
    }

    pub fn compute_metrics_summary(&self) -> Result<MetricsSummaryView, StoreError> {
        dispatch_store!(self, compute_metrics_summary())
    }

    pub fn compute_metrics_summary_for_project(
        &self,
        project_id: Option<&str>,
    ) -> Result<MetricsSummaryView, StoreError> {
        dispatch_store!(self, compute_metrics_summary_for_project(project_id))
    }

    pub fn compute_metrics_summary_for_project_since(
        &self,
        project_id: Option<&str>,
        since_ms: Option<i64>,
    ) -> Result<MetricsSummaryView, StoreError> {
        self.compute_metrics_summary_for_project_window(project_id, since_ms, None)
    }

    /// Includes the start of the period and excludes its end.
    pub fn compute_metrics_summary_for_project_window(
        &self,
        project_id: Option<&str>,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
    ) -> Result<MetricsSummaryView, StoreError> {
        dispatch_store!(
            self,
            compute_metrics_summary_for_project_window(project_id, since_ms, until_ms)
        )
    }

    pub fn publish_public_event(
        &self,
        at_ms: i64,
        run_id: &str,
        event: &PublicEvent,
    ) -> Result<i64, StoreError> {
        dispatch_store!(self, publish_public_event(at_ms, run_id, event))
    }

    pub fn upsert_merge_queue_item(&self, item: &MergeQueueItem) -> Result<(), StoreError> {
        dispatch_store!(self, upsert_merge_queue_item(item))
    }

    pub fn insert_merge_queue_item_if_absent(
        &self,
        item: &MergeQueueItem,
    ) -> Result<bool, StoreError> {
        dispatch_store!(self, insert_merge_queue_item_if_absent(item))
    }

    pub fn cas_upsert_merge_queue_item(
        &self,
        item: &MergeQueueItem,
        expected_updated_at_ms: i64,
        expected_state: Option<yunta_domain::merge_queue::MergeQueueItemState>,
    ) -> Result<bool, StoreError> {
        dispatch_store!(
            self,
            cas_upsert_merge_queue_item(item, expected_updated_at_ms, expected_state)
        )
    }

    pub fn enqueue_merge_queue_item_with_parent_binding_atomic(
        &self,
        item: &MergeQueueItem,
        expected_existing: Option<(i64, yunta_domain::merge_queue::MergeQueueItemState)>,
    ) -> Result<crate::traits::EnqueueMergeQueueOutcome, StoreError> {
        dispatch_store!(
            self,
            enqueue_merge_queue_item_with_parent_binding_atomic(item, expected_existing)
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finalize_merge_queue_item_merged_atomic(
        &self,
        item: &MergeQueueItem,
        expected_rejudging_rev: i64,
        synced_sha: &str,
        merge_sha: &str,
        receipt_digest: Option<&Digest>,
        audit_detail: &str,
        at_ms: i64,
    ) -> Result<bool, StoreError> {
        dispatch_store!(
            self,
            finalize_merge_queue_item_merged_atomic(
                item,
                expected_rejudging_rev,
                synced_sha,
                merge_sha,
                receipt_digest,
                audit_detail,
                at_ms
            )
        )
    }

    pub fn get_merge_queue_item(
        &self,
        item_id: &str,
    ) -> Result<Option<MergeQueueItem>, StoreError> {
        dispatch_store!(self, get_merge_queue_item(item_id))
    }

    pub fn list_merge_queue_items(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<MergeQueueItem>, StoreError> {
        dispatch_store!(self, list_merge_queue_items(project_id))
    }

    pub fn find_merge_queue_item_for_run_strict(
        &self,
        project_id: &str,
        run_id: &str,
        pr_number: Option<u64>,
    ) -> Result<Option<MergeQueueItem>, StoreError> {
        dispatch_store!(
            self,
            find_merge_queue_item_for_run_strict(project_id, run_id, pr_number)
        )
    }

    pub fn append_merge_queue_event(
        &self,
        item_id: &str,
        at_ms: i64,
        kind: MergeQueueEventKind,
        detail: &str,
        sha: Option<&str>,
        receipt_digest: Option<&Digest>,
    ) -> Result<MergeQueueEventRecord, StoreError> {
        dispatch_store!(
            self,
            append_merge_queue_event(item_id, at_ms, kind, detail, sha, receipt_digest)
        )
    }

    pub fn list_merge_queue_events(
        &self,
        item_id: &str,
    ) -> Result<Vec<MergeQueueEventRecord>, StoreError> {
        dispatch_store!(self, list_merge_queue_events(item_id))
    }

    pub fn upsert_tracked_pr(&self, rec: &TrackedPrRecord) -> Result<(), StoreError> {
        dispatch_store!(self, upsert_tracked_pr(rec))
    }

    pub fn list_tracked_prs(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<TrackedPrRecord>, StoreError> {
        dispatch_store!(self, list_tracked_prs(project_id))
    }

    pub fn upsert_worker_node(&self, node: &WorkerNodeRecord) -> Result<(), StoreError> {
        dispatch_store!(self, upsert_worker_node(node))
    }

    pub fn list_worker_nodes(&self) -> Result<Vec<WorkerNodeRecord>, StoreError> {
        dispatch_store!(self, list_worker_nodes())
    }

    pub fn touch_worker_heartbeat(&self, worker_id: &str, now_ms: i64) -> Result<bool, StoreError> {
        dispatch_store!(self, touch_worker_heartbeat(worker_id, now_ms))
    }

    pub fn touch_worker_lease_heartbeat(
        &self,
        run_id: &str,
        worker_id: &str,
        expected_epoch: u64,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        dispatch_store!(
            self,
            touch_worker_lease_heartbeat(run_id, worker_id, expected_epoch, now_ms)
        )
    }

    pub fn enqueue_worker_run(&self, row: &WorkerQueueRow) -> Result<(), StoreError> {
        dispatch_store!(self, enqueue_worker_run(row))
    }

    pub fn list_worker_queue(&self, pool: Option<&str>) -> Result<Vec<WorkerQueueRow>, StoreError> {
        dispatch_store!(self, list_worker_queue(pool))
    }

    pub fn claim_explicit_queued_run_atomic(
        &self,
        run_id: &str,
        worker_id: &str,
        leased_at_ms: i64,
        max_concurrent_for_project: Option<u32>,
    ) -> Result<crate::traits::ExplicitClaimOutcome, StoreError> {
        dispatch_store!(
            self,
            claim_explicit_queued_run_atomic(
                run_id,
                worker_id,
                leased_at_ms,
                max_concurrent_for_project
            )
        )
    }

    pub fn claim_next_queued_run_atomic(
        &self,
        pool: &str,
        project_scope: Option<&str>,
        worker_id: &str,
        leased_at_ms: i64,
        per_project_limits: &std::collections::BTreeMap<String, u32>,
        fallback_max_concurrent: Option<u32>,
    ) -> Result<Option<crate::traits::ClaimedQueuedRun>, StoreError> {
        dispatch_store!(
            self,
            claim_next_queued_run_atomic(
                pool,
                project_scope,
                worker_id,
                leased_at_ms,
                per_project_limits,
                fallback_max_concurrent
            )
        )
    }

    pub fn get_worker_lease(&self, run_id: &str) -> Result<Option<WorkerLeaseRecord>, StoreError> {
        dispatch_store!(self, get_worker_lease(run_id))
    }

    pub fn get_worker_lease_with_meta(
        &self,
        run_id: &str,
    ) -> Result<Option<ActiveWorkerLeaseRow>, StoreError> {
        dispatch_store!(self, get_worker_lease_with_meta(run_id))
    }

    pub fn get_worker_lease_row(
        &self,
        run_id: &str,
    ) -> Result<Option<ActiveWorkerLeaseRow>, StoreError> {
        dispatch_store!(self, get_worker_lease_row(run_id))
    }

    pub fn is_object_scoped_to_run(
        &self,
        run_id: &str,
        digest: &Digest,
    ) -> Result<bool, StoreError> {
        dispatch_store!(self, is_object_scoped_to_run(run_id, digest))
    }

    pub fn is_worker_upload_authorized(
        &self,
        run_id: &str,
        digest: &Digest,
    ) -> Result<bool, StoreError> {
        dispatch_store!(self, is_worker_upload_authorized(run_id, digest))
    }

    pub fn is_object_owned_by_other_run(
        &self,
        run_id: &str,
        digest: &Digest,
    ) -> Result<bool, StoreError> {
        dispatch_store!(self, is_object_owned_by_other_run(run_id, digest))
    }

    pub fn list_active_worker_leases(&self) -> Result<Vec<ActiveWorkerLeaseRow>, StoreError> {
        dispatch_store!(self, list_active_worker_leases())
    }

    pub fn upsert_initiative(
        &self,
        spec: &InitiativeSpec,
        view: &InitiativeView,
    ) -> Result<(), StoreError> {
        dispatch_store!(self, upsert_initiative(spec, view))
    }

    pub fn get_initiative(
        &self,
        initiative_id: &str,
    ) -> Result<Option<(InitiativeSpec, InitiativeView)>, StoreError> {
        dispatch_store!(self, get_initiative(initiative_id))
    }

    pub fn list_initiatives(&self) -> Result<Vec<InitiativeView>, StoreError> {
        dispatch_store!(self, list_initiatives())
    }

    pub fn append_initiative_event(
        &self,
        initiative_id: &str,
        at_ms: i64,
        body_json: &str,
    ) -> Result<(), StoreError> {
        dispatch_store!(
            self,
            append_initiative_event(initiative_id, at_ms, body_json)
        )
    }

    pub fn record_deployment_event(&self, rec: &DeploymentStatusRecord) -> Result<(), StoreError> {
        dispatch_store!(self, record_deployment_event(rec))
    }

    pub fn has_active_deployment_telemetry(&self, project_id: &str) -> Result<bool, StoreError> {
        dispatch_store!(self, has_active_deployment_telemetry(project_id))
    }

    pub fn get_clean_pr_streak(&self, project_id: &str, pack_ref: &str) -> Result<u32, StoreError> {
        dispatch_store!(self, get_clean_pr_streak(project_id, pack_ref))
    }

    pub fn set_clean_pr_streak(
        &self,
        project_id: &str,
        pack_ref: &str,
        streak: u32,
    ) -> Result<(), StoreError> {
        dispatch_store!(self, set_clean_pr_streak(project_id, pack_ref, streak))
    }

    pub fn demote_level_3_to_2(&self, project_id: &str, now_ms: i64) -> Result<usize, StoreError> {
        dispatch_store!(self, demote_level_3_to_2(project_id, now_ms))
    }

    pub fn seed_benchmark_runs(&self, count: usize) -> Result<(), StoreError> {
        dispatch_store!(self, seed_benchmark_runs(count))
    }

    pub fn count_live_and_waiting_runs(&self) -> Result<(usize, usize), StoreError> {
        dispatch_store!(self, count_live_and_waiting_runs())
    }

    pub fn save_run_snapshot(&self, run_id: &RunId, state: &RunState) -> Result<(), StoreError> {
        dispatch_store!(self, save_run_snapshot(run_id, state))
    }

    pub fn load_run_snapshot(&self, run_id: &RunId) -> Result<Option<RunState>, StoreError> {
        dispatch_store!(self, load_run_snapshot(run_id))
    }

    pub fn events_for_run_after(
        &self,
        run: &RunId,
        after_seq: u64,
    ) -> Result<Vec<Event>, StoreError> {
        dispatch_store!(self, events_for_run_after(run, after_seq))
    }

    pub fn events_for_run_page(
        &self,
        run: &RunId,
        after_seq: u64,
        limit: Option<usize>,
    ) -> Result<(Vec<Event>, bool), StoreError> {
        dispatch_store!(self, events_for_run_page(run, after_seq, limit))
    }

    pub fn insert_token(&self, row: &PersistedTokenRow) -> Result<(), StoreError> {
        dispatch_store!(self, insert_token(row))
    }

    pub fn list_tokens(&self) -> Result<Vec<PersistedTokenRow>, StoreError> {
        dispatch_store!(self, list_tokens())
    }

    pub fn find_token_by_hash(
        &self,
        hash_hex: &str,
    ) -> Result<Option<PersistedTokenRow>, StoreError> {
        dispatch_store!(self, find_token_by_hash(hash_hex))
    }

    pub fn revoke_token(&self, id: &str) -> Result<bool, StoreError> {
        dispatch_store!(self, revoke_token(id))
    }

    pub fn mark_token_used_once(&self, id: &str) -> Result<bool, StoreError> {
        dispatch_store!(self, mark_token_used_once(id))
    }

    pub fn max_token_seq(&self) -> Result<u64, StoreError> {
        dispatch_store!(self, max_token_seq())
    }

    pub fn append_audit_batch(
        &self,
        rows: &[(i64, String, String, String)],
    ) -> Result<(), StoreError> {
        dispatch_store!(self, append_audit_batch(rows))
    }

    pub fn list_audit_since(
        &self,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<PersistedAuditRow>, StoreError> {
        dispatch_store!(self, list_audit_since(since_seq, limit))
    }

    pub fn list_projects(&self) -> Result<Vec<(String, String)>, StoreError> {
        dispatch_store!(self, list_projects())
    }

    pub fn upsert_project(&self, name: &str, origin: &str) -> Result<(), StoreError> {
        dispatch_store!(self, upsert_project(name, origin))
    }

    pub fn remove_project(&self, name: &str) -> Result<bool, StoreError> {
        dispatch_store!(self, remove_project(name))
    }

    pub fn get_project(&self, name: &str) -> Result<Option<String>, StoreError> {
        dispatch_store!(self, get_project(name))
    }

    pub fn list_schedules(&self) -> Result<Vec<(String, String)>, StoreError> {
        dispatch_store!(self, list_schedules())
    }

    pub fn list_schedules_with_project(&self) -> Result<Vec<(String, String, String)>, StoreError> {
        dispatch_store!(self, list_schedules_with_project())
    }

    pub fn list_schedules_with_project_and_generation(
        &self,
    ) -> Result<Vec<(String, String, String, i64)>, StoreError> {
        dispatch_store!(self, list_schedules_with_project_and_generation())
    }

    pub fn get_schedule_owner(&self, name: &str) -> Result<Option<String>, StoreError> {
        dispatch_store!(self, get_schedule_owner(name))
    }

    pub fn get_schedule_with_generation(
        &self,
        name: &str,
    ) -> Result<Option<(String, String, i64)>, StoreError> {
        dispatch_store!(self, get_schedule_with_generation(name))
    }

    pub fn upsert_schedule(
        &self,
        name: &str,
        project_id: &str,
        spec_json: &str,
    ) -> Result<(), StoreError> {
        dispatch_store!(self, upsert_schedule(name, project_id, spec_json))
    }

    pub fn upsert_schedule_scoped(
        &self,
        name: &str,
        project_id: &str,
        allowed_project: Option<&str>,
        spec_json: &str,
    ) -> Result<Option<String>, StoreError> {
        dispatch_store!(
            self,
            upsert_schedule_scoped(name, project_id, allowed_project, spec_json)
        )
    }

    pub fn remove_schedule(&self, name: &str) -> Result<bool, StoreError> {
        dispatch_store!(self, remove_schedule(name))
    }

    pub fn remove_schedule_scoped(
        &self,
        name: &str,
        allowed_project: Option<&str>,
    ) -> Result<Result<bool, String>, StoreError> {
        dispatch_store!(self, remove_schedule_scoped(name, allowed_project))
    }

    pub fn claim_schedule_slot(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
    ) -> Result<bool, StoreError> {
        dispatch_store!(self, claim_schedule_slot(schedule_name, fire_at_ms))
    }

    pub fn claim_schedule_slot_scoped(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        allowed_project: Option<&str>,
        expected_generation: Option<i64>,
    ) -> Result<ClaimScheduleSlotResult, StoreError> {
        dispatch_store!(
            self,
            claim_schedule_slot_scoped(
                schedule_name,
                fire_at_ms,
                allowed_project,
                expected_generation
            )
        )
    }

    pub fn admit_schedule_slot_fenced(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        queued_at_ms: i64,
        allowed_project: Option<&str>,
        expected_generation: Option<i64>,
        candidate_run_id: &str,
    ) -> Result<crate::server_state::AdmitScheduleSlotResult, StoreError> {
        dispatch_store!(
            self,
            admit_schedule_slot_fenced(
                schedule_name,
                fire_at_ms,
                queued_at_ms,
                allowed_project,
                expected_generation,
                candidate_run_id
            )
        )
    }

    pub fn record_schedule_firing_run(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        run_id: Option<&str>,
        status: &str,
    ) -> Result<(), StoreError> {
        dispatch_store!(
            self,
            record_schedule_firing_run(schedule_name, fire_at_ms, run_id, status)
        )
    }

    pub fn complete_schedule_firing_atomic(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        run_id: Option<&str>,
        status: &str,
        delete_queue_slot_id: Option<i64>,
    ) -> Result<(), StoreError> {
        dispatch_store!(
            self,
            complete_schedule_firing_atomic(
                schedule_name,
                fire_at_ms,
                run_id,
                status,
                delete_queue_slot_id
            )
        )
    }

    pub fn reserve_schedule_firing_run(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        candidate_run_id: &str,
    ) -> Result<String, StoreError> {
        dispatch_store!(
            self,
            reserve_schedule_firing_run(schedule_name, fire_at_ms, candidate_run_id)
        )
    }

    pub fn reserve_deferred_schedule_firing(
        &self,
        slot_id: i64,
        schedule_name: &str,
        expected_project: &str,
        expected_generation: i64,
        fire_at_ms: i64,
        candidate_run_id: &str,
    ) -> Result<crate::server_state::DeferredScheduleReservation, StoreError> {
        dispatch_store!(
            self,
            reserve_deferred_schedule_firing(
                slot_id,
                schedule_name,
                expected_project,
                expected_generation,
                fire_at_ms,
                candidate_run_id
            )
        )
    }

    pub fn enqueue_schedule_slot(
        &self,
        schedule_name: &str,
        project_id: &str,
        schedule_generation: i64,
        fire_at_ms: i64,
        queued_at_ms: i64,
    ) -> Result<bool, StoreError> {
        dispatch_store!(
            self,
            enqueue_schedule_slot(
                schedule_name,
                project_id,
                schedule_generation,
                fire_at_ms,
                queued_at_ms
            )
        )
    }

    pub fn list_queued_schedule_slots(&self) -> Result<Vec<QueuedScheduleSlot>, StoreError> {
        dispatch_store!(self, list_queued_schedule_slots())
    }

    pub fn delete_queued_schedule_slot(&self, id: i64) -> Result<(), StoreError> {
        dispatch_store!(self, delete_queued_schedule_slot(id))
    }

    pub fn list_webhooks(&self) -> Result<Vec<PersistedWebhookRow>, StoreError> {
        dispatch_store!(self, list_webhooks())
    }

    pub fn get_webhook(&self, name: &str) -> Result<Option<PersistedWebhookRow>, StoreError> {
        dispatch_store!(self, get_webhook(name))
    }

    pub fn upsert_webhook(&self, name: &str, url: &str, secret: &str) -> Result<(), StoreError> {
        dispatch_store!(self, upsert_webhook(name, url, secret))
    }

    pub fn remove_webhook(&self, name: &str) -> Result<bool, StoreError> {
        dispatch_store!(self, remove_webhook(name))
    }

    pub fn increment_webhook_failed_deliveries(&self, name: &str) -> Result<(), StoreError> {
        dispatch_store!(self, increment_webhook_failed_deliveries(name))
    }

    pub fn total_failed_webhook_deliveries(&self) -> Result<u64, StoreError> {
        dispatch_store!(self, total_failed_webhook_deliveries())
    }

    pub fn append_public_event_and_enqueue_webhooks(
        &self,
        at_ms: i64,
        kind: &str,
        run_id: &str,
        body_json: &str,
    ) -> Result<u64, StoreError> {
        dispatch_store!(
            self,
            append_public_event_and_enqueue_webhooks(at_ms, kind, run_id, body_json)
        )
    }

    pub fn list_public_event_records_since(
        &self,
        since_position: u64,
        limit: usize,
    ) -> Result<Vec<PersistedPublicEventRow>, StoreError> {
        dispatch_store!(self, list_public_event_records_since(since_position, limit))
    }

    pub fn due_webhook_deliveries(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<PersistedOutboxDelivery>, StoreError> {
        dispatch_store!(self, due_webhook_deliveries(now_ms, limit))
    }

    pub fn reschedule_webhook_delivery(
        &self,
        id: i64,
        attempts: u32,
        next_attempt_at_ms: i64,
        last_error: &str,
    ) -> Result<(), StoreError> {
        dispatch_store!(
            self,
            reschedule_webhook_delivery(id, attempts, next_attempt_at_ms, last_error)
        )
    }

    pub fn mark_webhook_delivery_dead_letter(
        &self,
        id: i64,
        webhook_name: &str,
        attempts: u32,
        last_error: &str,
    ) -> Result<(), StoreError> {
        dispatch_store!(
            self,
            mark_webhook_delivery_dead_letter(id, webhook_name, attempts, last_error)
        )
    }

    pub fn record_run_starter(
        &self,
        run_id: &str,
        actor_id: &str,
        project_id: &str,
        created_at_ms: i64,
    ) -> Result<(), StoreError> {
        dispatch_store!(
            self,
            record_run_starter(run_id, actor_id, project_id, created_at_ms)
        )
    }

    pub fn get_run_starter(&self, run_id: &str) -> Result<Option<String>, StoreError> {
        dispatch_store!(self, get_run_starter(run_id))
    }

    pub fn get_run_project(&self, run_id: &str) -> Result<Option<String>, StoreError> {
        dispatch_store!(self, get_run_project(run_id))
    }

    pub fn get_run_status(&self, run_id: &str) -> Result<Option<String>, StoreError> {
        dispatch_store!(self, get_run_status(run_id))
    }

    pub fn save_policy_bundle_json(
        &self,
        bundle_json: &str,
        updated_at_ms: i64,
    ) -> Result<(), StoreError> {
        dispatch_store!(self, save_policy_bundle_json(bundle_json, updated_at_ms))
    }

    pub fn save_policy_bundle_monotonic(
        &self,
        bundle_json: &str,
        updated_at_ms: i64,
    ) -> Result<bool, StoreError> {
        dispatch_store!(
            self,
            save_policy_bundle_monotonic(bundle_json, updated_at_ms)
        )
    }

    pub fn save_policy_bundle_monotonic_with_notify(
        &self,
        bundle_json: &str,
        updated_at_ms: i64,
        notify: Option<(&str, &str)>,
    ) -> Result<bool, StoreError> {
        dispatch_store!(
            self,
            save_policy_bundle_monotonic_with_notify(bundle_json, updated_at_ms, notify)
        )
    }

    pub fn load_policy_bundle_json(&self) -> Result<Option<String>, StoreError> {
        dispatch_store!(self, load_policy_bundle_json())
    }

    pub fn clear_policy_bundle_json(&self) -> Result<(), StoreError> {
        dispatch_store!(self, clear_policy_bundle_json())
    }

    pub fn record_spend(
        &self,
        project_id: &str,
        day_key: &str,
        month_key: &str,
        used: &Used,
    ) -> Result<(Used, Used), StoreError> {
        dispatch_store!(self, record_spend(project_id, day_key, month_key, used))
    }

    pub fn get_spend(
        &self,
        project_id: &str,
        day_key: &str,
        month_key: &str,
    ) -> Result<(Used, Used), StoreError> {
        dispatch_store!(self, get_spend(project_id, day_key, month_key))
    }

    pub fn spend_by_project(
        &self,
        period: LimitPeriod,
        key: &str,
    ) -> Result<Vec<(String, Used)>, StoreError> {
        dispatch_store!(self, spend_by_project(period, key))
    }

    pub fn record_opened_place(
        &self,
        actor_key: &str,
        decision_id: &str,
        run_id: &str,
        place: &str,
        opened_at_ms: i64,
    ) -> Result<(), StoreError> {
        dispatch_store!(
            self,
            record_opened_place(actor_key, decision_id, run_id, place, opened_at_ms)
        )
    }

    pub fn opened_places_for_actor(
        &self,
        actor_key: &str,
        decision_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        dispatch_store!(self, opened_places_for_actor(actor_key, decision_id))
    }

    pub fn keep_voice(&self, records: &[crate::voice::VoiceRecord]) -> Result<(), StoreError> {
        dispatch_store!(self, keep_voice(records))
    }

    pub fn voice_before(
        &self,
        run: &RunId,
        session: &yunta_domain::id::SessionId,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<crate::voice::VoiceRecord>, StoreError> {
        dispatch_store!(self, voice_before(run, session, before, limit))
    }

    pub fn open_side_exchange(
        &self,
        question: &crate::side_chat::SideQuestion,
    ) -> Result<crate::side_chat::SideChatOpening, StoreError> {
        dispatch_store!(self, open_side_exchange(question))
    }

    pub fn write_side_exchange(
        &self,
        chat: &crate::side_chat::SideChatKey,
        id: u64,
        body: &str,
        open: bool,
        lost_before: Timestamp,
    ) -> Result<bool, StoreError> {
        dispatch_store!(self, write_side_exchange(chat, id, body, open, lost_before))
    }

    pub fn charge_side_exchange(
        &self,
        chat: &crate::side_chat::SideChatKey,
        id: u64,
        used: &Used,
    ) -> Result<(), StoreError> {
        dispatch_store!(self, charge_side_exchange(chat, id, used))
    }

    pub fn side_exchanges(
        &self,
        chat: &crate::side_chat::SideChatKey,
    ) -> Result<Vec<crate::side_chat::SideChatRecord>, StoreError> {
        dispatch_store!(self, side_exchanges(chat))
    }

    pub fn open_side_chats(
        &self,
        run: &RunId,
    ) -> Result<Vec<crate::side_chat::SideChatKey>, StoreError> {
        dispatch_store!(self, open_side_chats(run))
    }

    pub fn side_chat_charges(
        &self,
        person: &str,
        since: Timestamp,
    ) -> Result<Vec<(Timestamp, Used)>, StoreError> {
        dispatch_store!(self, side_chat_charges(person, since))
    }

    pub fn side_chat_day(&self, person: &str, since: Timestamp) -> Result<Used, StoreError> {
        dispatch_store!(self, side_chat_day(person, since))
    }

    pub fn side_ledger_is_open(
        &self,
        ledger: &RunId,
        lost_before: Timestamp,
    ) -> Result<bool, StoreError> {
        dispatch_store!(self, side_ledger_is_open(ledger, lost_before))
    }

    pub fn upsert_web_sessions(
        &self,
        rows: &[crate::server_state::PersistedWebSessionRow],
    ) -> Result<(), StoreError> {
        dispatch_store!(self, upsert_web_sessions(rows))
    }

    pub fn get_web_session(
        &self,
        session_hash: &str,
    ) -> Result<Option<crate::server_state::PersistedWebSessionRow>, StoreError> {
        dispatch_store!(self, get_web_session(session_hash))
    }

    pub fn touch_web_session(
        &self,
        session_hash: &str,
        last_active_ms: i64,
        new_expires_at_ms: i64,
    ) -> Result<bool, StoreError> {
        dispatch_store!(
            self,
            touch_web_session(session_hash, last_active_ms, new_expires_at_ms)
        )
    }

    pub fn delete_web_session(&self, session_hash: &str) -> Result<bool, StoreError> {
        dispatch_store!(self, delete_web_session(session_hash))
    }

    pub fn delete_web_session_if_expired(
        &self,
        session_hash: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        dispatch_store!(self, delete_web_session_if_expired(session_hash, now_ms))
    }

    pub fn insert_oidc_pending_login(
        &self,
        row: &crate::server_state::PersistedOidcPendingLogin,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        dispatch_store!(self, insert_oidc_pending_login(row, now_ms))
    }

    pub fn take_oidc_pending_login(
        &self,
        state_hash: &str,
        now_ms: i64,
    ) -> Result<Option<crate::server_state::PersistedOidcPendingLogin>, StoreError> {
        dispatch_store!(self, take_oidc_pending_login(state_hash, now_ms))
    }

    pub fn prune_expired_web_sessions(
        &self,
        now_ms: i64,
        idle_cutoff_ms: i64,
    ) -> Result<usize, StoreError> {
        dispatch_store!(self, prune_expired_web_sessions(now_ms, idle_cutoff_ms))
    }

    pub fn add_gateway_run_usage(
        &self,
        run_id: &str,
        delta_tokens: u64,
        now_ms: i64,
        limit_tokens: Option<u64>,
    ) -> Result<(u64, bool), StoreError> {
        dispatch_store!(
            self,
            add_gateway_run_usage(run_id, delta_tokens, now_ms, limit_tokens)
        )
    }

    pub fn settle_gateway_run_usage(
        &self,
        run_id: &str,
        reserved_tokens: u64,
        observed_tokens: u64,
        now_ms: i64,
    ) -> Result<u64, StoreError> {
        dispatch_store!(
            self,
            settle_gateway_run_usage(run_id, reserved_tokens, observed_tokens, now_ms)
        )
    }

    pub fn get_gateway_run_usage(&self, run_id: &str) -> Result<u64, StoreError> {
        dispatch_store!(self, get_gateway_run_usage(run_id))
    }

    pub fn seed_gateway_run_usage_floor(
        &self,
        run_id: &str,
        floor_tokens: u64,
        now_ms: i64,
    ) -> Result<u64, StoreError> {
        dispatch_store!(
            self,
            seed_gateway_run_usage_floor(run_id, floor_tokens, now_ms)
        )
    }

    pub fn check_and_increment_rate_limit(
        &self,
        actor_key: &str,
        window_minute: i64,
        limit_per_minute: u32,
    ) -> Result<bool, StoreError> {
        dispatch_store!(
            self,
            check_and_increment_rate_limit(actor_key, window_minute, limit_per_minute)
        )
    }

    pub fn get_workflow_draft_pr(
        &self,
        project_id: &str,
        workflow_name: &str,
    ) -> Result<Option<crate::server_state::PersistedWorkflowDraftPr>, StoreError> {
        dispatch_store!(self, get_workflow_draft_pr(project_id, workflow_name))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_workflow_draft_pr(
        &self,
        project_id: &str,
        workflow_name: &str,
        branch_name: &str,
        pr_number: u64,
        revision: &str,
        head_sha: &str,
        updated_at_ms: i64,
    ) -> Result<(), StoreError> {
        dispatch_store!(
            self,
            upsert_workflow_draft_pr(
                project_id,
                workflow_name,
                branch_name,
                pr_number,
                revision,
                head_sha,
                updated_at_ms
            )
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn cas_upsert_workflow_draft_pr(
        &self,
        draft: &crate::server_state::PersistedWorkflowDraftPr,
        expected_revision: Option<&str>,
    ) -> Result<bool, StoreError> {
        dispatch_store!(self, cas_upsert_workflow_draft_pr(draft, expected_revision))
    }

    pub fn delete_workflow_draft_pr(
        &self,
        project_id: &str,
        workflow_name: &str,
    ) -> Result<bool, StoreError> {
        dispatch_store!(self, delete_workflow_draft_pr(project_id, workflow_name))
    }

    pub fn delete_workflow_draft_pr_if_revision(
        &self,
        project_id: &str,
        workflow_name: &str,
        expected_revision: &str,
    ) -> Result<bool, StoreError> {
        dispatch_store!(
            self,
            delete_workflow_draft_pr_if_revision(project_id, workflow_name, expected_revision)
        )
    }

    pub fn try_acquire_merge_queue_reconcile_lock(
        &self,
        project_id: &str,
        holder_id: &str,
        now_ms: i64,
        ttl_ms: i64,
    ) -> Result<bool, StoreError> {
        dispatch_store!(
            self,
            try_acquire_merge_queue_reconcile_lock(project_id, holder_id, now_ms, ttl_ms)
        )
    }

    pub fn release_merge_queue_reconcile_lock(
        &self,
        project_id: &str,
        holder_id: &str,
    ) -> Result<(), StoreError> {
        dispatch_store!(
            self,
            release_merge_queue_reconcile_lock(project_id, holder_id)
        )
    }

    pub fn is_merge_queue_reconcile_lock_held(
        &self,
        project_id: &str,
        holder_id: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        dispatch_store!(
            self,
            is_merge_queue_reconcile_lock_held(project_id, holder_id, now_ms)
        )
    }
}

impl EventStore for ControlStore {
    fn append(&self, event: &Event) -> Result<(), StoreError> {
        dispatch_store!(self, append(event))
    }

    fn events_for_run(&self, run: &RunId) -> Result<Vec<Event>, StoreError> {
        dispatch_store!(self, events_for_run(run))
    }

    fn public_events_since(
        &self,
        since_position: u64,
        limit: u32,
    ) -> Result<Vec<PublicEventRow>, StoreError> {
        dispatch_store!(self, public_events_since(since_position, limit))
    }

    fn last_public_event(&self) -> Result<u64, StoreError> {
        dispatch_store!(self, last_public_event())
    }

    fn list_runs(&self) -> Result<Vec<RunSummary>, StoreError> {
        dispatch_store!(self, list_runs())
    }

    fn count_places_taken(&self) -> Result<usize, StoreError> {
        dispatch_store!(self, count_places_taken())
    }

    fn due_tasks(&self, now: Timestamp) -> Result<Vec<DueTask>, StoreError> {
        dispatch_store!(self, due_tasks(now))
    }

    fn list_open_decisions(&self) -> Result<Vec<OpenDecisionRow>, StoreError> {
        dispatch_store!(self, list_open_decisions())
    }

    fn decision_run_id(&self, decision: &DecisionId) -> Result<Option<RunId>, StoreError> {
        dispatch_store!(self, decision_run_id(decision))
    }

    fn record_object_ref(
        &self,
        owner: ObjectRefOwner,
        owner_id: &str,
        digest: &Digest,
    ) -> Result<(), StoreError> {
        dispatch_store!(self, record_object_ref(owner, owner_id, digest))
    }

    fn referenced_objects(&self) -> Result<Vec<Digest>, StoreError> {
        dispatch_store!(self, referenced_objects())
    }

    fn get_cursor(&self, stream: &str, reader: &str) -> Result<Option<u64>, StoreError> {
        dispatch_store!(self, get_cursor(stream, reader))
    }

    fn set_cursor(&self, stream: &str, reader: &str, cursor: u64) -> Result<(), StoreError> {
        dispatch_store!(self, set_cursor(stream, reader, cursor))
    }

    fn enqueue_outbox(&self, topic: &str, payload: &str, at: Timestamp) -> Result<i64, StoreError> {
        dispatch_store!(self, enqueue_outbox(topic, payload, at))
    }

    fn pending_outbox(&self, limit: u32) -> Result<Vec<OutboxEntry>, StoreError> {
        dispatch_store!(self, pending_outbox(limit))
    }

    fn complete_outbox(&self, id: i64) -> Result<(), StoreError> {
        dispatch_store!(self, complete_outbox(id))
    }

    fn rebuild_projections(&self) -> Result<(), StoreError> {
        dispatch_store!(self, rebuild_projections())
    }

    fn backup(&self, destination: &Path) -> Result<(), StoreError> {
        dispatch_store!(self, backup(destination))
    }
}

/// Unified content-addressed object storage backend (local disk or S3-compatible).
pub enum BlobBackend {
    Local(LocalBlobStore),
    S3(S3BlobStore),
}

impl From<LocalBlobStore> for BlobBackend {
    fn from(store: LocalBlobStore) -> Self {
        Self::Local(store)
    }
}

impl From<S3BlobStore> for BlobBackend {
    fn from(store: S3BlobStore) -> Self {
        Self::S3(store)
    }
}

impl BlobBackend {
    /// Returns the underlying [`S3BlobStore`] when configured for S3-compatible storage.
    #[must_use]
    pub fn as_s3(&self) -> Option<&S3BlobStore> {
        match self {
            Self::S3(s3) => Some(s3),
            Self::Local(_) => None,
        }
    }

    /// Returns the underlying [`LocalBlobStore`] when configured for local filesystem storage.
    #[must_use]
    pub fn as_local(&self) -> Option<&LocalBlobStore> {
        match self {
            Self::Local(local) => Some(local),
            Self::S3(_) => None,
        }
    }

    /// Returns elapsed duration since `digest` was last modified on local storage, or `None`
    /// when unknown or stored remotely in S3.
    #[must_use]
    pub fn modified_age(&self, digest: &Digest) -> Option<std::time::Duration> {
        match self {
            Self::Local(local) => local.modified_age(digest),
            Self::S3(_) => None,
        }
    }

    /// Atomically deletes `digest` only if it is older than `grace` under the local blob store
    /// write lock (returns `Ok(false)` for S3 where remote object age is not checked locally).
    pub fn delete_if_older_than(
        &self,
        digest: &Digest,
        grace: std::time::Duration,
    ) -> Result<bool, StoreError> {
        match self {
            Self::Local(local) => local.delete_if_older_than(digest, grace),
            Self::S3(_) => Ok(false),
        }
    }

    /// Returns the stored size in bytes for `digest`, or `None` when absent or unreadable.
    #[must_use]
    pub fn size(&self, digest: &Digest) -> Option<u64> {
        match self {
            Self::Local(local) => local.size(digest),
            Self::S3(s3) => s3.size(digest),
        }
    }
}

impl BlobStore for BlobBackend {
    fn put(&self, bytes: &[u8], max_size: u64) -> Result<Digest, StoreError> {
        match self {
            Self::Local(s) => s.put(bytes, max_size),
            Self::S3(s) => s.put(bytes, max_size),
        }
    }

    fn get(&self, digest: &Digest) -> Result<Vec<u8>, StoreError> {
        match self {
            Self::Local(s) => s.get(digest),
            Self::S3(s) => s.get(digest),
        }
    }

    fn exists(&self, digest: &Digest) -> bool {
        match self {
            Self::Local(s) => s.exists(digest),
            Self::S3(s) => s.exists(digest),
        }
    }

    fn delete(&self, digest: &Digest) -> Result<bool, StoreError> {
        match self {
            Self::Local(s) => s.delete(digest),
            Self::S3(s) => s.delete(digest),
        }
    }

    fn list(&self) -> Result<Vec<Digest>, StoreError> {
        match self {
            Self::Local(s) => s.list(),
            Self::S3(s) => s.list(),
        }
    }
}
