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
        let pool = self.pool();
        let rid = run_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT worker_id, lease_epoch, leased_at_ms, last_heartbeat_ms,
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

    /// Atomically force-releases an active worker lease only if its latest heartbeat/lease time
    /// is still at or before `stale_cutoff_ms`, preventing a race with a concurrent heartbeat.
    pub fn force_release_stale_worker_lease(
        &self,
        run_id: &str,
        expected_epoch: u64,
        stale_cutoff_ms: i64,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        let exp_i = i64::try_from(expected_epoch).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "UPDATE worker_leases SET active = FALSE
                     WHERE run_id = $1 AND lease_epoch = $2 AND active = TRUE
                       AND GREATEST(last_heartbeat_ms, leased_at_ms) <= $3",
                )
                .await
                .map_err(pg_err)?;
            let affected = client
                .execute(&stmt, &[&rid, &exp_i, &stale_cutoff_ms])
                .await
                .map_err(pg_err)?;
            Ok(affected > 0)
        })
    }
}
