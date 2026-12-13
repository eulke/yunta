//! Durable PostgreSQL persistence for Control Plane operational tables:
//! tokens, audit log, projects, schedules, webhooks/outbox, run starters,
//! policy bundles, spend totals, run snapshots, workers/leases/queues,
//! merge queue, learning, initiatives, adoption, and knowledge index.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use yunta_domain::cluster::{
    DeploymentOutcome, DeploymentStatusRecord, WorkerLeaseRecord, WorkerNodeRecord,
};
use yunta_domain::event::{Event, EventBody, PublicEvent};
use yunta_domain::fold::RunState;
use yunta_domain::id::{Digest, RunId, Seq, Timestamp};
use yunta_domain::initiative::{InitiativeSpec, InitiativeView};
use yunta_domain::learning::{LearningProposal, LearningSignal};
use yunta_domain::merge_queue::{
    MergeQueueEventKind, MergeQueueEventRecord, MergeQueueItem, TrackedPrRecord,
};
use yunta_domain::metrics::{
    EconomicsMetrics, FlakyTestRecord, FlowMetrics, HarnessHealthMetrics, MetricsSummaryView,
    QualityReworkMetrics,
};

use crate::postgres::{
    get_client, insert_public_event_in_tx, pg_err, PostgresStore, POSTGRES_LEARNING_EVENTS_LOCK_KEY,
};
use crate::server_state::{
    PersistedAuditRow, PersistedOutboxDelivery, PersistedPublicEventRow, PersistedTokenRow,
    PersistedWebhookRow, QueuedScheduleSlot,
};
use crate::sqlite::deserialize_event_body;
use crate::traits::{ActiveWorkerLeaseRow, StoreError, WorkerQueueRow};

/// Default basis-points denominator representing 100.00% clean delivery rate.
const BASIS_POINTS_WHOLE: u64 = 10_000;

impl PostgresStore {
    /// Returns the highest persisted `(count)` seed for monotonic ULID generation across restarts.
    pub fn max_event_rowid(&self) -> Result<u64, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let row = client
                .query_one("SELECT COUNT(*)::BIGINT FROM events", &[])
                .await
                .map_err(pg_err)?;
            let count: i64 = row.get(0);
            Ok(u64::try_from(count).unwrap_or(0))
        })
    }

    /// Returns the latest recorded sequence number for `run` directly from `events`.
    pub fn last_seq_for_run(&self, run: &RunId) -> Result<Option<Seq>, StoreError> {
        let pool = self.pool();
        let run_s = run.as_str().to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT MAX(seq) FROM events WHERE run_id = $1")
                .await
                .map_err(pg_err)?;
            let row = client.query_one(&stmt, &[&run_s]).await.map_err(pg_err)?;
            let seq_opt: Option<i64> = row.get(0);
            match seq_opt {
                Some(seq_i) if seq_i > 0 => Ok(Some(Seq::new(u64::try_from(seq_i).unwrap_or(1))?)),
                _ => Ok(None),
            }
        })
    }

    /// Returns all leased worktree paths recorded for `run` from newest to oldest.
    pub fn leased_trees_for_run(&self, run: &RunId) -> Result<Vec<String>, StoreError> {
        let pool = self.pool();
        let run_s = run.as_str().to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT body_json::text FROM events
                     WHERE run_id = $1 AND kind = 'tree_leased'
                     ORDER BY seq DESC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[&run_s]).await.map_err(pg_err)?;
            let mut out = Vec::new();
            for row in rows {
                let raw: String = row.get(0);
                if let EventBody::TreeLeased { tree, .. } = deserialize_event_body(&raw)? {
                    out.push(tree);
                }
            }
            Ok(out)
        })
    }

    /// Returns the latest bound or rebound branch name recorded for `run`.
    pub fn latest_branch_for_run(&self, run: &RunId) -> Result<Option<String>, StoreError> {
        let pool = self.pool();
        let run_s = run.as_str().to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT body_json::text FROM events
                     WHERE run_id = $1 AND kind IN ('branch_bound', 'branch_rebound')
                     ORDER BY seq DESC LIMIT 1",
                )
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&run_s]).await.map_err(pg_err)?;
            let Some(r) = row else {
                return Ok(None);
            };
            let raw: String = r.get(0);
            Ok(match deserialize_event_body(&raw)? {
                EventBody::BranchRebound { new_branch, .. } => Some(new_branch),
                EventBody::BranchBound { branch_name, .. } => Some(branch_name),
                _ => None,
            })
        })
    }

    /// Lists all active `(branch_name, run_id)` bindings recorded in `active_branches`.
    pub fn active_branches(&self) -> Result<Vec<(String, RunId)>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT branch_name, run_id FROM active_branches ORDER BY branch_name ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let branch: String = row.get(0);
                let run_s: String = row.get(1);
                out.push((branch, RunId::parse(run_s)?));
            }
            Ok(out)
        })
    }

    /// Records an active worktree relative path bound to `run`.
    pub fn record_active_worktree(
        &self,
        worktree_rel_path: &str,
        run: &RunId,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let rel = worktree_rel_path.to_string();
        let run_s = run.as_str().to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO active_worktrees (worktree_rel_path, run_id)
                     VALUES ($1, $2)
                     ON CONFLICT (worktree_rel_path) DO UPDATE SET run_id = EXCLUDED.run_id",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&rel, &run_s])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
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
        let pool = self.pool();
        let src = canonical_source_key.to_string();
        let sha = commit_sha.to_string();
        let path = doc_path.to_string();
        let prec = i32::from(source_precedence);
        let body = content.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO knowledge_index
                     (canonical_source_key, commit_sha, doc_path, source_precedence, content)
                     VALUES ($1, $2, $3, $4, $5)
                     ON CONFLICT (canonical_source_key, commit_sha, doc_path) DO UPDATE SET
                       source_precedence = EXCLUDED.source_precedence,
                       content = EXCLUDED.content",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&src, &sha, &path, &prec, &body])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Persists the folded [`RunState`] snapshot for `run_id`.
    pub fn save_run_snapshot(&self, run_id: &RunId, state: &RunState) -> Result<(), StoreError> {
        let pool = self.pool();
        let run_s = run_id.as_str().to_string();
        let seq_i = i64::try_from(state.last_seq).unwrap_or(0);
        let state_val = serde_json::to_value(state)?;
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO run_snapshots (run_id, seq, state_json)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (run_id) DO UPDATE SET
                       seq = EXCLUDED.seq,
                       state_json = EXCLUDED.state_json
                     WHERE EXCLUDED.seq >= run_snapshots.seq",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&run_s, &seq_i, &state_val])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Loads the latest persisted [`RunState`] snapshot for `run_id`.
    pub fn load_run_snapshot(&self, run_id: &RunId) -> Result<Option<RunState>, StoreError> {
        Ok(self.run_snapshot(run_id)?.map(|(_, s)| s))
    }

    /// Reads events for `run` strictly after `after_seq`, ordered by `seq ASC`.
    pub fn events_for_run_after(
        &self,
        run: &RunId,
        after_seq: u64,
    ) -> Result<Vec<Event>, StoreError> {
        let pool = self.pool();
        let run_clone = run.clone();
        let after_i = i64::try_from(after_seq).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT seq, at_ms, actor_json::text, body_json::text
                     FROM events WHERE run_id = $1 AND seq > $2 ORDER BY seq ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client
                .query(&stmt, &[&run_clone.as_str(), &after_i])
                .await
                .map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let seq_i: i64 = row.get(0);
                let at_ms: i64 = row.get(1);
                let actor_json: String = row.get(2);
                let body_json: String = row.get(3);
                out.push(Event {
                    run: run_clone.clone(),
                    seq: Seq::new(u64::try_from(seq_i).unwrap_or(1))?,
                    at: Timestamp::from_millis(at_ms),
                    actor: serde_json::from_str(&actor_json)?,
                    body: deserialize_event_body(&body_json)?,
                });
            }
            Ok(out)
        })
    }

    /// Returns `(running, waiting)` run counts directly from PostgreSQL.
    pub fn count_live_and_waiting_runs(&self) -> Result<(usize, usize), StoreError> {
        let pool = self.pool();
        let run_counts = self.run_counts();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let counts = crate::postgres::count_live_and_waiting_on_client(&client).await?;
            run_counts.store(counts.0, counts.1);
            Ok(counts)
        })
    }

    // -------------------------------------------------------------------------
    // Identity mappings, delegated approvals, adoption, deployment
    // -------------------------------------------------------------------------

    /// Registers an immutable external-account -> OIDC subject mapping in `identity_mappings`.
    pub fn set_identity_mapping(
        &self,
        provider: &str,
        external_account_id: &str,
        oidc_subject: &str,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let p = provider.to_string();
        let ext = external_account_id.to_string();
        let sub = oidc_subject.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO identity_mappings (provider, external_account_id, oidc_subject)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (provider, external_account_id) DO NOTHING",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&p, &ext, &sub])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Resolves `external_account_id` for `provider` from `identity_mappings`.
    pub fn resolve_identity_mapping(
        &self,
        provider: &str,
        external_account_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let pool = self.pool();
        let p = provider.to_string();
        let ext = external_account_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT oidc_subject FROM identity_mappings
                     WHERE provider = $1 AND external_account_id = $2",
                )
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&p, &ext]).await.map_err(pg_err)?;
            Ok(row.map(|r| r.get(0)))
        })
    }

    /// Records `webhook_event_id` in `delegated_approvals`; returns `false` on replay.
    pub fn record_delegated_approval_once(
        &self,
        webhook_event_id: &str,
        at_ms: i64,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let eid = webhook_event_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO delegated_approvals (webhook_event_id, at_ms)
                     VALUES ($1, $2)
                     ON CONFLICT (webhook_event_id) DO NOTHING",
                )
                .await
                .map_err(pg_err)?;
            let inserted = client
                .execute(&stmt, &[&eid, &at_ms])
                .await
                .map_err(pg_err)?;
            Ok(inserted > 0)
        })
    }

    /// Reads the persisted adoption level for `(project_id, pack_ref)` (`0` default).
    pub fn get_adoption_level(&self, project_id: &str, pack_ref: &str) -> Result<u8, StoreError> {
        let pool = self.pool();
        let proj = project_id.to_string();
        let pack = pack_ref.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT level FROM adoption_state WHERE project_id = $1 AND pack_ref = $2",
                )
                .await
                .map_err(pg_err)?;
            let row = client
                .query_opt(&stmt, &[&proj, &pack])
                .await
                .map_err(pg_err)?;
            Ok(row
                .map(|r| u8::try_from(r.get::<_, i32>(0)).unwrap_or(0))
                .unwrap_or(0))
        })
    }

    /// Updates `(project_id, pack_ref)` in `adoption_state` and appends an audit row.
    pub fn set_adoption_level(
        &self,
        project_id: &str,
        pack_ref: &str,
        level: u8,
        at_ms: i64,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let proj = project_id.to_string();
        let pack = pack_ref.to_string();
        let lvl = i32::from(level);
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "INSERT INTO adoption_state (project_id, pack_ref, level)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (project_id, pack_ref) DO UPDATE SET level = EXCLUDED.level",
                &[&proj, &pack, &lvl],
            )
            .await
            .map_err(pg_err)?;
            tx.execute(
                "INSERT INTO adoption_events (project_id, pack_ref, at_ms, level)
                 VALUES ($1, $2, $3, $4)",
                &[&proj, &pack, &at_ms, &lvl],
            )
            .await
            .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
            Ok(())
        })
    }

    /// Records a deployment status event for Adoption Level 3 correlation.
    pub fn record_deployment_event(&self, rec: &DeploymentStatusRecord) -> Result<(), StoreError> {
        let pool = self.pool();
        let r = rec.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let outcome = match r.outcome {
                DeploymentOutcome::Deployed => "deployed",
                DeploymentOutcome::RolledBack => "rolled_back",
                DeploymentOutcome::Failed => "failed",
            };
            let stmt = client
                .prepare_cached(
                    "INSERT INTO deployment_events
                     (project_id, environment, merge_sha, outcome, recorded_at_ms)
                     VALUES ($1, $2, $3, $4, $5)",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(
                    &stmt,
                    &[
                        &r.project_id,
                        &r.environment,
                        &r.merge_sha,
                        &outcome,
                        &r.recorded_at_ms,
                    ],
                )
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Returns whether `project_id` has at least one `deployed` telemetry event recorded.
    pub fn has_active_deployment_telemetry(&self, project_id: &str) -> Result<bool, StoreError> {
        let pool = self.pool();
        let proj = project_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT COUNT(*)::BIGINT FROM deployment_events
                     WHERE project_id = $1 AND outcome = 'deployed'",
                )
                .await
                .map_err(pg_err)?;
            let row = client.query_one(&stmt, &[&proj]).await.map_err(pg_err)?;
            let count: i64 = row.get(0);
            Ok(count > 0)
        })
    }

    /// Reads the consecutive clean PR streak for `(project_id, pack_ref)`.
    pub fn get_clean_pr_streak(&self, project_id: &str, pack_ref: &str) -> Result<u32, StoreError> {
        let pool = self.pool();
        let proj = project_id.to_string();
        let pack = pack_ref.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT consecutive_clean_prs FROM adoption_clean_streak
                     WHERE project_id = $1 AND pack_ref = $2",
                )
                .await
                .map_err(pg_err)?;
            let row = client
                .query_opt(&stmt, &[&proj, &pack])
                .await
                .map_err(pg_err)?;
            Ok(row
                .map(|r| u32::try_from(r.get::<_, i32>(0)).unwrap_or(0))
                .unwrap_or(0))
        })
    }

    /// Updates the consecutive clean PR streak for `(project_id, pack_ref)`.
    pub fn set_clean_pr_streak(
        &self,
        project_id: &str,
        pack_ref: &str,
        streak: u32,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let proj = project_id.to_string();
        let pack = pack_ref.to_string();
        let s = i32::try_from(streak).unwrap_or(i32::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO adoption_clean_streak (project_id, pack_ref, consecutive_clean_prs)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (project_id, pack_ref) DO UPDATE SET
                       consecutive_clean_prs = EXCLUDED.consecutive_clean_prs",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&proj, &pack, &s])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Demotes all Level-3 packs in `project_id` to Level 2 and resets clean streaks.
    pub fn demote_level_3_to_2(&self, project_id: &str, now_ms: i64) -> Result<usize, StoreError> {
        let pool = self.pool();
        let proj = project_id.to_string();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            let rows = tx
                .query(
                    "SELECT pack_ref FROM adoption_state WHERE project_id = $1 AND level >= 3",
                    &[&proj],
                )
                .await
                .map_err(pg_err)?;
            for row in &rows {
                let pack: String = row.get(0);
                tx.execute(
                    "UPDATE adoption_state SET level = 2 WHERE project_id = $1 AND pack_ref = $2",
                    &[&proj, &pack],
                )
                .await
                .map_err(pg_err)?;
                tx.execute(
                    "INSERT INTO adoption_events (project_id, pack_ref, at_ms, level)
                     VALUES ($1, $2, $3, 2)",
                    &[&proj, &pack, &now_ms],
                )
                .await
                .map_err(pg_err)?;
            }
            tx.execute(
                "UPDATE adoption_clean_streak SET consecutive_clean_prs = 0 WHERE project_id = $1",
                &[&proj],
            )
            .await
            .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
            Ok(rows.len())
        })
    }

    // -------------------------------------------------------------------------
    // Workers, WFQ queue, and fenced leases
    // -------------------------------------------------------------------------

    /// Upserts a standalone worker node heartbeat and capability advertisement in `worker_nodes`.
    pub fn upsert_worker_node(&self, node: &WorkerNodeRecord) -> Result<(), StoreError> {
        let pool = self.pool();
        let wid = node.worker_id.clone();
        let caps_json = serde_json::to_string(&node.capabilities)?;
        let hb = node.last_heartbeat_ms;
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO worker_nodes (worker_id, capabilities_json, last_heartbeat_ms)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (worker_id) DO UPDATE SET
                       capabilities_json = EXCLUDED.capabilities_json,
                       last_heartbeat_ms = EXCLUDED.last_heartbeat_ms",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&wid, &caps_json, &hb])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Lists registered standalone worker nodes ordered by `worker_id`.
    pub fn list_worker_nodes(&self) -> Result<Vec<WorkerNodeRecord>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT worker_id, capabilities_json, last_heartbeat_ms
                     FROM worker_nodes ORDER BY worker_id ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let worker_id: String = row.get(0);
                let caps_json: String = row.get(1);
                let last_heartbeat_ms: i64 = row.get(2);
                out.push(WorkerNodeRecord {
                    worker_id,
                    capabilities: serde_json::from_str(&caps_json)?,
                    last_heartbeat_ms,
                });
            }
            Ok(out)
        })
    }

    /// Refreshes a registered worker node's `last_heartbeat_ms`; returns `false` if unknown.
    pub fn touch_worker_heartbeat(&self, worker_id: &str, now_ms: i64) -> Result<bool, StoreError> {
        let pool = self.pool();
        let wid = worker_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "UPDATE worker_nodes SET last_heartbeat_ms = $1 WHERE worker_id = $2",
                )
                .await
                .map_err(pg_err)?;
            let affected = client
                .execute(&stmt, &[&now_ms, &wid])
                .await
                .map_err(pg_err)?;
            Ok(affected > 0)
        })
    }

    /// Enqueues a run into `worker_queue` for WFQ pool dispatch.
    pub fn enqueue_worker_run(&self, row: &WorkerQueueRow) -> Result<(), StoreError> {
        let pool = self.pool();
        let r = row.clone();
        let priority = serde_json::to_string(&r.priority)?;
        let bundle = r
            .source_bundle_digest
            .as_ref()
            .map(|d| d.as_str().to_string());
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO worker_queue
                     (run_id, project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                      source_bundle_digest, base_sha, work_spec_json)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                     ON CONFLICT (run_id) DO UPDATE SET
                       project_id = EXCLUDED.project_id,
                       pool = EXCLUDED.pool,
                       priority = EXCLUDED.priority,
                       enqueued_at_ms = EXCLUDED.enqueued_at_ms,
                       is_merge_repair = EXCLUDED.is_merge_repair,
                       source_bundle_digest = COALESCE(EXCLUDED.source_bundle_digest, worker_queue.source_bundle_digest),
                       base_sha = COALESCE(EXCLUDED.base_sha, worker_queue.base_sha),
                       work_spec_json = COALESCE(EXCLUDED.work_spec_json, worker_queue.work_spec_json)",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(
                    &stmt,
                    &[
                        &r.run_id,
                        &r.project_id,
                        &r.pool,
                        &priority,
                        &r.enqueued_at_ms,
                        &r.is_merge_repair,
                        &bundle,
                        &r.base_sha,
                        &r.work_spec_json,
                    ],
                )
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Lists queued worker runs for `pool` (or all pools when `None`).
    pub fn list_worker_queue(
        &self,
        pool_filter: Option<&str>,
    ) -> Result<Vec<WorkerQueueRow>, StoreError> {
        let pool = self.pool();
        let pf = pool_filter.map(ToString::to_string);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let rows = if let Some(ref p) = pf {
                let stmt = client
                    .prepare_cached(
                        "SELECT run_id, project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                                source_bundle_digest, base_sha, work_spec_json
                         FROM worker_queue WHERE pool = $1 ORDER BY enqueued_at_ms ASC, run_id ASC",
                    )
                    .await
                    .map_err(pg_err)?;
                client.query(&stmt, &[p]).await.map_err(pg_err)?
            } else {
                let stmt = client
                    .prepare_cached(
                        "SELECT run_id, project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                                source_bundle_digest, base_sha, work_spec_json
                         FROM worker_queue ORDER BY enqueued_at_ms ASC, run_id ASC",
                    )
                    .await
                    .map_err(pg_err)?;
                client.query(&stmt, &[]).await.map_err(pg_err)?
            };
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let priority_s: String = row.get(3);
                let bundle_s: Option<String> = row.get(6);
                out.push(WorkerQueueRow {
                    run_id: row.get(0),
                    project_id: row.get(1),
                    pool: row.get(2),
                    priority: serde_json::from_str(&priority_s)?,
                    enqueued_at_ms: row.get(4),
                    is_merge_repair: row.get(5),
                    source_bundle_digest: match bundle_s {
                        Some(s) => Some(Digest::parse(s)?),
                        None => None,
                    },
                    base_sha: row.get(7),
                    work_spec_json: row.get(8),
                });
            }
            Ok(out)
        })
    }

    /// Removes `run_id` from `worker_queue`; returns the removed row if present.
    pub fn remove_worker_queue_run(
        &self,
        run_id: &str,
    ) -> Result<Option<WorkerQueueRow>, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "DELETE FROM worker_queue WHERE run_id = $1
                     RETURNING run_id, project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                               source_bundle_digest, base_sha, work_spec_json",
                )
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&rid]).await.map_err(pg_err)?;
            let Some(r) = row else {
                return Ok(None);
            };
            let priority_s: String = r.get(3);
            let bundle_s: Option<String> = r.get(6);
            Ok(Some(WorkerQueueRow {
                run_id: r.get(0),
                project_id: r.get(1),
                pool: r.get(2),
                priority: serde_json::from_str(&priority_s)?,
                enqueued_at_ms: r.get(4),
                is_merge_repair: r.get(5),
                source_bundle_digest: match bundle_s {
                    Some(s) => Some(Digest::parse(s)?),
                    None => None,
                },
                base_sha: r.get(7),
                work_spec_json: r.get(8),
            }))
        })
    }

    /// Atomically claims or re-claims a run lease in `worker_leases`, incrementing `lease_epoch`
    /// strictly monotonically.
    pub fn claim_worker_lease(
        &self,
        run_id: &str,
        worker_id: &str,
    ) -> Result<WorkerLeaseRecord, StoreError> {
        self.claim_worker_lease_with_meta(run_id, worker_id, 0, None, None, None)
    }

    /// Atomically claims or re-claims a run lease in `worker_leases` with source bundle and
    /// work metadata, incrementing `lease_epoch` strictly monotonically.
    pub fn claim_worker_lease_with_meta(
        &self,
        run_id: &str,
        worker_id: &str,
        leased_at_ms: i64,
        source_bundle_digest: Option<&Digest>,
        base_sha: Option<&str>,
        work_spec_json: Option<&str>,
    ) -> Result<WorkerLeaseRecord, StoreError> {
        self.try_claim_worker_lease_with_meta(
            run_id,
            worker_id,
            leased_at_ms,
            source_bundle_digest,
            base_sha,
            work_spec_json,
            true,
        )?
        .ok_or_else(|| StoreError::Postgres("unconditional lease claim returned None".to_string()))
    }

    /// Atomically claims a run lease in `worker_leases` with optional active-lease protection.
    ///
    /// When `allow_steal_active` is `false` and `run_id` already has an active lease,
    /// returns `Ok(None)` without modifying `worker_leases` or bumping `lease_epoch`.
    #[allow(clippy::too_many_arguments)]
    pub fn try_claim_worker_lease_with_meta(
        &self,
        run_id: &str,
        worker_id: &str,
        leased_at_ms: i64,
        source_bundle_digest: Option<&Digest>,
        base_sha: Option<&str>,
        work_spec_json: Option<&str>,
        allow_steal_active: bool,
    ) -> Result<Option<WorkerLeaseRecord>, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        let wid = worker_id.to_string();
        let bundle = source_bundle_digest.map(|d| d.as_str().to_string());
        let base = base_sha.map(ToString::to_string);
        let spec = work_spec_json.map(ToString::to_string);
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 2))",
                &[&rid],
            )
            .await
            .map_err(pg_err)?;
            let existing = tx
                .query_opt(
                    "SELECT active, lease_epoch FROM worker_leases WHERE run_id = $1 FOR UPDATE",
                    &[&rid],
                )
                .await
                .map_err(pg_err)?;
            if let Some(ref row) = existing {
                let active: bool = row.get(0);
                if !allow_steal_active && active {
                    return Ok(None);
                }
            }
            let row = tx
                .query_one(
                    "INSERT INTO worker_leases
                     (run_id, worker_id, lease_epoch, active, source_bundle_digest, base_sha, work_spec_json, leased_at_ms)
                     VALUES ($1, $2, 1, TRUE, $3, $4, $5, $6)
                     ON CONFLICT (run_id) DO UPDATE SET
                       worker_id = EXCLUDED.worker_id,
                       lease_epoch = worker_leases.lease_epoch + 1,
                       active = TRUE,
                       source_bundle_digest = COALESCE(EXCLUDED.source_bundle_digest, worker_leases.source_bundle_digest),
                       base_sha = COALESCE(EXCLUDED.base_sha, worker_leases.base_sha),
                       work_spec_json = COALESCE(EXCLUDED.work_spec_json, worker_leases.work_spec_json),
                       leased_at_ms = EXCLUDED.leased_at_ms
                     RETURNING lease_epoch",
                    &[&rid, &wid, &bundle, &base, &spec, &leased_at_ms],
                )
                .await
                .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
            let epoch_i: i64 = row.get(0);
            Ok(Some(WorkerLeaseRecord {
                run_id: rid,
                worker_id: wid,
                lease_epoch: u64::try_from(epoch_i).unwrap_or(1),
            }))
        })
    }

    /// Returns the active [`WorkerLeaseRecord`] for `run_id`, if any.
    pub fn get_worker_lease(&self, run_id: &str) -> Result<Option<WorkerLeaseRecord>, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT worker_id, lease_epoch FROM worker_leases
                     WHERE run_id = $1 AND active = TRUE",
                )
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&rid]).await.map_err(pg_err)?;
            Ok(row.map(|r| {
                let epoch_i: i64 = r.get(1);
                WorkerLeaseRecord {
                    run_id: rid,
                    worker_id: r.get(0),
                    lease_epoch: u64::try_from(epoch_i).unwrap_or(0),
                }
            }))
        })
    }

    /// Returns the active [`ActiveWorkerLeaseRow`] with source bundle and work spec for `run_id`.
    pub fn get_worker_lease_with_meta(
        &self,
        run_id: &str,
    ) -> Result<Option<ActiveWorkerLeaseRow>, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT worker_id, lease_epoch, leased_at_ms,
                            source_bundle_digest, base_sha, work_spec_json
                     FROM worker_leases WHERE run_id = $1 AND active = TRUE",
                )
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&rid]).await.map_err(pg_err)?;
            let Some(r) = row else {
                return Ok(None);
            };
            let epoch_i: i64 = r.get(1);
            let bundle_s: Option<String> = r.get(3);
            Ok(Some(ActiveWorkerLeaseRow {
                run_id: rid,
                worker_id: r.get(0),
                lease_epoch: u64::try_from(epoch_i).unwrap_or(0),
                leased_at_ms: r.get(2),
                source_bundle_digest: match bundle_s {
                    Some(s) => Some(Digest::parse(s)?),
                    None => None,
                },
                base_sha: r.get(4),
                work_spec_json: r.get(5),
            }))
        })
    }

    /// Returns whether `digest` is scoped to `run_id` via committed run `object_refs` or `worker_leases`.
    pub fn is_object_scoped_to_run(
        &self,
        run_id: &str,
        digest: &Digest,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        let dig = digest.as_str().to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT EXISTS (
                         SELECT 1 FROM object_refs
                         WHERE owner_kind = 'run' AND owner_id = $1 AND digest = $2
                         UNION ALL
                         SELECT 1 FROM worker_leases
                         WHERE run_id = $1 AND source_bundle_digest = $2
                     )",
                )
                .await
                .map_err(pg_err)?;
            let row = client
                .query_one(&stmt, &[&rid, &dig])
                .await
                .map_err(pg_err)?;
            Ok(row.get(0))
        })
    }

    /// Returns whether `digest` is authorized for checkpoint attachment by `run_id`.
    pub fn is_worker_upload_authorized(
        &self,
        run_id: &str,
        digest: &Digest,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        let dig = digest.as_str().to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT EXISTS (
                         SELECT 1 FROM object_refs
                         WHERE owner_kind IN ('run', 'worker_upload') AND owner_id = $1 AND digest = $2
                         UNION ALL
                         SELECT 1 FROM worker_leases
                         WHERE run_id = $1 AND source_bundle_digest = $2
                     )",
                )
                .await
                .map_err(pg_err)?;
            let row = client
                .query_one(&stmt, &[&rid, &dig])
                .await
                .map_err(pg_err)?;
            Ok(row.get(0))
        })
    }

    /// Returns whether `digest` is referenced by any owner other than `run_id`
    /// (including another run's committed/in-flight artifacts, ingestion, merge queue,
    /// or another run's active worker source bundle).
    pub fn is_object_owned_by_other_run(
        &self,
        run_id: &str,
        digest: &Digest,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        let dig = digest.as_str().to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT EXISTS (
                         SELECT 1 FROM object_refs
                         WHERE digest = $2
                           AND NOT (owner_kind IN ('run', 'worker_upload') AND owner_id = $1)
                         UNION ALL
                         SELECT 1 FROM worker_leases
                         WHERE run_id <> $1 AND source_bundle_digest = $2
                     )",
                )
                .await
                .map_err(pg_err)?;
            let row = client
                .query_one(&stmt, &[&rid, &dig])
                .await
                .map_err(pg_err)?;
            Ok(row.get(0))
        })
    }

    /// Returns all currently active worker leases with metadata.
    pub fn list_active_worker_leases(&self) -> Result<Vec<ActiveWorkerLeaseRow>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT run_id, worker_id, lease_epoch, leased_at_ms,
                            source_bundle_digest, base_sha, work_spec_json
                     FROM worker_leases WHERE active = TRUE ORDER BY run_id ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                let epoch_i: i64 = r.get(2);
                let bundle_s: Option<String> = r.get(4);
                out.push(ActiveWorkerLeaseRow {
                    run_id: r.get(0),
                    worker_id: r.get(1),
                    lease_epoch: u64::try_from(epoch_i).unwrap_or(0),
                    leased_at_ms: r.get(3),
                    source_bundle_digest: match bundle_s {
                        Some(s) => Some(Digest::parse(s)?),
                        None => None,
                    },
                    base_sha: r.get(5),
                    work_spec_json: r.get(6),
                });
            }
            Ok(out)
        })
    }

    /// Releases a worker lease if `(worker_id, expected_epoch)` matches an active lease while
    /// preserving the monotonic high-water `lease_epoch`; returns `false` on stale epoch or
    /// mismatched owner.
    pub fn release_worker_lease(
        &self,
        run_id: &str,
        worker_id: &str,
        expected_epoch: u64,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        let wid = worker_id.to_string();
        let exp_i = i64::try_from(expected_epoch).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "UPDATE worker_leases SET active = FALSE
                     WHERE run_id = $1 AND worker_id = $2 AND lease_epoch = $3 AND active = TRUE",
                )
                .await
                .map_err(pg_err)?;
            let affected = client
                .execute(&stmt, &[&rid, &wid, &exp_i])
                .await
                .map_err(pg_err)?;
            Ok(affected > 0)
        })
    }

    /// Force-releases a stale active worker lease by `(run_id, expected_epoch)` during
    /// Control Plane reaping, preserving the monotonic high-water `lease_epoch`.
    pub fn force_release_worker_lease(
        &self,
        run_id: &str,
        expected_epoch: u64,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        let exp_i = i64::try_from(expected_epoch).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "UPDATE worker_leases SET active = FALSE
                     WHERE run_id = $1 AND lease_epoch = $2 AND active = TRUE",
                )
                .await
                .map_err(pg_err)?;
            let affected = client
                .execute(&stmt, &[&rid, &exp_i])
                .await
                .map_err(pg_err)?;
            Ok(affected > 0)
        })
    }

    // -------------------------------------------------------------------------
    // Learning, flaky tests, metrics, merge queue, initiatives
    // -------------------------------------------------------------------------

    /// Appends one serialized signal into `learning_events` under Leader advisory lock.
    pub fn record_learning_signal(&self, signal: &LearningSignal) -> Result<u64, StoreError> {
        let pool = self.pool();
        let at_ms = signal.at_ms;
        let kind = serde_json::to_string(&signal.kind)?
            .trim_matches('"')
            .to_string();
        let body_val = serde_json::to_value(signal)?;
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock($1)",
                &[&POSTGRES_LEARNING_EVENTS_LOCK_KEY],
            )
            .await
            .map_err(pg_err)?;
            let row = tx
                .query_one(
                    "INSERT INTO learning_events (at_ms, kind, body_json)
                     VALUES ($1, $2, $3)
                     RETURNING signal_seq",
                    &[&at_ms, &kind, &body_val],
                )
                .await
                .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
            let seq_i: i64 = row.get(0);
            Ok(u64::try_from(seq_i).unwrap_or(0))
        })
    }

    /// Lists learning signals strictly after `since_seq`, ordered by `signal_seq ASC`.
    pub fn list_learning_signals(
        &self,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<LearningSignal>, StoreError> {
        let pool = self.pool();
        let since_i = i64::try_from(since_seq).unwrap_or(i64::MAX);
        let limit_i = i64::try_from(limit).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT signal_seq, body_json::text
                     FROM learning_events
                     WHERE signal_seq > $1 AND kind <> 'sequence_allocated'
                     ORDER BY signal_seq ASC LIMIT $2",
                )
                .await
                .map_err(pg_err)?;
            let rows = client
                .query(&stmt, &[&since_i, &limit_i])
                .await
                .map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let seq_i: i64 = row.get(0);
                let raw: String = row.get(1);
                let mut sig: LearningSignal = serde_json::from_str(&raw)?;
                sig.signal_seq = u64::try_from(seq_i).unwrap_or(0);
                out.push(sig);
            }
            Ok(out)
        })
    }

    /// Purges all learning signals tied to `run_id`.
    pub fn purge_learning_by_run(&self, run_id: &str) -> Result<usize, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("DELETE FROM learning_events WHERE body_json->>'run_id' = $1")
                .await
                .map_err(pg_err)?;
            let deleted = client.execute(&stmt, &[&rid]).await.map_err(pg_err)?;
            Ok(usize::try_from(deleted).unwrap_or(0))
        })
    }

    /// Purges all learning signals tied to `actor_id`.
    pub fn purge_learning_by_actor(&self, actor_id: &str) -> Result<usize, StoreError> {
        let pool = self.pool();
        let aid = actor_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("DELETE FROM learning_events WHERE body_json->>'actor_id' = $1")
                .await
                .map_err(pg_err)?;
            let deleted = client.execute(&stmt, &[&aid]).await.map_err(pg_err)?;
            Ok(usize::try_from(deleted).unwrap_or(0))
        })
    }

    /// Upserts a [`LearningProposal`] in `learning_proposals`.
    pub fn upsert_learning_proposal(&self, proposal: &LearningProposal) -> Result<(), StoreError> {
        let pool = self.pool();
        let pid = proposal.proposal_id.clone();
        let status = serde_json::to_string(&proposal.status)?
            .trim_matches('"')
            .to_string();
        let cooldown = proposal.cooldown_until_ms;
        let body_val = serde_json::to_value(proposal)?;
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO learning_proposals (proposal_id, status, cooldown_until_ms, body_json)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (proposal_id) DO UPDATE SET
                       status = EXCLUDED.status,
                       cooldown_until_ms = EXCLUDED.cooldown_until_ms,
                       body_json = EXCLUDED.body_json",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&pid, &status, &cooldown, &body_val])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Lists all persisted [`LearningProposal`] records ordered by `proposal_id`.
    pub fn list_learning_proposals(&self) -> Result<Vec<LearningProposal>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT body_json::text FROM learning_proposals ORDER BY proposal_id ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let raw: String = row.get(0);
                out.push(serde_json::from_str(&raw)?);
            }
            Ok(out)
        })
    }

    /// Upserts a flaky test record in `flaky_tests` using a 7-day rolling window and the
    /// shared quarantine rule (`failures >= 3` and `rate >= 5%`).
    pub fn upsert_flaky_test(
        &self,
        project_id: &str,
        test_id: &str,
        last_seen_ms: i64,
        quarantined: bool,
    ) -> Result<(), StoreError> {
        /// Rolling 7-day window in milliseconds for flaky test failure-rate calculation.
        const FLAKY_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1_000;

        let pool = self.pool();
        let proj = project_id.to_string();
        let tid = test_id.to_string();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            let prev = tx
                .query_opt(
                    "SELECT failures, total_runs, window_started_ms, quarantined
                     FROM flaky_tests WHERE project_id = $1 AND test_id = $2 FOR UPDATE",
                    &[&proj, &tid],
                )
                .await
                .map_err(pg_err)?;
            let (failures, total_runs, window_started_ms, prev_q) = match prev {
                Some(row) => {
                    let prev_f: i64 = row.get(0);
                    let prev_t: i64 = row.get(1);
                    let prev_win: i64 = row.get(2);
                    let pq: bool = row.get(3);
                    if prev_win > 0 && last_seen_ms.saturating_sub(prev_win) <= FLAKY_WINDOW_MS {
                        (prev_f.saturating_add(1), prev_t.saturating_add(1), prev_win, pq)
                    } else {
                        (1, 1, last_seen_ms, false)
                    }
                }
                None => (1, 1, last_seen_ms, false),
            };
            let win_row = tx
                .query_one(
                    "SELECT COUNT(*)::BIGINT FROM runs WHERE project_id = $1 AND updated_at_ms >= $2",
                    &[&proj, &window_started_ms],
                )
                .await
                .map_err(pg_err)?;
            let window_runs: i64 = win_row.get(0);
            let eff_total = total_runs.max(window_runs).max(failures);
            let f_u32 = u32::try_from(failures).unwrap_or(u32::MAX);
            let t_u32 = u32::try_from(eff_total).unwrap_or(u32::MAX);
            let (rule_q, _) = yunta_domain::metrics::qualifies_for_quarantine(f_u32, t_u32);
            let is_quarantined = quarantined || prev_q || rule_q;

            let stmt = tx
                .prepare_cached(
                    "INSERT INTO flaky_tests (project_id, test_id, last_seen_ms, quarantined, failures, total_runs, window_started_ms)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)
                     ON CONFLICT (project_id, test_id) DO UPDATE SET
                       last_seen_ms = EXCLUDED.last_seen_ms,
                       quarantined = EXCLUDED.quarantined,
                       failures = EXCLUDED.failures,
                       total_runs = EXCLUDED.total_runs,
                       window_started_ms = EXCLUDED.window_started_ms",
                )
                .await
                .map_err(pg_err)?;
            tx.execute(
                &stmt,
                &[
                    &proj,
                    &tid,
                    &last_seen_ms,
                    &is_quarantined,
                    &failures,
                    &eff_total,
                    &window_started_ms,
                ],
            )
            .await
            .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
            Ok(())
        })
    }

    /// Lists flaky test rows from `flaky_tests` with real persisted failure counts and rates.
    pub fn list_flaky_tests(&self) -> Result<Vec<FlakyTestRecord>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT project_id, test_id, last_seen_ms, quarantined, failures, total_runs
                     FROM flaky_tests ORDER BY project_id ASC, test_id ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let q: bool = row.get(3);
                let failures_i: i64 = row.get(4);
                let total_i: i64 = row.get(5);
                let failures = u32::try_from(failures_i.max(0)).unwrap_or(u32::MAX);
                let total_runs = u32::try_from(total_i.max(failures_i).max(1)).unwrap_or(u32::MAX);
                let (rule_q, failure_rate_bps) =
                    yunta_domain::metrics::qualifies_for_quarantine(failures, total_runs);
                out.push(FlakyTestRecord {
                    project_id: row.get(0),
                    test_id: row.get(1),
                    failures,
                    total_runs,
                    failure_rate_bps,
                    quarantined: q || rule_q,
                    last_seen_ms: row.get(2),
                });
            }
            Ok(out)
        })
    }

    /// Computes a [`MetricsSummaryView`] directly via SQL aggregates (including true
    /// `PERCENTILE_CONT(0.5)` median duration) over `runs`, `flaky_tests`, and `audit`.
    pub fn compute_metrics_summary(&self) -> Result<MetricsSummaryView, StoreError> {
        /// Reference baseline price in cents per 1M weighted tokens when per-run cost is unset.
        const BASELINE_CENTS_PER_MILLION_TOKENS: u64 = 300;
        /// One million tokens scaling divisor for cost estimation.
        const ONE_MILLION_TOKENS: u64 = 1_000_000;

        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let row = client
                .query_one(
                    "SELECT
                        COUNT(*)::BIGINT,
                        COALESCE(SUM(CASE WHEN status = 'running' THEN 1 ELSE 0 END), 0)::BIGINT,
                        COALESCE(SUM(CASE WHEN status = 'waiting' THEN 1 ELSE 0 END), 0)::BIGINT,
                        COALESCE(SUM(CASE WHEN status = 'finished' THEN 1 ELSE 0 END), 0)::BIGINT,
                        COALESCE(SUM(CASE WHEN outcome = 'delivered' THEN 1 ELSE 0 END), 0)::BIGINT,
                        COALESCE(CAST(PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY GREATEST(updated_at_ms - created_at_ms, 0)) FILTER (WHERE status = 'finished') AS BIGINT), 0),
                        COALESCE(SUM(reroutes), 0)::BIGINT,
                        COALESCE(SUM(open_findings), 0)::BIGINT,
                        COALESCE(SUM(CASE WHEN confined THEN 1 ELSE 0 END), 0)::BIGINT,
                        COALESCE(SUM(CASE WHEN untrusted_gated THEN 1 ELSE 0 END), 0)::BIGINT,
                        COALESCE(SUM(engine_faults), 0)::BIGINT,
                        COALESCE(SUM(weighted_tokens), 0)::BIGINT,
                        COALESCE(SUM(cache_read_tokens), 0)::BIGINT,
                        COALESCE(SUM(estimated_cost_cents), 0)::BIGINT
                     FROM runs",
                    &[],
                )
                .await
                .map_err(pg_err)?;
            let total_runs: i64 = row.get(0);
            let running_runs: i64 = row.get(1);
            let waiting_runs: i64 = row.get(2);
            let finished_runs: i64 = row.get(3);
            let delivered_runs: i64 = row.get(4);
            let median_dur_ms: i64 = row.get(5);
            let total_reroutes: i64 = row.get(6);
            let open_findings: i64 = row.get(7);
            let confined_runs: i64 = row.get(8);
            let untrusted_gated_runs: i64 = row.get(9);
            let engine_faults: i64 = row.get(10);
            let total_weighted_tokens: i64 = row.get(11);
            let total_cache_read_tokens: i64 = row.get(12);
            let recorded_cost_cents: i64 = row.get(13);

            let q_row = client
                .query_one(
                    "SELECT COALESCE(SUM(CASE WHEN quarantined THEN 1 ELSE 0 END), 0)::BIGINT FROM flaky_tests",
                    &[],
                )
                .await
                .map_err(pg_err)?;
            let quarantined_flaky: i64 = q_row.get(0);

            let audit_row = client
                .query_one(
                    "SELECT COUNT(*)::BIGINT FROM audit WHERE NOT allowed",
                    &[],
                )
                .await
                .map_err(pg_err)?;
            let policy_refusals: i64 = audit_row.get(0);

            let total_u = u64::try_from(total_runs).unwrap_or(0);
            let finished_u = u64::try_from(finished_runs).unwrap_or(0);
            let delivered_u = u64::try_from(delivered_runs).unwrap_or(0);
            let weighted_u = u64::try_from(total_weighted_tokens).unwrap_or(0);
            let cache_u = u64::try_from(total_cache_read_tokens).unwrap_or(0);
            let avg_tokens = weighted_u.checked_div(total_u).unwrap_or(0);
            let recorded_cost_u = u64::try_from(recorded_cost_cents).unwrap_or(0);
            let estimated_cost_cents = if recorded_cost_u > 0 {
                recorded_cost_u
            } else {
                weighted_u
                    .saturating_mul(BASELINE_CENTS_PER_MILLION_TOKENS)
                    / ONE_MILLION_TOKENS
            };
            let clean_bps = delivered_u
                .saturating_mul(BASIS_POINTS_WHOLE)
                .checked_div(finished_u)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(u32::try_from(BASIS_POINTS_WHOLE).unwrap_or(10_000));

            Ok(MetricsSummaryView {
                flow: Some(FlowMetrics {
                    total_runs: total_u,
                    running_runs: u64::try_from(running_runs).unwrap_or(0),
                    waiting_runs: u64::try_from(waiting_runs).unwrap_or(0),
                    finished_runs: finished_u,
                    delivered_runs: delivered_u,
                    median_duration_ms: u64::try_from(median_dur_ms).unwrap_or(0),
                }),
                quality_rework: Some(QualityReworkMetrics {
                    total_reroutes: u64::try_from(total_reroutes).unwrap_or(0),
                    open_findings: u64::try_from(open_findings).unwrap_or(0),
                    quarantined_flaky_tests: u64::try_from(quarantined_flaky).unwrap_or(0),
                    clean_delivery_rate_bps: clean_bps,
                }),
                harness_health: Some(HarnessHealthMetrics {
                    confined_runs: u64::try_from(confined_runs).unwrap_or(0),
                    untrusted_gated_runs: u64::try_from(untrusted_gated_runs).unwrap_or(0),
                    policy_refusals: u64::try_from(policy_refusals).unwrap_or(0),
                    engine_faults: u64::try_from(engine_faults).unwrap_or(0),
                }),
                economics: Some(EconomicsMetrics {
                    total_weighted_tokens: weighted_u,
                    total_cache_read_tokens: cache_u,
                    avg_weighted_tokens_per_run: avg_tokens,
                    estimated_cost_cents,
                }),
            })
        })
    }

    /// Publishes an out-of-band [`PublicEvent`] onto `public_events` and enqueues webhooks.
    pub fn publish_public_event(
        &self,
        at_ms: i64,
        run_id: &str,
        event: &PublicEvent,
    ) -> Result<i64, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        let ev = event.clone();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            let pos = insert_public_event_in_tx(&tx, at_ms, &rid, &ev).await?;
            tx.commit().await.map_err(pg_err)?;
            Ok(i64::try_from(pos).unwrap_or(0))
        })
    }

    /// Upserts a [`MergeQueueItem`] in `merge_queue_items`.
    pub fn upsert_merge_queue_item(&self, item: &MergeQueueItem) -> Result<(), StoreError> {
        let pool = self.pool();
        let it = item.clone();
        let state = it.state.as_str().to_string();
        let body = serde_json::to_string(&it)?;
        let pr_i = i64::try_from(it.pr_number).unwrap_or(0);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO merge_queue_items
                     (item_id, project_id, pr_number, state, updated_at_ms, body_json)
                     VALUES ($1, $2, $3, $4, $5, $6)
                     ON CONFLICT (item_id) DO UPDATE SET
                       project_id = EXCLUDED.project_id,
                       pr_number = EXCLUDED.pr_number,
                       state = EXCLUDED.state,
                       updated_at_ms = EXCLUDED.updated_at_ms,
                       body_json = EXCLUDED.body_json",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(
                    &stmt,
                    &[
                        &it.item_id,
                        &it.project_id,
                        &pr_i,
                        &state,
                        &it.updated_at_ms,
                        &body,
                    ],
                )
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Loads one [`MergeQueueItem`] by `item_id`.
    pub fn get_merge_queue_item(
        &self,
        item_id: &str,
    ) -> Result<Option<MergeQueueItem>, StoreError> {
        let pool = self.pool();
        let id = item_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT body_json FROM merge_queue_items WHERE item_id = $1")
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&id]).await.map_err(pg_err)?;
            match row {
                Some(r) => {
                    let raw: String = r.get(0);
                    Ok(Some(serde_json::from_str(&raw)?))
                }
                None => Ok(None),
            }
        })
    }

    /// Lists merge queue items, optionally filtered by `project_id`.
    pub fn list_merge_queue_items(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<MergeQueueItem>, StoreError> {
        let pool = self.pool();
        let pf = project_id.map(ToString::to_string);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let rows = if let Some(ref p) = pf {
                let stmt = client
                    .prepare_cached(
                        "SELECT body_json FROM merge_queue_items
                         WHERE project_id = $1 ORDER BY updated_at_ms ASC, item_id ASC",
                    )
                    .await
                    .map_err(pg_err)?;
                client.query(&stmt, &[p]).await.map_err(pg_err)?
            } else {
                let stmt = client
                    .prepare_cached(
                        "SELECT body_json FROM merge_queue_items ORDER BY updated_at_ms ASC, item_id ASC",
                    )
                    .await
                    .map_err(pg_err)?;
                client.query(&stmt, &[]).await.map_err(pg_err)?
            };
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let raw: String = row.get(0);
                out.push(serde_json::from_str(&raw)?);
            }
            Ok(out)
        })
    }

    /// Appends one audit event row into `merge_queue_events`.
    pub fn append_merge_queue_event(
        &self,
        item_id: &str,
        at_ms: i64,
        kind: MergeQueueEventKind,
        detail: &str,
        sha: Option<&str>,
        receipt_digest: Option<&Digest>,
    ) -> Result<MergeQueueEventRecord, StoreError> {
        let pool = self.pool();
        let id_s = item_id.to_string();
        let kind_s = kind.as_str().to_string();
        let detail_s = detail.to_string();
        let sha_s = sha.map(ToString::to_string);
        let digest_c = receipt_digest.cloned();
        let rec_body = serde_json::json!({
            "detail": detail,
            "sha": sha,
            "receipt_digest": receipt_digest.map(Digest::as_str),
        });
        let body = serde_json::to_string(&rec_body)?;
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO merge_queue_events (item_id, at_ms, kind, body_json)
                     VALUES ($1, $2, $3, $4) RETURNING id",
                )
                .await
                .map_err(pg_err)?;
            let row = client
                .query_one(&stmt, &[&id_s, &at_ms, &kind_s, &body])
                .await
                .map_err(pg_err)?;
            Ok(MergeQueueEventRecord {
                id: row.get(0),
                item_id: id_s,
                at_ms,
                kind,
                detail: detail_s,
                sha: sha_s,
                receipt_digest: digest_c,
            })
        })
    }

    /// Lists merge queue events for `item_id` ordered by `id ASC`.
    pub fn list_merge_queue_events(
        &self,
        item_id: &str,
    ) -> Result<Vec<MergeQueueEventRecord>, StoreError> {
        let pool = self.pool();
        let id = item_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT id, at_ms, kind, body_json FROM merge_queue_events
                     WHERE item_id = $1 ORDER BY id ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[&id]).await.map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let rec_id: i64 = row.get(0);
                let at_ms: i64 = row.get(1);
                let kind_s: String = row.get(2);
                let body_s: String = row.get(3);
                let kind: MergeQueueEventKind =
                    serde_json::from_value(serde_json::Value::String(kind_s))?;
                let val: serde_json::Value = serde_json::from_str(&body_s)?;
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
                out.push(MergeQueueEventRecord {
                    id: rec_id,
                    item_id: id.clone(),
                    at_ms,
                    kind,
                    detail,
                    sha,
                    receipt_digest,
                });
            }
            Ok(out)
        })
    }

    /// Upserts a [`TrackedPrRecord`] in `tracked_prs`.
    pub fn upsert_tracked_pr(&self, rec: &TrackedPrRecord) -> Result<(), StoreError> {
        let pool = self.pool();
        let r = rec.clone();
        let pr_i = i64::try_from(r.pr_number).unwrap_or(0);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO tracked_prs
                     (project_id, pr_number, run_id, merged_at_ms, branch_name, head_sha, merge_sha)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)
                     ON CONFLICT (project_id, pr_number) DO UPDATE SET
                       run_id = EXCLUDED.run_id,
                       merged_at_ms = EXCLUDED.merged_at_ms,
                       branch_name = EXCLUDED.branch_name,
                       head_sha = EXCLUDED.head_sha,
                       merge_sha = EXCLUDED.merge_sha",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(
                    &stmt,
                    &[
                        &r.project_id,
                        &pr_i,
                        &r.run_id,
                        &r.merged_at_ms,
                        &r.branch_name,
                        &r.head_sha,
                        &r.merge_sha,
                    ],
                )
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Lists tracked PRs for `project_id` (or all projects when `None`).
    pub fn list_tracked_prs(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<TrackedPrRecord>, StoreError> {
        let pool = self.pool();
        let pf = project_id.map(ToString::to_string);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let rows = if let Some(ref p) = pf {
                let stmt = client
                    .prepare_cached(
                        "SELECT project_id, pr_number, run_id, branch_name, head_sha, merge_sha, merged_at_ms
                         FROM tracked_prs WHERE project_id = $1 ORDER BY pr_number ASC",
                    )
                    .await
                    .map_err(pg_err)?;
                client.query(&stmt, &[p]).await.map_err(pg_err)?
            } else {
                let stmt = client
                    .prepare_cached(
                        "SELECT project_id, pr_number, run_id, branch_name, head_sha, merge_sha, merged_at_ms
                         FROM tracked_prs ORDER BY project_id ASC, pr_number ASC",
                    )
                    .await
                    .map_err(pg_err)?;
                client.query(&stmt, &[]).await.map_err(pg_err)?
            };
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let pr_i: i64 = row.get(1);
                out.push(TrackedPrRecord {
                    project_id: row.get(0),
                    pr_number: u64::try_from(pr_i).unwrap_or(0),
                    run_id: row.get(2),
                    branch_name: row.get(3),
                    head_sha: row.get(4),
                    merge_sha: row.get(5),
                    merged_at_ms: row.get(6),
                });
            }
            Ok(out)
        })
    }

    /// Persists an initiative specification and view in `initiatives`.
    pub fn upsert_initiative(
        &self,
        spec: &InitiativeSpec,
        view: &InitiativeView,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let id = spec.id.clone();
        let json_str = serde_json::to_string(&serde_json::json!({ "spec": spec, "view": view }))?;
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO initiatives (initiative_id, spec_json)
                     VALUES ($1, $2)
                     ON CONFLICT (initiative_id) DO UPDATE SET spec_json = EXCLUDED.spec_json",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&id, &json_str])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Loads one `(InitiativeSpec, InitiativeView)` pair by `initiative_id`.
    pub fn get_initiative(
        &self,
        initiative_id: &str,
    ) -> Result<Option<(InitiativeSpec, InitiativeView)>, StoreError> {
        let pool = self.pool();
        let id = initiative_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT spec_json FROM initiatives WHERE initiative_id = $1")
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&id]).await.map_err(pg_err)?;
            let Some(r) = row else {
                return Ok(None);
            };
            let raw: String = r.get(0);
            let val: serde_json::Value = serde_json::from_str(&raw)?;
            let spec: InitiativeSpec = serde_json::from_value(
                val.get("spec").cloned().unwrap_or(serde_json::Value::Null),
            )?;
            let view: InitiativeView = serde_json::from_value(
                val.get("view").cloned().unwrap_or(serde_json::Value::Null),
            )?;
            Ok(Some((spec, view)))
        })
    }

    /// Lists all persisted [`InitiativeView`] records ordered by `initiative_id`.
    pub fn list_initiatives(&self) -> Result<Vec<InitiativeView>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT spec_json FROM initiatives ORDER BY initiative_id ASC")
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let raw: String = row.get(0);
                let val: serde_json::Value = serde_json::from_str(&raw)?;
                out.push(serde_json::from_value(
                    val.get("view").cloned().unwrap_or(serde_json::Value::Null),
                )?);
            }
            Ok(out)
        })
    }

    /// Appends an initiative audit event into `initiative_events`.
    pub fn append_initiative_event(
        &self,
        initiative_id: &str,
        at_ms: i64,
        detail: &str,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let id = initiative_id.to_string();
        let body = serde_json::to_string(&serde_json::json!({ "detail": detail }))?;
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO initiative_events (initiative_id, at_ms, body_json)
                     VALUES ($1, $2, $3)",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&id, &at_ms, &body])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Bulk-inserts `count` synthetic finished runs for benchmark verification.
    pub fn seed_benchmark_runs(&self, count: usize) -> Result<(), StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            let stmt = tx
                .prepare_cached(
                    "INSERT INTO runs
                     (run_id, project_id, workflow, status, outcome, last_seq, created_at_ms, updated_at_ms)
                     VALUES ($1, 'bench', 'fragua', 'finished', 'delivered', 5, $2, $3)
                     ON CONFLICT (run_id) DO NOTHING",
                )
                .await
                .map_err(pg_err)?;
            for i in 0..count {
                let id = format!("01BENCH{i:019}");
                let created = 1_700_000_000_000i64 + i64::try_from(i).unwrap_or(0) * 1000;
                let updated = created + 12_000;
                tx.execute(&stmt, &[&id, &created, &updated])
                    .await
                    .map_err(pg_err)?;
            }
            tx.commit().await.map_err(pg_err)?;
            Ok(())
        })
    }

    // -------------------------------------------------------------------------
    // Server operational state: tokens, audit, projects, schedules, webhooks, policy, spend
    // -------------------------------------------------------------------------

    /// Inserts a newly created hashed token record into `tokens`.
    pub fn insert_token(&self, row: &PersistedTokenRow) -> Result<(), StoreError> {
        let pool = self.pool();
        let r = row.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO tokens
                     (token_id, subject, purpose, expires_at_ms, hash_hex, role, project_id, revoked, used_once, local_person)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(
                    &stmt,
                    &[
                        &r.id,
                        &r.name,
                        &r.purpose,
                        &r.expires_at_ms,
                        &r.hash_hex,
                        &r.role,
                        &r.project,
                        &r.revoked,
                        &r.used_once,
                        &r.local_person,
                    ],
                )
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Lists all persisted tokens ordered by `token_id ASC`.
    pub fn list_tokens(&self) -> Result<Vec<PersistedTokenRow>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT token_id, subject, hash_hex, role, project_id, purpose, revoked, used_once, local_person, expires_at_ms
                     FROM tokens ORDER BY token_id ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            Ok(rows.iter().map(map_pg_token_row).collect())
        })
    }

    /// Finds a persisted token by its SHA-256 `hash_hex`.
    pub fn find_token_by_hash(
        &self,
        hash_hex: &str,
    ) -> Result<Option<PersistedTokenRow>, StoreError> {
        let pool = self.pool();
        let hash = hash_hex.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT token_id, subject, hash_hex, role, project_id, purpose, revoked, used_once, local_person, expires_at_ms
                     FROM tokens WHERE hash_hex = $1",
                )
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&hash]).await.map_err(pg_err)?;
            Ok(row.as_ref().map(map_pg_token_row))
        })
    }

    /// Marks token `id` revoked; returns `false` if missing.
    pub fn revoke_token(&self, id: &str) -> Result<bool, StoreError> {
        let pool = self.pool();
        let tid = id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("UPDATE tokens SET revoked = TRUE WHERE token_id = $1")
                .await
                .map_err(pg_err)?;
            let changed = client.execute(&stmt, &[&tid]).await.map_err(pg_err)?;
            Ok(changed > 0)
        })
    }

    /// Atomically marks single-use token `id` spent; returns `false` if already spent or missing.
    pub fn mark_token_used_once(&self, id: &str) -> Result<bool, StoreError> {
        let pool = self.pool();
        let tid = id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "UPDATE tokens SET used_once = TRUE WHERE token_id = $1 AND used_once = FALSE",
                )
                .await
                .map_err(pg_err)?;
            let changed = client.execute(&stmt, &[&tid]).await.map_err(pg_err)?;
            Ok(changed > 0)
        })
    }

    /// Returns the highest numeric suffix across `tok-<N>` ids.
    pub fn max_token_seq(&self) -> Result<u64, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT token_id FROM tokens")
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            let mut max_n = 0u64;
            for row in rows {
                let id: String = row.get(0);
                if let Some(suffix) = id.strip_prefix("tok-") {
                    if let Ok(n) = suffix.parse::<u64>() {
                        max_n = max_n.max(n);
                    }
                }
            }
            Ok(max_n)
        })
    }

    /// Appends a batch of protocol audit records inside one PostgreSQL transaction.
    pub fn append_audit_batch(
        &self,
        rows: &[(i64, String, String, String)],
    ) -> Result<(), StoreError> {
        if rows.is_empty() {
            return Ok(());
        }
        let pool = self.pool();
        let owned = rows.to_vec();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            let stmt = tx
                .prepare_cached(
                    "INSERT INTO audit (at_ms, actor_json, action, detail_json, allowed)
                     VALUES ($1, $2, $3, $4, $5)",
                )
                .await
                .map_err(pg_err)?;
            for (at_ms, actor_id, method, detail_json) in owned {
                let allowed = serde_json::from_str::<serde_json::Value>(&detail_json)
                    .ok()
                    .and_then(|v| v.get("allowed").and_then(serde_json::Value::as_bool))
                    .unwrap_or(true);
                tx.execute(&stmt, &[&at_ms, &actor_id, &method, &detail_json, &allowed])
                    .await
                    .map_err(pg_err)?;
            }
            tx.commit().await.map_err(pg_err)?;
            Ok(())
        })
    }

    /// Lists protocol audit records strictly after `since_seq` ordered by `id ASC`.
    pub fn list_audit_since(
        &self,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<PersistedAuditRow>, StoreError> {
        let pool = self.pool();
        let since_i = i64::try_from(since_seq).unwrap_or(i64::MAX);
        let limit_i = i64::try_from(limit).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT id, at_ms, actor_json, action, detail_json
                     FROM audit WHERE id > $1 ORDER BY id ASC LIMIT $2",
                )
                .await
                .map_err(pg_err)?;
            let rows = client
                .query(&stmt, &[&since_i, &limit_i])
                .await
                .map_err(pg_err)?;
            Ok(rows
                .into_iter()
                .map(|r| PersistedAuditRow {
                    seq: u64::try_from(r.get::<_, i64>(0)).unwrap_or(0),
                    at_ms: r.get(1),
                    actor_id: r.get(2),
                    method: r.get(3),
                    detail_json: r.get(4),
                })
                .collect())
        })
    }

    /// Lists registered projects `(project_id, origin)`.
    pub fn list_projects(&self) -> Result<Vec<(String, String)>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT project_id, origin FROM projects ORDER BY project_id ASC")
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            Ok(rows.into_iter().map(|r| (r.get(0), r.get(1))).collect())
        })
    }

    /// Upserts a registered project `(name, origin)`.
    pub fn upsert_project(&self, name: &str, origin: &str) -> Result<(), StoreError> {
        let pool = self.pool();
        let n = name.to_string();
        let o = origin.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO projects (project_id, slug, origin)
                     VALUES ($1, $1, $2)
                     ON CONFLICT (project_id) DO UPDATE SET
                       slug = EXCLUDED.slug,
                       origin = EXCLUDED.origin",
                )
                .await
                .map_err(pg_err)?;
            client.execute(&stmt, &[&n, &o]).await.map_err(pg_err)?;
            Ok(())
        })
    }

    /// Removes a registered project; returns `false` if not found.
    pub fn remove_project(&self, name: &str) -> Result<bool, StoreError> {
        let pool = self.pool();
        let n = name.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("DELETE FROM projects WHERE project_id = $1")
                .await
                .map_err(pg_err)?;
            let changed = client.execute(&stmt, &[&n]).await.map_err(pg_err)?;
            Ok(changed > 0)
        })
    }

    /// Looks up a registered project's origin by `name`.
    pub fn get_project(&self, name: &str) -> Result<Option<String>, StoreError> {
        let pool = self.pool();
        let n = name.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT origin FROM projects WHERE project_id = $1")
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&n]).await.map_err(pg_err)?;
            Ok(row.map(|r| r.get(0)))
        })
    }

    /// Lists all persisted schedule JSON blobs `(name, spec_json)`.
    pub fn list_schedules(&self) -> Result<Vec<(String, String)>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT id, spec_json FROM schedules ORDER BY id ASC")
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            Ok(rows.into_iter().map(|r| (r.get(0), r.get(1))).collect())
        })
    }

    /// Upserts a schedule specification in `schedules`.
    pub fn upsert_schedule(
        &self,
        name: &str,
        project_id: &str,
        spec_json: &str,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let n = name.to_string();
        let p = project_id.to_string();
        let s = spec_json.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO schedules (id, project_id, spec_json)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (id) DO UPDATE SET
                       project_id = EXCLUDED.project_id,
                       spec_json = EXCLUDED.spec_json",
                )
                .await
                .map_err(pg_err)?;
            client.execute(&stmt, &[&n, &p, &s]).await.map_err(pg_err)?;
            Ok(())
        })
    }

    /// Removes a schedule and its queued overlap slots.
    pub fn remove_schedule(&self, name: &str) -> Result<bool, StoreError> {
        let pool = self.pool();
        let n = name.to_string();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute("DELETE FROM schedule_queue WHERE schedule_name = $1", &[&n])
                .await
                .map_err(pg_err)?;
            let changed = tx
                .execute("DELETE FROM schedules WHERE id = $1", &[&n])
                .await
                .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
            Ok(changed > 0)
        })
    }

    /// Atomically claims `(schedule_name, fire_at_ms)` in `schedule_firings`.
    pub fn claim_schedule_slot(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let n = schedule_name.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO schedule_firings (schedule_name, fire_at_ms, status)
                     VALUES ($1, $2, 'claimed')
                     ON CONFLICT (schedule_name, fire_at_ms) DO NOTHING",
                )
                .await
                .map_err(pg_err)?;
            let inserted = client
                .execute(&stmt, &[&n, &fire_at_ms])
                .await
                .map_err(pg_err)?;
            Ok(inserted > 0)
        })
    }

    /// Records the created `run_id` and status for a claimed firing slot.
    pub fn record_schedule_firing_run(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        run_id: Option<&str>,
        status: &str,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let n = schedule_name.to_string();
        let rid = run_id.map(ToString::to_string);
        let st = status.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "UPDATE schedule_firings SET run_id = $1, status = $2
                     WHERE schedule_name = $3 AND fire_at_ms = $4",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&rid, &st, &n, &fire_at_ms])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Enqueues an overlapped schedule firing in `schedule_queue`.
    pub fn enqueue_schedule_slot(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        queued_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let n = schedule_name.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO schedule_queue (schedule_name, fire_at_ms, queued_at_ms)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (schedule_name, fire_at_ms) DO NOTHING",
                )
                .await
                .map_err(pg_err)?;
            let inserted = client
                .execute(&stmt, &[&n, &fire_at_ms, &queued_at_ms])
                .await
                .map_err(pg_err)?;
            Ok(inserted > 0)
        })
    }

    /// Lists queued schedule firing slots ordered by `fire_at_ms ASC, id ASC`.
    pub fn list_queued_schedule_slots(&self) -> Result<Vec<QueuedScheduleSlot>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT id, schedule_name, fire_at_ms, queued_at_ms
                     FROM schedule_queue ORDER BY fire_at_ms ASC, id ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            Ok(rows
                .into_iter()
                .map(|r| QueuedScheduleSlot {
                    id: r.get(0),
                    schedule_name: r.get(1),
                    fire_at_ms: r.get(2),
                    queued_at_ms: r.get(3),
                })
                .collect())
        })
    }

    /// Deletes a queued schedule slot by `id`.
    pub fn delete_queued_schedule_slot(&self, id: i64) -> Result<(), StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("DELETE FROM schedule_queue WHERE id = $1")
                .await
                .map_err(pg_err)?;
            client.execute(&stmt, &[&id]).await.map_err(pg_err)?;
            Ok(())
        })
    }

    /// Lists all persisted webhooks ordered by `name ASC`.
    pub fn list_webhooks(&self) -> Result<Vec<PersistedWebhookRow>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT name, url, secret, failed_deliveries FROM webhooks ORDER BY name ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            Ok(rows
                .into_iter()
                .map(|r| PersistedWebhookRow {
                    name: r.get(0),
                    url: r.get(1),
                    secret: r.get(2),
                    failed_deliveries: u64::try_from(r.get::<_, i64>(3)).unwrap_or(0),
                })
                .collect())
        })
    }

    /// Looks up one webhook by `name`.
    pub fn get_webhook(&self, name: &str) -> Result<Option<PersistedWebhookRow>, StoreError> {
        let pool = self.pool();
        let n = name.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT name, url, secret, failed_deliveries FROM webhooks WHERE name = $1",
                )
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&n]).await.map_err(pg_err)?;
            Ok(row.map(|r| PersistedWebhookRow {
                name: r.get(0),
                url: r.get(1),
                secret: r.get(2),
                failed_deliveries: u64::try_from(r.get::<_, i64>(3)).unwrap_or(0),
            }))
        })
    }

    /// Upserts a webhook configuration preserving `failed_deliveries`.
    pub fn upsert_webhook(&self, name: &str, url: &str, secret: &str) -> Result<(), StoreError> {
        let pool = self.pool();
        let n = name.to_string();
        let u = url.to_string();
        let s = secret.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO webhooks (name, url, secret, failed_deliveries)
                     VALUES ($1, $2, $3, 0)
                     ON CONFLICT (name) DO UPDATE SET
                       url = EXCLUDED.url,
                       secret = EXCLUDED.secret",
                )
                .await
                .map_err(pg_err)?;
            client.execute(&stmt, &[&n, &u, &s]).await.map_err(pg_err)?;
            Ok(())
        })
    }

    /// Removes a webhook and its pending outbox rows.
    pub fn remove_webhook(&self, name: &str) -> Result<bool, StoreError> {
        let pool = self.pool();
        let n = name.to_string();
        let failed = Arc::clone(&self.failed_webhook_deliveries);
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "DELETE FROM outbox WHERE webhook_name = $1 AND status = 'pending'",
                &[&n],
            )
            .await
            .map_err(pg_err)?;
            let changed = tx
                .execute("DELETE FROM webhooks WHERE name = $1", &[&n])
                .await
                .map_err(pg_err)?;
            let total_row = tx
                .query_one(
                    "SELECT COALESCE(SUM(failed_deliveries), 0)::BIGINT FROM webhooks",
                    &[],
                )
                .await
                .map_err(pg_err)?;
            let total = u64::try_from(total_row.get::<_, i64>(0)).unwrap_or(0);
            tx.commit().await.map_err(pg_err)?;
            failed.store(total, Ordering::Release);
            Ok(changed > 0)
        })
    }

    /// Increments `failed_deliveries` for `name`.
    pub fn increment_webhook_failed_deliveries(&self, name: &str) -> Result<(), StoreError> {
        let pool = self.pool();
        let n = name.to_string();
        let failed = Arc::clone(&self.failed_webhook_deliveries);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "UPDATE webhooks SET failed_deliveries = failed_deliveries + 1 WHERE name = $1",
                )
                .await
                .map_err(pg_err)?;
            let updated = client.execute(&stmt, &[&n]).await.map_err(pg_err)?;
            if updated > 0 {
                failed.fetch_add(1, Ordering::AcqRel);
            }
            Ok(())
        })
    }

    /// Returns total dead-lettered webhook deliveries across all webhooks.
    pub fn total_failed_webhook_deliveries(&self) -> Result<u64, StoreError> {
        let pool = self.pool();
        let failed = Arc::clone(&self.failed_webhook_deliveries);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let total = crate::postgres::total_failed_webhooks_on_client(&client).await?;
            failed.store(total, Ordering::Release);
            Ok(total)
        })
    }

    /// Appends one serialized `public_events` row and enqueues pending webhook outbox rows.
    pub fn append_public_event_and_enqueue_webhooks(
        &self,
        at_ms: i64,
        kind: &str,
        run_id: &str,
        body_json: &str,
    ) -> Result<u64, StoreError> {
        let pool = self.pool();
        let k = kind.to_string();
        let rid = run_id.to_string();
        let body_val: serde_json::Value = serde_json::from_str(body_json)?;
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            let pos = append_public_event_in_pg_tx(&tx, at_ms, &k, &rid, body_val).await?;
            tx.commit().await.map_err(pg_err)?;
            Ok(pos)
        })
    }

    /// Lists raw `public_events` rows strictly after `since_position`.
    pub fn list_public_event_records_since(
        &self,
        since_position: u64,
        limit: usize,
    ) -> Result<Vec<PersistedPublicEventRow>, StoreError> {
        let pool = self.pool();
        let since_i = i64::try_from(since_position).unwrap_or(i64::MAX);
        let limit_i = i64::try_from(limit).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT position, at_ms, kind, run_id, body_json::text
                     FROM public_events WHERE position > $1
                     ORDER BY position ASC LIMIT $2",
                )
                .await
                .map_err(pg_err)?;
            let rows = client
                .query(&stmt, &[&since_i, &limit_i])
                .await
                .map_err(pg_err)?;
            Ok(rows
                .into_iter()
                .map(|r| PersistedPublicEventRow {
                    position: u64::try_from(r.get::<_, i64>(0)).unwrap_or(0),
                    at_ms: r.get(1),
                    kind: r.get(2),
                    run_id: r.get(3),
                    body_json: r.get(4),
                })
                .collect())
        })
    }

    /// Lists due pending webhook deliveries ready at or before `now_ms`.
    pub fn due_webhook_deliveries(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<PersistedOutboxDelivery>, StoreError> {
        let pool = self.pool();
        let limit_i = i64::try_from(limit).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT id, webhook_name, event_position, topic, payload, created_at_ms,
                            attempts, next_attempt_at_ms, status, last_error
                     FROM outbox
                     WHERE status = 'pending' AND webhook_name <> '' AND next_attempt_at_ms <= $1
                     ORDER BY next_attempt_at_ms ASC, id ASC
                     LIMIT $2",
                )
                .await
                .map_err(pg_err)?;
            let rows = client
                .query(&stmt, &[&now_ms, &limit_i])
                .await
                .map_err(pg_err)?;
            Ok(rows
                .into_iter()
                .map(|r| PersistedOutboxDelivery {
                    id: r.get(0),
                    webhook_name: r.get(1),
                    event_position: u64::try_from(r.get::<_, i64>(2)).unwrap_or(0),
                    topic: r.get(3),
                    payload: r.get(4),
                    created_at_ms: r.get(5),
                    attempts: u32::try_from(r.get::<_, i32>(6)).unwrap_or(0),
                    next_attempt_at_ms: r.get(7),
                    status: r.get(8),
                    last_error: r.get(9),
                })
                .collect())
        })
    }

    /// Reschedules a failed webhook delivery for retry with updated attempt count and backoff time.
    pub fn reschedule_webhook_delivery(
        &self,
        id: i64,
        attempts: u32,
        next_attempt_at_ms: i64,
        last_error: &str,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let att_i = i32::try_from(attempts).unwrap_or(i32::MAX);
        let err = last_error.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "UPDATE outbox SET attempts = $1, next_attempt_at_ms = $2, last_error = $3
                     WHERE id = $4",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&att_i, &next_attempt_at_ms, &err, &id])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Marks an outbox delivery dead-lettered and increments its webhook's `failed_deliveries`.
    pub fn mark_webhook_delivery_dead_letter(
        &self,
        id: i64,
        webhook_name: &str,
        attempts: u32,
        last_error: &str,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let wh = webhook_name.to_string();
        let att_i = i32::try_from(attempts).unwrap_or(i32::MAX);
        let err = last_error.to_string();
        let failed = Arc::clone(&self.failed_webhook_deliveries);
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "UPDATE outbox SET status = 'dead_letter', attempts = $1, last_error = $2
                 WHERE id = $3",
                &[&att_i, &err, &id],
            )
            .await
            .map_err(pg_err)?;
            let updated = tx
                .execute(
                    "UPDATE webhooks SET failed_deliveries = failed_deliveries + 1 WHERE name = $1",
                    &[&wh],
                )
                .await
                .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
            if updated > 0 {
                failed.fetch_add(1, Ordering::AcqRel);
            }
            Ok(())
        })
    }

    /// Persists the actor who started `run_id` and its owning `project_id`.
    pub fn record_run_starter(
        &self,
        run_id: &str,
        actor_id: &str,
        project_id: &str,
        created_at_ms: i64,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        let aid = actor_id.to_string();
        let pid = project_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO run_starters (run_id, actor_id, project_id, created_at_ms)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (run_id) DO UPDATE SET
                       actor_id = EXCLUDED.actor_id,
                       project_id = EXCLUDED.project_id",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&rid, &aid, &pid, &created_at_ms])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Looks up the durable starter actor id for `run_id`.
    pub fn get_run_starter(&self, run_id: &str) -> Result<Option<String>, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT actor_id FROM run_starters WHERE run_id = $1")
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&rid]).await.map_err(pg_err)?;
            Ok(row.map(|r| r.get(0)))
        })
    }

    /// Looks up the owning project id for `run_id`.
    pub fn get_run_project(&self, run_id: &str) -> Result<Option<String>, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT project_id FROM run_starters WHERE run_id = $1")
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&rid]).await.map_err(pg_err)?;
            Ok(row.map(|r| r.get(0)))
        })
    }

    /// Persists the active signed organization policy bundle JSON.
    pub fn save_policy_bundle_json(
        &self,
        bundle_json: &str,
        updated_at_ms: i64,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let body = bundle_json.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO policy_state (id, bundle_json, updated_at_ms)
                     VALUES (1, $1, $2)
                     ON CONFLICT (id) DO UPDATE SET
                       bundle_json = EXCLUDED.bundle_json,
                       updated_at_ms = EXCLUDED.updated_at_ms",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&body, &updated_at_ms])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Loads the persisted signed organization policy bundle JSON.
    pub fn load_policy_bundle_json(&self) -> Result<Option<String>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT bundle_json FROM policy_state WHERE id = 1")
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[]).await.map_err(pg_err)?;
            Ok(row.map(|r| r.get(0)))
        })
    }

    /// Atomically increments daily and monthly spend totals for `project_id`.
    pub fn record_spend_cents(
        &self,
        project_id: &str,
        day_key: &str,
        month_key: &str,
        cents: u64,
    ) -> Result<(u64, u64), StoreError> {
        let pool = self.pool();
        let proj = project_id.to_string();
        let day = day_key.to_string();
        let month = month_key.to_string();
        let delta = i64::try_from(cents).unwrap_or(i64::MAX);
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            let day_row = tx
                .query_one(
                    "INSERT INTO spend_totals (project_id, bucket_kind, bucket_key, cents)
                     VALUES ($1, 'day', $2, $3)
                     ON CONFLICT (project_id, bucket_kind, bucket_key) DO UPDATE SET
                       cents = spend_totals.cents + EXCLUDED.cents
                     RETURNING cents",
                    &[&proj, &day, &delta],
                )
                .await
                .map_err(pg_err)?;
            let month_row = tx
                .query_one(
                    "INSERT INTO spend_totals (project_id, bucket_kind, bucket_key, cents)
                     VALUES ($1, 'month', $2, $3)
                     ON CONFLICT (project_id, bucket_kind, bucket_key) DO UPDATE SET
                       cents = spend_totals.cents + EXCLUDED.cents
                     RETURNING cents",
                    &[&proj, &month, &delta],
                )
                .await
                .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
            Ok((
                u64::try_from(day_row.get::<_, i64>(0)).unwrap_or(0),
                u64::try_from(month_row.get::<_, i64>(0)).unwrap_or(0),
            ))
        })
    }

    /// Reads current daily and monthly spend totals for `project_id`.
    pub fn get_spend_cents(
        &self,
        project_id: &str,
        day_key: &str,
        month_key: &str,
    ) -> Result<(u64, u64), StoreError> {
        let pool = self.pool();
        let proj = project_id.to_string();
        let day = day_key.to_string();
        let month = month_key.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT cents FROM spend_totals
                     WHERE project_id = $1 AND bucket_kind = $2 AND bucket_key = $3",
                )
                .await
                .map_err(pg_err)?;
            let day_cents = client
                .query_opt(&stmt, &[&proj, &"day", &day])
                .await
                .map_err(pg_err)?
                .map(|r| u64::try_from(r.get::<_, i64>(0)).unwrap_or(0))
                .unwrap_or(0);
            let month_cents = client
                .query_opt(&stmt, &[&proj, &"month", &month])
                .await
                .map_err(pg_err)?
                .map(|r| u64::try_from(r.get::<_, i64>(0)).unwrap_or(0))
                .unwrap_or(0);
            Ok((day_cents, month_cents))
        })
    }
}

fn map_pg_token_row(row: &tokio_postgres::Row) -> PersistedTokenRow {
    PersistedTokenRow {
        id: row.get(0),
        name: row.get(1),
        hash_hex: row.get(2),
        role: row.get(3),
        project: row.get(4),
        purpose: row.get(5),
        revoked: row.get(6),
        used_once: row.get(7),
        local_person: row.get(8),
        expires_at_ms: row.get(9),
    }
}

pub(crate) async fn append_public_event_in_pg_tx(
    tx: &tokio_postgres::Transaction<'_>,
    at_ms: i64,
    kind: &str,
    run_id: &str,
    body_val: serde_json::Value,
) -> Result<u64, StoreError> {
    tx.execute(
        "SELECT pg_advisory_xact_lock($1)",
        &[&crate::postgres::POSTGRES_PUBLIC_EVENTS_LOCK_KEY],
    )
    .await
    .map_err(pg_err)?;
    let row = tx
        .query_one(
            "INSERT INTO public_events (at_ms, kind, run_id, body_json)
             VALUES ($1, $2, $3, $4) RETURNING position",
            &[&at_ms, &kind, &run_id, &body_val],
        )
        .await
        .map_err(pg_err)?;
    let pos_i: i64 = row.get(0);
    let pos = u64::try_from(pos_i).unwrap_or(0);
    let mut inner_payload = body_val;
    crate::server_state::mirror_decision_id_field(&mut inner_payload);
    let payload_str = serde_json::to_string(&serde_json::json!({
        "position": pos,
        "kind": kind,
        "run_id": run_id,
        "payload": inner_payload,
    }))?;
    let webhooks = tx
        .query("SELECT name FROM webhooks ORDER BY name ASC", &[])
        .await
        .map_err(pg_err)?;
    for wh in webhooks {
        let name: String = wh.get(0);
        tx.execute(
            "INSERT INTO outbox
             (topic, payload, created_at_ms, attempts, webhook_name, event_position, next_attempt_at_ms, status)
             VALUES ($1, $2, $3, 0, $4, $5, $3, 'pending')",
            &[&kind, &payload_str, &at_ms, &name, &pos_i],
        )
        .await
        .map_err(pg_err)?;
    }
    Ok(pos)
}
