//! PostgreSQL persistence for remote worker nodes, WFQ dispatch queues, fenced
//! execution leases, and worker blob-upload authorization.

use yunta_domain::cluster::{WorkerLeaseRecord, WorkerNodeRecord};
use yunta_domain::id::Digest;

use crate::postgres::{get_client, pg_err, PostgresStore};
use crate::traits::{ActiveWorkerLeaseRow, StoreError, WorkerQueueRow};

impl PostgresStore {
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
                let capabilities = match serde_json::from_str(&caps_json) {
                    Ok(c) => c,
                    Err(err) => {
                        tracing::warn!(
                            worker_id = %worker_id,
                            error = %err,
                            "skipping unreadable postgres worker_nodes row"
                        );
                        continue;
                    }
                };
                out.push(WorkerNodeRecord {
                    worker_id,
                    capabilities,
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
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 2))",
                &[&r.run_id],
            )
            .await
            .map_err(pg_err)?;
            tx.execute(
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
            tx.commit().await.map_err(pg_err)?;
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
                let run_id: String = row.get(0);
                let priority_s: String = row.get(3);
                let bundle_s: Option<String> = row.get(6);
                let priority = match serde_json::from_str(&priority_s) {
                    Ok(p) => p,
                    Err(err) => {
                        tracing::warn!(
                            run_id = %run_id,
                            error = %err,
                            "skipping unreadable postgres worker_queue priority"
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
                                "skipping unreadable postgres worker_queue source_bundle_digest"
                            );
                            continue;
                        }
                    },
                    None => None,
                };
                out.push(WorkerQueueRow {
                    run_id,
                    project_id: row.get(1),
                    pool: row.get(2),
                    priority,
                    enqueued_at_ms: row.get(4),
                    is_merge_repair: row.get(5),
                    source_bundle_digest,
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
                "SELECT pg_advisory_xact_lock(hashtext('yunta_worker_claim'), 0)",
                &[],
            )
            .await
            .map_err(pg_err)?;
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
                     (run_id, worker_id, lease_epoch, active, source_bundle_digest, base_sha, work_spec_json, leased_at_ms, last_heartbeat_ms)
                     VALUES ($1, $2, 1, TRUE, $3, $4, $5, $6, $6)
                     ON CONFLICT (run_id) DO UPDATE SET
                       worker_id = EXCLUDED.worker_id,
                       lease_epoch = worker_leases.lease_epoch + 1,
                       active = TRUE,
                       source_bundle_digest = COALESCE(EXCLUDED.source_bundle_digest, worker_leases.source_bundle_digest),
                       base_sha = COALESCE(EXCLUDED.base_sha, worker_leases.base_sha),
                       work_spec_json = COALESCE(EXCLUDED.work_spec_json, worker_leases.work_spec_json),
                       leased_at_ms = EXCLUDED.leased_at_ms,
                       last_heartbeat_ms = EXCLUDED.last_heartbeat_ms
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

    /// Atomically removes an explicitly requested `run_id` from `worker_queue` (if queued) and
    /// claims its lease in `worker_leases` inside one PostgreSQL transaction.
    pub fn claim_explicit_queued_run_atomic(
        &self,
        run_id: &str,
        worker_id: &str,
        leased_at_ms: i64,
        allow_steal_active: bool,
        max_concurrent_for_project: Option<u32>,
    ) -> Result<crate::traits::ExplicitClaimOutcome, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        let wid = worker_id.to_string();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('yunta_worker_claim'), 0)",
                &[],
            )
            .await
            .map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 2))",
                &[&rid],
            )
            .await
            .map_err(pg_err)?;
            super::lock_run_xact(&tx, &rid).await?;
            let run_row = tx
                .query_opt("SELECT status FROM runs WHERE run_id = $1", &[&rid])
                .await
                .map_err(pg_err)?;
            let Some(rr) = run_row else {
                return Ok(crate::traits::ExplicitClaimOutcome::RunNotFound);
            };
            let run_status: String = rr.get(0);
            if run_status != "running" && run_status != "waiting" {
                return Ok(crate::traits::ExplicitClaimOutcome::RunTerminal(run_status));
            }
            let existing = tx
                .query_opt(
                    "SELECT active, source_bundle_digest, base_sha, work_spec_json
                     FROM worker_leases WHERE run_id = $1 FOR UPDATE",
                    &[&rid],
                )
                .await
                .map_err(pg_err)?;
            let was_active = existing.as_ref().is_some_and(|row| row.get::<_, bool>(0));
            if !allow_steal_active && was_active {
                return Ok(crate::traits::ExplicitClaimOutcome::AlreadyLeased);
            }
            let queued_peek = tx
                .query_opt(
                    "SELECT project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                            source_bundle_digest, base_sha, work_spec_json
                     FROM worker_queue WHERE run_id = $1",
                    &[&rid],
                )
                .await
                .map_err(pg_err)?;
            if !allow_steal_active {
                let open_failure = tx
                    .query_opt(
                        "SELECT 1 FROM decisions WHERE run_id = $1 AND kind = 'failure' LIMIT 1",
                        &[&rid],
                    )
                    .await
                    .map_err(pg_err)?;
                if open_failure.is_some() {
                    return Ok(crate::traits::ExplicitClaimOutcome::RunAwaitingHumanAuthorization);
                }
                if queued_peek.is_none() {
                    let prev_spec: Option<String> = existing.as_ref().and_then(|r| r.get(3));
                    let inactive_non_repeatable = prev_spec
                        .as_deref()
                        .and_then(|raw| {
                            serde_json::from_str::<yunta_domain::cluster::WorkerWorkSpec>(raw).ok()
                        })
                        .is_some_and(|spec| spec.has_network_or_secrets && !spec.repeatable);
                    if inactive_non_repeatable {
                        return Ok(
                            crate::traits::ExplicitClaimOutcome::RunAwaitingHumanAuthorization,
                        );
                    }
                }
            }
            let starter_row = tx
                .query_opt(
                    "SELECT project_id FROM run_starters WHERE run_id = $1",
                    &[&rid],
                )
                .await
                .map_err(pg_err)?;
            let starter_proj: Option<String> = starter_row.map(|r| r.get(0));
            let queued_proj: Option<String> = queued_peek.as_ref().map(|r| r.get(0));
            let project_id = starter_proj
                .as_deref()
                .or(queued_proj.as_deref())
                .map(crate::sqlite::normalize_incident_project)
                .unwrap_or("default")
                .to_string();
            if let Some(limit) = max_concurrent_for_project {
                if !was_active {
                    let active_row = tx
                        .query_one(
                            "SELECT COUNT(*)
                             FROM worker_leases wl
                             LEFT JOIN run_starters rs ON rs.run_id = wl.run_id
                             WHERE wl.active = TRUE
                               AND COALESCE(NULLIF(NULLIF(rs.project_id, ''), '01J00000000000000000000000'), 'default') = $1",
                            &[&project_id],
                        )
                        .await
                        .map_err(pg_err)?;
                    let active_i64: i64 = active_row.get(0);
                    let active = u32::try_from(active_i64).unwrap_or(u32::MAX);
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
            }
            if queued_peek.is_some() {
                tx.execute("DELETE FROM worker_queue WHERE run_id = $1", &[&rid])
                    .await
                    .map_err(pg_err)?;
            }
            let q_bundle: Option<String> = queued_peek.as_ref().and_then(|r| r.get(5));
            let q_base: Option<String> = queued_peek.as_ref().and_then(|r| r.get(6));
            let q_spec: Option<String> = queued_peek.as_ref().and_then(|r| r.get(7));
            let dequeued_row = match queued_peek.as_ref() {
                Some(qr) => {
                    let q_proj: String = qr.get(0);
                    let q_pool: String = qr.get(1);
                    let q_prio_s: String = qr.get(2);
                    let q_enq: i64 = qr.get(3);
                    let q_repair: bool = qr.get(4);
                    let q_prio: yunta_domain::cluster::QueuePriority =
                        serde_json::from_str(&q_prio_s)?;
                    let q_bundle_digest = match q_bundle.as_deref() {
                        Some(s) => Some(Digest::parse(s)?),
                        None => None,
                    };
                    Some(crate::traits::WorkerQueueRow {
                        run_id: rid.clone(),
                        project_id: q_proj,
                        pool: q_pool,
                        priority: q_prio,
                        enqueued_at_ms: q_enq,
                        is_merge_repair: q_repair,
                        source_bundle_digest: q_bundle_digest,
                        base_sha: q_base.clone(),
                        work_spec_json: q_spec.clone(),
                    })
                }
                None => None,
            };
            let e_bundle: Option<String> = existing.as_ref().and_then(|r| r.get(1));
            let e_base: Option<String> = existing.as_ref().and_then(|r| r.get(2));
            let e_spec: Option<String> = existing.as_ref().and_then(|r| r.get(3));
            let bundle_s = q_bundle.or(e_bundle);
            let base_sha = q_base.or(e_base);
            let work_spec_json = q_spec.or(e_spec);
            let source_bundle_digest = match bundle_s.as_deref() {
                Some(s) => Some(Digest::parse(s)?),
                None => None,
            };
            let row = tx
                .query_one(
                    "INSERT INTO worker_leases
                     (run_id, worker_id, lease_epoch, active, source_bundle_digest, base_sha, work_spec_json, leased_at_ms, last_heartbeat_ms)
                     VALUES ($1, $2, 1, TRUE, $3, $4, $5, $6, $6)
                     ON CONFLICT (run_id) DO UPDATE SET
                       worker_id = EXCLUDED.worker_id,
                       lease_epoch = worker_leases.lease_epoch + 1,
                       active = TRUE,
                       source_bundle_digest = COALESCE(EXCLUDED.source_bundle_digest, worker_leases.source_bundle_digest),
                       base_sha = COALESCE(EXCLUDED.base_sha, worker_leases.base_sha),
                       work_spec_json = COALESCE(EXCLUDED.work_spec_json, worker_leases.work_spec_json),
                       leased_at_ms = EXCLUDED.leased_at_ms,
                       last_heartbeat_ms = EXCLUDED.last_heartbeat_ms
                     RETURNING lease_epoch",
                    &[&rid, &wid, &bundle_s, &base_sha, &work_spec_json, &leased_at_ms],
                )
                .await
                .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
            let epoch_i: i64 = row.get(0);
            Ok(crate::traits::ExplicitClaimOutcome::Claimed(Box::new(
                crate::traits::ClaimedQueuedRun {
                    run_id: rid.clone(),
                    project_id,
                    lease: WorkerLeaseRecord {
                        run_id: rid,
                        worker_id: wid,
                        lease_epoch: u64::try_from(epoch_i).unwrap_or(1),
                    },
                    source_bundle_digest,
                    base_sha,
                    work_spec_json,
                    dequeued_row,
                },
            )))
        })
    }

    /// Atomically evaluates per-project concurrency limits + WFQ selection, removes the selected
    /// run from `worker_queue`, and inserts its active lease in `worker_leases` inside one
    /// PostgreSQL transaction serialized per pool via advisory transaction lock.
    pub fn claim_next_queued_run_atomic(
        &self,
        pool_name: &str,
        project_scope: Option<&str>,
        worker_id: &str,
        leased_at_ms: i64,
        per_project_limits: &std::collections::BTreeMap<String, u32>,
        fallback_max_concurrent: Option<u32>,
    ) -> Result<Option<crate::traits::ClaimedQueuedRun>, StoreError> {
        let pool = self.pool();
        let p_name = pool_name.to_string();
        let scope = project_scope.map(String::from);
        let wid = worker_id.to_string();
        let limits = per_project_limits.clone();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            // Bound per-claim retry iterations when skipped or concurrently mutated candidates
            // force re-selection in a fresh single-run transaction (preventing multi-run lock holds).
            /// Maximum single-run claim retries before returning empty when concurrent mutations churn the queue.
            const MAX_PG_CLAIM_ATTEMPTS: usize = 64;
            let mut skipped_run_ids: std::collections::BTreeSet<String> =
                std::collections::BTreeSet::new();
            for _attempt in 0..MAX_PG_CLAIM_ATTEMPTS {
                let tx = client.transaction().await.map_err(pg_err)?;
                tx.execute(
                    "SELECT pg_advisory_xact_lock(hashtext('yunta_worker_claim'), 0)",
                    &[],
                )
                .await
                .map_err(pg_err)?;
                let rows = tx
                    .query(
                        "SELECT wq.run_id,
                                COALESCE(NULLIF(NULLIF(rs.project_id, ''), '01J00000000000000000000000'), wq.project_id),
                                wq.pool, wq.priority, wq.enqueued_at_ms, wq.is_merge_repair
                         FROM worker_queue wq
                         JOIN runs r ON r.run_id = wq.run_id
                         LEFT JOIN run_starters rs ON rs.run_id = wq.run_id
                         LEFT JOIN worker_leases wl ON wl.run_id = wq.run_id
                         WHERE wq.pool = $1
                           AND r.status IN ('running', 'waiting')
                           AND COALESCE(wl.active, FALSE) = FALSE
                           AND NOT EXISTS (
                               SELECT 1 FROM decisions d
                               WHERE d.run_id = wq.run_id AND d.kind = 'failure'
                           )
                         ORDER BY wq.enqueued_at_ms ASC",
                        &[&p_name],
                    )
                    .await
                    .map_err(pg_err)?;
                struct PgCandidateQueueRow {
                    norm_proj: String,
                    priority: yunta_domain::cluster::QueuePriority,
                    run_id: String,
                    pool_col: String,
                    enqueued_at_ms: i64,
                    is_merge_repair: bool,
                }
                let mut candidates: Vec<PgCandidateQueueRow> = Vec::new();
                for r in rows {
                    let candidate_rid: String = r.get(0);
                    if skipped_run_ids.contains(&candidate_rid) {
                        continue;
                    }
                    let raw_proj: String = r.get(1);
                    let norm_proj =
                        crate::sqlite::normalize_incident_project(&raw_proj).to_string();
                    if let Some(ref sc) = scope {
                        if &norm_proj != sc {
                            continue;
                        }
                    }
                    let prio_s: String = r.get(3);
                    let priority: yunta_domain::cluster::QueuePriority =
                        serde_json::from_str(&prio_s)?;
                    candidates.push(PgCandidateQueueRow {
                        norm_proj,
                        priority,
                        run_id: candidate_rid,
                        pool_col: r.get(2),
                        enqueued_at_ms: r.get(4),
                        is_merge_repair: r.get(5),
                    });
                }
                if candidates.is_empty() {
                    return Ok(None);
                }
                let active_rows = tx
                    .query(
                        "SELECT COALESCE(NULLIF(NULLIF(rs.project_id, ''), '01J00000000000000000000000'), 'default'), COUNT(*)
                         FROM worker_leases wl
                         LEFT JOIN run_starters rs ON rs.run_id = wl.run_id
                         WHERE wl.active = TRUE
                         GROUP BY 1",
                        &[],
                    )
                    .await
                    .map_err(pg_err)?;
                let mut active_per_project: std::collections::BTreeMap<String, u32> =
                    std::collections::BTreeMap::new();
                for ar in active_rows {
                    let proj: String = ar.get(0);
                    let cnt: i64 = ar.get(1);
                    active_per_project.insert(proj, u32::try_from(cnt).unwrap_or(u32::MAX));
                }
                let entries: Vec<yunta_domain::cluster::PoolQueueEntry> = candidates
                    .iter()
                    .map(|c| yunta_domain::cluster::PoolQueueEntry {
                        run_id: c.run_id.clone(),
                        project_id: c.norm_proj.clone(),
                        pool: c.pool_col.clone(),
                        priority: c.priority,
                        enqueued_at_ms: c.enqueued_at_ms,
                        is_merge_repair: c.is_merge_repair,
                    })
                    .collect();
                let Some(best_idx) = yunta_domain::cluster::select_next_wfq_with_limits(
                    &entries,
                    &active_per_project,
                    &limits,
                    fallback_max_concurrent,
                ) else {
                    return Ok(None);
                };
                let chosen = candidates.swap_remove(best_idx);
                let rid = chosen.run_id;
                // Lock at most one `run_id` per transaction (`yunta_worker_claim -> seed 2 -> seed 0`)
                // so multi-run batch deletions locking `seed 0` in ascending order can never deadlock.
                tx.execute(
                    "SELECT pg_advisory_xact_lock(hashtextextended($1, 2))",
                    &[&rid],
                )
                .await
                .map_err(pg_err)?;
                super::lock_run_xact(&tx, &rid).await?;
                // Revalidate run status, absence of open failure decisions, lease inactivity,
                // and live `worker_queue` row scheduling attributes BEFORE deleting so concurrent
                // `run.stop` or `enqueue_worker_run` replacements never cause stale dispatch.
                let live_run = tx
                    .query_opt("SELECT status FROM runs WHERE run_id = $1", &[&rid])
                    .await
                    .map_err(pg_err)?;
                let eligible_status = live_run.is_some_and(|r| {
                    let s: String = r.get(0);
                    s == "running" || s == "waiting"
                });
                if !eligible_status {
                    tx.rollback().await.map_err(pg_err)?;
                    skipped_run_ids.insert(rid);
                    continue;
                }
                let open_failure = tx
                    .query_opt(
                        "SELECT 1 FROM decisions WHERE run_id = $1 AND kind = 'failure' LIMIT 1",
                        &[&rid],
                    )
                    .await
                    .map_err(pg_err)?;
                if open_failure.is_some() {
                    tx.rollback().await.map_err(pg_err)?;
                    skipped_run_ids.insert(rid);
                    continue;
                }
                let live_lease = tx
                    .query_opt(
                        "SELECT active, source_bundle_digest, base_sha, work_spec_json
                         FROM worker_leases WHERE run_id = $1 FOR UPDATE",
                        &[&rid],
                    )
                    .await
                    .map_err(pg_err)?;
                if live_lease.as_ref().is_some_and(|r| r.get::<_, bool>(0)) {
                    tx.rollback().await.map_err(pg_err)?;
                    skipped_run_ids.insert(rid);
                    continue;
                }
                let live_wq = tx
                    .query_opt(
                        "SELECT project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                                source_bundle_digest, base_sha, work_spec_json
                         FROM worker_queue WHERE run_id = $1 FOR UPDATE",
                        &[&rid],
                    )
                    .await
                    .map_err(pg_err)?;
                let Some(wq_row) = live_wq else {
                    tx.rollback().await.map_err(pg_err)?;
                    skipped_run_ids.insert(rid);
                    continue;
                };
                let del_raw_proj: String = wq_row.get(0);
                let del_pool: String = wq_row.get(1);
                let del_prio_s: String = wq_row.get(2);
                let del_prio: yunta_domain::cluster::QueuePriority =
                    serde_json::from_str(&del_prio_s)?;
                let del_enqueued_ms: i64 = wq_row.get(3);
                let del_is_repair: bool = wq_row.get(4);
                let starter_row = tx
                    .query_opt(
                        "SELECT project_id FROM run_starters WHERE run_id = $1",
                        &[&rid],
                    )
                    .await
                    .map_err(pg_err)?;
                let starter_proj: Option<String> = starter_row.map(|r| r.get(0));
                let live_norm_proj = crate::sqlite::normalize_incident_project(
                    starter_proj
                        .as_deref()
                        .filter(|s| !s.trim().is_empty() && *s != "01J00000000000000000000000")
                        .unwrap_or(&del_raw_proj),
                )
                .to_string();
                // Verify live scheduling attributes still match the selected WFQ winner, pool,
                // tenant scope, and per-project concurrency cap before deleting the queue row.
                let scope_matches = scope.as_ref().is_none_or(|sc| sc == &live_norm_proj);
                let attrs_unchanged = del_pool == p_name
                    && scope_matches
                    && live_norm_proj == chosen.norm_proj
                    && del_prio == chosen.priority
                    && del_is_repair == chosen.is_merge_repair;
                if !attrs_unchanged {
                    tx.rollback().await.map_err(pg_err)?;
                    continue;
                }
                let live_active = active_per_project
                    .get(&live_norm_proj)
                    .copied()
                    .unwrap_or(0);
                let Some(base_cap_raw) = limits
                    .get(&live_norm_proj)
                    .copied()
                    .or(fallback_max_concurrent)
                else {
                    tx.rollback().await.map_err(pg_err)?;
                    skipped_run_ids.insert(rid);
                    continue;
                };
                let burst = u32::from(
                    del_prio == yunta_domain::cluster::QueuePriority::Urgent
                        || (del_prio == yunta_domain::cluster::QueuePriority::High
                            && del_is_repair),
                );
                let cap = base_cap_raw.max(1).saturating_add(burst);
                if live_active >= cap {
                    tx.rollback().await.map_err(pg_err)?;
                    skipped_run_ids.insert(rid);
                    continue;
                }
                let deleted_rows = tx
                    .execute("DELETE FROM worker_queue WHERE run_id = $1", &[&rid])
                    .await
                    .map_err(pg_err)?;
                if deleted_rows == 0 {
                    tx.rollback().await.map_err(pg_err)?;
                    skipped_run_ids.insert(rid);
                    continue;
                }
                let del_q_bundle: Option<String> = wq_row.get(5);
                let del_q_base: Option<String> = wq_row.get(6);
                let del_q_spec: Option<String> = wq_row.get(7);
                let q_bundle_digest = match del_q_bundle.as_deref() {
                    Some(s) => Some(Digest::parse(s)?),
                    None => None,
                };
                let dequeued_row = Some(crate::traits::WorkerQueueRow {
                    run_id: rid.clone(),
                    project_id: del_raw_proj,
                    pool: del_pool,
                    priority: del_prio,
                    enqueued_at_ms: del_enqueued_ms,
                    is_merge_repair: del_is_repair,
                    source_bundle_digest: q_bundle_digest,
                    base_sha: del_q_base.clone(),
                    work_spec_json: del_q_spec.clone(),
                });
                let e_bundle: Option<String> = live_lease.as_ref().and_then(|r| r.get(1));
                let e_base: Option<String> = live_lease.as_ref().and_then(|r| r.get(2));
                let e_spec: Option<String> = live_lease.as_ref().and_then(|r| r.get(3));
                let bundle_s = del_q_bundle.or(e_bundle);
                let base_sha = del_q_base.or(e_base);
                let work_spec_json = del_q_spec.or(e_spec);
                let source_bundle_digest = match bundle_s.as_deref() {
                    Some(s) => Some(Digest::parse(s)?),
                    None => None,
                };
                let row = tx
                    .query_one(
                        "INSERT INTO worker_leases
                         (run_id, worker_id, lease_epoch, active, source_bundle_digest, base_sha, work_spec_json, leased_at_ms, last_heartbeat_ms)
                         VALUES ($1, $2, 1, TRUE, $3, $4, $5, $6, $6)
                         ON CONFLICT (run_id) DO UPDATE SET
                           worker_id = EXCLUDED.worker_id,
                           lease_epoch = worker_leases.lease_epoch + 1,
                           active = TRUE,
                           source_bundle_digest = COALESCE(EXCLUDED.source_bundle_digest, worker_leases.source_bundle_digest),
                           base_sha = COALESCE(EXCLUDED.base_sha, worker_leases.base_sha),
                           work_spec_json = COALESCE(EXCLUDED.work_spec_json, worker_leases.work_spec_json),
                           leased_at_ms = EXCLUDED.leased_at_ms,
                           last_heartbeat_ms = EXCLUDED.last_heartbeat_ms
                         RETURNING lease_epoch",
                        &[&rid, &wid, &bundle_s, &base_sha, &work_spec_json, &leased_at_ms],
                    )
                    .await
                    .map_err(pg_err)?;
                tx.commit().await.map_err(pg_err)?;
                let epoch_i: i64 = row.get(0);
                return Ok(Some(crate::traits::ClaimedQueuedRun {
                    run_id: rid.clone(),
                    project_id: live_norm_proj,
                    lease: WorkerLeaseRecord {
                        run_id: rid,
                        worker_id: wid,
                        lease_epoch: u64::try_from(epoch_i).unwrap_or(1),
                    },
                    source_bundle_digest,
                    base_sha,
                    work_spec_json,
                    dequeued_row,
                }));
            }
            Ok(None)
        })
    }

    /// Atomically deactivates a freshly claimed lease and restores any dequeued `worker_queue`
    /// row when a post-claim event append or checkpoint lookup fails.
    pub fn rollback_worker_claim_atomic(
        &self,
        run_id: &str,
        lease_epoch: u64,
        restore_row: Option<&crate::traits::WorkerQueueRow>,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        let epoch_i = i64::try_from(lease_epoch).unwrap_or(i64::MAX);
        let restore = restore_row.cloned();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 2))",
                &[&rid],
            )
            .await
            .map_err(pg_err)?;
            super::lock_run_xact(&tx, &rid).await?;
            let changed = tx
                .execute(
                    "UPDATE worker_leases SET active = FALSE
                     WHERE run_id = $1 AND lease_epoch = $2::BIGINT AND active = TRUE",
                    &[&rid, &epoch_i],
                )
                .await
                .map_err(pg_err)?;
            if changed > 0 {
                if let Some(ref wq_row) = restore {
                    let run_active = tx
                        .query_opt("SELECT status FROM runs WHERE run_id = $1", &[&rid])
                        .await
                        .map_err(pg_err)?
                        .is_some_and(|r| {
                            let s: String = r.get(0);
                            s == "running" || s == "waiting"
                        });
                    if run_active {
                        let prio_s = serde_json::to_string(&wq_row.priority)?;
                        let bundle_s = wq_row.source_bundle_digest.as_ref().map(Digest::as_str);
                        tx.execute(
                            "INSERT INTO worker_queue
                             (run_id, project_id, pool, priority, enqueued_at_ms, is_merge_repair,
                              source_bundle_digest, base_sha, work_spec_json)
                             VALUES ($1, $2, $3, $4, $5::BIGINT, $6, $7, $8, $9)
                             ON CONFLICT (run_id) DO NOTHING",
                            &[
                                &wq_row.run_id,
                                &wq_row.project_id,
                                &wq_row.pool,
                                &prio_s,
                                &wq_row.enqueued_at_ms,
                                &wq_row.is_merge_repair,
                                &bundle_s,
                                &wq_row.base_sha,
                                &wq_row.work_spec_json,
                            ],
                        )
                        .await
                        .map_err(pg_err)?;
                    }
                }
            }
            tx.commit().await.map_err(pg_err)?;
            Ok(())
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

    /// Refreshes the per-lease heartbeat timestamp for an active worker lease `(run_id, worker_id, lease_epoch)`.
    pub fn touch_worker_lease_heartbeat(
        &self,
        run_id: &str,
        worker_id: &str,
        expected_epoch: u64,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        let wid = worker_id.to_string();
        let exp_i = i64::try_from(expected_epoch).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "UPDATE worker_leases SET last_heartbeat_ms = $1
                     WHERE run_id = $2 AND worker_id = $3 AND lease_epoch = $4 AND active = TRUE",
                )
                .await
                .map_err(pg_err)?;
            let affected = client
                .execute(&stmt, &[&now_ms, &rid, &wid, &exp_i])
                .await
                .map_err(pg_err)?;
            Ok(affected > 0)
        })
    }

    /// Returns the active [`ActiveWorkerLeaseRow`] with source bundle and work spec for `run_id`.
    pub fn get_worker_lease_with_meta(
        &self,
        run_id: &str,
    ) -> Result<Option<ActiveWorkerLeaseRow>, StoreError> {
        self.get_worker_lease_row_inner(run_id, true)
    }

    /// Returns the most recent worker lease row (active or inactive) for `run_id`, if any.
    pub fn get_worker_lease_row(
        &self,
        run_id: &str,
    ) -> Result<Option<ActiveWorkerLeaseRow>, StoreError> {
        self.get_worker_lease_row_inner(run_id, false)
    }

    fn get_worker_lease_row_inner(
        &self,
        run_id: &str,
        active_only: bool,
    ) -> Result<Option<ActiveWorkerLeaseRow>, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let sql = if active_only {
                "SELECT worker_id, lease_epoch, leased_at_ms, last_heartbeat_ms,
                        source_bundle_digest, base_sha, work_spec_json
                 FROM worker_leases WHERE run_id = $1 AND active = TRUE"
            } else {
                "SELECT worker_id, lease_epoch, leased_at_ms, last_heartbeat_ms,
                        source_bundle_digest, base_sha, work_spec_json
                 FROM worker_leases WHERE run_id = $1"
            };
            let stmt = client.prepare_cached(sql).await.map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&rid]).await.map_err(pg_err)?;
            let Some(r) = row else {
                return Ok(None);
            };
            let epoch_i: i64 = r.get(1);
            let bundle_s: Option<String> = r.get(4);
            Ok(Some(ActiveWorkerLeaseRow {
                run_id: rid,
                worker_id: r.get(0),
                lease_epoch: u64::try_from(epoch_i).unwrap_or(0),
                leased_at_ms: r.get(2),
                last_heartbeat_ms: r.get(3),
                source_bundle_digest: match bundle_s {
                    Some(s) => Some(Digest::parse(s)?),
                    None => None,
                },
                base_sha: r.get(5),
                work_spec_json: r.get(6),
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
                    "SELECT run_id, worker_id, lease_epoch, leased_at_ms, last_heartbeat_ms,
                            source_bundle_digest, base_sha, work_spec_json
                     FROM worker_leases WHERE active = TRUE ORDER BY run_id ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                let epoch_i: i64 = r.get(2);
                let bundle_s: Option<String> = r.get(5);
                out.push(ActiveWorkerLeaseRow {
                    run_id: r.get(0),
                    worker_id: r.get(1),
                    lease_epoch: u64::try_from(epoch_i).unwrap_or(0),
                    leased_at_ms: r.get(3),
                    last_heartbeat_ms: r.get(4),
                    source_bundle_digest: match bundle_s {
                        Some(s) => Some(Digest::parse(s)?),
                        None => None,
                    },
                    base_sha: r.get(6),
                    work_spec_json: r.get(7),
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
}
