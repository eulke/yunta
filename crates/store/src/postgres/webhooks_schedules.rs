//! PostgreSQL persistence for idempotent cron schedules, overlap queues,
//! outbound webhook endpoints, and durable outbox delivery retries.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::postgres::server_state::append_public_event_in_pg_tx;
use crate::postgres::{get_client, pg_err, PostgresStore};
use crate::server_state::{
    advance_schedule_spec_last_fired, merge_schedule_spec_on_upsert, ClaimScheduleSlotResult,
    PersistedOutboxDelivery, PersistedPublicEventRow, PersistedWebhookRow, QueuedScheduleSlot,
};
use crate::traits::StoreError;

impl PostgresStore {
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

    /// Lists all persisted schedule rows `(name, project_id, spec_json)`.
    pub fn list_schedules_with_project(&self) -> Result<Vec<(String, String, String)>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT id, project_id, spec_json FROM schedules ORDER BY id ASC")
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            Ok(rows
                .into_iter()
                .map(|r| (r.get(0), r.get(1), r.get(2)))
                .collect())
        })
    }

    /// Lists all persisted schedule rows `(name, project_id, spec_json, generation)`.
    pub fn list_schedules_with_project_and_generation(
        &self,
    ) -> Result<Vec<(String, String, String, i64)>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT id, project_id, spec_json, generation FROM schedules ORDER BY id ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            Ok(rows
                .into_iter()
                .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
                .collect())
        })
    }

    /// Returns the stored owning `project_id` for schedule `name` without decoding `spec_json`,
    /// so unreadable rows never disappear from authorization checks.
    pub fn get_schedule_owner(&self, name: &str) -> Result<Option<String>, StoreError> {
        let pool = self.pool();
        let n = name.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT project_id FROM schedules WHERE id = $1")
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&n]).await.map_err(pg_err)?;
            Ok(row.map(|r| r.get(0)))
        })
    }

    /// Returns `(project_id, spec_json, generation)` for schedule `name`, if present.
    pub fn get_schedule_with_generation(
        &self,
        name: &str,
    ) -> Result<Option<(String, String, i64)>, StoreError> {
        let pool = self.pool();
        let n = name.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT project_id, spec_json, generation FROM schedules WHERE id = $1",
                )
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&n]).await.map_err(pg_err)?;
            Ok(row.map(|r| (r.get(0), r.get(1), r.get(2))))
        })
    }

    /// Upserts a schedule specification in `schedules`, advancing `generation` and purging
    /// deferred `schedule_queue` slots whenever ownership changes projects.
    pub fn upsert_schedule(
        &self,
        name: &str,
        project_id: &str,
        spec_json: &str,
    ) -> Result<(), StoreError> {
        self.upsert_schedule_scoped(name, project_id, None, spec_json)
            .map(|_| ())
    }

    /// Atomically upserts schedule `name`, refusing with `Ok(None)` if an existing row is owned
    /// by a project other than `allowed_project` (when `allowed_project` is `Some`). Inside the
    /// same transaction, preserves the highest `last_fired_ms` on same-project edits, and advances
    /// `generation`, resets `last_fired_ms`, and deletes pending `schedule_queue` slots whenever
    /// ownership changes projects. Returns `Ok(Some(persisted_spec_json))` on success.
    pub fn upsert_schedule_scoped(
        &self,
        name: &str,
        project_id: &str,
        allowed_project: Option<&str>,
        spec_json: &str,
    ) -> Result<Option<String>, StoreError> {
        let pool = self.pool();
        let n = name.to_string();
        let p = project_id.to_string();
        let allowed = allowed_project.map(String::from);
        let s = spec_json.to_string();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            // Serialize concurrent creation, reassignment, deletion, and slot claims per schedule
            // name even when the row does not yet exist (`SELECT ... FOR UPDATE` cannot lock absent rows).
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('yunta_schedule'), hashtext($1))",
                &[&n],
            )
            .await
            .map_err(pg_err)?;
            let existing = tx
                .query_opt(
                    "SELECT project_id, spec_json, generation FROM schedules WHERE id = $1 FOR UPDATE",
                    &[&n],
                )
                .await
                .map_err(pg_err)?;
            let existing_info: Option<(String, String, i64)> =
                existing.map(|r| (r.get(0), r.get(1), r.get(2)));
            if let Some(ref req_proj) = allowed {
                if let Some((ref owner, _, _)) = existing_info {
                    if owner != req_proj {
                        return Ok(None);
                    }
                }
            }
            let (same_project, next_generation, existing_spec) = match existing_info {
                Some((ref owner, ref prev_spec, cur_gen)) if owner != &p => {
                    tx.execute("DELETE FROM schedule_queue WHERE schedule_name = $1", &[&n])
                        .await
                        .map_err(pg_err)?;
                    tx.execute(
                        "UPDATE schedule_firings SET status = 'failed'
                         WHERE schedule_name = $1 AND status = 'starting'",
                        &[&n],
                    )
                    .await
                    .map_err(pg_err)?;
                    (false, cur_gen.saturating_add(1), Some(prev_spec.as_str()))
                }
                Some((_, ref prev_spec, cur_gen)) => (true, cur_gen, Some(prev_spec.as_str())),
                None => (true, 1, None),
            };
            let merged_spec =
                merge_schedule_spec_on_upsert(existing_spec, same_project, &s, &p)?;
            let ok = tx
                .query_opt(
                    "INSERT INTO schedules (id, project_id, spec_json, generation)
                     VALUES ($1, $2, $3, $4::BIGINT)
                     ON CONFLICT (id) DO UPDATE SET
                       project_id = EXCLUDED.project_id,
                       spec_json = EXCLUDED.spec_json,
                       generation = EXCLUDED.generation
                     WHERE $5::TEXT IS NULL OR schedules.project_id = $5
                     RETURNING id",
                    &[&n, &p, &merged_spec, &next_generation, &allowed],
                )
                .await
                .map_err(pg_err)?
                .is_some();
            if ok {
                tx.commit().await.map_err(pg_err)?;
                Ok(Some(merged_spec))
            } else {
                Ok(None)
            }
        })
    }

    /// Removes a schedule and its queued overlap slots.
    pub fn remove_schedule(&self, name: &str) -> Result<bool, StoreError> {
        let pool = self.pool();
        let n = name.to_string();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('yunta_schedule'), hashtext($1))",
                &[&n],
            )
            .await
            .map_err(pg_err)?;
            tx.execute("DELETE FROM schedule_queue WHERE schedule_name = $1", &[&n])
                .await
                .map_err(pg_err)?;
            tx.execute(
                "UPDATE schedule_firings SET status = 'failed'
                 WHERE schedule_name = $1 AND status = 'starting'",
                &[&n],
            )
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

    /// Atomically removes schedule `name` only when owned by `allowed_project` (when `Some`).
    /// Returns `Ok(Ok(true))` on delete, `Ok(Ok(false))` if absent, or `Ok(Err(owner_project))` on conflict.
    pub fn remove_schedule_scoped(
        &self,
        name: &str,
        allowed_project: Option<&str>,
    ) -> Result<Result<bool, String>, StoreError> {
        let pool = self.pool();
        let n = name.to_string();
        let allowed = allowed_project.map(String::from);
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('yunta_schedule'), hashtext($1))",
                &[&n],
            )
            .await
            .map_err(pg_err)?;
            let existing_owner: Option<String> = tx
                .query_opt(
                    "SELECT project_id FROM schedules WHERE id = $1 FOR UPDATE",
                    &[&n],
                )
                .await
                .map_err(pg_err)?
                .map(|r| r.get(0));
            if let Some(ref req_proj) = allowed {
                if let Some(ref owner) = existing_owner {
                    if owner != req_proj {
                        return Ok(Err(owner.clone()));
                    }
                }
            }
            let changed = tx
                .execute(
                    "DELETE FROM schedules WHERE id = $1 AND ($2::TEXT IS NULL OR project_id = $2)",
                    &[&n, &allowed],
                )
                .await
                .map_err(pg_err)?;
            if changed > 0 || (allowed.is_none() && existing_owner.is_none()) {
                tx.execute("DELETE FROM schedule_queue WHERE schedule_name = $1", &[&n])
                    .await
                    .map_err(pg_err)?;
                tx.execute(
                    "UPDATE schedule_firings SET status = 'failed'
                     WHERE schedule_name = $1 AND status = 'starting'",
                    &[&n],
                )
                .await
                .map_err(pg_err)?;
            }
            tx.commit().await.map_err(pg_err)?;
            Ok(Ok(changed > 0))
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

    /// Atomically locks the schedule row (`FOR UPDATE`), verifies ownership against
    /// `allowed_project` (when `Some`) and generation against `expected_generation` (when `Some`),
    /// claims `(schedule_name, fire_at_ms)`, and updates `last_fired_ms` inside the same
    /// PostgreSQL transaction so concurrent edits, deletions, or ownership changes never cross.
    pub fn claim_schedule_slot_scoped(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        allowed_project: Option<&str>,
        expected_generation: Option<i64>,
    ) -> Result<ClaimScheduleSlotResult, StoreError> {
        let pool = self.pool();
        let n = schedule_name.to_string();
        let allowed = allowed_project.map(String::from);
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('yunta_schedule'), hashtext($1))",
                &[&n],
            )
            .await
            .map_err(pg_err)?;
            let row = tx
                .query_opt(
                    "SELECT project_id, spec_json, generation FROM schedules WHERE id = $1 FOR UPDATE",
                    &[&n],
                )
                .await
                .map_err(pg_err)?;
            let Some(r) = row else {
                return Ok(ClaimScheduleSlotResult::NotFound);
            };
            let project_id: String = r.get(0);
            let spec_json: String = r.get(1);
            let generation: i64 = r.get(2);
            if let Some(ref req_proj) = allowed {
                if &project_id != req_proj {
                    return Ok(ClaimScheduleSlotResult::ForbiddenOwner(project_id));
                }
            }
            if let Some(exp_gen) = expected_generation {
                if generation != exp_gen {
                    return Ok(ClaimScheduleSlotResult::StaleGeneration);
                }
            }
            let Some(updated_spec_json) =
                advance_schedule_spec_last_fired(&spec_json, &project_id, fire_at_ms)?
            else {
                return Ok(ClaimScheduleSlotResult::ForbiddenOwner(project_id));
            };
            let inserted = tx
                .execute(
                    "INSERT INTO schedule_firings (schedule_name, fire_at_ms, status)
                     VALUES ($1, $2::BIGINT, 'claimed')
                     ON CONFLICT (schedule_name, fire_at_ms) DO NOTHING",
                    &[&n, &fire_at_ms],
                )
                .await
                .map_err(pg_err)?;
            if inserted == 0 {
                return Ok(ClaimScheduleSlotResult::AlreadyClaimed);
            }
            tx.execute(
                "UPDATE schedules SET spec_json = $2 WHERE id = $1 AND project_id = $3 AND generation = $4::BIGINT",
                &[&n, &updated_spec_json, &project_id, &generation],
            )
            .await
            .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
            Ok(ClaimScheduleSlotResult::Claimed {
                project_id,
                spec_json: updated_spec_json,
                generation,
            })
        })
    }

    async fn has_overlapping_schedule_run_pg(
        tx: &deadpool_postgres::Transaction<'_>,
        project_id: &str,
        workflow: &str,
        exclude_slot: Option<(&str, i64)>,
    ) -> Result<bool, StoreError> {
        if workflow.is_empty() {
            return Ok(false);
        }
        // Evaluate both live runs and active recoverable `starting` reservations in a single
        // SQL statement so PostgreSQL `READ COMMITTED` uses one consistent MVCC snapshot.
        let rows = tx
            .query(
                "SELECT 1::INT AS is_live, ''::TEXT AS schedule_name, 0::BIGINT AS fire_at_ms, ''::TEXT AS spec_json
                 FROM runs r
                 LEFT JOIN run_starters rs ON rs.run_id = r.run_id
                 WHERE r.workflow = $1
                   AND r.status NOT IN ('finished', 'closed')
                   AND COALESCE(NULLIF(NULLIF(rs.project_id, ''), '01J00000000000000000000000'), 'default') = $2
                 UNION ALL
                 SELECT 0::INT AS is_live, sf.schedule_name, sf.fire_at_ms, s.spec_json
                 FROM schedule_firings sf
                 JOIN schedule_queue sq
                   ON sq.schedule_name = sf.schedule_name
                  AND sq.fire_at_ms = sf.fire_at_ms
                  AND sq.project_id = $2
                 JOIN schedules s
                   ON s.id = sf.schedule_name
                  AND s.project_id = sq.project_id
                  AND s.generation = sq.schedule_generation
                 WHERE sf.status = 'starting'",
                &[&workflow, &project_id],
            )
            .await
            .map_err(pg_err)?;
        for row in rows {
            let is_live: i32 = row.get(0);
            if is_live != 0 {
                return Ok(true);
            }
            let s_name: String = row.get(1);
            let s_fire: i64 = row.get(2);
            let s_spec: String = row.get(3);
            if let Some((ex_name, ex_fire)) = exclude_slot {
                if s_name == ex_name && s_fire == ex_fire {
                    continue;
                }
            }
            let (other_wf, _) = crate::server_state::extract_schedule_workflow_and_overlap(&s_spec);
            if other_wf == workflow {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Atomically verifies schedule ownership/generation, evaluates overlap admission against
    /// live runs and in-flight starting firings, advances `last_fired_ms`, and either skips,
    /// enqueues, or reserves a crash-recoverable immediate firing inside one serialized PG tx.
    #[allow(clippy::too_many_arguments)]
    pub fn admit_schedule_slot_fenced(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        queued_at_ms: i64,
        allowed_project: Option<&str>,
        expected_generation: Option<i64>,
        candidate_run_id: &str,
    ) -> Result<crate::server_state::AdmitScheduleSlotResult, StoreError> {
        let pool = self.pool();
        let n = schedule_name.to_string();
        let allowed = allowed_project.map(ToString::to_string);
        let cand = candidate_run_id.to_string();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('yunta_schedule_admit'), 0)",
                &[],
            )
            .await
            .map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('yunta_schedule'), hashtext($1))",
                &[&n],
            )
            .await
            .map_err(pg_err)?;
            let row = tx
                .query_opt(
                    "SELECT project_id, spec_json, generation FROM schedules WHERE id = $1 FOR UPDATE",
                    &[&n],
                )
                .await
                .map_err(pg_err)?;
            let Some(row) = row else {
                return Ok(crate::server_state::AdmitScheduleSlotResult::NotFound);
            };
            let project_id: String = row.get(0);
            let spec_json: String = row.get(1);
            let generation: i64 = row.get(2);
            if let Some(ref allowed_proj) = allowed {
                if &project_id != allowed_proj {
                    return Ok(crate::server_state::AdmitScheduleSlotResult::ForbiddenOwner(
                        project_id,
                    ));
                }
            }
            if let Some(exp_gen) = expected_generation {
                if generation != exp_gen {
                    return Ok(crate::server_state::AdmitScheduleSlotResult::StaleGeneration);
                }
            }
            let Some(updated_spec_json) =
                advance_schedule_spec_last_fired(&spec_json, &project_id, fire_at_ms)?
            else {
                return Ok(crate::server_state::AdmitScheduleSlotResult::ForbiddenOwner(
                    project_id,
                ));
            };
            let existing = tx
                .query_opt(
                    "SELECT 1 FROM schedule_firings WHERE schedule_name = $1 AND fire_at_ms = $2::BIGINT",
                    &[&n, &fire_at_ms],
                )
                .await
                .map_err(pg_err)?;
            if existing.is_some() {
                return Ok(crate::server_state::AdmitScheduleSlotResult::AlreadyClaimed);
            }
            let (workflow, overlap) =
                crate::server_state::extract_schedule_workflow_and_overlap(&updated_spec_json);
            let has_overlap = if overlap == "allow" {
                false
            } else {
                Self::has_overlapping_schedule_run_pg(&tx, &project_id, &workflow, None).await?
            };
            tx.execute(
                "UPDATE schedules SET spec_json = $2 WHERE id = $1 AND project_id = $3 AND generation = $4::BIGINT",
                &[&n, &updated_spec_json, &project_id, &generation],
            )
            .await
            .map_err(pg_err)?;

            if has_overlap && overlap == "skip" {
                tx.execute(
                    "INSERT INTO schedule_firings (schedule_name, fire_at_ms, run_id, status)
                     VALUES ($1, $2::BIGINT, NULL, 'skipped')",
                    &[&n, &fire_at_ms],
                )
                .await
                .map_err(pg_err)?;
                tx.commit().await.map_err(pg_err)?;
                return Ok(crate::server_state::AdmitScheduleSlotResult::Skipped {
                    project_id,
                    spec_json: updated_spec_json,
                    generation,
                });
            }
            if has_overlap && overlap == "queue" {
                tx.execute(
                    "INSERT INTO schedule_firings (schedule_name, fire_at_ms, run_id, status)
                     VALUES ($1, $2::BIGINT, NULL, 'queued')",
                    &[&n, &fire_at_ms],
                )
                .await
                .map_err(pg_err)?;
                tx.execute(
                    "INSERT INTO schedule_queue
                     (schedule_name, project_id, schedule_generation, fire_at_ms, queued_at_ms)
                     VALUES ($1, $2, $3::BIGINT, $4::BIGINT, $5::BIGINT)
                     ON CONFLICT (schedule_name, fire_at_ms) DO NOTHING",
                    &[&n, &project_id, &generation, &fire_at_ms, &queued_at_ms],
                )
                .await
                .map_err(pg_err)?;
                tx.commit().await.map_err(pg_err)?;
                return Ok(crate::server_state::AdmitScheduleSlotResult::Queued {
                    project_id,
                    spec_json: updated_spec_json,
                    generation,
                });
            }
            tx.execute(
                "INSERT INTO schedule_firings (schedule_name, fire_at_ms, run_id, status)
                 VALUES ($1, $2::BIGINT, $3, 'starting')",
                &[&n, &fire_at_ms, &cand],
            )
            .await
            .map_err(pg_err)?;
            tx.execute(
                "INSERT INTO schedule_queue
                 (schedule_name, project_id, schedule_generation, fire_at_ms, queued_at_ms)
                 VALUES ($1, $2, $3::BIGINT, $4::BIGINT, $5::BIGINT)
                 ON CONFLICT (schedule_name, fire_at_ms) DO NOTHING",
                &[&n, &project_id, &generation, &fire_at_ms, &queued_at_ms],
            )
            .await
            .map_err(pg_err)?;
            let qrow = tx
                .query_one(
                    "SELECT id FROM schedule_queue WHERE schedule_name = $1 AND fire_at_ms = $2::BIGINT",
                    &[&n, &fire_at_ms],
                )
                .await
                .map_err(pg_err)?;
            let queue_slot_id: i64 = qrow.get(0);
            tx.commit().await.map_err(pg_err)?;
            Ok(crate::server_state::AdmitScheduleSlotResult::Reserved {
                project_id,
                spec_json: updated_spec_json,
                generation,
                run_id: cand,
                queue_slot_id,
            })
        })
    }

    /// Records the created `run_id` and status for a claimed firing slot, preserving any
    /// previously reserved `run_id` when `run_id` is `None`.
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
                    "UPDATE schedule_firings
                     SET run_id = COALESCE($1, run_id),
                         status = CASE WHEN status = 'started' THEN 'started' ELSE $2 END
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

    /// Atomically updates `schedule_firings` (never regressing terminal `'started'`) and
    /// optionally removes the matching `schedule_queue` slot inside one serialized transaction.
    pub fn complete_schedule_firing_atomic(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        run_id: Option<&str>,
        status: &str,
        delete_queue_slot_id: Option<i64>,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let n = schedule_name.to_string();
        let rid = run_id.map(ToString::to_string);
        let st = status.to_string();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('yunta_schedule'), hashtext($1))",
                &[&n],
            )
            .await
            .map_err(pg_err)?;
            tx.execute(
                "UPDATE schedule_firings
                 SET run_id = COALESCE($1, run_id),
                     status = CASE WHEN status = 'started' THEN 'started' ELSE $2 END
                 WHERE schedule_name = $3 AND fire_at_ms = $4::BIGINT",
                &[&rid, &st, &n, &fire_at_ms],
            )
            .await
            .map_err(pg_err)?;
            if let Some(slot_id) = delete_queue_slot_id {
                tx.execute(
                    "DELETE FROM schedule_queue WHERE id = $1::BIGINT",
                    &[&slot_id],
                )
                .await
                .map_err(pg_err)?;
            }
            tx.commit().await.map_err(pg_err)?;
            Ok(())
        })
    }

    /// Durably binds a deterministic `run_id` to a claimed `(schedule_name, fire_at_ms)` firing
    /// before starting the run, returning any previously bound `run_id` for idempotent recovery.
    pub fn reserve_schedule_firing_run(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        candidate_run_id: &str,
    ) -> Result<String, StoreError> {
        let pool = self.pool();
        let n = schedule_name.to_string();
        let cand = candidate_run_id.to_string();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('yunta_schedule'), hashtext($1))",
                &[&n],
            )
            .await
            .map_err(pg_err)?;
            let existing = tx
                .query_opt(
                    "SELECT run_id FROM schedule_firings WHERE schedule_name = $1 AND fire_at_ms = $2::BIGINT FOR UPDATE",
                    &[&n, &fire_at_ms],
                )
                .await
                .map_err(pg_err)?;
            if let Some(row) = existing {
                let rid: Option<String> = row.get(0);
                if let Some(rid) = rid.filter(|s| !s.trim().is_empty()) {
                    tx.commit().await.map_err(pg_err)?;
                    return Ok(rid);
                }
            }
            let row = tx
                .query_one(
                    "INSERT INTO schedule_firings (schedule_name, fire_at_ms, run_id, status)
                     VALUES ($1, $2::BIGINT, $3, 'starting')
                     ON CONFLICT (schedule_name, fire_at_ms) DO UPDATE SET
                       run_id = COALESCE(schedule_firings.run_id, EXCLUDED.run_id),
                       status = CASE WHEN schedule_firings.status = 'started' THEN 'started' ELSE 'starting' END
                     RETURNING run_id",
                    &[&n, &fire_at_ms, &cand],
                )
                .await
                .map_err(pg_err)?;
            let final_rid: String = row.get(0);
            tx.commit().await.map_err(pg_err)?;
            Ok(final_rid)
        })
    }

    /// Atomically verifies `schedule_queue` slot ownership and generation, checks whether a
    /// previously reserved run already exists in `runs`, and either prunes the completed slot
    /// (`AlreadyStarted`) or reserves one durable `run_id` (`Reserved`) for exactly-once start.
    pub fn reserve_deferred_schedule_firing(
        &self,
        slot_id: i64,
        schedule_name: &str,
        expected_project: &str,
        expected_generation: i64,
        fire_at_ms: i64,
        candidate_run_id: &str,
    ) -> Result<crate::server_state::DeferredScheduleReservation, StoreError> {
        let pool = self.pool();
        let n = schedule_name.to_string();
        let proj = expected_project.to_string();
        let cand = candidate_run_id.to_string();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('yunta_schedule_admit'), 0)",
                &[],
            )
            .await
            .map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('yunta_schedule'), hashtext($1))",
                &[&n],
            )
            .await
            .map_err(pg_err)?;
            let slot_row = tx
                .query_opt(
                    "SELECT schedule_name, project_id, schedule_generation, fire_at_ms
                     FROM schedule_queue WHERE id = $1::BIGINT FOR UPDATE",
                    &[&slot_id],
                )
                .await
                .map_err(pg_err)?;
            let Some(sr) = slot_row else {
                return Ok(crate::server_state::DeferredScheduleReservation::Stale);
            };
            let s_name: String = sr.get(0);
            let s_proj: String = sr.get(1);
            let s_gen: i64 = sr.get(2);
            let s_fire: i64 = sr.get(3);
            if s_name != n || s_proj != proj || s_gen != expected_generation || s_fire != fire_at_ms
            {
                return Ok(crate::server_state::DeferredScheduleReservation::Stale);
            }
            let sched_row = tx
                .query_opt(
                    "SELECT spec_json FROM schedules WHERE id = $1 AND project_id = $2 AND generation = $3::BIGINT FOR SHARE",
                    &[&n, &proj, &expected_generation],
                )
                .await
                .map_err(pg_err)?;
            let Some(sched_r) = sched_row else {
                tx.execute("DELETE FROM schedule_queue WHERE id = $1::BIGINT", &[&slot_id])
                    .await
                    .map_err(pg_err)?;
                tx.execute(
                    "UPDATE schedule_firings SET status = 'failed'
                     WHERE schedule_name = $1 AND fire_at_ms = $2::BIGINT AND status = 'starting'",
                    &[&n, &fire_at_ms],
                )
                .await
                .map_err(pg_err)?;
                tx.commit().await.map_err(pg_err)?;
                return Ok(crate::server_state::DeferredScheduleReservation::Stale);
            };
            let spec_json: String = sched_r.get(0);
            let firing = tx
                .query_opt(
                    "SELECT run_id, status FROM schedule_firings
                     WHERE schedule_name = $1 AND fire_at_ms = $2::BIGINT FOR UPDATE",
                    &[&n, &fire_at_ms],
                )
                .await
                .map_err(pg_err)?;
            let mut existing_reserved_rid: Option<String> = None;
            if let Some(ref fr) = firing {
                let existing_rid: Option<String> = fr.get(0);
                let status: String = fr.get(1);
                if let Some(existing_rid) = existing_rid.filter(|s| !s.trim().is_empty()) {
                    let run_exists = tx
                        .query_opt("SELECT 1 FROM runs WHERE run_id = $1", &[&existing_rid])
                        .await
                        .map_err(pg_err)?;
                    if status == "started" || run_exists.is_some() {
                        tx.execute(
                            "UPDATE schedule_firings SET status = 'started'
                             WHERE schedule_name = $1 AND fire_at_ms = $2::BIGINT",
                            &[&n, &fire_at_ms],
                        )
                        .await
                        .map_err(pg_err)?;
                        tx.execute("DELETE FROM schedule_queue WHERE id = $1::BIGINT", &[&slot_id])
                            .await
                            .map_err(pg_err)?;
                        tx.commit().await.map_err(pg_err)?;
                        return Ok(
                            crate::server_state::DeferredScheduleReservation::AlreadyStarted(
                                existing_rid,
                            ),
                        );
                    }
                    existing_reserved_rid = Some(existing_rid);
                }
            }
            let (workflow, overlap) =
                crate::server_state::extract_schedule_workflow_and_overlap(&spec_json);
            if overlap != "allow"
                && Self::has_overlapping_schedule_run_pg(
                    &tx,
                    &proj,
                    &workflow,
                    Some((&n, fire_at_ms)),
                )
                .await?
            {
                return Ok(crate::server_state::DeferredScheduleReservation::Busy);
            }
            if let Some(existing_rid) = existing_reserved_rid {
                tx.execute(
                    "UPDATE schedule_firings SET status = 'starting'
                     WHERE schedule_name = $1 AND fire_at_ms = $2::BIGINT",
                    &[&n, &fire_at_ms],
                )
                .await
                .map_err(pg_err)?;
                tx.commit().await.map_err(pg_err)?;
                return Ok(crate::server_state::DeferredScheduleReservation::Reserved(
                    existing_rid,
                ));
            }
            let row = tx
                .query_one(
                    "INSERT INTO schedule_firings (schedule_name, fire_at_ms, run_id, status)
                     VALUES ($1, $2::BIGINT, $3, 'starting')
                     ON CONFLICT (schedule_name, fire_at_ms) DO UPDATE SET
                       run_id = COALESCE(schedule_firings.run_id, EXCLUDED.run_id),
                       status = 'starting'
                     RETURNING run_id",
                    &[&n, &fire_at_ms, &cand],
                )
                .await
                .map_err(pg_err)?;
            let reserved_rid: String = row.get(0);
            tx.commit().await.map_err(pg_err)?;
            Ok(crate::server_state::DeferredScheduleReservation::Reserved(
                reserved_rid,
            ))
        })
    }

    /// Enqueues an overlapped schedule firing in `schedule_queue`, verifying inside the
    /// transaction that the schedule still belongs to `(project_id, schedule_generation)`.
    pub fn enqueue_schedule_slot(
        &self,
        schedule_name: &str,
        project_id: &str,
        schedule_generation: i64,
        fire_at_ms: i64,
        queued_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let n = schedule_name.to_string();
        let p = project_id.to_string();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('yunta_schedule'), hashtext($1))",
                &[&n],
            )
            .await
            .map_err(pg_err)?;
            let matches = tx
                .query_opt(
                    "SELECT 1 FROM schedules WHERE id = $1 AND project_id = $2 AND generation = $3::BIGINT FOR SHARE",
                    &[&n, &p, &schedule_generation],
                )
                .await
                .map_err(pg_err)?;
            if matches.is_none() {
                return Ok(false);
            }
            let inserted = tx
                .execute(
                    "INSERT INTO schedule_queue
                     (schedule_name, project_id, schedule_generation, fire_at_ms, queued_at_ms)
                     VALUES ($1, $2, $3::BIGINT, $4::BIGINT, $5::BIGINT)
                     ON CONFLICT (schedule_name, fire_at_ms) DO NOTHING",
                    &[&n, &p, &schedule_generation, &fire_at_ms, &queued_at_ms],
                )
                .await
                .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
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
                    "SELECT id, schedule_name, project_id, schedule_generation, fire_at_ms, queued_at_ms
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
                    project_id: r.get(2),
                    schedule_generation: r.get(3),
                    fire_at_ms: r.get(4),
                    queued_at_ms: r.get(5),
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
}
