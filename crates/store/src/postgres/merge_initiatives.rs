//! PostgreSQL persistence for the PR-only merge queue, tracked pull requests,
//! multi-repository initiatives, and benchmark seeding.

use yunta_domain::event::PublicEvent;
use yunta_domain::id::Digest;
use yunta_domain::initiative::{InitiativeSpec, InitiativeView};
use yunta_domain::merge_queue::{
    MergeQueueEventKind, MergeQueueEventRecord, MergeQueueItem, TrackedPrRecord,
};

use crate::postgres::{get_client, insert_public_event_in_tx, pg_err, PostgresStore};
use crate::traits::StoreError;

impl PostgresStore {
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

    /// Inserts a new [`MergeQueueItem`] row only if `item.item_id` does not already exist.
    /// Returns `true` when inserted or `false` when another row already owns `item_id`.
    pub fn insert_merge_queue_item_if_absent(
        &self,
        item: &MergeQueueItem,
    ) -> Result<bool, StoreError> {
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
                     ON CONFLICT (item_id) DO NOTHING",
                )
                .await
                .map_err(pg_err)?;
            let affected = client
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
            Ok(affected > 0)
        })
    }

    /// Conditionally updates an existing `merge_queue_items` row only when its persisted
    /// `updated_at_ms` equals `expected_updated_at_ms` (and optional `expected_state` matches).
    pub fn cas_upsert_merge_queue_item(
        &self,
        item: &MergeQueueItem,
        expected_updated_at_ms: i64,
        expected_state: Option<yunta_domain::merge_queue::MergeQueueItemState>,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let it = item.clone();
        let state = it.state.as_str().to_string();
        let body = serde_json::to_string(&it)?;
        let pr_i = i64::try_from(it.pr_number).unwrap_or(0);
        let expected_state_str = expected_state.map(|s| s.as_str().to_string());
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "UPDATE merge_queue_items
                     SET project_id = $2, pr_number = $3, state = $4, updated_at_ms = $5, body_json = $6
                     WHERE item_id = $1 AND updated_at_ms = $7 AND ($8::TEXT IS NULL OR state = $8)",
                )
                .await
                .map_err(pg_err)?;
            let affected = client
                .execute(
                    &stmt,
                    &[
                        &it.item_id,
                        &it.project_id,
                        &pr_i,
                        &state,
                        &it.updated_at_ms,
                        &body,
                        &expected_updated_at_ms,
                        &expected_state_str,
                    ],
                )
                .await
                .map_err(pg_err)?;
            Ok(affected > 0)
        })
    }

    /// Atomically verifies exclusive `(project_id, run_id) -> pr_number` parent binding across
    /// `tracked_prs` and `merge_queue_items`, inserts or CAS-updates `merge_queue_items`, and
    /// persists the `tracked_prs` binding inside one serialized PostgreSQL transaction.
    pub fn enqueue_merge_queue_item_with_parent_binding_atomic(
        &self,
        item: &MergeQueueItem,
        expected_existing: Option<(i64, yunta_domain::merge_queue::MergeQueueItemState)>,
    ) -> Result<crate::traits::EnqueueMergeQueueOutcome, StoreError> {
        let pool = self.pool();
        let it = item.clone();
        let state = it.state.as_str().to_string();
        let body = serde_json::to_string(&it)?;
        let pr_i = i64::try_from(it.pr_number).unwrap_or(0);
        let lock_key = format!("{}:{}", it.project_id, it.run_id);
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('yunta_mq_parent'), hashtext($1))",
                &[&lock_key],
            )
            .await
            .map_err(pg_err)?;
            let tracked_conflict = tx
                .query_opt(
                    "SELECT pr_number FROM tracked_prs
                     WHERE project_id = $1 AND run_id = $2 AND pr_number != $3::BIGINT
                     LIMIT 1",
                    &[&it.project_id, &it.run_id, &pr_i],
                )
                .await
                .map_err(pg_err)?;
            if let Some(row) = tracked_conflict {
                let bound_pr: i64 = row.get(0);
                return Ok(crate::traits::EnqueueMergeQueueOutcome::ParentPrMismatch(
                    u64::try_from(bound_pr).unwrap_or(0),
                ));
            }
            let existing_rows = tx
                .query(
                    "SELECT pr_number, body_json FROM merge_queue_items
                     WHERE project_id = $1 AND pr_number != $2::BIGINT",
                    &[&it.project_id, &pr_i],
                )
                .await
                .map_err(pg_err)?;
            for row in existing_rows {
                let other_pr: i64 = row.get(0);
                let raw: String = row.get(1);
                if let Ok(other) = serde_json::from_str::<MergeQueueItem>(&raw) {
                    if other.run_id == it.run_id {
                        return Ok(crate::traits::EnqueueMergeQueueOutcome::ParentPrMismatch(
                            u64::try_from(other_pr).unwrap_or(0),
                        ));
                    }
                }
            }
            let affected = if let Some((exp_rev, exp_state)) = expected_existing {
                let exp_state_s = exp_state.as_str().to_string();
                tx.execute(
                    "UPDATE merge_queue_items
                     SET project_id = $2, pr_number = $3::BIGINT, state = $4, updated_at_ms = $5::BIGINT, body_json = $6
                     WHERE item_id = $1 AND updated_at_ms = $7::BIGINT AND state = $8",
                    &[
                        &it.item_id,
                        &it.project_id,
                        &pr_i,
                        &state,
                        &it.updated_at_ms,
                        &body,
                        &exp_rev,
                        &exp_state_s,
                    ],
                )
                .await
                .map_err(pg_err)?
            } else {
                tx.execute(
                    "INSERT INTO merge_queue_items
                     (item_id, project_id, pr_number, state, updated_at_ms, body_json)
                     VALUES ($1, $2, $3::BIGINT, $4, $5::BIGINT, $6)
                     ON CONFLICT (item_id) DO NOTHING",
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
                .map_err(pg_err)?
            };
            if affected == 0 {
                return Ok(crate::traits::EnqueueMergeQueueOutcome::CasConflict);
            }
            tx.execute(
                "INSERT INTO tracked_prs
                 (project_id, pr_number, run_id, merged_at_ms, branch_name, head_sha, merge_sha)
                 VALUES ($1, $2::BIGINT, $3, NULL, $4, $5, NULL)
                 ON CONFLICT (project_id, pr_number) DO UPDATE SET
                   run_id = EXCLUDED.run_id,
                   branch_name = EXCLUDED.branch_name,
                   head_sha = EXCLUDED.head_sha",
                &[
                    &it.project_id,
                    &pr_i,
                    &it.run_id,
                    &it.branch_name,
                    &it.pr_head_sha,
                ],
            )
            .await
            .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
            Ok(crate::traits::EnqueueMergeQueueOutcome::Committed)
        })
    }

    /// Atomically transitions a `Rejudging` queue item to `Merged`, upserts `tracked_prs`,
    /// appends the `Merged` audit event, and publishes `PublicEvent::MergeQueueMerged` into
    /// `public_events` + webhook `outbox` inside one PostgreSQL transaction.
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
        let pool = self.pool();
        let it = item.clone();
        let pr_i = i64::try_from(it.pr_number).unwrap_or(0);
        let body = serde_json::to_string(&it)?;
        let synced_s = synced_sha.to_string();
        let merge_s = merge_sha.to_string();
        let merged_state = yunta_domain::merge_queue::MergeQueueItemState::Merged
            .as_str()
            .to_string();
        let rejudging_state = yunta_domain::merge_queue::MergeQueueItemState::Rejudging
            .as_str()
            .to_string();
        let audit_kind = MergeQueueEventKind::Merged.as_str().to_string();
        let audit_body = serde_json::to_string(&serde_json::json!({
            "detail": audit_detail,
            "sha": merge_sha,
            "receipt_digest": receipt_digest.map(Digest::as_str),
        }))?;
        let pub_ev = PublicEvent::MergeQueueMerged {
            item_id: it.item_id.clone(),
            pr_number: it.pr_number,
            merge_sha: merge_s.clone(),
        };
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            let affected = tx
                .execute(
                    "UPDATE merge_queue_items
                     SET project_id = $2, pr_number = $3::BIGINT, state = $4, updated_at_ms = $5::BIGINT, body_json = $6
                     WHERE item_id = $1 AND updated_at_ms = $7::BIGINT AND state = $8",
                    &[
                        &it.item_id,
                        &it.project_id,
                        &pr_i,
                        &merged_state,
                        &it.updated_at_ms,
                        &body,
                        &expected_rejudging_rev,
                        &rejudging_state,
                    ],
                )
                .await
                .map_err(pg_err)?;
            if affected == 0 {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO tracked_prs
                 (project_id, pr_number, run_id, merged_at_ms, branch_name, head_sha, merge_sha)
                 VALUES ($1, $2::BIGINT, $3, $4::BIGINT, $5, $6, $7)
                 ON CONFLICT (project_id, pr_number) DO UPDATE SET
                   run_id = EXCLUDED.run_id,
                   merged_at_ms = EXCLUDED.merged_at_ms,
                   branch_name = EXCLUDED.branch_name,
                   head_sha = EXCLUDED.head_sha,
                   merge_sha = EXCLUDED.merge_sha",
                &[
                    &it.project_id,
                    &pr_i,
                    &it.run_id,
                    &at_ms,
                    &it.branch_name,
                    &synced_s,
                    &merge_s,
                ],
            )
            .await
            .map_err(pg_err)?;
            tx.execute(
                "INSERT INTO merge_queue_events (item_id, at_ms, kind, body_json)
                 VALUES ($1, $2::BIGINT, $3, $4)",
                &[&it.item_id, &at_ms, &audit_kind, &audit_body],
            )
            .await
            .map_err(pg_err)?;
            insert_public_event_in_tx(&tx, at_ms, &it.run_id, &pub_ev).await?;
            tx.commit().await.map_err(pg_err)?;
            Ok(true)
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
                match serde_json::from_str::<MergeQueueItem>(&raw) {
                    Ok(item) => out.push(item),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "skipping unreadable postgres merge_queue_items row"
                        );
                    }
                }
            }
            Ok(out)
        })
    }

    /// Looks up the latest merge queue item for `(project_id, run_id)` (optionally filtered by
    /// `pr_number`), propagating deserialization errors instead of silently omitting malformed rows.
    pub fn find_merge_queue_item_for_run_strict(
        &self,
        project_id: &str,
        run_id: &str,
        pr_number: Option<u64>,
    ) -> Result<Option<MergeQueueItem>, StoreError> {
        let pool = self.pool();
        let pid = project_id.to_string();
        let rid = run_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let rows = if let Some(pr_num) = pr_number {
                let pr_i = i64::try_from(pr_num).unwrap_or(i64::MAX);
                let stmt = client
                    .prepare_cached(
                        "SELECT body_json FROM merge_queue_items
                         WHERE project_id = $1 AND pr_number = $2
                         ORDER BY updated_at_ms DESC, item_id DESC",
                    )
                    .await
                    .map_err(pg_err)?;
                client.query(&stmt, &[&pid, &pr_i]).await.map_err(pg_err)?
            } else {
                let stmt = client
                    .prepare_cached(
                        "SELECT body_json FROM merge_queue_items
                         WHERE project_id = $1
                         ORDER BY updated_at_ms DESC, item_id DESC",
                    )
                    .await
                    .map_err(pg_err)?;
                client.query(&stmt, &[&pid]).await.map_err(pg_err)?
            };
            for r in rows {
                let raw: String = r.get(0);
                let item: MergeQueueItem = serde_json::from_str(&raw)?;
                if item.run_id == rid && pr_number.is_none_or(|num| item.pr_number == num) {
                    return Ok(Some(item));
                }
            }
            Ok(None)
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
                    match serde_json::from_value(serde_json::Value::String(kind_s)) {
                        Ok(k) => k,
                        Err(err) => {
                            tracing::warn!(
                                id = rec_id,
                                error = %err,
                                "skipping unreadable postgres merge_queue_events kind"
                            );
                            continue;
                        }
                    };
                let val: serde_json::Value = match serde_json::from_str(&body_s) {
                    Ok(v) => v,
                    Err(err) => {
                        tracing::warn!(
                            id = rec_id,
                            error = %err,
                            "skipping unreadable postgres merge_queue_events body"
                        );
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
                let val: serde_json::Value = match serde_json::from_str(&raw) {
                    Ok(v) => v,
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "skipping unreadable postgres initiatives row"
                        );
                        continue;
                    }
                };
                match serde_json::from_value(
                    val.get("view").cloned().unwrap_or(serde_json::Value::Null),
                ) {
                    Ok(view) => out.push(view),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "skipping unreadable postgres initiative view"
                        );
                    }
                }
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
}
