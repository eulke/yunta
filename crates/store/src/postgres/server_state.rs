//! Core PostgreSQL Control Plane persistence for run snapshots, worktree/branch
//! tracking, knowledge indexing, linked accounts, adoption state, projects,
//! run starters, signed policy bundles, spend totals, and transactional public events.

use yunta_domain::bridges::AccountLink;
use yunta_domain::cluster::{DeploymentOutcome, DeploymentStatusRecord};
use yunta_domain::event::{Event, EventBody};
use yunta_domain::fold::RunState;
use yunta_domain::id::{BridgeName, RunId, Seq, Timestamp};
use yunta_domain::project_limit::LimitPeriod;
use yunta_domain::spend::Used;

use crate::postgres::{get_client, pg_err, PostgresStore, DEFAULT_LEADER_ADVISORY_LOCK_KEY};
use crate::server_state::{account_link, APPEND_WORKSPACE_EVENT, WORKSPACE_HEAD, WORKSPACE_ITEMS};
use crate::spend::{used_in_pg_row, used_to_columns};
use crate::sqlite::deserialize_event_body;
use crate::traits::StoreError;

impl PostgresStore {
    pub fn workspace_head(&self, stream: &str) -> Result<Option<(i64, String)>, StoreError> {
        let pool = self.pool();
        let stream = stream.to_owned();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let row = client
                .query_opt(WORKSPACE_HEAD, &[&stream])
                .await
                .map_err(pg_err)?;
            Ok(row.map(|r| (r.get(0), r.get(1))))
        })
    }

    pub fn workspace_items(&self) -> Result<Vec<String>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let rows = client.query(WORKSPACE_ITEMS, &[]).await.map_err(pg_err)?;
            Ok(rows.into_iter().map(|r| r.get(0)).collect())
        })
    }

    pub fn append_workspace_event(
        &self,
        stream: &str,
        revision: i64,
        body: &str,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let stream = stream.to_owned();
        let body = body.to_owned();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let inserted = client
                .execute(APPEND_WORKSPACE_EVENT, &[&stream, &revision, &body])
                .await
                .map_err(pg_err)?;
            Ok(inserted == 1)
        })
    }

    pub(crate) fn append_leader_workspace_event(
        &self,
        stream: &str,
        revision: i64,
        body: &str,
        leader_id: &str,
        term: u64,
    ) -> Result<bool, StoreError> {
        let Ok(term) = i64::try_from(term) else {
            return Ok(false);
        };
        let pool = self.pool();
        let stream = stream.to_owned();
        let body = body.to_owned();
        let leader_id = leader_id.to_owned();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            let inserted = tx
                .execute(APPEND_WORKSPACE_EVENT, &[&stream, &revision, &body])
                .await
                .map_err(pg_err)?;
            if inserted == 0 {
                return Ok(false);
            }
            // Check after any wait for the revision. FOR SHARE blocks a term change until commit.
            // A shared lock succeeds only when the elector's exclusive session lock is gone.
            let lease = tx
                .query_opt(
                    "WITH lease AS (
                         SELECT expires_at_ms FROM leader_leases
                         WHERE lock_key = $1 AND leader_id = $2 AND term = $3 AND term > 0
                         FOR SHARE
                     )
                     SELECT 1 FROM lease
                     WHERE expires_at_ms > EXTRACT(EPOCH FROM clock_timestamp()) * 1000
                       AND NOT pg_try_advisory_xact_lock_shared($1)",
                    &[&DEFAULT_LEADER_ADVISORY_LOCK_KEY, &leader_id, &term],
                )
                .await
                .map_err(pg_err)?;
            if lease.is_none() {
                return Ok(false);
            }
            tx.commit().await.map_err(pg_err)?;
            Ok(true)
        })
    }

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
        let snap_ver = i32::try_from(crate::migrations::PROJECTION_VERSION).unwrap_or(1);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO run_snapshots (run_id, seq, state_json, snapshot_version)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (run_id) DO UPDATE SET
                       seq = EXCLUDED.seq,
                       state_json = EXCLUDED.state_json,
                       snapshot_version = EXCLUDED.snapshot_version
                     WHERE EXCLUDED.seq >= run_snapshots.seq
                        OR run_snapshots.snapshot_version != EXCLUDED.snapshot_version",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&run_s, &seq_i, &state_val, &snap_ver])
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

    /// Reads one paginated slice of events for `run` strictly after `after_seq`, ordered by
    /// `seq ASC`. When `limit` is `Some(n)`, queries `LIMIT n + 1` in SQL and returns
    /// `(events, has_more)`; when `limit` is `None`, returns all events after `after_seq`.
    pub fn events_for_run_page(
        &self,
        run: &RunId,
        after_seq: u64,
        limit: Option<usize>,
    ) -> Result<(Vec<Event>, bool), StoreError> {
        let Some(lim) = limit else {
            return Ok((self.events_for_run_after(run, after_seq)?, false));
        };
        let pool = self.pool();
        let run_clone = run.clone();
        let after_i = i64::try_from(after_seq).unwrap_or(i64::MAX);
        let fetch = i64::try_from(lim.saturating_add(1)).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT seq, at_ms, actor_json::text, body_json::text
                     FROM events WHERE run_id = $1 AND seq > $2 ORDER BY seq ASC LIMIT $3",
                )
                .await
                .map_err(pg_err)?;
            let rows = client
                .query(&stmt, &[&run_clone.as_str(), &after_i, &fetch])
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
            let has_more = out.len() > lim;
            if has_more {
                out.truncate(lim);
            }
            Ok((out, has_more))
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
    // Linked accounts, used deliveries, adoption, deployment
    // -------------------------------------------------------------------------

    /// See [`ControlStore::link_account`](crate::backend::ControlStore::link_account). The update that
    /// changes nothing is what makes the statement answer with a row that was there.
    pub fn link_account(&self, link: &AccountLink) -> Result<String, StoreError> {
        let pool = self.pool();
        let link = link.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO identity_mappings (provider, external_account_id, oidc_subject)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (provider, external_account_id)
                     DO UPDATE SET provider = excluded.provider
                     RETURNING oidc_subject",
                )
                .await
                .map_err(pg_err)?;
            let row = client
                .query_one(
                    &stmt,
                    &[&link.bridge.as_str(), &link.account, &link.subject],
                )
                .await
                .map_err(pg_err)?;
            Ok(row.get(0))
        })
    }

    pub fn unlink_account(&self, bridge: &BridgeName, account: &str) -> Result<bool, StoreError> {
        let pool = self.pool();
        let (bridge, account) = (bridge.clone(), account.to_owned());
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "DELETE FROM identity_mappings
                     WHERE provider = $1 AND external_account_id = $2",
                )
                .await
                .map_err(pg_err)?;
            let gone = client
                .execute(&stmt, &[&bridge.as_str(), &account])
                .await
                .map_err(pg_err)?;
            Ok(gone > 0)
        })
    }

    pub fn unlink_accounts_of(&self, bridge: &BridgeName) -> Result<bool, StoreError> {
        let pool = self.pool();
        let bridge = bridge.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("DELETE FROM identity_mappings WHERE provider = $1")
                .await
                .map_err(pg_err)?;
            let gone = client
                .execute(&stmt, &[&bridge.as_str()])
                .await
                .map_err(pg_err)?;
            Ok(gone > 0)
        })
    }

    pub fn account_links(
        &self,
        bridge: Option<&BridgeName>,
        subject: Option<&str>,
    ) -> Result<Vec<AccountLink>, StoreError> {
        let pool = self.pool();
        let bridge = bridge.map(|name| name.as_str().to_owned());
        let subject = subject.map(str::to_owned);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT provider, external_account_id, oidc_subject FROM identity_mappings
                     WHERE ($1::text IS NULL OR provider = $1)
                       AND ($2::text IS NULL OR oidc_subject = $2)
                     ORDER BY provider, external_account_id",
                )
                .await
                .map_err(pg_err)?;
            let rows = client
                .query(&stmt, &[&bridge, &subject])
                .await
                .map_err(pg_err)?;
            let rows = rows.iter().map(|row| (row.get(0), row.get(1), row.get(2)));
            Ok(rows.filter_map(account_link).collect())
        })
    }

    pub fn linked_subject(
        &self,
        bridge: &BridgeName,
        account: &str,
    ) -> Result<Option<String>, StoreError> {
        let pool = self.pool();
        let (bridge, account) = (bridge.clone(), account.to_owned());
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT oidc_subject FROM identity_mappings
                     WHERE provider = $1 AND external_account_id = $2",
                )
                .await
                .map_err(pg_err)?;
            let row = client
                .query_opt(&stmt, &[&bridge.as_str(), &account])
                .await
                .map_err(pg_err)?;
            Ok(row.map(|r| r.get(0)))
        })
    }

    pub fn delivery_used(&self, key: &str) -> Result<bool, StoreError> {
        let pool = self.pool();
        let key = key.to_owned();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT 1 FROM delegated_approvals WHERE webhook_event_id = $1")
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&key]).await.map_err(pg_err)?;
            Ok(row.is_some())
        })
    }

    pub fn use_delivery(&self, key: &str, at_ms: i64) -> Result<bool, StoreError> {
        let pool = self.pool();
        let key = key.to_owned();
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
                .execute(&stmt, &[&key, &at_ms])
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

    /// Looks up the current persisted lifecycle status string for `run_id` in `runs` (`O(1)` PK lookup).
    pub fn get_run_status(&self, run_id: &str) -> Result<Option<String>, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT status FROM runs WHERE run_id = $1")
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

    /// Atomically persists a signed policy bundle only when no bundle exists yet or the existing
    /// persisted `updated_at_ms` is strictly older than `updated_at_ms`. Returns `true` when
    /// persisted and `false` when superseded by an equal or newer bundle.
    pub fn save_policy_bundle_monotonic(
        &self,
        bundle_json: &str,
        updated_at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.save_policy_bundle_monotonic_with_notify(bundle_json, updated_at_ms, None)
    }

    /// Atomically persists a signed policy bundle monotonically and, when persisted and `notify`
    /// is provided, emits `pg_notify(channel, payload)` inside the same PostgreSQL transaction
    /// so no crash window exists between policy commit and cross-pod invalidation.
    pub fn save_policy_bundle_monotonic_with_notify(
        &self,
        bundle_json: &str,
        updated_at_ms: i64,
        notify: Option<(&str, &str)>,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let body = bundle_json.to_string();
        let notify_owned = notify.map(|(ch, pl)| (ch.to_string(), pl.to_string()));
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            // A concurrent reload shares the policy lock with this writer.
            tx.batch_execute("SET LOCAL statement_timeout = '4s'")
                .await
                .map_err(pg_err)?;
            let row = tx
                .query_opt(
                    "INSERT INTO policy_state (id, bundle_json, updated_at_ms)
                     VALUES (1, $1, $2)
                     ON CONFLICT (id) DO UPDATE SET
                       bundle_json = EXCLUDED.bundle_json,
                       updated_at_ms = EXCLUDED.updated_at_ms
                     WHERE policy_state.updated_at_ms < EXCLUDED.updated_at_ms
                     RETURNING id",
                    &[&body, &updated_at_ms],
                )
                .await
                .map_err(pg_err)?;
            let persisted = row.is_some();
            if persisted {
                if let Some((ref channel, ref payload)) = notify_owned {
                    tx.execute("SELECT pg_notify($1, $2)", &[channel, payload])
                        .await
                        .map_err(pg_err)?;
                }
            }
            tx.commit().await.map_err(pg_err)?;
            Ok(persisted)
        })
    }

    /// Loads the persisted signed organization policy bundle JSON.
    pub fn load_policy_bundle_json(&self) -> Result<Option<String>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            // Bound pool wait and query together so the policy sync mutex cannot
            // remain held indefinitely when a peer holds an exclusive table lock.
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let mut client = get_client(&pool).await?;
                let tx = client.transaction().await.map_err(pg_err)?;
                tx.batch_execute("SET LOCAL statement_timeout = '4s'")
                    .await
                    .map_err(pg_err)?;
                let row = tx
                    .query_opt("SELECT bundle_json FROM policy_state WHERE id = 1", &[])
                    .await
                    .map_err(pg_err)?;
                tx.commit().await.map_err(pg_err)?;
                Ok(row.map(|r| r.get(0)))
            })
            .await
            .map_err(|_| StoreError::Postgres("policy reload timed out".into()))?
        })
    }

    /// Removes the persisted signed organization policy bundle row from `policy_state`.
    pub fn clear_policy_bundle_json(&self) -> Result<(), StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("DELETE FROM policy_state WHERE id = 1")
                .await
                .map_err(pg_err)?;
            client.execute(&stmt, &[]).await.map_err(pg_err)?;
            Ok(())
        })
    }

    /// Adds `used` to a UTC day and month of `project_id`, and answers what both add up to.
    pub fn record_spend(
        &self,
        project_id: &str,
        day_key: &str,
        month_key: &str,
        used: &Used,
    ) -> Result<(Used, Used), StoreError> {
        let pool = self.pool();
        let proj = project_id.to_string();
        let day = day_key.to_string();
        let month = month_key.to_string();
        let [cost_micros, tokens, unpriced_tokens] = used_to_columns(used);
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            let add = tx
                .prepare_cached(
                    "INSERT INTO spend_totals
                       (project_id, bucket_kind, bucket_key, cost_micros, tokens, unpriced_tokens)
                     VALUES ($1, $2, $3, $4, $5, $6)
                     ON CONFLICT (project_id, bucket_kind, bucket_key) DO UPDATE SET
                       cost_micros = spend_totals.cost_micros + EXCLUDED.cost_micros,
                       tokens = spend_totals.tokens + EXCLUDED.tokens,
                       unpriced_tokens = spend_totals.unpriced_tokens + EXCLUDED.unpriced_tokens
                     RETURNING cost_micros, tokens, unpriced_tokens",
                )
                .await
                .map_err(pg_err)?;
            let day_row = tx
                .query_one(
                    &add,
                    &[
                        &proj,
                        &LimitPeriod::Day.noun(),
                        &day,
                        &cost_micros,
                        &tokens,
                        &unpriced_tokens,
                    ],
                )
                .await
                .map_err(pg_err)?;
            let month_row = tx
                .query_one(
                    &add,
                    &[
                        &proj,
                        &LimitPeriod::Month.noun(),
                        &month,
                        &cost_micros,
                        &tokens,
                        &unpriced_tokens,
                    ],
                )
                .await
                .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
            Ok((used_in_pg_row(&day_row), used_in_pg_row(&month_row)))
        })
    }

    /// What a UTC day and month of `project_id` add up to.
    pub fn get_spend(
        &self,
        project_id: &str,
        day_key: &str,
        month_key: &str,
    ) -> Result<(Used, Used), StoreError> {
        let pool = self.pool();
        let proj = project_id.to_string();
        let day = day_key.to_string();
        let month = month_key.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let read = client
                .prepare_cached(
                    "SELECT cost_micros, tokens, unpriced_tokens FROM spend_totals
                     WHERE project_id = $1 AND bucket_kind = $2 AND bucket_key = $3",
                )
                .await
                .map_err(pg_err)?;
            let day_row = client
                .query_opt(&read, &[&proj, &LimitPeriod::Day.noun(), &day])
                .await
                .map_err(pg_err)?;
            let month_row = client
                .query_opt(&read, &[&proj, &LimitPeriod::Month.noun(), &month])
                .await
                .map_err(pg_err)?;
            let used = |row: Option<tokio_postgres::Row>| {
                row.as_ref().map(used_in_pg_row).unwrap_or_default()
            };
            Ok((used(day_row), used(month_row)))
        })
    }

    /// What each project that used something in the `period` of `key` used, by its name.
    pub fn spend_by_project(
        &self,
        period: LimitPeriod,
        key: &str,
    ) -> Result<Vec<(String, Used)>, StoreError> {
        let pool = self.pool();
        let key = key.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let read = client
                .prepare_cached(
                    "SELECT cost_micros, tokens, unpriced_tokens, project_id FROM spend_totals
                     WHERE bucket_kind = $1 AND bucket_key = $2 ORDER BY project_id",
                )
                .await
                .map_err(pg_err)?;
            let rows = client
                .query(&read, &[&period.noun(), &key])
                .await
                .map_err(pg_err)?;
            Ok(rows
                .iter()
                .map(|row| (row.get(3), used_in_pg_row(row)))
                .collect())
        })
    }

    /// Records that `actor_key` inspected `place` on `(run_id, decision_id)` durably in `opened_places`.
    pub fn record_opened_place(
        &self,
        actor_key: &str,
        decision_id: &str,
        run_id: &str,
        place: &str,
        opened_at_ms: i64,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let ak = actor_key.to_string();
        let did = decision_id.to_string();
        let rid = run_id.to_string();
        let pl = place.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO opened_places (actor_key, decision_id, run_id, place, opened_at_ms)
                     VALUES ($1, $2, $3, $4, $5)
                     ON CONFLICT (actor_key, decision_id, place) DO UPDATE SET
                       opened_at_ms = GREATEST(opened_places.opened_at_ms, EXCLUDED.opened_at_ms)",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(&stmt, &[&ak, &did, &rid, &pl, &opened_at_ms])
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Lists all recorded opened review places for `(actor_key, decision_id)` sorted lexicographically.
    pub fn opened_places_for_actor(
        &self,
        actor_key: &str,
        decision_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        let pool = self.pool();
        let ak = actor_key.to_string();
        let did = decision_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT place FROM opened_places
                     WHERE actor_key = $1 AND decision_id = $2
                     ORDER BY place ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[&ak, &did]).await.map_err(pg_err)?;
            Ok(rows.into_iter().map(|r| r.get(0)).collect())
        })
    }

    /// Persists hashed browser sessions atomically, including the maintenance handoff.
    pub fn upsert_web_sessions(
        &self,
        rows: &[crate::server_state::PersistedWebSessionRow],
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let rows = rows.to_vec();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            let stmt = tx
                .prepare_cached(
                    "INSERT INTO web_sessions
                     (session_hash, auth_json, created_at_ms, last_active_ms, expires_at_ms)
                     VALUES ($1, $2, $3, $4, $5)
                     ON CONFLICT (session_hash) DO UPDATE SET
                       auth_json = EXCLUDED.auth_json,
                       last_active_ms = GREATEST(web_sessions.last_active_ms, EXCLUDED.last_active_ms),
                       expires_at_ms = EXCLUDED.expires_at_ms",
                )
                .await
                .map_err(pg_err)?;
            for r in rows {
                tx.execute(
                    &stmt,
                    &[
                        &r.session_hash,
                        &r.auth_json,
                        &r.created_at_ms,
                        &r.last_active_ms,
                        &r.expires_at_ms,
                    ],
                )
                .await
                .map_err(pg_err)?;
            }
            tx.commit().await.map_err(pg_err)?;
            Ok(())
        })
    }

    /// Loads one persisted hashed web session by `session_hash`.
    pub fn get_web_session(
        &self,
        session_hash: &str,
    ) -> Result<Option<crate::server_state::PersistedWebSessionRow>, StoreError> {
        let pool = self.pool();
        let sh = session_hash.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT session_hash, auth_json, created_at_ms, last_active_ms, expires_at_ms
                     FROM web_sessions WHERE session_hash = $1",
                )
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&sh]).await.map_err(pg_err)?;
            Ok(row.map(|r| crate::server_state::PersistedWebSessionRow {
                session_hash: r.get(0),
                auth_json: r.get(1),
                created_at_ms: r.get(2),
                last_active_ms: r.get(3),
                expires_at_ms: r.get(4),
            }))
        })
    }

    /// Atomically extends `last_active_ms` and sliding `expires_at_ms` for an unexpired web session.
    /// Returns `true` when the row exists and is still valid, `false` when deleted/revoked or expired.
    pub fn touch_web_session(
        &self,
        session_hash: &str,
        last_active_ms: i64,
        new_expires_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let sh = session_hash.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "UPDATE web_sessions
                     SET last_active_ms = GREATEST(last_active_ms, $2),
                         expires_at_ms = GREATEST(expires_at_ms, $3)
                     WHERE session_hash = $1 AND expires_at_ms > $2",
                )
                .await
                .map_err(pg_err)?;
            let affected = client
                .execute(&stmt, &[&sh, &last_active_ms, &new_expires_at_ms])
                .await
                .map_err(pg_err)?;
            Ok(affected > 0)
        })
    }

    /// Deletes a persisted web session by `session_hash`.
    pub fn delete_web_session(&self, session_hash: &str) -> Result<bool, StoreError> {
        let pool = self.pool();
        let sh = session_hash.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("DELETE FROM web_sessions WHERE session_hash = $1")
                .await
                .map_err(pg_err)?;
            let affected = client.execute(&stmt, &[&sh]).await.map_err(pg_err)?;
            Ok(affected > 0)
        })
    }

    /// Deletes a persisted web session only if its durable `expires_at_ms <= now_ms`.
    pub fn delete_web_session_if_expired(
        &self,
        session_hash: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let sh = session_hash.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "DELETE FROM web_sessions WHERE session_hash = $1 AND expires_at_ms <= $2",
                )
                .await
                .map_err(pg_err)?;
            let affected = client
                .execute(&stmt, &[&sh, &now_ms])
                .await
                .map_err(pg_err)?;
            Ok(affected > 0)
        })
    }

    /// Inserts a short-lived pending OIDC PKCE login state and prunes expired entries.
    pub fn insert_oidc_pending_login(
        &self,
        row: &crate::server_state::PersistedOidcPendingLogin,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let row = row.clone();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            tx.execute(
                "DELETE FROM oidc_pending_logins WHERE expires_at_ms <= $1",
                &[&now_ms],
            )
            .await
            .map_err(pg_err)?;
            tx.execute(
                "INSERT INTO oidc_pending_logins
                 (state_hash, code_verifier, redirect_uri, next_path, created_at_ms, expires_at_ms)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (state_hash) DO UPDATE SET
                   code_verifier = EXCLUDED.code_verifier,
                   redirect_uri = EXCLUDED.redirect_uri,
                   next_path = EXCLUDED.next_path,
                   created_at_ms = EXCLUDED.created_at_ms,
                   expires_at_ms = EXCLUDED.expires_at_ms",
                &[
                    &row.state_hash,
                    &row.code_verifier,
                    &row.redirect_uri,
                    &row.next_path,
                    &row.created_at_ms,
                    &row.expires_at_ms,
                ],
            )
            .await
            .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
            Ok(())
        })
    }

    /// Atomically consumes and returns a pending OIDC PKCE login state if present and unexpired.
    pub fn take_oidc_pending_login(
        &self,
        state_hash: &str,
        now_ms: i64,
    ) -> Result<Option<crate::server_state::PersistedOidcPendingLogin>, StoreError> {
        let pool = self.pool();
        let sh = state_hash.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "DELETE FROM oidc_pending_logins
                     WHERE state_hash = $1
                     RETURNING state_hash, code_verifier, redirect_uri, next_path, created_at_ms, expires_at_ms",
                )
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&sh]).await.map_err(pg_err)?;
            Ok(row
                .map(|r| crate::server_state::PersistedOidcPendingLogin {
                    state_hash: r.get(0),
                    code_verifier: r.get(1),
                    redirect_uri: r.get(2),
                    next_path: r.get(3),
                    created_at_ms: r.get(4),
                    expires_at_ms: r.get(5),
                })
                .filter(|r| r.expires_at_ms > now_ms))
        })
    }

    /// Deletes expired or idle web sessions from `web_sessions`.
    pub fn prune_expired_web_sessions(
        &self,
        now_ms: i64,
        idle_cutoff_ms: i64,
    ) -> Result<usize, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "DELETE FROM web_sessions WHERE expires_at_ms <= $1 OR last_active_ms <= $2",
                )
                .await
                .map_err(pg_err)?;
            let affected = client
                .execute(&stmt, &[&now_ms, &idle_cutoff_ms])
                .await
                .map_err(pg_err)?;
            Ok(usize::try_from(affected).unwrap_or(0))
        })
    }

    /// Atomically checks and adds `delta_tokens` to `gateway_run_usage` for `run_id` using a
    /// single conditional upsert safe under PostgreSQL `READ COMMITTED` concurrency.
    /// A capped addition reserves capacity until settlement. An uncapped addition records spend.
    pub fn add_gateway_run_usage(
        &self,
        run_id: &str,
        delta_tokens: u64,
        now_ms: i64,
        limit_tokens: Option<u64>,
    ) -> Result<(u64, bool), StoreError> {
        if let Some(cap) = limit_tokens {
            if cap > 0 && delta_tokens > cap {
                let current = self.get_gateway_run_usage(run_id)?;
                return Ok((current, false));
            }
        }
        let pool = self.pool();
        let rid = run_id.to_string();
        let delta_i = i64::try_from(delta_tokens).unwrap_or(i64::MAX);
        let cap_i = limit_tokens
            .filter(|&c| c > 0)
            .map(|c| i64::try_from(c).unwrap_or(i64::MAX))
            .unwrap_or(0);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO gateway_run_usage (run_id, tokens, updated_at_ms, reserved_tokens)
                     VALUES ($1, $2::BIGINT, $3::BIGINT, CASE WHEN $4::BIGINT > 0 THEN $2::BIGINT ELSE 0 END)
                     ON CONFLICT (run_id) DO UPDATE SET
                       reserved_tokens = gateway_run_usage.reserved_tokens + EXCLUDED.reserved_tokens,
                       tokens = gateway_run_usage.tokens + EXCLUDED.tokens,
                       updated_at_ms = EXCLUDED.updated_at_ms
                     WHERE $4::BIGINT <= 0::BIGINT
                        OR gateway_run_usage.tokens + EXCLUDED.tokens <= $4::BIGINT
                     RETURNING tokens",
                )
                .await
                .map_err(pg_err)?;
            if let Some(row) = client
                .query_opt(&stmt, &[&rid, &delta_i, &now_ms, &cap_i])
                .await
                .map_err(pg_err)?
            {
                let total = u64::try_from(row.get::<_, i64>(0)).unwrap_or(0);
                return Ok((total, true));
            }
            let cur_stmt = client
                .prepare_cached("SELECT tokens FROM gateway_run_usage WHERE run_id = $1")
                .await
                .map_err(pg_err)?;
            let current = client
                .query_opt(&cur_stmt, &[&rid])
                .await
                .map_err(pg_err)?
                .map(|r| u64::try_from(r.get::<_, i64>(0)).unwrap_or(0))
                .unwrap_or(0);
            Ok((current, false))
        })
    }

    /// Atomically settles a prior gateway token reservation (`reserved_tokens`) against
    /// actual `observed_tokens`, clamping the resulting usage at zero.
    pub fn settle_gateway_run_usage(
        &self,
        run_id: &str,
        reserved_tokens: u64,
        observed_tokens: u64,
        now_ms: i64,
    ) -> Result<u64, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        let res_i = i64::try_from(reserved_tokens).unwrap_or(i64::MAX);
        let obs_i = i64::try_from(observed_tokens).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO gateway_run_usage (run_id, tokens, updated_at_ms)
                     VALUES ($1, $3::BIGINT, $4::BIGINT)
                     ON CONFLICT (run_id) DO UPDATE SET
                       reserved_tokens = GREATEST(0::BIGINT, gateway_run_usage.reserved_tokens - $2::BIGINT),
                       tokens = GREATEST(0::BIGINT, gateway_run_usage.tokens - $2::BIGINT) + $3::BIGINT,
                       updated_at_ms = EXCLUDED.updated_at_ms
                     RETURNING tokens",
                )
                .await
                .map_err(pg_err)?;
            let row = client
                .query_one(&stmt, &[&rid, &res_i, &obs_i, &now_ms])
                .await
                .map_err(pg_err)?;
            Ok(u64::try_from(row.get::<_, i64>(0)).unwrap_or(0))
        })
    }

    /// Reads the accumulated gateway token count for `run_id`.
    pub fn get_gateway_run_usage(&self, run_id: &str) -> Result<u64, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT tokens FROM gateway_run_usage WHERE run_id = $1")
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&rid]).await.map_err(pg_err)?;
            Ok(row
                .map(|r| u64::try_from(r.get::<_, i64>(0)).unwrap_or(0))
                .unwrap_or(0))
        })
    }

    pub fn seed_gateway_run_usage_floor(
        &self,
        run_id: &str,
        floor_tokens: u64,
        now_ms: i64,
    ) -> Result<u64, StoreError> {
        let pool = self.pool();
        let rid = run_id.to_string();
        let floor_i = i64::try_from(floor_tokens).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO gateway_run_usage (run_id, tokens, updated_at_ms)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (run_id) DO UPDATE SET
                       tokens = GREATEST(gateway_run_usage.tokens,
                           EXCLUDED.tokens + gateway_run_usage.reserved_tokens),
                       updated_at_ms = GREATEST(gateway_run_usage.updated_at_ms, EXCLUDED.updated_at_ms)
                     RETURNING tokens",
                )
                .await
                .map_err(pg_err)?;
            let row = client
                .query_one(&stmt, &[&rid, &floor_i, &now_ms])
                .await
                .map_err(pg_err)?;
            Ok(u64::try_from(row.get::<_, i64>(0)).unwrap_or(0))
        })
    }

    /// Atomically checks and increments the per-minute rate limit window for `actor_key` using
    /// a single conditional upsert safe under PostgreSQL `READ COMMITTED` concurrency.
    pub fn check_and_increment_rate_limit(
        &self,
        actor_key: &str,
        window_minute: i64,
        limit_per_minute: u32,
    ) -> Result<bool, StoreError> {
        /// Retention horizon in minutes kept in `rate_limit_windows` before pruning stale windows.
        const RATE_WINDOW_RETAIN_MINUTES: i64 = 5;

        if limit_per_minute == 0 {
            return Ok(false);
        }
        let pool = self.pool();
        let ak = actor_key.to_string();
        let limit_i = i64::from(limit_per_minute);
        let prune_before = window_minute.saturating_sub(RATE_WINDOW_RETAIN_MINUTES);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO rate_limit_windows (actor_key, window_minute, request_count)
                     VALUES ($1, $2::BIGINT, 1::BIGINT)
                     ON CONFLICT (actor_key, window_minute) DO UPDATE SET
                       request_count = rate_limit_windows.request_count + 1::BIGINT
                     WHERE rate_limit_windows.request_count < $3::BIGINT
                     RETURNING request_count",
                )
                .await
                .map_err(pg_err)?;
            let allowed = client
                .query_opt(&stmt, &[&ak, &window_minute, &limit_i])
                .await
                .map_err(pg_err)?
                .is_some();
            if allowed {
                let prune_stmt = client
                    .prepare_cached("DELETE FROM rate_limit_windows WHERE window_minute < $1")
                    .await
                    .map_err(pg_err)?;
                // best-effort: prune stale rate limit windows older than the retention horizon.
                let _ = client.execute(&prune_stmt, &[&prune_before]).await;
            }
            Ok(allowed)
        })
    }

    /// Loads the persisted draft PR record for `(project_id, workflow_name)`, if any.
    pub fn get_workflow_draft_pr(
        &self,
        project_id: &str,
        workflow_name: &str,
    ) -> Result<Option<crate::server_state::PersistedWorkflowDraftPr>, StoreError> {
        let pool = self.pool();
        let pid = project_id.to_string();
        let wfn = workflow_name.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT project_id, workflow_name, branch_name, pr_number, revision, head_sha, pending_head_sha, updated_at_ms
                     FROM workflow_draft_prs WHERE project_id = $1 AND workflow_name = $2",
                )
                .await
                .map_err(pg_err)?;
            let row = client
                .query_opt(&stmt, &[&pid, &wfn])
                .await
                .map_err(pg_err)?;
            Ok(row.map(|r| crate::server_state::PersistedWorkflowDraftPr {
                project_id: r.get(0),
                workflow_name: r.get(1),
                branch_name: r.get(2),
                pr_number: u64::try_from(r.get::<_, i64>(3)).unwrap_or(0),
                revision: r.get(4),
                head_sha: r.get(5),
                pending_head_sha: r.get(6),
                updated_at_ms: r.get(7),
            }))
        })
    }

    /// Upserts a persisted workflow draft PR record in `workflow_draft_prs`.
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
        let pool = self.pool();
        let pid = project_id.to_string();
        let wfn = workflow_name.to_string();
        let br = branch_name.to_string();
        let rev = revision.to_string();
        let hsha = head_sha.to_string();
        let pr_i = i64::try_from(pr_number).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO workflow_draft_prs
                     (project_id, workflow_name, branch_name, pr_number, revision, head_sha, pending_head_sha, updated_at_ms)
                     VALUES ($1, $2, $3, $4, $5, $6, '', $7)
                     ON CONFLICT (project_id, workflow_name) DO UPDATE SET
                       branch_name = EXCLUDED.branch_name,
                       pr_number = EXCLUDED.pr_number,
                       revision = EXCLUDED.revision,
                       head_sha = EXCLUDED.head_sha,
                       pending_head_sha = '',
                       updated_at_ms = EXCLUDED.updated_at_ms",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(
                    &stmt,
                    &[&pid, &wfn, &br, &pr_i, &rev, &hsha, &updated_at_ms],
                )
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Atomically inserts (when `expected_revision` is `None`) or updates (when `expected_revision`
    /// matches the current stored `revision`) a persisted workflow draft PR record.
    pub fn cas_upsert_workflow_draft_pr(
        &self,
        draft: &crate::server_state::PersistedWorkflowDraftPr,
        expected_revision: Option<&str>,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let pid = draft.project_id.clone();
        let wfn = draft.workflow_name.clone();
        let exp = expected_revision.map(String::from);
        let br = draft.branch_name.clone();
        let new_rev = draft.revision.clone();
        let hsha = draft.head_sha.clone();
        let psha = draft.pending_head_sha.clone();
        let updated_at_ms = draft.updated_at_ms;
        let pr_i = i64::try_from(draft.pr_number).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            match exp {
                None => {
                    let stmt = client
                        .prepare_cached(
                            "INSERT INTO workflow_draft_prs
                             (project_id, workflow_name, branch_name, pr_number, revision, head_sha, pending_head_sha, updated_at_ms)
                             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                             ON CONFLICT (project_id, workflow_name) DO NOTHING
                             RETURNING project_id",
                        )
                        .await
                        .map_err(pg_err)?;
                    let inserted = client
                        .query_opt(
                            &stmt,
                            &[&pid, &wfn, &br, &pr_i, &new_rev, &hsha, &psha, &updated_at_ms],
                        )
                        .await
                        .map_err(pg_err)?
                        .is_some();
                    Ok(inserted)
                }
                Some(exp_rev) => {
                    let stmt = client
                        .prepare_cached(
                            "UPDATE workflow_draft_prs
                             SET branch_name = $3, pr_number = $4, revision = $5, head_sha = $6, pending_head_sha = $7, updated_at_ms = $8
                             WHERE project_id = $1 AND workflow_name = $2 AND revision = $9",
                        )
                        .await
                        .map_err(pg_err)?;
                    let affected = client
                        .execute(
                            &stmt,
                            &[
                                &pid,
                                &wfn,
                                &br,
                                &pr_i,
                                &new_rev,
                                &hsha,
                                &psha,
                                &updated_at_ms,
                                &exp_rev,
                            ],
                        )
                        .await
                        .map_err(pg_err)?;
                    Ok(affected > 0)
                }
            }
        })
    }

    /// Deletes a persisted workflow draft PR record from `workflow_draft_prs`.
    pub fn delete_workflow_draft_pr(
        &self,
        project_id: &str,
        workflow_name: &str,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let pid = project_id.to_string();
        let wfn = workflow_name.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "DELETE FROM workflow_draft_prs WHERE project_id = $1 AND workflow_name = $2",
                )
                .await
                .map_err(pg_err)?;
            let affected = client.execute(&stmt, &[&pid, &wfn]).await.map_err(pg_err)?;
            Ok(affected > 0)
        })
    }

    /// Deletes a persisted workflow draft PR record only if its stored `revision` matches
    /// `expected_revision`, preventing retirement of a concurrently replaced draft PR.
    pub fn delete_workflow_draft_pr_if_revision(
        &self,
        project_id: &str,
        workflow_name: &str,
        expected_revision: &str,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let pid = project_id.to_string();
        let wfn = workflow_name.to_string();
        let exp = expected_revision.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "DELETE FROM workflow_draft_prs
                     WHERE project_id = $1 AND workflow_name = $2 AND revision = $3",
                )
                .await
                .map_err(pg_err)?;
            let affected = client
                .execute(&stmt, &[&pid, &wfn, &exp])
                .await
                .map_err(pg_err)?;
            Ok(affected > 0)
        })
    }

    /// Atomically acquires a time-bounded merge-queue reconciliation lock for `project_id`
    /// using a single conditional upsert safe under PostgreSQL `READ COMMITTED` concurrency.
    pub fn try_acquire_merge_queue_reconcile_lock(
        &self,
        project_id: &str,
        holder_id: &str,
        now_ms: i64,
        ttl_ms: i64,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let pid = project_id.to_string();
        let hid = holder_id.to_string();
        let expires_at_ms = now_ms.saturating_add(ttl_ms.max(1));
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO merge_queue_reconcile_locks (project_id, holder_id, expires_at_ms)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (project_id) DO UPDATE SET
                       holder_id = EXCLUDED.holder_id,
                       expires_at_ms = EXCLUDED.expires_at_ms
                     WHERE merge_queue_reconcile_locks.holder_id = EXCLUDED.holder_id
                        OR merge_queue_reconcile_locks.expires_at_ms <= $4
                     RETURNING holder_id",
                )
                .await
                .map_err(pg_err)?;
            let acquired = client
                .query_opt(&stmt, &[&pid, &hid, &expires_at_ms, &now_ms])
                .await
                .map_err(pg_err)?
                .is_some();
            Ok(acquired)
        })
    }

    /// Releases the merge-queue reconciliation lock for `project_id` if still owned by `holder_id`.
    pub fn release_merge_queue_reconcile_lock(
        &self,
        project_id: &str,
        holder_id: &str,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let pid = project_id.to_string();
        let hid = holder_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "DELETE FROM merge_queue_reconcile_locks
                     WHERE project_id = $1 AND holder_id = $2",
                )
                .await
                .map_err(pg_err)?;
            client.execute(&stmt, &[&pid, &hid]).await.map_err(pg_err)?;
            Ok(())
        })
    }

    /// Returns whether `holder_id` currently owns an unexpired reconciliation lock for `project_id`.
    pub fn is_merge_queue_reconcile_lock_held(
        &self,
        project_id: &str,
        holder_id: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let pid = project_id.to_string();
        let hid = holder_id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT 1 FROM merge_queue_reconcile_locks
                     WHERE project_id = $1 AND holder_id = $2 AND expires_at_ms > $3",
                )
                .await
                .map_err(pg_err)?;
            let held = client
                .query_opt(&stmt, &[&pid, &hid, &now_ms])
                .await
                .map_err(pg_err)?
                .is_some();
            Ok(held)
        })
    }
}

pub(crate) async fn append_public_event_in_pg_tx(
    tx: &tokio_postgres::Transaction<'_>,
    at_ms: i64,
    kind: &str,
    run_id: &str,
    mut body_val: serde_json::Value,
) -> Result<u64, StoreError> {
    tx.execute(
        "SELECT pg_advisory_xact_lock($1)",
        &[&crate::postgres::POSTGRES_PUBLIC_EVENTS_LOCK_KEY],
    )
    .await
    .map_err(pg_err)?;
    crate::server_state::mirror_decision_id_field(&mut body_val);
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
    let payload_str = serde_json::to_string(&serde_json::json!({
        "position": pos,
        "at_ms": at_ms,
        "kind": kind,
        "run_id": run_id,
        "payload": body_val,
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
